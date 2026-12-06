//! Shared production WebSocket write guards for streaming ASR providers.
//!
//! Providers still own URL construction, handshake payload shape, parsers,
//! reconnect policy, and terminal semantics. This module centralizes the
//! content-egress check at the write primitive so provider session tasks cannot
//! accidentally bypass the runtime privacy guard.

use std::{fmt, future::Future, time::Duration};

use futures_util::SinkExt;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{self, Message},
};

use super::{
    AsrSessionStop, ProviderContentEgressPolicy, RuntimeDiagnostic, websocket_error,
    websocket_write_error,
};

pub(super) type AsrWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
pub(super) type AsrWsWriter = futures_util::stream::SplitSink<AsrWsStream, Message>;
pub(super) type AsrWsReader = futures_util::stream::SplitStream<AsrWsStream>;

// 200 steady-state chunks at 32 ms hold 6.4 seconds. Detect a stalled
// send before that queue fills at the normal capture cadence.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
// Shared across every queued tail chunk and the terminator. Deepgram's caller
// allows 1.4 s including a 900 ms final-results drain, leaving 100 ms slack.
const STOP_WRITE_GRACE: Duration = Duration::from_millis(400);

// Silence is valid audio. Use the provider heartbeat or a WebSocket Ping
// (RFC 6455 §5.5.2) independently of transcript and setup events.
const INBOUND_IDLE: Duration = Duration::from_secs(15);
const PROBE_GRACE: Duration = Duration::from_secs(10);

#[cfg(test)]
struct TestLivenessConfig {
    inbound_idle: Duration,
    probe_grace: Duration,
    probe_count: Option<std::sync::Arc<tokio::sync::watch::Sender<usize>>>,
}

#[cfg(test)]
tokio::task_local! {
    static TEST_LIVENESS_TIMINGS: TestLivenessConfig;
}

#[cfg(test)]
pub(super) async fn with_test_liveness_timings<F: Future>(
    inbound_idle: Duration,
    probe_grace: Duration,
    future: F,
) -> F::Output {
    TEST_LIVENESS_TIMINGS
        .scope(
            TestLivenessConfig {
                inbound_idle,
                probe_grace,
                probe_count: None,
            },
            future,
        )
        .await
}

#[cfg(test)]
pub(super) async fn with_test_liveness_timings_and_probe_counter<F: Future>(
    inbound_idle: Duration,
    probe_grace: Duration,
    probe_count: std::sync::Arc<tokio::sync::watch::Sender<usize>>,
    future: F,
) -> F::Output {
    TEST_LIVENESS_TIMINGS
        .scope(
            TestLivenessConfig {
                inbound_idle,
                probe_grace,
                probe_count: Some(probe_count),
            },
            future,
        )
        .await
}

fn inbound_idle_timeout() -> Duration {
    #[cfg(test)]
    {
        TEST_LIVENESS_TIMINGS
            .try_with(|timings| timings.inbound_idle)
            .unwrap_or(INBOUND_IDLE)
    }
    #[cfg(not(test))]
    {
        INBOUND_IDLE
    }
}

fn probe_grace_timeout() -> Duration {
    #[cfg(test)]
    {
        TEST_LIVENESS_TIMINGS
            .try_with(|timings| timings.probe_grace)
            .unwrap_or(PROBE_GRACE)
    }
    #[cfg(not(test))]
    {
        PROBE_GRACE
    }
}

#[cfg(test)]
fn notify_probe_sent() {
    let _ = TEST_LIVENESS_TIMINGS.try_with(|timings| {
        if let Some(counter) = &timings.probe_count {
            counter.send_modify(|count| *count += 1);
        }
    });
}

// Distinguish a reply to our probe from ordinary keepalive or unsolicited Pongs.
pub(super) const PROBE_PAYLOAD: &[u8] = b"asr";

pub(super) struct PeerLiveness<'a> {
    answers_pings: Option<&'a mut bool>,
    sent_probe: bool,
    pub deadline: tokio::time::Instant,
    probe_outstanding: bool,
}

