//! Speak-aloud loop: chat token deltas → TTS → audio playback.
//!
//! Wave C / audio-graph-92c7 / ADR-0006 sub-decision A consequence.
//!
//! When `AppSettings::speak_aloud` is true and `tts_provider` is something
//! other than `None`, [`SpeakAloudPipe`] glues three Wave A/B components
//! together:
//!
//! ```text
//!   chat-token-delta events ──────► clause buffer ──flush──► TtsSession.speak()
//!                                                                │
//!                                                                ▼
//!                                                       TtsEventStream
//!                                                                │
//!                                                                ▼ AudioChunk
//!                                                       AudioPlayer.push_samples
//!                                                                │
//!                                                                ▼
//!                                                          cpal callback → device
//! ```
//!
//! Cancellation propagates the same chain: `cancel_streaming_chat` →
//! [`SpeakAloudPipe::cancel`] which calls `TtsSession::clear()` (server
//! drops the in-flight utterance) AND `AudioPlayer::cancel()` (device
//! callback drains its ringbuf + emits silence).

use audio_graph_provider_contract::{
    CancellationToken, RuntimeOperation,
    tts::{TtsEvent, TtsEventStream, TtsSession},
};
use futures_util::StreamExt;

use crate::credentials::CredentialStore;
use crate::playback::{AudioPlayer, PlaybackConfig, PlaybackError};
use crate::settings::TtsProvider;

/// Punctuation marks that mark a clause boundary and trigger a TTS flush.
/// Aggressive flushing keeps first-audio latency low: the TTS provider can
/// start synthesising "Hello," without waiting for the rest of the sentence.
///
/// Newline is included so well-formatted markdown lists also flush
/// per-bullet.
fn is_clause_boundary(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '—' | '\n')
}

/// Live speak-aloud pipe. Each `start_streaming_chat` invocation creates one
/// when settings request it; the pipe lives as long as the streaming chat
/// task, then drops on `finish` or `cancel`.
pub struct SpeakAloudPipe {
    session: Box<dyn TtsSession>,
    player: AudioPlayer,
    /// Buffer accumulating un-flushed text. Reset on each clause-boundary flush.
    pending: String,
    /// Cancel token shared with the audio-pump task. On drop / cancel we
    /// fire the token to stop the pump cleanly.
    audio_pump_cancel: CancellationToken,
}

impl SpeakAloudPipe {
    /// Construct a speak-aloud pipe. Returns `Ok(None)` when speak-aloud is
    /// disabled or the TTS provider is `None` — the caller should treat
    /// this as a no-op (regular streaming chat continues without TTS).
    pub async fn maybe_new(
        speak_aloud: bool,
        tts_provider: &TtsProvider,
        credentials: &Result<CredentialStore, crate::credentials::LegacyCredentialError>,
        content_egress_policy: crate::asr::ProviderContentEgressPolicy,
        player: AudioPlayer,
    ) -> Result<Option<Self>, String> {
        if !speak_aloud {
            return Ok(None);
        }
        let Some(crate::tts::ResolvedTtsRoute { provider, request }) =
            crate::tts::resolve(tts_provider, credentials, content_egress_policy)?
        else {
            return Ok(None);
        };
        let sample_rate = request.config.sample_rate;
        let cancel = CancellationToken::new();
        let mut session = provider
            .open_session(request, CancellationToken::new())
            .await
            .map_err(|error| format!("tts_session_open:{error}"))?;
        match player.open_default_for(
            PlaybackConfig {
                source_sample_rate: sample_rate,
                source_channels: 1,
            },
            RuntimeOperation::SpeechSynthesis,
        ) {
            Ok(()) => {}
            Err(PlaybackError::Cancelled) => return Ok(None),
            Err(_) => return Err("playback_device_unavailable".to_owned()),
        }
        let events = session
            .take_events()
            .ok_or_else(|| "tts_event_stream_unavailable".to_owned())?;
        let cancel_for_task = cancel.clone();
        let player_for_task = player.clone();
        crate::worker_group::process_workers().spawn_task_on(
            &tokio::runtime::Handle::current(),
            async move {
                pump_audio(events, player_for_task, cancel_for_task).await;
            },
        );
        Ok(Some(Self {
            session,
            player,
            pending: String::new(),
            audio_pump_cancel: cancel,
        }))
    }
    /// Test-only constructor bypassing provider/device wiring in [`Self::maybe_new`].
    /// goes through `maybe_new`; this seam lets unit tests inject a fake
    /// [`TtsSession`] + a no-device [`AudioPlayer`] to assert the
    /// clause-buffering and barge-in ordering without any network or audio
    /// hardware. Behaviour of the methods under test is identical.
    #[cfg(test)]
    fn from_parts(
        session: Box<dyn TtsSession>,
        player: AudioPlayer,
        audio_pump_cancel: CancellationToken,
    ) -> Self {
        Self {
            session,
            player,
            pending: String::new(),
            audio_pump_cancel,
        }
    }

