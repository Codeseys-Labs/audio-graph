use super::*;
use crate::asr::ws_fixture;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

const FINAL: &str = r#"{"type":"Results","is_final":true,"speech_final":true,"start":2.0,"duration":0.3,"channel":{"alternatives":[{"transcript":"drained final","confidence":0.9,"words":[]}]}}"#;

/// Healthy link, send buffer momentarily full at Stop: the peer resumes
/// reading after `resume_ms`, then answers CloseStream with a final.
async fn stop_with_briefly_full_buffer(resume_ms: u64, queued_chunk: bool) -> Vec<DeepgramEvent> {
    let (client, mut server) = ws_fixture::backpressured_pair().await;
    let (writer, reader) = client.split();
    let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
    if queued_chunk {
        audio.send(AudioCmd::Chunk(b"tail".to_vec())).unwrap();
    }
    let (event_tx, events) = crossbeam_channel::unbounded();
    let stop_signal = Arc::new(AsrSessionStop::default());
    // DeepgramStreamingClient::disconnect order: latch, then Stop command.
    stop_signal.request(AsrStopReason::UserRequested);
    audio.send(AudioCmd::Stop).unwrap();
    let peer = tokio::spawn(async move {
        let mut saw_tail = false;
        tokio::time::sleep(Duration::from_millis(resume_ms)).await;
        loop {
            match server.next().await {
                Some(Ok(Message::Binary(b))) if b.is_empty() => break,
                Some(Ok(Message::Binary(b))) if b.as_ref() == b"tail" => saw_tail = true,
                Some(Ok(_)) => continue,
                _ => return false,
            }
        }
        assert_eq!(saw_tail, queued_chunk);
        let _ = server.send(Message::Text(FINAL.into())).await;
        let _ = server.close(None).await;
        true
    });
    let worker = session_task_with_backoff(
        DeepgramSessionCtx {
            writer,
            reader,
            audio_rx,
            event_tx,
            config: test_config("nova-3"),
            connected: Arc::default(),
            disconnected_emitted: Arc::default(),
            stop_signal,
            pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(usize::from(
                queued_chunk,
            ))),
            run_io_entries: None,
            reconnect_opener: Some(Arc::new(|_| panic!("Stop must not reconnect"))),
        },
        |_| Duration::ZERO,
        tokio::time::Instant::now,
    );

    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("worker hung");
    assert!(peer.await.unwrap(), "peer must receive CloseStream");
    events.try_iter().collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_briefly_full_buffer_keeps_final_words() {
    for queued_chunk in [false, true] {
        let events = stop_with_briefly_full_buffer(150, queued_chunk).await;
        assert!(matches!(events.as_slice(), [
            DeepgramEvent::Transcript { text, .. }, DeepgramEvent::Turn { .. },
            DeepgramEvent::Disconnected
        ] if text == "drained final"));
    }
}

#[tokio::test]
async fn delayed_server_close_receives_its_close_reply() {
    let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
        assert!(
            matches!(socket.next().await, Some(Ok(Message::Binary(bytes))) if bytes.is_empty())
        );
        tokio::time::sleep(Duration::from_millis(550)).await;
        socket.send(Message::Close(None)).await.unwrap();
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    })
    .await;
    let (mut writer, mut reader) = ws_fixture::connect_client(&url).await.split();
    let (audio, mut rx) = tokio_mpsc::unbounded_channel();
    let (events, _received) = crossbeam_channel::unbounded();
    let stop = AsrSessionStop::default();
    stop.request(AsrStopReason::UserRequested);
    audio.send(AudioCmd::Stop).unwrap();
    let guard = AsrWsWriteGuard::new(
        "asr.deepgram",
        crate::asr::ProviderContentEgressPolicy::allow(),
    );
    assert!(matches!(
        run_io(
            &mut writer,
            &mut reader,
            &mut rx,
            &events,
            &stop,
            &Arc::default(),
            &guard
        )
        .await,
        DisconnectKind::UserRequested
    ));
    drop((writer, reader));
    tokio::time::timeout(Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
}