impl<'a> PeerLiveness<'a> {
    pub fn new() -> Self {
        Self {
            deadline: tokio::time::Instant::now() + inbound_idle_timeout(),
            probe_outstanding: false,
            sent_probe: false,
            answers_pings: None,
        }
    }

    // Deepgram and OpenAI promise no inbound cadence during silence. Learn
    // control-Pong support on this client before enforcing probe expiry.
    pub fn learn_control_pong(answers_pings: &'a mut bool) -> Self {
        Self {
            answers_pings: Some(answers_pings),
            ..Self::new()
        }
    }

    pub fn received_ws(&mut self, frame: &Result<Message, tungstenite::Error>) {
        if self.sent_probe
            && matches!(frame, Ok(Message::Pong(payload)) if payload.as_ref() == PROBE_PAYLOAD)
            && let Some(confirmed) = &mut self.answers_pings
        {
            **confirmed = true;
            self.sent_probe = false;
        }
        self.received();
    }

    pub fn received(&mut self) {
        self.deadline = tokio::time::Instant::now() + inbound_idle_timeout();
        self.probe_outstanding = false;
    }

    // While an outbound write was pending, both a frame and the timer may
    // have become ready. Keep the outer command/reader select fair.
    pub async fn read_or_probe<T>(
        &self,
        read: impl Future<Output = T>,
        enabled: bool,
    ) -> Option<T> {
        tokio::select! {
            biased;
            frame = read => Some(frame),
            _ = tokio::time::sleep_until(self.deadline), if enabled => None,
        }
    }

    // Keepalive and idle probes both establish whether this socket echoes Pings.
    // Sending another keepalive does not extend the deadline for an inbound reply.
    pub async fn send_tracked_ping(
        &mut self,
        ping: impl Future<Output = Result<(), AsrTransportWriteError>>,
    ) -> Result<(), AsrTransportWriteError> {
        ping.await?;
        self.sent_probe = true;
        Ok(())
    }

    pub async fn probe(
        &mut self,
        ping: impl Future<Output = Result<(), AsrTransportWriteError>>,
    ) -> Result<(), RuntimeDiagnostic> {
        if self.probe_outstanding {
            return Err(super::websocket_diagnostic(
                super::RuntimeErrorCode::NetworkUnreachable,
            ));
        }
        self.send_tracked_ping(ping)
            .await
            .map_err(|error| websocket_write_error(&error))?;
        self.probe_outstanding = self.answers_pings.as_deref().copied().unwrap_or(true);
        let interval = if self.probe_outstanding {
            probe_grace_timeout()
        } else {
            inbound_idle_timeout()
        };
        self.deadline = tokio::time::Instant::now() + interval;
        #[cfg(test)]
        notify_probe_sent();
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AsrTransportPayloadKind {
    SessionJson,
    Audio,
    Terminal,
}

impl AsrTransportPayloadKind {
    fn label(self) -> &'static str {
        match self {
            Self::SessionJson => "session_json",
            Self::Audio => "audio",
            Self::Terminal => "terminal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AsrTransportWriteError {
    Policy,
    /// The sink may already have accepted part or all of this frame.
    Abandoned(super::RuntimeErrorCode),
    Write {
        provider: &'static str,
        payload_kind: AsrTransportPayloadKind,
        diagnostic: RuntimeDiagnostic,
    },
}

impl AsrTransportWriteError {
    pub(super) fn is_policy_blocked(&self) -> bool {
        matches!(self, Self::Policy)
    }
}

impl fmt::Display for AsrTransportWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy | Self::Abandoned(_) => fmt::Display::fmt(&websocket_write_error(self), f),
            Self::Write {
                provider,
                payload_kind,
                diagnostic,
            } => write!(
                f,
                "WebSocket write failed for {provider} {}: {diagnostic}",
                payload_kind.label()
            ),
        }
    }
}

impl std::error::Error for AsrTransportWriteError {}

#[derive(Debug, Clone, Copy)]
pub(super) struct AsrWsWriteGuard<'a> {
    provider: &'static str,
    policy: ProviderContentEgressPolicy,
    stop: Option<&'a AsrSessionStop>,
}