    /// Append a delta from the streaming chat. Flushes to the TTS provider
    /// at clause boundaries.
    pub fn append_delta(&mut self, delta: &str) -> Result<(), String> {
        self.pending.push_str(delta);

        // Find the last clause-boundary character in the pending buffer.
        // Anything up to and including it gets flushed; anything after
        // stays buffered for the next call.
        let mut split_at: Option<usize> = None;
        for (idx, ch) in self.pending.char_indices() {
            if is_clause_boundary(ch) {
                // Include the boundary character itself in the flushed chunk.
                split_at = Some(idx + ch.len_utf8());
            }
        }
        if let Some(boundary) = split_at {
            let to_flush: String = self.pending.drain(..boundary).collect();
            if !to_flush.trim().is_empty() {
                self.session
                    .speak(&to_flush)
                    .map_err(|e| format!("tts_speak:{e}"))?;
            }
        }
        Ok(())
    }

    /// Final flush at end-of-reply. Sends any unflushed buffer + a Flush
    /// frame to force synthesis of the trailing fragment.
    pub fn finish(self) -> Result<(), String> {
        let Self {
            mut session,
            player: _player,
            pending,
            audio_pump_cancel: _,
        } = self;
        if !pending.trim().is_empty() {
            session
                .speak(&pending)
                .map_err(|e| format!("tts_speak:{e}"))?;
        }
        session.flush().map_err(|e| format!("tts_flush:{e}"))?;
        let _ = session.close();
        crate::worker_group::process_workers().spawn_task_on(
            &tokio::runtime::Handle::current(),
            async move {
                match session.finish().await {
                    Ok(receipt) => {
                        if let Some(diagnostic) = receipt.terminal_diagnostic {
                            log::warn!("TTS session ended: {diagnostic}");
                        }
                    }
                    Err(diagnostic) => log::warn!("TTS session finish failed: {diagnostic}"),
                }
            },
        );
        Ok(())
    }

    /// Barge-in: cancel the in-flight utterance + drain audio playback.
    /// Frames already on the wire / in the ringbuf are dropped at the
    /// session layer (audio-graph-7107) and the playback callback (cpal
    /// drain).
    pub fn cancel(self) -> Result<(), String> {
        let Self {
            session,
            player,
            pending: _,
            audio_pump_cancel,
        } = self;
        let _ = session.clear();
        player.cancel();
        // Stop the audio pump promptly so any frames the session emits
        // post-Clear (which the session layer should already be
        // suppressing — defence in depth) don't reach the player.
        audio_pump_cancel.cancel();
        let _ = session.close();
        Ok(())
    }
}

/// Pump TtsEvent::AudioChunk samples into the AudioPlayer. Stops on cancel
/// or when the event stream ends (session closed).
async fn pump_audio(mut events: TtsEventStream, player: AudioPlayer, cancel: CancellationToken) {
    loop {
        tokio::select! {
            // The pipe already cancelled playback. A newer utterance may own it now.
            biased;
            _ = cancel.cancelled() => return,
            next = events.next() => {
                match next {
                    None => {
                        let _ = player.flush_samples();
                        return;
                    }
                    Some(TtsEvent::AudioChunk { samples, .. }) => {
                        let _ = player.push_samples(&samples);
                    }
                    Some(TtsEvent::Status(_)) => {}
                    Some(TtsEvent::Error { fatal, diagnostic }) => {
                        if fatal {
                            log::warn!("Fatal TTS error during speak-aloud: {diagnostic}");
                            player.cancel();
                            return;
                        }
                        log::warn!("Non-fatal TTS warning during speak-aloud (continuing): {diagnostic}");
                    }
                }
            }
        }
    }
}

