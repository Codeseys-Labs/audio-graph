use super::*;
use std::task::{Context, Wake, Waker};
use tokio::sync::Notify;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(5);

fn reply() -> String {
    let body = r#"{"model":"fixture","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

// Register a real waker without polling the caller a second time. Its next
// wake tells the test that the result is ready even if nobody receives it.
struct CompletionWake(Notify);

impl Wake for CompletionWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

fn start<F: Future>(call: std::pin::Pin<&mut F>) -> Arc<CompletionWake> {
    let ready = Arc::new(CompletionWake(Notify::new()));
    let waker = Waker::from(ready.clone());
    assert!(call.poll(&mut Context::from_waker(&waker)).is_pending());
    ready
}

async fn wait_for_receipts(capture: &ReceiptCapture, count: usize) {
    timeout(DEADLINE, async {
        while capture.count() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("every observed request has a receipt");
}

#[tokio::test]
async fn drop_in_flight_leaves_the_actual_response_to_the_worker() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter = api_request_adapter(
        &format!("http://{}/v1", listener.local_addr().unwrap()),
        AppPolicy::allow(),
    );
    let request = adapter
        .chat_request(&history(), "graph", LlmSamplingParams::default())
        .unwrap();
    let cancel = CancellationToken::new();
    let mut call = Box::pin(dispatch_completion(&adapter, request, cancel.clone()));
    let capture = ReceiptCapture::start();
    start(call.as_mut());
    let (mut socket, _) = timeout(DEADLINE, listener.accept()).await.unwrap().unwrap();
    let mut first_byte = [0; 1];
    timeout(DEADLINE, socket.read_exact(&mut first_byte))
        .await
        .unwrap()
        .unwrap();
    // The token wakes the caller, but it is dropped before it can poll that wake.
    cancel.cancel();
    drop(call);
    socket.write_all(reply().as_bytes()).await.unwrap();
    wait_for_receipts(&capture, 1).await;
    let receipts = capture.finish();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].data_classes, CHAT_DATA_CLASSES.to_vec());
    assert_eq!(receipts[0].usage.total_tokens, Some(7));
    assert_eq!(receipts[0].terminal_diagnostic, None);
}

#[tokio::test]
async fn completed_response_has_one_owner_when_the_waiter_drops_or_cancels() {
    let base = scripted_server(|_, _| reply()).await;
    let adapter = api_request_adapter(&format!("{base}/v1"), AppPolicy::allow());
    for poll_cancel in [false, true] {
        let cancel = CancellationToken::new();
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .unwrap();
        let mut call = Box::pin(dispatch_completion(&adapter, request, cancel.clone()));
        let capture = ReceiptCapture::start();
        let ready = start(call.as_mut());
        timeout(DEADLINE, ready.0.notified())
            .await
            .expect("worker finished");
        if poll_cancel {
            cancel.cancel();
            let error = call.await.expect_err("token wins the ready-result race");
            assert_eq!(code_of(&error.diagnostic), Some(Code::Cancelled));
            assert_eq!(error.receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
            assert!(
                capture.finish().is_empty(),
                "caller received the sent receipt"
            );
        } else {
            drop(call);
            let receipts = capture.finish();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].usage.total_tokens, Some(7));
            assert_eq!(receipts[0].terminal_diagnostic, None);
        }
    }
}

#[tokio::test]
async fn collecting_the_response_delivers_its_receipt_only_to_the_caller() {
    let base = scripted_server(|_, _| reply()).await;
    let adapter = api_request_adapter(&format!("{base}/v1"), AppPolicy::allow());
    let request = adapter
        .chat_request(&history(), "graph", LlmSamplingParams::default())
        .unwrap();
    let capture = ReceiptCapture::start();
    let result = dispatch_completion(&adapter, request, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.receipt.usage.total_tokens, Some(7));
    assert!(capture.finish().is_empty());
}

#[tokio::test]
async fn drop_during_openrouter_backoff_accounts_for_both_sends() {
    let first_response = Arc::new(Notify::new());
    let observed = first_response.clone();
    crate::llm::http_diag::after_send::set(move || observed.notify_one());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let base = scripted_server(move |attempt, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
        } else {
            reply()
        }
    }).await;
    let adapter = openrouter_request_adapter(&format!("{base}/api/v1"), AppPolicy::allow());
    let request = adapter
        .chat_request(&history(), "graph", LlmSamplingParams::default())
        .unwrap();
    let capture = ReceiptCapture::start();
    let mut call = Box::pin(dispatch_completion(
        &adapter,
        request,
        CancellationToken::new(),
    ));
    start(call.as_mut());
    timeout(DEADLINE, first_response.notified())
        .await
        .expect("first HTTP response observed");
    crate::llm::http_diag::after_send::set(|| {});
    assert_eq!(count.load(Ordering::SeqCst), 1);
    drop(call);
    wait_for_receipts(&capture, 2).await;
    let receipts = capture.finish();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(receipts.len(), 2);
    assert!(receipts[0].terminal_diagnostic.is_some());
    assert_eq!(receipts[1].usage.total_tokens, Some(7));
    assert!(
        receipts
            .iter()
            .all(|r| r.data_classes == CHAT_DATA_CLASSES.to_vec())
    );
}

#[tokio::test]
async fn dropping_a_waiter_before_send_does_not_invent_a_sent_receipt() {
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    let base = scripted_server(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        reply()
    })
    .await;
    let client = ApiClient::new(api_config(&format!("{base}/v1"), "fixture"))
        .with_content_egress_policy(AppPolicy::allow());
    let slot = Arc::new(Mutex::new(Some(client.clone())));
    let adapter =
        OpenAiCompatLlm::admitted(AdmittedClient::Present(client.admitted_from(slot.clone())));
    let request = adapter
        .chat_request(&history(), "graph", LlmSamplingParams::default())
        .unwrap();
    let capture = ReceiptCapture::start();
    let mut call = Box::pin(dispatch_completion(
        &adapter,
        request,
        CancellationToken::new(),
    ));
    let ready = start(call.as_mut());
    // On this current-thread runtime the HTTP worker is still queued.
    *slot.lock().unwrap() = None;
    drop(call);
    timeout(DEADLINE, ready.0.notified())
        .await
        .expect("refused worker finished");
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    assert!(capture.finish().is_empty());
}