impl<'a> AsrWsWriteGuard<'a> {
    pub(super) const fn new(provider: &'static str, policy: ProviderContentEgressPolicy) -> Self {
        Self {
            provider,
            policy,
            stop: None,
        }
    }

    pub(super) fn interruptible(self, stop: &'a AsrSessionStop) -> Self {
        Self {
            stop: Some(stop),
            ..self
        }
    }

    async fn write(
        self,
        kind: AsrTransportPayloadKind,
        operation: impl Future<Output = Result<(), tungstenite::Error>>,
    ) -> Result<(), AsrTransportWriteError> {
        if let Some((super::AsrStopReason::UserRequested, at)) =
            self.stop.and_then(AsrSessionStop::requested)
        {
            let deadline = at + STOP_WRITE_GRACE;
            if tokio::time::Instant::now() >= deadline {
                return Err(AsrTransportWriteError::Abandoned(
                    super::RuntimeErrorCode::Cancelled,
                ));
            }
            return tokio::time::timeout_at(deadline, operation)
                .await
                .map_err(|_| AsrTransportWriteError::Abandoned(super::RuntimeErrorCode::Cancelled))?
                .map_err(|error| self.write_error(kind, error));
        }
        let stopped = async {
            match self.stop {
                Some(stop) => stop.stopped().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            // A writable socket can still send its graceful terminator on Stop.
            result = tokio::time::timeout(WRITE_TIMEOUT, operation) => match result {
                Ok(result) => result.map_err(|error| self.write_error(kind, error)),
                Err(_) => Err(AsrTransportWriteError::Abandoned(super::RuntimeErrorCode::NetworkUnreachable)),
            },
            _ = stopped => {
                let code = match self.stop.and_then(AsrSessionStop::reason) {
                    Some(super::AsrStopReason::BacklogTimeout) => super::RuntimeErrorCode::Timeout,
                    _ => super::RuntimeErrorCode::Cancelled,
                };
                Err(AsrTransportWriteError::Abandoned(code))
            }
        }
    }

    pub(super) async fn close(
        self,
        writer: &mut AsrWsWriter,
    ) -> Result<(), AsrTransportWriteError> {
        self.write(AsrTransportPayloadKind::Terminal, writer.close())
            .await
    }

    // Flush the Close response queued by the reader after the final-results drain.
    // This grace is exclusive to the closing handshake. Audio and the provider
    // terminator still share the original Stop write deadline.
    pub(super) async fn close_after_drain(
        self,
        writer: &mut AsrWsWriter,
        shutdown_budget: Duration,
    ) {
        let now = tokio::time::Instant::now();
        let grace = Duration::from_millis(50);
        if let Some((super::AsrStopReason::UserRequested, at)) =
            self.stop.and_then(AsrSessionStop::requested)
        {
            let deadline = (now + grace).min(at + shutdown_budget);
            if now < deadline {
                let _ = tokio::time::timeout_at(deadline, writer.close()).await;
            }
        } else {
            // Preserve the regular guard: backlog Stop can complete an immediately
            // writable Close, and interrupts one that would wait.
            let _ = tokio::time::timeout(grace, self.close(writer)).await;
        }
    }

    pub(super) async fn send_text(
        self,
        writer: &mut AsrWsWriter,
        payload_kind: AsrTransportPayloadKind,
        text: String,
    ) -> Result<(), AsrTransportWriteError> {
        self.check(payload_kind)?;
        self.write(payload_kind, writer.send(Message::Text(text.into())))
            .await
    }

    pub(super) async fn send_binary(
        self,
        writer: &mut AsrWsWriter,
        payload_kind: AsrTransportPayloadKind,
        bytes: Vec<u8>,
    ) -> Result<(), AsrTransportWriteError> {
        self.check(payload_kind)?;
        self.write(payload_kind, writer.send(Message::Binary(bytes.into())))
            .await
    }

    /// Send a WebSocket `Ping` control frame as an idle keepalive.
    ///
    /// Control frames carry no transcript/audio content, so — like the empty
    /// `Terminal` frame — they bypass the content-egress policy check. This is
    /// the provider-neutral keepalive fallback for streaming ASR clients whose
    /// protocols document no application-level idle no-op frame (M2 /
    /// audio-graph-63be).
    pub(super) async fn send_ping(
        self,
        writer: &mut AsrWsWriter,
        payload: Vec<u8>,
    ) -> Result<(), AsrTransportWriteError> {
        self.write(
            AsrTransportPayloadKind::Terminal,
            writer.send(Message::Ping(payload.into())),
        )
        .await
    }

    fn check(self, payload_kind: AsrTransportPayloadKind) -> Result<(), AsrTransportWriteError> {
        let result = match payload_kind {
            AsrTransportPayloadKind::SessionJson => self.policy.check_json(self.provider),
            AsrTransportPayloadKind::Audio => self.policy.check_audio(self.provider),
            AsrTransportPayloadKind::Terminal => Ok(()),
        };

        result.map_err(|_| AsrTransportWriteError::Policy)
    }

    fn write_error(
        self,
        payload_kind: AsrTransportPayloadKind,
        error: tungstenite::Error,
    ) -> AsrTransportWriteError {
        AsrTransportWriteError::Write {
            provider: self.provider,
            payload_kind,
            diagnostic: websocket_error(&error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::ws_fixture::{self, ClientFrame, ServerStep};
    use futures_util::StreamExt;

    #[tokio::test]
    async fn interrupting_a_pending_write_preserves_the_stop_reason() {
        use super::super::{AsrStopReason, RuntimeErrorCode};
        for (reason, code) in [
            (AsrStopReason::UserRequested, RuntimeErrorCode::Cancelled),
            (AsrStopReason::BacklogTimeout, RuntimeErrorCode::Timeout),
        ] {
            let stop = AsrSessionStop::default();
            let guard = AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::allow())
                .interruptible(&stop);
            let write = guard.write(AsrTransportPayloadKind::Audio, std::future::pending());
            tokio::pin!(write);
            assert!(futures_util::poll!(&mut write).is_pending());
            stop.request(reason);
            assert_eq!(write.await, Err(AsrTransportWriteError::Abandoned(code)));
        }
    }

    #[tokio::test]
    async fn buffered_reply_is_read_before_expired_probe() {
        let mut peer = PeerLiveness::new();
        peer.probe(std::future::ready(Ok(()))).await.unwrap();
        peer.deadline = tokio::time::Instant::now();
        tokio::time::sleep_until(peer.deadline + Duration::from_millis(5)).await;
        let frame = Message::Pong(Vec::new().into());
        assert_eq!(
            peer.read_or_probe(std::future::ready(frame.clone()), true)
                .await,
            Some(frame)
        );
    }

    #[tokio::test]
    async fn only_a_probe_reply_enables_silence_expiry_across_reconnects() {
        let mut confirmed = false;
        let pong = Ok(Message::Pong(PROBE_PAYLOAD.to_vec().into()));
        {
            let mut first = PeerLiveness::learn_control_pong(&mut confirmed);
            first.received_ws(&pong); // unsolicited
            first.probe(std::future::ready(Ok(()))).await.unwrap();
            first.received_ws(&Ok(Message::Pong(Vec::new().into()))); // ordinary keepalive
            for _ in 0..8 {
                first.probe(std::future::ready(Ok(()))).await.unwrap();
            }
            first.received_ws(&pong);
        }
        let mut reopened = PeerLiveness::learn_control_pong(&mut confirmed);
        reopened.probe(std::future::ready(Ok(()))).await.unwrap();
        assert_eq!(
            reopened.probe(std::future::ready(Ok(()))).await,
            Err(super::super::websocket_diagnostic(
                super::super::RuntimeErrorCode::NetworkUnreachable
            ))
        );
    }

    #[tokio::test]
    async fn pong_rearms_the_idle_probe_without_a_transcript() {
        let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
            for _ in 0..2 {
                assert!(matches!(socket.next().await, Some(Ok(Message::Ping(_)))));
                socket.flush().await.unwrap(); // tungstenite's automatic Pong
            }
        })
        .await;
        let (mut writer, mut reader) = ws_fixture::connect_client(&url).await.split();
        let guard = AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::allow());
        let mut peer_liveness = PeerLiveness::new();
        for _ in 0..2 {
            peer_liveness
                .probe(guard.send_ping(&mut writer, Vec::new()))
                .await
                .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(3), reader.next())
                .await
                .unwrap();
            assert!(matches!(reply, Some(Ok(Message::Pong(_)))));
            peer_liveness.received();
        }
        peer.await.unwrap();
    }

    #[test]
    fn write_errors_keep_the_typed_class_and_drop_native_details() {
        use super::super::diagnostic_tests::assert_safe;
        use super::super::{RuntimeErrorCode as Code, RuntimeSafeRecoveryAction as Recovery};
        use tungstenite::{
            Error,
            error::{CapacityError, ProtocolError},
        };

        let guard = AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::allow());
        for (native, code, action) in [
            (
                Error::Capacity(CapacityError::MessageTooLong {
                    size: 691,
                    max_size: 379,
                }),
                Code::ProtocolError,
                Recovery::None,
            ),
            (
                Error::Protocol(ProtocolError::SendAfterClosing),
                Code::ProtocolError,
                Recovery::None,
            ),
            (
                Error::WriteBufferFull(Box::new(Message::Text("asr-secret-canary".into()))),
                Code::Internal,
                Recovery::None,
            ),
        ] {
            let error = guard.write_error(AsrTransportPayloadKind::Audio, native);
            assert_safe(&format!("{error:?} {error}"));
            let RuntimeDiagnostic::Runtime(actual) = websocket_write_error(&error) else {
                panic!("expected runtime write diagnostic");
            };
            assert_eq!(
                (actual.code, actual.retryable, actual.recovery_action),
                (code, false, action)
            );
        }
    }

    #[test]
    fn content_bearing_payloads_require_policy_allow() {
        let guard =
            AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::block("local_only"));

        for payload_kind in [
            AsrTransportPayloadKind::SessionJson,
            AsrTransportPayloadKind::Audio,
        ] {
            let error = guard
                .check(payload_kind)
                .expect_err("content-bearing payload should be blocked");
            assert!(error.is_policy_blocked());
            assert_eq!(error.to_string(), "runtime/policy_blocked");
            assert!(!error.to_string().contains("secret-session-json"));
        }
    }

    #[test]
    fn terminal_payload_does_not_require_content_transfer_policy() {
        let guard =
            AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::block("local_only"));

        guard
            .check(AsrTransportPayloadKind::Terminal)
            .expect("terminal control frame should not be content-bearing");
    }

    /// Direct write-primitive block test for the shared ASR WebSocket write
    /// guard (2e39). Every streaming ASR sender (deepgram, assemblyai,
    /// openai_realtime, soniox) ships its content frames through THIS exact
    /// `send_text` / `send_binary` primitive. The per-sender `run_io` tests
    /// drive the production loop; this drives the primitive itself against a
    /// live socket so the refusal is proven at the lowest reachable write layer
    /// regardless of which sender routes through it.
    ///
    /// Non-vacuous: the fake server is scripted to expect ONLY the empty
    /// terminal control frame followed by the client close — NO content frame.
    /// If the guard ever stopped calling `check()` inside `send_text` /
    /// `send_binary`, the refused audio/session-json content would reach the
    /// socket and the scripted server's first `expect_binary(vec![])` would
    /// observe the leaked content frame (e.g. `Binary(SECRET_AUDIO...)` or a
    /// `Text` frame) instead of the empty terminator and panic.
    #[tokio::test(flavor = "current_thread")]
    async fn send_primitives_refuse_content_under_blocked_policy_and_write_nothing() {
        // The scripted server expects EXACTLY the empty terminal control frame
        // (allowed even when blocked) and then the close — and NO content
        // frame. A blocked guard must put no audio/session-json bytes on the
        // wire, so the first thing the server ever sees is the empty terminator.
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ServerStep::expect_binary(Vec::new()),
            ServerStep::expect_close(),
        ])
        .await;

        let client = ws_fixture::connect_client(&url).await;
        let (mut writer, _reader) = client.split();

        let guard =
            AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::block("local_only"));

        // Audio payload (binary) — payload-like bytes that must never reach the
        // socket and must never appear in the redacted error.
        let secret_audio = b"SECRET_AUDIO_PCM_FRAME".to_vec();
        let binary_error = guard
            .send_binary(&mut writer, AsrTransportPayloadKind::Audio, secret_audio)
            .await
            .expect_err("blocked policy must refuse the audio write primitive");
        assert!(
            binary_error.is_policy_blocked(),
            "audio refusal must be a policy block, not a transport error: {binary_error:?}"
        );
        let binary_message = binary_error.to_string();
        assert_eq!(binary_message, "runtime/policy_blocked");
        assert!(
            !format!("{binary_error:?} {binary_message}").contains("SECRET_AUDIO_PCM_FRAME"),
            "policy error must not echo audio bytes: {binary_message}"
        );

        // Session-config payload (text) — carries a JSON handshake the guard
        // classifies as content. Must be refused identically.
        let secret_session_json = r#"{"api_key":"SECRET_SESSION_JSON","sample_rate":16000}"#;
        let text_error = guard
            .send_text(
                &mut writer,
                AsrTransportPayloadKind::SessionJson,
                secret_session_json.to_string(),
            )
            .await
            .expect_err("blocked policy must refuse the session-json write primitive");
        assert!(
            text_error.is_policy_blocked(),
            "session-json refusal must be a policy block: {text_error:?}"
        );
        let text_message = text_error.to_string();
        assert_eq!(text_message, "runtime/policy_blocked");
        assert!(
            !format!("{text_error:?} {text_message}").contains("SECRET_SESSION_JSON"),
            "policy error must not echo session-config payload: {text_message}"
        );

        // Terminal control frames are NOT content-bearing; the guard must still
        // let a close/terminator through even under a blocked policy.
        guard
            .send_binary(&mut writer, AsrTransportPayloadKind::Terminal, Vec::new())
            .await
            .expect("terminal control frame must pass the guard even when blocked");

        // Close the client socket; the scripted server asserts it observed a
        // single close frame and zero content frames before this resolves.
        writer.close().await.expect("client closes socket");

        tokio::time::timeout(std::time::Duration::from_secs(1), server)
            .await
            .expect("scripted server task finishes")
            .expect("scripted server task panicked");
    }

    /// Companion to the blocked-policy test above: prove the SAME write
    /// primitive actually puts content on the wire under an allow policy. This
    /// is what makes the blocked test non-vacuous — the guard is the only
    /// difference between "frame reaches the socket" and "frame is refused".
    #[tokio::test(flavor = "current_thread")]
    async fn send_primitives_emit_content_under_allow_policy() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ServerStep::expect_binary(vec![1, 2, 3, 4]),
            ServerStep::expect_text(r#"{"type":"Start"}"#),
        ])
        .await;

        let client = ws_fixture::connect_client(&url).await;
        let (mut writer, _reader) = client.split();

        let guard = AsrWsWriteGuard::new("asr.test", ProviderContentEgressPolicy::allow());

        guard
            .send_binary(
                &mut writer,
                AsrTransportPayloadKind::Audio,
                vec![1, 2, 3, 4],
            )
            .await
            .expect("allow policy must send the audio frame");
        guard
            .send_text(
                &mut writer,
                AsrTransportPayloadKind::SessionJson,
                r#"{"type":"Start"}"#.to_string(),
            )
            .await
            .expect("allow policy must send the session-json frame");

        let received = tokio::time::timeout(std::time::Duration::from_secs(1), server)
            .await
            .expect("scripted server task finishes")
            .expect("scripted server task panicked");
        assert_eq!(
            received,
            vec![
                ClientFrame::Binary(vec![1, 2, 3, 4]),
                ClientFrame::Text(r#"{"type":"Start"}"#.into()),
            ]
        );
    }
}