// Re-export Arc so consumers can keep their imports tidy.
pub use std::sync::Arc as _Arc;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tts::deepgram_aura::handle_server_text;
    use crate::tts::test_support::{assert_no_canaries, capture_tts_logs, take_tts_logs};
    use crate::tts::{TtsError, TtsErrorKind};
    use audio_graph_provider_contract::{DataMovementReceipt, RuntimeDiagnostic, tts::TtsStatus};
    use std::sync::{Arc, Mutex};

    /// Records the ordered sequence of method calls a fake [`TtsSession`]
    /// receives, so tests can assert clause-buffer flushing + barge-in
    /// ordering deterministically.
    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Speak(String),
        Flush,
        Clear,
        Close,
        Finish,
    }

    #[derive(Clone, Default)]
    struct FakeSession {
        calls: Arc<Mutex<Vec<Call>>>,
        error: Option<RuntimeDiagnostic>,
        finished: Arc<tokio::sync::Notify>,
    }

    impl FakeSession {
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
        fn spoken(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter_map(|c| match c {
                    Call::Speak(s) => Some(s),
                    _ => None,
                })
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl TtsSession for FakeSession {
        fn speak(&self, text: &str) -> Result<(), RuntimeDiagnostic> {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Speak(text.to_string()));
            self.error.clone().map_or(Ok(()), Err)
        }
        fn flush(&self) -> Result<(), RuntimeDiagnostic> {
            self.calls.lock().unwrap().push(Call::Flush);
            self.error.clone().map_or(Ok(()), Err)
        }
        fn clear(&self) -> Result<(), RuntimeDiagnostic> {
            self.calls.lock().unwrap().push(Call::Clear);
            Ok(())
        }
        fn close(&self) -> Result<(), RuntimeDiagnostic> {
            self.calls.lock().unwrap().push(Call::Close);
            Ok(())
        }
        async fn finish(&mut self) -> Result<DataMovementReceipt, RuntimeDiagnostic> {
            self.calls.lock().unwrap().push(Call::Finish);
            self.finished.notify_waiters();
            Ok(crate::tts::deepgram_aura::aura_receipt())
        }
        fn take_events(&mut self) -> Option<TtsEventStream> {
            None
        }
    }

    fn pipe_with(session: FakeSession) -> SpeakAloudPipe {
        SpeakAloudPipe::from_parts(
            Box::new(session),
            AudioPlayer::new(),
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn pipe_open_errors_are_closed_tokens() {
        let settings = TtsProvider::DeepgramAura {
            voice: "aura-test-voice-canary".into(),
            sample_rate: 24_000,
            speed: 1.0,
        };
        let mut credentials = Ok(CredentialStore::default());
        let policy = crate::asr::ProviderContentEgressPolicy::allow();

        let missing =
            SpeakAloudPipe::maybe_new(true, &settings, &credentials, policy, AudioPlayer::new())
                .await
                .err()
                .expect("missing credential");
        assert_eq!(missing, "tts_credential_missing");

        let secret = "pipe-handshake-secret-canary";
        // An invalid header value fails request construction before network I/O.
        credentials.as_mut().unwrap().deepgram_api_key = Some(format!("{secret}\ncanary"));
        let rejected =
            SpeakAloudPipe::maybe_new(true, &settings, &credentials, policy, AudioPlayer::new())
                .await
                .err()
                .expect("invalid header");
        assert_eq!(rejected, "tts_session_open:runtime/request_rejected");
        assert_no_canaries(&rejected, &[secret, "/v1/speak", "aura-test-voice-canary"]);
    }

    #[test]
    fn pipe_speak_and_flush_errors_discard_utterance_and_lengths() {
        let fake = FakeSession {
            error: Some(TtsError::from_http_status(422, true).into()),
            ..FakeSession::default()
        };
        let secret = "pipe-utterance-secret-canary";
        let utterance = secret.repeat(113);

        let mut pipe = pipe_with(fake.clone());
        let append_error = pipe.append_delta(&format!("{utterance}.")).unwrap_err();
        let mut pipe = pipe_with(fake.clone());
        pipe.append_delta(&utterance).unwrap();
        let finish_error = pipe.finish().unwrap_err();
        let flush_error = pipe_with(fake).finish().unwrap_err();

        assert_eq!(append_error, "tts_speak:runtime/request_rejected");
        assert_eq!(finish_error, "tts_speak:runtime/request_rejected");
        assert_eq!(flush_error, "tts_flush:runtime/request_rejected");
        assert_no_canaries(
            &format!("{append_error} {finish_error} {flush_error}"),
            &[
                secret,
                &utterance.len().to_string(),
                &(utterance.len() + 1).to_string(),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pump_logs_only_typed_aura_diagnostics_and_continues_past_warning() {
        capture_tts_logs();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut flushes = std::collections::VecDeque::new();
        let clearing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let secret = "pipe-provider-secret-canary";
        let request_id = "pipe-request-id-canary";
        let route = "/v1/speak?model=pipe-private-voice";
        let description = format!("provider message canary {secret} {route}").repeat(29);
        for frame in ["Warning", "Error"] {
            handle_server_text(
                &serde_json::json!({
                    "type": frame,
                    "code": "NET-0000",
                    "request_id": request_id,
                    "description": description,
                })
                .to_string(),
                &tx,
                &mut flushes,
                &clearing,
            );
        }
        let events = futures_util::stream::iter([
            rx.try_recv().unwrap(),
            TtsEvent::AudioChunk {
                samples: vec![-13719; 1871],
                sample_rate: 24_000,
            },
            rx.try_recv().unwrap(),
        ])
        .chain(futures_util::stream::pending());
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            pump_audio(
                Box::pin(events),
                AudioPlayer::new(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("fatal frame stops the pump after the warning");

        let logs = take_tts_logs();
        assert_eq!(
            logs,
            [
                "Non-fatal TTS warning during speak-aloud (continuing): runtime/provider_unavailable",
                "Fatal TTS error during speak-aloud: runtime/provider_unavailable",
            ],
        );
        assert_no_canaries(
            &logs.join("\n"),
            &[
                secret,
                request_id,
                route,
                "provider message canary",
                "NET-0000",
                &description.len().to_string(),
                "1871",
                "3742",
                "-13719",
            ],
        );
    }

    // ----- is_clause_boundary truth table ----------------------------------

    #[test]
    fn is_clause_boundary_truth_table() {
        for c in ['.', ',', ';', ':', '!', '?', '—', '\n'] {
            assert!(is_clause_boundary(c), "{c:?} should be a boundary");
        }
        for c in ['a', 'Z', '0', ' ', '\t', '-', '(', '\'', '"'] {
            assert!(!is_clause_boundary(c), "{c:?} should NOT be a boundary");
        }
    }

    // ----- append_delta clause buffering ------------------------------------

    #[test]
    fn append_delta_buffers_until_boundary() {
        let fake = FakeSession::default();
        let mut pipe = pipe_with(fake.clone());
        // No boundary yet → nothing flushed.
        pipe.append_delta("Hello").unwrap();
        assert!(fake.spoken().is_empty(), "no boundary → buffered, no speak");
        assert_eq!(pipe.pending, "Hello");
    }

    #[test]
    fn append_delta_flushes_through_boundary_and_keeps_tail() {
        let fake = FakeSession::default();
        let mut pipe = pipe_with(fake.clone());
        pipe.append_delta("Hello, ").unwrap();
        // Last boundary is the comma at index 5 → split_at = 6 → the flushed
        // chunk is "Hello," (verbatim, including the boundary char) and the
        // trailing space stays buffered for the next call.
        assert_eq!(fake.spoken(), vec!["Hello,".to_string()]);
        assert_eq!(pipe.pending, " ");
    }

    #[test]
    fn append_delta_flushes_up_to_last_boundary() {
        let fake = FakeSession::default();
        let mut pipe = pipe_with(fake.clone());
        // Multiple boundaries: everything up to the LAST one flushes at once.
        pipe.append_delta("One. Two. Three").unwrap();
        assert_eq!(fake.spoken(), vec!["One. Two.".to_string()]);
        assert_eq!(pipe.pending, " Three");
    }

    #[test]
    fn append_delta_whitespace_only_does_not_speak() {
        let fake = FakeSession::default();
        let mut pipe = pipe_with(fake.clone());
        // A boundary preceded only by whitespace → trimmed chunk is empty →
        // no speak call, but the buffer still drains past the boundary.
        pipe.append_delta("\n").unwrap();
        assert!(
            fake.spoken().is_empty(),
            "whitespace-only flush must not call speak"
        );
    }

    // ----- finish flushes tail then flush + close ---------------------------

    #[tokio::test]
    async fn finish_speaks_trailing_fragment_then_flushes_and_closes() {
        let fake = FakeSession::default();
        let finished = fake.finished.notified();
        let mut pipe = pipe_with(fake.clone());
        pipe.append_delta("Tail without boundary").unwrap();
        assert!(fake.spoken().is_empty());
        pipe.finish().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), finished)
            .await
            .expect("pipe.finish() must invoke session.finish()");
        assert_eq!(
            fake.calls(),
            vec![
                Call::Speak("Tail without boundary".to_string()),
                Call::Flush,
                Call::Close,
                Call::Finish,
            ],
            "finish must speak the tail, then flush, then close, then finish"
        );
    }
    #[tokio::test]
    async fn finish_with_empty_tail_only_flushes_and_closes() {
        let fake = FakeSession::default();
        let finished = fake.finished.notified();
        let pipe = pipe_with(fake.clone());
        pipe.finish().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), finished)
            .await
            .expect("pipe.finish() must invoke session.finish()");
        assert_eq!(fake.calls(), vec![Call::Flush, Call::Close, Call::Finish]);
    }

    // ----- cancel (barge-in) ordering ---------------------------------------

    #[test]
    fn cancel_clears_then_closes_and_fires_pump_token() {
        let fake = FakeSession::default();
        let token = CancellationToken::new();
        let pipe =
            SpeakAloudPipe::from_parts(Box::new(fake.clone()), AudioPlayer::new(), token.clone());
        pipe.cancel().unwrap();
        // Session: clear() before close(); player.cancel() is a no-op on a
        // no-device player but must not panic.
        assert_eq!(
            fake.calls(),
            vec![Call::Clear, Call::Close],
            "cancel must clear() then close() the session"
        );
        assert!(
            token.is_cancelled(),
            "cancel must fire the audio-pump cancel token"
        );
    }

    // ----- pump_audio arms (in-memory stream, no device) --------------------

    #[tokio::test]
    async fn pump_audio_stops_on_cancel() {
        let cancel = CancellationToken::new();
        // A chunk, then a never-ending stream → only cancel can stop the pump.
        let stream = futures_util::stream::iter(vec![TtsEvent::AudioChunk {
            samples: vec![1, 2, 3],
            sample_rate: 24_000,
        }])
        .chain(futures_util::stream::pending());
        let player = AudioPlayer::new();
        let token = cancel.clone();
        let handle = tokio::spawn(pump_audio(Box::pin(stream), player, cancel));
        token.cancel();
        // Returns promptly via the select! cancel arm.
        handle.await.expect("pump task joins");
    }

    #[tokio::test]
    async fn cancelled_pump_does_not_cancel_playback_for_the_next_utterance() {
        let player = AudioPlayer::new();
        let token = CancellationToken::new();
        SpeakAloudPipe::from_parts(
            Box::new(FakeSession::default()),
            player.clone(),
            token.clone(),
        )
        .cancel()
        .unwrap();
        assert!(player.is_cancelled());
        player.resume();
        // A terminal event from the old utterance is ready when its pump wakes.
        let events = futures_util::stream::iter([TtsError::from_http_status(503, true).into()]);
        pump_audio(Box::pin(events), player.clone(), token).await;
        assert!(!player.is_cancelled());
    }

    #[tokio::test]
    async fn pump_audio_returns_on_stream_end() {
        let cancel = CancellationToken::new();
        let stream = futures_util::stream::iter(vec![
            TtsEvent::AudioChunk {
                samples: vec![1, 2],
                sample_rate: 24_000,
            },
            TtsEvent::Status(TtsStatus::Connected),
        ]);
        let player = AudioPlayer::new();
        // No cancel fired; the finite stream ends → clean return.
        pump_audio(Box::pin(stream), player, cancel).await;
    }

    #[tokio::test]
    async fn pump_audio_returns_on_error_event() {
        let cancel = CancellationToken::new();
        // A FATAL Error event before a pending tail → the error arm must return
        // even though the stream would otherwise never end.
        let stream = futures_util::stream::iter([TtsError::from_http_status(503, true).into()])
            .chain(futures_util::stream::pending());
        let player = AudioPlayer::new();
        // Must return (not hang) via the error arm.
        pump_audio(Box::pin(stream), player, cancel).await;
    }

    #[tokio::test]
    async fn pump_audio_continues_past_non_fatal_warning() {
        let cancel = CancellationToken::new();
        let stream = futures_util::stream::iter(vec![
            TtsError::runtime(
                TtsErrorKind::Unknown,
                audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode::Internal,
                audio_graph_ipc_contract::runtime_diagnostic::RuntimeDiagnosticContext::new(
                    audio_graph_ipc_contract::runtime_diagnostic::RuntimeOperation::SpeechSynthesis,
                ),
            )
            .into(),
            TtsEvent::AudioChunk {
                samples: vec![7, 8, 9],
                sample_rate: 24_000,
            },
        ])
        .chain(futures_util::stream::pending());
        let player = AudioPlayer::new();
        let token = cancel.clone();
        let handle = tokio::spawn(pump_audio(Box::pin(stream), player, cancel));

        // Give the pump time to process the Warning + the trailing chunk. If
        // the Warning had been treated as fatal, the task would already have
        // finished; assert it is STILL running (needs an explicit cancel).
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !handle.is_finished(),
            "pump must keep running past a non-fatal Warning"
        );

        // Only cancel stops it.
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("pump must stop promptly after cancel")
            .expect("pump task joins");
    }
}
