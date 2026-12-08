//! Soniox realtime STT parser and WebSocket client.
//!
//! It normalizes Soniox WebSocket JSON responses into the app's ASR
//! span-revision contract and owns the provider-local live WebSocket runtime.
//! Provider selection remains gated elsewhere until live smoke/source-policy
//! evidence is strong enough to promote Soniox from planned to selectable.

use super::{
    AsrReconnectReason, AsrSessionStop, AsrStopReason, BuiltInCredentialSetId,
    is_terminal_reconnect_error, required_api_key, websocket_close, websocket_diagnostic,
    websocket_error, websocket_upgrade_error, websocket_write_error,
};
use crate::error::AppError;
use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};

#[cfg(test)]
use super::reconnect::backoff_for_attempt;
use super::reconnect::{ReconnectStep, next_reconnect_step};
use super::transport::{AsrTransportPayloadKind, AsrWsReader, AsrWsWriteGuard, AsrWsWriter};
#[cfg(test)]
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(test)]
use std::{future::Future, pin::Pin};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::events::{AsrSpanRevisionPayload, AsrSpanStability};

const PROVIDER: &str = "soniox";
const WEBSOCKET_URL: &str = "wss://stt-rt.soniox.com/transcribe-websocket";
/// Steady-state cap on the audio-chunk backlog (~6.4s at the 32ms chunk
/// cadence). Overflow is **fail-fast** (latch a backlog timeout, end the
/// session) — the shared ASR overflow policy documented on
/// `asr::deepgram::AUDIO_BUFFER_MAX_CHUNKS` (deliberately the opposite of
/// Gemini's lossy-drop; review m2). While a reconnect is climbing the ladder
/// `send_audio` uses the wider `RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` (Codex P2).
const AUDIO_BUFFER_MAX_CHUNKS: usize = 200;
/// Reconnect-scoped audio-backlog cap, derived from the reconnect ladder budget
/// so a long capture survives a multi-minute partition instead of fail-fasting
/// ~6s in. See `asr::deepgram::RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` (Codex P2 /
/// review m1).
const RECONNECT_AUDIO_BUFFER_MAX_CHUNKS: usize = crate::reconnect::reconnect_backlog_cap_chunks(
    crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS,
);
pub const DEFAULT_MODEL: &str = "stt-rt-v5";
/// Idle keepalive cadence (M2 / audio-graph-63be). Soniox's realtime protocol
/// uses an empty text frame as the end-of-stream signal, so it cannot be
/// reused as an idle no-op; we send a WebSocket `Ping` control frame during
/// quiet periods instead. The mixer normally keeps `last_outbound` warm with a
/// continuous silence-padded stream, so this only fires when the audio cadence
/// actually stalls.
const KEEPALIVE_INTERVAL_SECS: u64 = 8;
// Allow a healthy peer to send its final tokens after Stop. A peer that
// accepts the empty terminator but never responds must release the worker.
const FINISH_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default)]
pub struct SonioxParsedMessage {
    pub revisions: Vec<SonioxParsedRevision>,
    pub finished: bool,
    pub error: Option<RuntimeDiagnostic>,
    pub final_audio_proc_ms: Option<u64>,
    pub total_audio_proc_ms: Option<u64>,
    accepted: bool,
    duration_reached: bool,
}

#[derive(Debug, Clone)]
pub struct SonioxParsedRevision {
    pub payload: AsrSpanRevisionPayload,
    pub language: Option<String>,
    pub source_language: Option<String>,
    pub final_audio_proc_ms: Option<u64>,
    pub total_audio_proc_ms: Option<u64>,
}

pub use super::AsrParseError as SonioxParseError;

// Channel event enum: boxing the large `Revision` variant would ripple
// through every construction and match site for negligible benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SonioxEvent {
    Revision(SonioxParsedRevision),
    Finished,
    Error {
        message: RuntimeDiagnostic,
    },
    /// A diagnostic that leaves streaming or reconnecting active.
    Advisory {
        message: RuntimeDiagnostic,
    },
    Connected,
    Disconnected,
    Reconnecting {
        attempt: u32,
        backoff_secs: u64,
        reason: AsrReconnectReason,
    },
    Reconnected,
}

#[derive(Clone)]
pub struct SonioxConfig {
    pub api_key: String,
    pub model: String,
    pub source_id: String,
    pub enable_diarization: bool,
    pub enable_language_identification: bool,
    pub language_hints: Vec<String>,
    pub content_egress_policy: crate::asr::ProviderContentEgressPolicy,
}

impl std::fmt::Debug for SonioxConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SonioxConfig")
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            .field("model", &self.model)
            .field("source_id", &self.source_id)
            .field("enable_diarization", &self.enable_diarization)
            .field(
                "enable_language_identification",
                &self.enable_language_identification,
            )
            .field("language_hints", &self.language_hints)
            .field("content_egress_policy", &self.content_egress_policy)
            .finish()
    }
}

#[derive(Debug)]
pub struct SonioxRealtimeParser {
    source_id: String,
    turn_index: u64,
    response_sequence: u64,
    active_turn: Option<SonioxActiveTurn>,
}

#[derive(Debug, Clone)]
struct SonioxActiveTurn {
    span_id: String,
    provider_item_id: String,
    revision_number: u64,
    final_tokens: Vec<SonioxToken>,
    non_final_tokens: Vec<SonioxToken>,
}

#[derive(Deserialize)]
struct SonioxResponse {
    #[serde(rename = "type")]
    message_type: Option<String>,
    #[serde(default)]
    tokens: Option<Vec<SonioxToken>>,
    #[serde(default)]
    finished: bool,
    #[serde(default)]
    final_audio_proc_ms: Option<u64>,
    #[serde(default)]
    total_audio_proc_ms: Option<u64>,
    #[serde(default)]
    error_code: Option<serde_json::Value>,
    #[serde(default)]
    error_type: Option<String>,
    #[serde(default)]
    error_message: Option<serde::de::IgnoredAny>,
}

impl SonioxResponse {
    fn diagnostic(&self) -> Option<RuntimeDiagnostic> {
        if self.error_code.is_none() && self.error_type.is_none() && self.error_message.is_none() {
            return None;
        }

        // https://docs.soniox.com/api-reference/errors
        // The numeric 403 alone cannot distinguish permission from expiry.
        let code = match self.error_type.as_deref() {
            Some("unauthenticated") => Code::CredentialRejected,
            Some("temp_api_key_session_expired") => Code::CredentialExpired,
            Some("permission_denied") => Code::PermissionDenied,
            Some("invalid_request" | "model_not_available") => Code::InvalidConfiguration,
            // The replacement already owns the stream.
            Some("connection_replaced") => Code::Cancelled,
            Some(
                "organization_balance_exhausted"
                | "organization_monthly_budget_exhausted"
                | "project_monthly_budget_exhausted",
            ) => Code::CapacityExhausted,
            _ => match self.error_code.as_ref().and_then(Value::as_u64) {
                Some(400 | 401 | 403) => Code::RequestRejected,
                Some(408 | 504) => Code::Timeout,
                Some(429) => Code::RateLimited,
                Some(503) => Code::ProviderUnavailable,
                _ => Code::Internal,
            },
        };
        Some(websocket_diagnostic(code))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct SonioxToken {
    text: String,
    #[serde(default)]
    start_ms: Option<u64>,
    #[serde(default)]
    end_ms: Option<u64>,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default)]
    is_final: bool,
    #[serde(default)]
    speaker: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    source_language: Option<String>,
}

impl SonioxRealtimeParser {
    pub fn new(source_id: impl Into<String>) -> Self {
        Self {
            source_id: source_id.into(),
            turn_index: 0,
            response_sequence: 0,
            active_turn: None,
        }
    }

    pub fn abandon_active_turn(&mut self) {
        self.active_turn = None;
    }

    /// Finalize the active turn on reconnect (M3 / audio-graph-c6de).
    ///
    /// A Soniox reconnect abandons the in-flight turn and resumes buffered audio
    /// under a fresh `turn-{n}` namespace. Without this, the pre-drop partial
    /// span (`soniox:{source}:turn-{n}`, `is_final=false`) is never superseded
    /// and lingers as an orphaned never-finalized partial in the transcript
    /// ledger. This emits a terminal (`is_final=true`) revision for that span —
    /// superseding the last emitted partial with the last-known text — mirroring
    /// how OpenAI-realtime finalizes across a reconnect. Returns `None` when
    /// there is no active turn or it carries no emitted text (nothing to
    /// orphan). Clears the active turn either way so post-call state matches
    /// [`Self::abandon_active_turn`].
    pub fn finalize_active_turn_for_reconnect(
        &mut self,
        received_at_ms: u64,
    ) -> Option<SonioxParsedRevision> {
        let active_turn = self.active_turn.as_mut()?;
        let tokens = active_turn.combined_tokens();
        let text = joined_text(&tokens);
        if text.is_empty() {
            // No partial was ever emitted downstream, so nothing is orphaned.
            self.active_turn = None;
            return None;
        }

        active_turn.revision_number += 1;
        let revision_number = active_turn.revision_number;
        // A finalize is only meaningful once a partial (rev >= 1) was emitted;
        // supersede it so the ledger retcons the provisional span to final.
        let supersedes =
            (revision_number > 1).then(|| revision_ref(&active_turn.span_id, revision_number - 1));
        let start_ms = min_start_ms(&tokens).unwrap_or(0);
        let end_ms = max_end_ms(&tokens).unwrap_or(start_ms);
        let language = consistent_token_field(&tokens, |token| token.language.as_deref());
        let source_language =
            consistent_token_field(&tokens, |token| token.source_language.as_deref());
        let speaker = consistent_token_field(&tokens, |token| token.speaker.as_deref());

        let revision = SonioxParsedRevision {
            payload: AsrSpanRevisionPayload {
                span_id: active_turn.span_id.clone(),
                provider: PROVIDER.to_string(),
                source_id: self.source_id.clone(),
                provider_item_id: Some(active_turn.provider_item_id.clone()),
                transcript_segment_id: None,
                speaker_id: speaker.clone(),
                speaker_label: speaker.as_ref().map(|speaker| format!("Speaker {speaker}")),
                channel: None,
                text,
                start_time: millis_to_secs(start_ms),
                end_time: millis_to_secs(end_ms),
                confidence: average_confidence(&tokens),
                is_final: true,
                stability: AsrSpanStability::Final,
                revision_number,
                supersedes,
                turn_id: Some(active_turn.provider_item_id.clone()),
                end_of_turn: true,
                raw_event_ref: Some(format!(
                    "soniox.reconnect.finalize.{}",
                    self.response_sequence
                )),
                capture_latency_ms: None,
                asr_latency_ms: None,
                received_at_ms,
            },
            language,
            source_language,
            final_audio_proc_ms: None,
            total_audio_proc_ms: None,
        };

        self.active_turn = None;
        Some(revision)
    }

    pub fn parse_message(
        &mut self,
        text: &str,
        received_at_ms: u64,
    ) -> Result<SonioxParsedMessage, SonioxParseError> {
        let response: SonioxResponse =
            serde_json::from_str(text).map_err(|_| SonioxParseError::InvalidJson)?;

        // Error responses have no transcription output. Convert their private
        // fields before returning from the parser.
        // Soniox documents opening a fresh connection at the duration limit.
        // https://docs.soniox.com/api-reference/errors#max-duration-reached
        let duration_reached = response.error_type.as_deref() == Some("max_duration_reached");
        let error = if duration_reached {
            None
        } else {
            response.diagnostic()
        };
        // A Pong has no transcript sequence. Its receipt has already refreshed
        // the connection deadline, independently of provider acceptance.
        if response.message_type.as_deref() == Some("pong") && !duration_reached && error.is_none()
        {
            return Ok(SonioxParsedMessage::default());
        }
        self.response_sequence += 1;
        if duration_reached || error.is_some() {
            return Ok(SonioxParsedMessage {
                revisions: Vec::new(),
                finished: response.finished,
                final_audio_proc_ms: None,
                total_audio_proc_ms: None,
                error,
                accepted: false,
                duration_reached,
            });
        }

        // Soniox has no distinct start acknowledgement. A successful
        // transcription response confirms that the stream was accepted.
        // https://docs.soniox.com/api-reference/stt/websocket-api#response
        let accepted = response.tokens.is_some()
            || response.finished
            || response.final_audio_proc_ms.is_some()
            || response.total_audio_proc_ms.is_some();
        let tokens = response.tokens.as_deref().unwrap_or_default();
        let mut revisions = Vec::new();
        let transcript_tokens = tokens
            .iter()
            .filter(|token| !is_marker_only(&token.text))
            .count();
        if transcript_tokens > 0
            && let Some(active_turn) = self.active_turn.as_mut()
        {
            active_turn.non_final_tokens.clear();
        }

        let mut updated_active_turn = false;
        for token in tokens {
            let (clean_token, closes_turn) = token_without_markers(token);

            if let Some(clean_token) = clean_token {
                let active_turn = self.ensure_active_turn();
                if clean_token.is_final {
                    active_turn.final_tokens.push(clean_token);
                } else {
                    active_turn.non_final_tokens.push(clean_token);
                }
                updated_active_turn = true;
            }

            if closes_turn {
                if let Some(revision) = self.emit_active_revision(&response, received_at_ms, true) {
                    revisions.push(revision);
                }
                self.active_turn = None;
                updated_active_turn = false;
            }
        }

        if response.finished {
            if let Some(revision) = self.emit_active_revision(&response, received_at_ms, true) {
                revisions.push(revision);
            }
            self.active_turn = None;
        } else if updated_active_turn
            && let Some(revision) = self.emit_active_revision(&response, received_at_ms, false)
        {
            revisions.push(revision);
        }

        Ok(SonioxParsedMessage {
            revisions,
            finished: response.finished,
            error: None,
            final_audio_proc_ms: response.final_audio_proc_ms,
            total_audio_proc_ms: response.total_audio_proc_ms,
            accepted,
            duration_reached: false,
        })
    }

    fn ensure_active_turn(&mut self) -> &mut SonioxActiveTurn {
        if self.active_turn.is_none() {
            self.turn_index += 1;
            let provider_item_id = format!("turn-{}", self.turn_index);
            self.active_turn = Some(SonioxActiveTurn {
                span_id: soniox_span_id(&self.source_id, self.turn_index),
                provider_item_id,
                revision_number: 0,
                final_tokens: Vec::new(),
                non_final_tokens: Vec::new(),
            });
        }
        self.active_turn.as_mut().expect("active turn initialized")
    }

    fn emit_active_revision(
        &mut self,
        response: &SonioxResponse,
        received_at_ms: u64,
        is_final: bool,
    ) -> Option<SonioxParsedRevision> {
        let active_turn = self.active_turn.as_mut()?;
        let tokens = active_turn.combined_tokens();
        let text = joined_text(&tokens);
        if text.is_empty() {
            return None;
        }

        active_turn.revision_number += 1;
        let revision_number = active_turn.revision_number;
        let supersedes =
            (revision_number > 1).then(|| revision_ref(&active_turn.span_id, revision_number - 1));
        let start_ms = min_start_ms(&tokens).unwrap_or_else(|| {
            response
                .final_audio_proc_ms
                .or(response.total_audio_proc_ms)
                .unwrap_or(0)
        });
        let end_ms = max_end_ms(&tokens).unwrap_or(start_ms);
        let language = consistent_token_field(&tokens, |token| token.language.as_deref());
        let source_language =
            consistent_token_field(&tokens, |token| token.source_language.as_deref());
        let speaker = consistent_token_field(&tokens, |token| token.speaker.as_deref());

        Some(SonioxParsedRevision {
            payload: AsrSpanRevisionPayload {
                span_id: active_turn.span_id.clone(),
                provider: PROVIDER.to_string(),
                source_id: self.source_id.clone(),
                provider_item_id: Some(active_turn.provider_item_id.clone()),
                transcript_segment_id: None,
                speaker_id: speaker.clone(),
                speaker_label: speaker.as_ref().map(|speaker| format!("Speaker {speaker}")),
                channel: None,
                text,
                start_time: millis_to_secs(start_ms),
                end_time: millis_to_secs(end_ms),
                confidence: average_confidence(&tokens),
                is_final,
                stability: if is_final {
                    AsrSpanStability::Final
                } else {
                    AsrSpanStability::Partial
                },
                revision_number,
                supersedes,
                turn_id: Some(active_turn.provider_item_id.clone()),
                end_of_turn: is_final,
                raw_event_ref: Some(format!("soniox.response.{}", self.response_sequence)),
                capture_latency_ms: None,
                asr_latency_ms: None,
                received_at_ms,
            },
            language,
            source_language,
            final_audio_proc_ms: response.final_audio_proc_ms,
            total_audio_proc_ms: response.total_audio_proc_ms,
        })
    }
}

enum AudioCmd {
    Chunk(Vec<u8>),
    Stop,
}

pub struct SonioxClient {
    config: SonioxConfig,
    event_tx: crossbeam_channel::Sender<SonioxEvent>,
    event_rx: crossbeam_channel::Receiver<SonioxEvent>,
    connected: Arc<AtomicBool>,
    stop_signal: Arc<AsrSessionStop>,
    audio_tx: Option<tokio_mpsc::UnboundedSender<AudioCmd>>,
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    /// Latch for the reconnect-scoped backlog cap; see
    /// `reconnect::active_audio_backlog_cap` (Codex P2).
    reconnect_backlog_active: std::sync::atomic::AtomicBool,
    session_handle: Option<tokio::task::JoinHandle<()>>,
    /// The session's outbox as this client sees it: what is still waiting
    /// for the consumer, and what was dropped.
    delivery: Option<crate::session_events::OutboxState<SonioxEvent>>,
}

impl SonioxClient {
    pub fn new(config: SonioxConfig) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::bounded(256);
        Self {
            config,
            event_tx,
            event_rx,
            connected: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::new(AsrSessionStop::default()),
            audio_tx: None,
            pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reconnect_backlog_active: std::sync::atomic::AtomicBool::new(false),
            session_handle: None,
            delivery: None,
        }
    }

    /// Open the WebSocket and spawn the session task on `runtime`. The
    /// client builds no runtime of its own (#717).
    pub async fn connect(&mut self, runtime: &tokio::runtime::Handle) -> Result<(), AppError> {
        required_api_key(&self.config.api_key, BuiltInCredentialSetId::Soniox)?;
        if self.config.model.trim().is_empty() {
            return Err(websocket_diagnostic(Code::RequestRejected).into());
        }
        let config = self.config.clone();
        self.connect_over(runtime, open_ws(&config)).await
    }

    /// [`Self::connect`] over a socket that `open` yields.
    ///
    /// `open` is the last thing this awaits. Once the socket is open the
    /// session is installed and the client reports connected in one step, so
    /// a caller that drops this future cannot be left with a client that
    /// says it is connected and has no session.
    async fn connect_over(
        &mut self,
        runtime: &tokio::runtime::Handle,
        open: impl Future<Output = Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic>>,
    ) -> Result<(), AppError> {
        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let connected = Arc::clone(&self.connected);
        let stop_signal = Arc::clone(&self.stop_signal);
        stop_signal.reset();
        self.pending_chunks
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // Disarm the reconnect-scoped backlog latch for the fresh session.
        self.reconnect_backlog_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pending_chunks = Arc::clone(&self.pending_chunks);

        let (writer, reader) = open.await?;
        // Nothing below awaits.
        connected.store(true, Ordering::SeqCst);
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel::<AudioCmd>();
        let (session_handle, delivery) = super::spawn_session(
            runtime,
            event_tx,
            Arc::clone(&stop_signal),
            "SonioxClient",
            |_| {},
            move |event_tx| {
                // First into the session's outbox, so it precedes the
                // session's first event. If the consumer has no room it
                // waits there, not in `connect`.
                let _ = event_tx.send(SonioxEvent::Connected);
                session_task(SonioxSessionCtx {
                    writer,
                    reader,
                    audio_rx,
                    config,
                    event_tx,
                    connected,
                    stop_signal,
                    pending_chunks,
                    #[cfg(test)]
                    reconnect_opener: None,
                    #[cfg(test)]
                    run_io_entries: None,
                })
            },
        );

        self.audio_tx = Some(audio_tx);
        self.session_handle = Some(session_handle);
        self.delivery = Some(delivery);
        Ok(())
    }

    pub fn send_audio(&self, audio: &[f32]) -> Result<(), String> {
        match self.stop_signal.reason() {
            Some(AsrStopReason::UserRequested) => {
                return Err("Soniox client has been disconnected".to_string());
            }
            Some(AsrStopReason::BacklogTimeout) => {
                return Err(websocket_diagnostic(Code::Timeout).to_string());
            }
            None => {}
        }
        if audio.is_empty() {
            return Ok(());
        }

        self.config
            .content_egress_policy
            .check_audio("asr.soniox")
            .map_err(|_| websocket_diagnostic(Code::PolicyBlocked).to_string())?;

        let tx = self
            .audio_tx
            .as_ref()
            .ok_or_else(|| "Audio channel not initialized".to_string())?;
        let depth = self
            .pending_chunks
            .load(std::sync::atomic::Ordering::Relaxed);
        let cap = crate::reconnect::active_audio_backlog_cap(
            &self.reconnect_backlog_active,
            self.connected.load(Ordering::SeqCst),
            depth,
            AUDIO_BUFFER_MAX_CHUNKS,
            RECONNECT_AUDIO_BUFFER_MAX_CHUNKS,
        );
        if depth >= cap {
            self.stop_signal.request(AsrStopReason::BacklogTimeout);
            return Err(websocket_diagnostic(Code::Timeout).to_string());
        }

        let pcm_bytes = crate::audio::pcm::f32_mono_to_pcm_s16le_bytes(audio);
        self.pending_chunks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx.send(AudioCmd::Chunk(pcm_bytes)).map_err(|_| {
            self.pending_chunks
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            "Audio channel closed".to_string()
        })
    }

    pub fn event_rx(&self) -> crossbeam_channel::Receiver<SonioxEvent> {
        self.event_rx.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Finish the stream and wait for the session task to end.
    ///
    /// Takes at most [`crate::shared_runtime::SESSION_CLOSE_TIMEOUT`] (3 s)
    /// in all, against one deadline fixed when it starts. Until 100 ms
    /// before it the session task may finish its stop sequence and hand over
    /// what it has sent; a task that has not ended by then is cancelled and
    /// what it still held is dropped. The return value says which:
    /// `Finished` only if the task ended by itself with everything
    /// delivered. The client owns the task until this returns, so a `close`
    /// that is itself cancelled part-way can be called again.
    pub async fn close(&mut self) -> crate::shared_runtime::TaskEnd {
        log::info!("SonioxClient: disconnecting");
        let deadline =
            crate::shared_runtime::close_deadline(crate::shared_runtime::SESSION_CLOSE_TIMEOUT);
        self.request_stop();
        super::close_session(
            &mut self.session_handle,
            self.delivery.as_ref(),
            deadline,
            "SonioxClient",
        )
        .await
    }

    /// Ask the session task to stop, without waiting for it.
    fn request_stop(&self) {
        self.stop_signal.request(AsrStopReason::UserRequested);
        self.connected.store(false, Ordering::SeqCst);
        if let Some(ref tx) = self.audio_tx {
            let _ = tx.send(AudioCmd::Stop);
        }
    }
}

impl Drop for SonioxClient {
    fn drop(&mut self) {
        self.request_stop();
        self.audio_tx = None;
        // Cancel what is left of the session task. Never blocks, so the
        // client can be dropped on a runtime thread.
        if let Some(session) = self.session_handle.take() {
            session.abort();
            crate::worker_group::retiring_providers().retain_task(session);
        }
        log::info!("SonioxClient: dropped");
    }
}

#[derive(Debug)]
#[allow(dead_code)]
enum DisconnectKind {
    DurationRollover,
    ProviderRetryLater,
    ServerClose(RuntimeDiagnostic),
    NetworkError(RuntimeDiagnostic),
    PolicyBlocked(RuntimeDiagnostic),
    TerminalError(RuntimeDiagnostic),
    ProtocolError(RuntimeDiagnostic),
    UserRequested,
    WriterEnded,
}

async fn open_ws(config: &SonioxConfig) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    open_ws_url(config, WEBSOCKET_URL).await
}

async fn open_ws_url(
    config: &SonioxConfig,
    url_str: &str,
) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    let api_key = required_api_key(&config.api_key, BuiltInCredentialSetId::Soniox)?;
    let mut authorization = tungstenite::http::HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|_| websocket_diagnostic(Code::InvalidConfiguration))?;
    authorization.set_sensitive(true);
    let request = crate::ws_request::build_ws_upgrade_request(
        url_str,
        [(tungstenite::http::header::AUTHORIZATION, authorization)],
    )
    .map_err(|_| websocket_diagnostic(Code::RequestRejected))?;
    // Bounded connect so a stalled TLS/HTTP-upgrade handshake surfaces as an
    // ordinary connect error instead of hanging the reconnect ladder forever.
    // Soniox still reports credential failures as frames after upgrading.
    // https://docs.soniox.com/authentication/migrate-websocket-authentication
    let (ws_stream, _response) = crate::ws_request::connect_async_bounded(request)
        .await
        .map_err(|error| websocket_upgrade_error(&error, true))?;
    let (mut writer, reader) = ws_stream.split();
    let payload = soniox_session_config_payload(config);
    AsrWsWriteGuard::new("asr.soniox", config.content_egress_policy)
        .send_text(
            &mut writer,
            AsrTransportPayloadKind::SessionJson,
            payload.to_string(),
        )
        .await
        .map_err(|error| websocket_write_error(&error))?;
    Ok((writer, reader))
}

#[cfg(test)]
type ReconnectOpenFuture =
    Pin<Box<dyn Future<Output = Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic>> + Send>>;

#[cfg(test)]
type ReconnectOpener = Arc<dyn Fn(SonioxConfig) -> ReconnectOpenFuture + Send + Sync>;

#[cfg(test)]
async fn open_reconnect_ws(
    config: &SonioxConfig,
    opener: Option<&ReconnectOpener>,
) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    if let Some(opener) = opener {
        opener(config.clone()).await
    } else {
        open_ws(config).await
    }
}

struct SonioxSessionCtx {
    writer: AsrWsWriter,
    reader: AsrWsReader,
    audio_rx: tokio_mpsc::UnboundedReceiver<AudioCmd>,
    config: SonioxConfig,
    event_tx: crossbeam_channel::Sender<SonioxEvent>,
    connected: Arc<AtomicBool>,
    stop_signal: Arc<AsrSessionStop>,
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    reconnect_opener: Option<ReconnectOpener>,
    #[cfg(test)]
    run_io_entries: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// Emit a single terminal [`SonioxEvent::Disconnected`], guarded by a one-shot
/// atomic so a teardown that reaches this from more than one arm (e.g. a
/// user-cancel racing the session task's own drop path) never double-emits
/// (review n4 — mirrors `deepgram::emit_disconnected_once` /
/// `openai_realtime::emit_disconnected_once`). Returns `true` if this call was
/// the one that emitted. Re-armed (`store(false)`) on a successful reconnect so
/// a later disconnect on the fresh session still fires exactly once.
fn emit_disconnected_once(
    event_tx: &crossbeam_channel::Sender<SonioxEvent>,
    disconnected_emitted: &Arc<AtomicBool>,
) -> bool {
    if disconnected_emitted.swap(true, Ordering::SeqCst) {
        return false;
    }
    let _ = event_tx.send(SonioxEvent::Disconnected);
    true
}

async fn session_task(ctx: SonioxSessionCtx) {
    session_task_with_backoff(ctx, Duration::from_secs, tokio::time::Instant::now).await;
}

async fn session_task_with_backoff(
    ctx: SonioxSessionCtx,
    backoff_duration: impl Fn(u64) -> Duration,
    now: impl Fn() -> tokio::time::Instant,
) {
    let mut socket = Some((ctx.writer, ctx.reader));
    let mut audio_rx = ctx.audio_rx;
    let config = ctx.config;
    let event_tx = ctx.event_tx;
    let connected = ctx.connected;
    let stop_signal = ctx.stop_signal;
    let pending_chunks = ctx.pending_chunks;
    #[cfg(test)]
    let reconnect_opener = ctx.reconnect_opener;
    #[cfg(test)]
    let run_io_entries = ctx.run_io_entries;
    // One-shot terminal-event guard, fresh per session task (re-armed on each
    // successful reconnect below). See `emit_disconnected_once`.
    let disconnected_emitted = Arc::new(AtomicBool::new(false));
    let mut reconnect_attempts: u32 = 0;
    let mut last_open_error = None;
    let mut parser = SonioxRealtimeParser::new(config.source_id.clone());
    let write_guard = AsrWsWriteGuard::new("asr.soniox", config.content_egress_policy);

    while let Some((mut writer, mut reader)) = socket.take() {
        #[cfg(test)]
        if let Some(entries) = &run_io_entries {
            entries.fetch_add(1, Ordering::SeqCst);
        }

        let mut ready_at = None;
        let disconnect = run_io(
            &mut writer,
            &mut reader,
            &mut audio_rx,
            &event_tx,
            &stop_signal,
            &pending_chunks,
            &mut parser,
            &write_guard,
            Some(|| {
                ready_at = Some(now());
                if reconnect_attempts > 0 {
                    connected.store(true, Ordering::SeqCst);
                    disconnected_emitted.store(false, Ordering::SeqCst);
                    let _ = event_tx.send(SonioxEvent::Reconnected);
                }
            }),
        )
        .await;
        // An abandoned frame must never be flushed on the next connection.
        drop((writer, reader));

        connected.store(false, Ordering::SeqCst);
        if crate::reconnect::should_reset_reconnect_budget(ready_at, &now) {
            reconnect_attempts = 0;
        }

        let disconnect = if stop_signal.reason() == Some(AsrStopReason::BacklogTimeout)
            && !matches!(
                disconnect,
                DisconnectKind::TerminalError(_) | DisconnectKind::PolicyBlocked(_)
            ) {
            DisconnectKind::TerminalError(websocket_diagnostic(Code::Timeout))
        } else {
            disconnect
        };
        match disconnect {
            DisconnectKind::UserRequested | DisconnectKind::WriterEnded => {
                log::info!("Soniox session: ending ({disconnect:?})");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                break;
            }
            DisconnectKind::PolicyBlocked(message) => {
                log::warn!("Soniox session: content egress blocked: {message}");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                let _ = event_tx.send(SonioxEvent::Error { message });
                break;
            }
            DisconnectKind::TerminalError(message) => {
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                let _ = event_tx.send(SonioxEvent::Error { message });
                break;
            }
            _ => {
                if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                    emit_disconnected_once(&event_tx, &disconnected_emitted);
                    break;
                }

                if matches!(disconnect, DisconnectKind::DurationRollover) {
                    log::info!("Soniox session: rolling over at the duration limit");
                } else {
                    log::warn!("Soniox session: disconnected — {disconnect:?}");
                }
                if let Err(message) =
                    required_api_key(&config.api_key, BuiltInCredentialSetId::Soniox)
                {
                    emit_disconnected_once(&event_tx, &disconnected_emitted);
                    let _ = event_tx.send(SonioxEvent::Error { message });
                    break;
                }

                let initial_reason = match &disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic) => {
                        AsrReconnectReason::from_diagnostic(diagnostic)
                    }
                    DisconnectKind::DurationRollover => AsrReconnectReason::SessionRollover,
                    DisconnectKind::ProviderRetryLater => AsrReconnectReason::ProviderRetryLater,
                    _ => AsrReconnectReason::ConnectionLost,
                };
                let reconnected = loop {
                    match stop_signal.reason() {
                        Some(AsrStopReason::UserRequested) => {
                            emit_disconnected_once(&event_tx, &disconnected_emitted);
                            break false;
                        }
                        Some(AsrStopReason::BacklogTimeout) => {
                            emit_disconnected_once(&event_tx, &disconnected_emitted);
                            let _ = event_tx.send(SonioxEvent::Error {
                                message: websocket_diagnostic(Code::Timeout),
                            });
                            break false;
                        }
                        None => {}
                    }
                    let (backoff, attempt) = match next_reconnect_step(reconnect_attempts) {
                        ReconnectStep::Retry {
                            attempt,
                            backoff_secs,
                        } => {
                            reconnect_attempts = attempt;
                            (backoff_secs, attempt)
                        }
                        ReconnectStep::GiveUp { attempted } => {
                            log::error!(
                                "Soniox session: reconnect budget exhausted after {attempted} attempts"
                            );
                            let message = last_open_error
                                .take()
                                .unwrap_or_else(|| websocket_diagnostic(Code::ProviderUnavailable));
                            emit_disconnected_once(&event_tx, &disconnected_emitted);
                            let _ = event_tx.send(SonioxEvent::Error { message });
                            break false;
                        }
                    };

                    log::info!("Soniox session: reconnecting (attempt {attempt})");
                    let _ = event_tx.send(SonioxEvent::Reconnecting {
                        attempt,
                        backoff_secs: backoff,
                        reason: last_open_error
                            .as_ref()
                            .map_or(initial_reason, AsrReconnectReason::from_diagnostic),
                    });

                    stop_signal
                        .wait_for_stop_or_timeout(backoff_duration(backoff))
                        .await;
                    if stop_signal.reason().is_some() {
                        continue;
                    }

                    #[cfg(test)]
                    let reopen = open_reconnect_ws(&config, reconnect_opener.as_ref());
                    #[cfg(not(test))]
                    let reopen = open_ws(&config);
                    let Some(reconnect_result) = stop_signal.while_running(reopen).await else {
                        continue;
                    };

                    match reconnect_result {
                        Ok(_) if stop_signal.reason().is_some() => continue,
                        Ok((new_writer, new_reader)) => {
                            socket = Some((new_writer, new_reader));
                            // Finalize (not silently abandon) the pre-drop turn so
                            // its provisional span is superseded rather than left
                            // orphaned as a never-finalized partial in the ledger
                            // (M3 / audio-graph-c6de). Falls back to a plain
                            // abandon when the turn carried no emitted text.
                            if let Some(revision) =
                                parser.finalize_active_turn_for_reconnect(current_unix_millis())
                            {
                                let _ = event_tx.send(SonioxEvent::Revision(revision));
                            }
                            last_open_error = None;
                            log::info!(
                                "Soniox session: socket opened on attempt {attempt}; awaiting stream response"
                            );
                            break true;
                        }
                        Err(diag) => {
                            log::warn!("Soniox session: {diag}");
                            if is_terminal_reconnect_error(&diag) {
                                emit_disconnected_once(&event_tx, &disconnected_emitted);
                                let _ = event_tx.send(SonioxEvent::Error { message: diag });
                                break false;
                            }
                            last_open_error = Some(diag.clone());
                            let _ = event_tx.send(SonioxEvent::Advisory { message: diag });
                        }
                    }
                };

                if reconnected {
                    continue;
                }
                break;
            }
        }
    }

    connected.store(false, Ordering::SeqCst);
    log::info!("Soniox: session task exited");
}

#[allow(clippy::too_many_arguments)]
async fn run_io(
    writer: &mut AsrWsWriter,
    reader: &mut AsrWsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<SonioxEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    parser: &mut SonioxRealtimeParser,
    write_guard: &AsrWsWriteGuard<'_>,
    on_accepted: Option<impl FnOnce()>,
) -> DisconnectKind {
    run_io_with_keepalive_interval(
        writer,
        reader,
        audio_rx,
        event_tx,
        stop_signal,
        pending_chunks,
        parser,
        write_guard,
        Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
        on_accepted,
    )
    .await
}

async fn finish_stream(
    guard: &AsrWsWriteGuard<'_>,
    writer: &mut AsrWsWriter,
) -> Result<tokio::time::Instant, super::transport::AsrTransportWriteError> {
    guard
        .send_text(writer, AsrTransportPayloadKind::Terminal, String::new())
        .await?;
    Ok(tokio::time::Instant::now() + FINISH_TIMEOUT)
}

#[allow(clippy::too_many_arguments)]
async fn run_io_with_keepalive_interval(
    writer: &mut AsrWsWriter,
    reader: &mut AsrWsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<SonioxEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    parser: &mut SonioxRealtimeParser,
    write_guard: &AsrWsWriteGuard<'_>,
    keepalive_interval: Duration,
    mut on_accepted: Option<impl FnOnce()>,
) -> DisconnectKind {
    let mut finish_deadline = None;
    let mut keep_alive = tokio::time::interval(keepalive_interval);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let write_guard = write_guard.interruptible(stop_signal);
    let mut peer = super::transport::PeerLiveness::new();
    let mut last_outbound = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(finish_deadline.unwrap_or(last_outbound)), if finish_deadline.is_some() => {
                return DisconnectKind::UserRequested;
            }
            // Idle keepalive: a WS Ping control frame during quiet periods keeps
            // the Soniox socket warm when the audio cadence stalls (M2 /
            // audio-graph-63be). Suppressed during finalization so it never races
            // the finalize/close handshake, and guarded by `last_outbound` so it
            // never fires while audio is actively flowing.
            _ = keep_alive.tick(), if finish_deadline.is_none() => {
                if last_outbound.elapsed() >= keepalive_interval {
                    if let Err(e) = write_guard.send_ping(writer, Vec::new()).await {
                        let message = websocket_write_error(&e);
                        log::error!("Soniox: failed to send keepalive: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                    last_outbound = tokio::time::Instant::now();
                }
            }

            cmd = audio_rx.recv(), if finish_deadline.is_none() => {
                match cmd {
                    Some(AudioCmd::Chunk(bytes)) => {
                        // INVARIANT (decrement-before-send; review m3): this
                        // client cannot replay a failed chunk, so the decrement
                        // happens up front — the chunk leaves the queue whether the
                        // write succeeds or errors, and must not keep counting
                        // against the cap. Opposite of OpenAI-realtime, which holds
                        // the decrement for replay; see the Deepgram Chunk arm for
                        // the full cross-client note. Adding replay here without
                        // moving the decrement past the write would double-count.
                        pending_chunks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        if let Err(e) = write_guard
                            .send_binary(writer, AsrTransportPayloadKind::Audio, bytes)
                            .await
                        {
                            let policy_blocked = e.is_policy_blocked();
                            let message = websocket_write_error(&e);
                            log::error!("Soniox: failed to send audio: {message}");
                            return if policy_blocked {
                                DisconnectKind::PolicyBlocked(message)
                            } else {
                                DisconnectKind::NetworkError(message)
                            };
                        }
                        last_outbound = tokio::time::Instant::now();
                    }
                    Some(AudioCmd::Stop) => {
                        match finish_stream(&write_guard, writer).await {
                            Ok(deadline) => finish_deadline = Some(deadline),
                            Err(_) => return DisconnectKind::UserRequested,
                        }
                    }
                    None => {
                        let _ = finish_stream(&write_guard, writer).await;
                        return DisconnectKind::WriterEnded;
                    }
                }
            }

            incoming = peer.read_or_probe(reader.next(), finish_deadline.is_none()) => {
                let Some(result) = incoming else {
                    if let Err(message) = peer.probe(write_guard.send_text(writer, AsrTransportPayloadKind::Terminal, r#"{"type":"ping"}"#.to_owned())).await {
                        return DisconnectKind::NetworkError(message);
                    }
                    continue;
                };
                let Some(result) = result else {
                    return DisconnectKind::NetworkError(websocket_diagnostic(Code::NetworkUnreachable));
                };

                peer.received();
                match result {
                    Ok(Message::Text(text)) => {
                        match handle_server_message_with_acceptance(
                            &text, event_tx, parser, &mut on_accepted,
                        ) {
                            Ok(message @ (ServerMessage::DurationRollover | ServerMessage::RetryLater)) => {
                                let _ = tokio::time::timeout(Duration::from_secs(1), write_guard.close(writer)).await;
                                return if finish_deadline.is_some() || stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                                    DisconnectKind::UserRequested
                                } else if matches!(message, ServerMessage::DurationRollover) {
                                    DisconnectKind::DurationRollover
                                } else {
                                    DisconnectKind::ProviderRetryLater
                                };
                            }
                            Ok(ServerMessage::Finished) if finish_deadline.is_some() => {
                                write_guard.close_after_drain(writer, FINISH_TIMEOUT + Duration::from_millis(500)).await;
                                return DisconnectKind::UserRequested;
                            }
                            Ok(_) => {}
                            Err(_) if stop_signal.reason() == Some(AsrStopReason::UserRequested)
                                || (finish_deadline.is_some() && stop_signal.reason().is_none()) =>
                            {
                                return DisconnectKind::UserRequested;
                            }
                            Err(message) => return DisconnectKind::TerminalError(message),
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        let locally_closed = stop_signal.reason() == Some(AsrStopReason::UserRequested) || finish_deadline.is_some();
                        let diagnostic = if locally_closed {
                            websocket_diagnostic(Code::Cancelled)
                        } else {
                            websocket_close(frame.as_ref())
                        };
                        log::info!("Soniox: server closed connection {diagnostic}");
                        if locally_closed {
                            return DisconnectKind::UserRequested;
                        }
                        return DisconnectKind::ServerClose(diagnostic);
                    }
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                    Ok(Message::Binary(_)) => {
                        log::debug!("Soniox: unexpected binary message from server");
                    }
                    Err(tungstenite::Error::ConnectionClosed)
                    | Err(tungstenite::Error::AlreadyClosed) => {
                        return DisconnectKind::NetworkError(websocket_diagnostic(Code::NetworkUnreachable));
                    }
                    Err(error @ tungstenite::Error::Protocol(_)) => {
                        return DisconnectKind::ProtocolError(websocket_error(&error));
                    }
                    Err(e) => {
                        let message = websocket_error(&e);
                        log::error!("Soniox: WebSocket read error: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) fn handle_server_message(
    text: &str,
    tx: &crossbeam_channel::Sender<SonioxEvent>,
    parser: &mut SonioxRealtimeParser,
) -> Result<bool, RuntimeDiagnostic> {
    handle_server_message_with_acceptance(text, tx, parser, &mut None::<fn()>)
        .map(|message| matches!(message, ServerMessage::Finished))
}

enum ServerMessage {
    Continue,
    Finished,
    DurationRollover,
    RetryLater,
}

fn handle_server_message_with_acceptance(
    text: &str,
    tx: &crossbeam_channel::Sender<SonioxEvent>,
    parser: &mut SonioxRealtimeParser,
    on_accepted: &mut Option<impl FnOnce()>,
) -> Result<ServerMessage, RuntimeDiagnostic> {
    let parsed = match parser.parse_message(text, current_unix_millis()) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = tx.send(SonioxEvent::Advisory {
                message: error.into(),
            });
            return Ok(ServerMessage::Continue);
        }
    };

    if parsed.duration_reached {
        return Ok(ServerMessage::DurationRollover);
    }
    if let Some(message) = parsed.error {
        if is_terminal_reconnect_error(&message)
            || matches!(&message, RuntimeDiagnostic::Runtime(error) if error.code == Code::Cancelled)
        {
            return Err(message);
        }
        let reason = AsrReconnectReason::from_diagnostic(&message);
        let _ = tx.send(SonioxEvent::Advisory { message });
        if reason == AsrReconnectReason::ProviderRetryLater {
            return Ok(ServerMessage::RetryLater);
        }
    }

    if parsed.accepted
        && let Some(accepted) = on_accepted.take()
    {
        accepted();
    }

    for revision in parsed.revisions {
        let _ = tx.send(SonioxEvent::Revision(revision));
    }

    if parsed.finished {
        let _ = tx.send(SonioxEvent::Finished);
        return Ok(ServerMessage::Finished);
    }

    Ok(ServerMessage::Continue)
}

fn soniox_session_config_payload(config: &SonioxConfig) -> Value {
    let mut payload = json!({
        "model": config.model,
        "audio_format": "pcm_s16le",
        "sample_rate": 16_000,
        "num_channels": 1,
        "enable_speaker_diarization": config.enable_diarization,
        "enable_language_identification": config.enable_language_identification,
        "enable_endpoint_detection": true,
    });
    if !config.language_hints.is_empty() {
        payload["language_hints"] = json!(config.language_hints);
    }
    payload
}

fn current_unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl SonioxActiveTurn {
    fn combined_tokens(&self) -> Vec<SonioxToken> {
        self.final_tokens
            .iter()
            .chain(self.non_final_tokens.iter())
            .cloned()
            .collect()
    }
}

fn token_without_markers(token: &SonioxToken) -> (Option<SonioxToken>, bool) {
    let mut text = token.text.clone();
    let had_marker = contains_turn_marker(&text);
    text = text.replace("<end>", "").replace("<fin>", "");
    let mut cleaned = token.clone();
    cleaned.text = text;

    if cleaned.text.is_empty() || (had_marker && cleaned.text.trim().is_empty()) {
        (None, had_marker)
    } else {
        (Some(cleaned), had_marker)
    }
}

fn joined_text(tokens: &[SonioxToken]) -> String {
    tokens
        .iter()
        .map(|token| token.text.as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

fn min_start_ms(tokens: &[SonioxToken]) -> Option<u64> {
    tokens.iter().filter_map(|token| token.start_ms).min()
}

fn max_end_ms(tokens: &[SonioxToken]) -> Option<u64> {
    tokens.iter().filter_map(|token| token.end_ms).max()
}

fn average_confidence(tokens: &[SonioxToken]) -> f32 {
    let mut total = 0.0;
    let mut count = 0usize;
    for confidence in tokens.iter().filter_map(|token| token.confidence) {
        total += confidence;
        count += 1;
    }

    if count == 0 {
        0.0
    } else {
        total / count as f32
    }
}

fn consistent_token_field(
    tokens: &[SonioxToken],
    field: impl Fn(&SonioxToken) -> Option<&str>,
) -> Option<String> {
    let mut value = None::<&str>;
    for token in tokens.iter().filter(|token| !token.text.trim().is_empty()) {
        let token_value = field(token)?;
        match value {
            Some(current) if current != token_value => return None,
            Some(_) => {}
            None => value = Some(token_value),
        }
    }
    value.map(str::to_string)
}

fn revision_ref(span_id: &str, revision_number: u64) -> String {
    format!("{span_id}@rev{revision_number}")
}

fn soniox_span_id(source_id: &str, turn_index: u64) -> String {
    format!("{PROVIDER}:{source_id}:turn-{turn_index}")
}

fn millis_to_secs(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

fn contains_turn_marker(text: &str) -> bool {
    text.contains("<end>") || text.contains("<fin>")
}

fn is_marker_only(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == "<end>" || trimmed == "<fin>"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn silent_session_uses_provider_ping_and_pong_without_advancing_recognition() {
        let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_))))); // start
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(ping)))
                if ping.as_str() == r#"{"type":"ping"}"#));
            socket
                .send(Message::Text(r#"{"type":"pong"}"#.into()))
                .await
                .unwrap();
            socket.close(None).await.unwrap();
        })
        .await;
        let config = test_config();
        let (mut writer, mut reader) = open_ws_url(&config, &url).await.unwrap();
        let (_audio, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (events, received) = crossbeam_channel::unbounded();
        let mut parser = SonioxRealtimeParser::new("river");
        let outcome = super::super::transport::with_test_liveness_timings(
            Duration::from_millis(150),
            Duration::from_millis(100),
            tokio::time::timeout(
                Duration::from_secs(5),
                run_io_with_keepalive_interval(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &events,
                    &AsrSessionStop::default(),
                    &Arc::default(),
                    &mut parser,
                    &AsrWsWriteGuard::new("asr.soniox", config.content_egress_policy),
                    Duration::from_secs(60),
                    Some(|| panic!("Pong cannot confirm transcription")),
                ),
            ),
        )
        .await
        .expect("client never sent its probe");
        assert!(matches!(outcome, DisconnectKind::ServerClose(_)));
        assert_eq!(parser.response_sequence, 0);
        assert!(received.try_recv().is_err());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn slow_terminator_preserves_the_entire_response_window() {
        let (socket, mut peer) = ws_fixture::backpressured_pair().await;
        let (mut writer, _reader) = socket.split();
        let guard = AsrWsWriteGuard::new(
            "asr.soniox",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );
        let send = finish_stream(&guard, &mut writer);
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());
        let released = tokio::time::Instant::now();
        let drain = async {
            while let Some(Ok(frame)) = peer.next().await {
                if frame.is_empty() {
                    break;
                }
            }
        };
        let (deadline, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send, drain) })
                .await
                .unwrap();
        assert!(deadline.unwrap() >= released + FINISH_TIMEOUT);
    }

    #[tokio::test]
    async fn delayed_finished_after_stop_receives_close() {
        let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
            assert!(
                matches!(socket.next().await, Some(Ok(Message::Text(text))) if text.is_empty())
            );
            tokio::time::sleep(Duration::from_millis(550)).await;
            socket
                .send(Message::Text(r#"{"tokens":[],"finished":true}"#.into()))
                .await
                .unwrap();
            socket.next().await
        })
        .await;
        let (writer, reader) = ws_fixture::connect_client(&url).await.split();
        let stop_signal = Arc::new(AsrSessionStop::default());
        let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
        stop_signal.request(AsrStopReason::UserRequested);
        audio.send(AudioCmd::Stop).unwrap();
        let (event_tx, events) = crossbeam_channel::unbounded();
        tokio::time::timeout(Duration::from_secs(5), async {
            session_task(SonioxSessionCtx {
                writer,
                reader,
                config: test_config(),
                audio_rx,
                event_tx,
                connected: Arc::default(),
                stop_signal,
                pending_chunks: Arc::default(),
                run_io_entries: None,
                reconnect_opener: Some(Arc::new(|_| panic!("Stop must not reconnect"))),
            })
            .await;
            assert!(
                events
                    .try_iter()
                    .any(|event| matches!(event, SonioxEvent::Finished))
            );
            let frame = peer.await.unwrap();
            assert!(
                matches!(frame, Some(Ok(Message::Close(_)))),
                "expected Close, got {frame:?}"
            );
        })
        .await
        .expect("closing handshake hung");
    }

    #[tokio::test]
    async fn stop_ends_a_silent_finalization_after_the_terminator() {
        for explicit_stop in [true, false] {
            let (release, released) = tokio::sync::oneshot::channel();
            let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
                assert!(
                    matches!(socket.next().await, Some(Ok(Message::Text(text))) if text.is_empty())
                );
                released.await.unwrap();
            })
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let stop_signal = Arc::new(AsrSessionStop::default());
            let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
            if explicit_stop {
                stop_signal.request(AsrStopReason::UserRequested);
                audio.send(AudioCmd::Stop).unwrap();
            } else {
                drop(audio);
            }
            let (event_tx, events) = crossbeam_channel::unbounded();
            let worker = session_task(SonioxSessionCtx {
                writer,
                reader,
                config: test_config(),
                audio_rx,
                event_tx,
                connected: Arc::default(),
                stop_signal,
                pending_chunks: Arc::default(),
                run_io_entries: None,
                reconnect_opener: Some(Arc::new(|_| panic!("Stop must not reconnect"))),
            });
            tokio::time::timeout(Duration::from_secs(4), worker)
                .await
                .expect("silent finalization held the worker");
            assert!(matches!(
                events.try_iter().collect::<Vec<_>>().as_slice(),
                [SonioxEvent::Disconnected]
            ));
            release.send(()).unwrap();
            peer.await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_exhausts_budget_when_every_socket_closes_before_readiness() {
        assert_reconnect_exhausts_when_sockets_flap(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_exhausts_budget_when_confirmed_sockets_flap() {
        assert_reconnect_exhausts_when_sockets_flap(true).await;
    }

    async fn assert_reconnect_exhausts_when_sockets_flap(confirmed: bool) {
        use super::super::diagnostic_tests::{close_each_attempt, session_clock};
        use std::sync::atomic::AtomicUsize;

        let (initial_url, initial) =
            ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let mut steps = vec![ws_fixture::ServerStep::expect_any_text()];
        if confirmed {
            steps.push(ws_fixture::ServerStep::send_text(r#"{"tokens":[]}"#));
        }
        let (endpoints, servers): (Vec<_>, Vec<_>) =
            close_each_attempt(steps).await.into_iter().unzip();
        let budget = endpoints.len();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let opener: ReconnectOpener = Arc::new(move |config| {
            let url = endpoints[count.fetch_add(1, Ordering::SeqCst)].clone();
            Box::pin(async move { open_ws_url(&config, &url).await })
        });
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        tokio::time::timeout(
            Duration::from_secs(8),
            session_task_with_backoff(
                SonioxSessionCtx {
                    writer,
                    reader,
                    config: test_config(),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                session_clock(Duration::from_secs(1)),
            ),
        )
        .await
        .expect("unconfirmed upgrades must exhaust the budget");

        assert_eq!(attempts.load(Ordering::SeqCst), budget);
        initial.await.unwrap();
        for server in servers {
            server.await.unwrap();
        }
        let events: Vec<_> = event_rx.try_iter().collect();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SonioxEvent::Reconnected))
                .count(),
            if confirmed { budget } else { 0 },
        );
        let ladder_events: Vec<_> = events
            .iter()
            .filter(|event| !matches!(event, SonioxEvent::Reconnected))
            .collect();
        let (retry_events, terminal) = ladder_events.split_at(budget);
        assert!(
            retry_events
                .iter()
                .enumerate()
                .all(|(index, event)| matches!(
                    event,
                    SonioxEvent::Reconnecting { attempt, .. } if *attempt == index as u32 + 1
                )),
            "each unconfirmed upgrade must advance the ladder: {events:?}"
        );
        assert!(
            matches!(
                terminal,
                [SonioxEvent::Disconnected, SonioxEvent::Error { message }] if *message == websocket_diagnostic(Code::ProviderUnavailable)
            ),
            "expected exhaustion after the final attempt: {events:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_frame_after_stop_preserves_backlog_timeout_reason() {
        for expected in [None, Some(Code::CapacityExhausted), Some(Code::Timeout)] {
            let terminal = if expected == Some(Code::Timeout) {
                ws_fixture::ServerStep::send_close()
            } else {
                ws_fixture::ServerStep::send_text(
                    r#"{"error_code":402,"error_type":"organization_balance_exhausted"}"#,
                )
            };
            let (url, peer) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::expect_text(""),
                terminal,
            ])
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let mut client = SonioxClient::new(test_config());
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            client.audio_tx = Some(audio_tx);
            if expected.is_some() {
                client
                    .pending_chunks
                    .store(RECONNECT_AUDIO_BUFFER_MAX_CHUNKS, Ordering::SeqCst);
                assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
                client.request_stop();
                assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
            } else {
                client
                    .audio_tx
                    .as_ref()
                    .unwrap()
                    .send(AudioCmd::Stop)
                    .unwrap();
            }
            let (event_tx, event_rx) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(3),
                session_task(SonioxSessionCtx {
                    writer,
                    reader,
                    config: test_config(),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::clone(&client.stop_signal),
                    pending_chunks: Arc::clone(&client.pending_chunks),
                    reconnect_opener: Some(Arc::new(|_| panic!("stop must not reconnect"))),
                    run_io_entries: None,
                }),
            )
            .await
            .expect("stop must complete after the terminal frame");
            peer.await.unwrap();
            let events: Vec<_> = event_rx.try_iter().collect();
            match expected {
                None => assert!(matches!(events.as_slice(), [SonioxEvent::Disconnected])),
                Some(code) => assert!(
                    matches!(
                        events.as_slice(),
                        [SonioxEvent::Disconnected, SonioxEvent::Error { message }]
                            if *message == websocket_diagnostic(code)
                    ),
                    "unexpected events: {events:?}"
                ),
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_exhausts_fresh_budget_with_last_diagnostic() {
        use super::super::diagnostic_tests::{assert_fresh_outage, fresh_outage};
        use std::sync::atomic::AtomicUsize;

        let (initial_url, initial) =
            ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
        let config = test_config();
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let script = fresh_outage(
            vec![
                ws_fixture::ServerStep::expect_any_text(),
                ws_fixture::ServerStep::send_text(r#"{"tokens":[],"total_audio_proc_ms":0}"#),
                ws_fixture::ServerStep::send_close(),
            ],
            true,
        )
        .await;
        let (recovery, rejections) = (script.recovery, script.rejections);
        let endpoints = script.endpoints;
        let expected_attempts = endpoints.len();
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let opener: ReconnectOpener = Arc::new(move |config| {
            let url = endpoints[count.fetch_add(1, Ordering::SeqCst)].clone();
            Box::pin(async move { open_ws_url(&config, &url).await })
        });
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        tokio::time::timeout(
            Duration::from_secs(8),
            session_task_with_backoff(
                SonioxSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                super::super::diagnostic_tests::session_clock(
                    crate::reconnect::HEALTHY_SESSION_RESET_AFTER + Duration::from_secs(1),
                ),
            ),
        )
        .await
        .expect("second outage must exhaust the budget");
        assert_eq!(attempts.load(Ordering::SeqCst), expected_attempts);
        initial.await.unwrap();
        recovery.await.unwrap();
        rejections.await.unwrap();
        let events: Vec<_> = event_rx.try_iter().collect();
        assert_fresh_outage(
            &events,
            |event| matches!(event, SonioxEvent::Reconnected),
            |event| match event {
                SonioxEvent::Reconnecting { attempt, .. } => Some(*attempt),
                _ => None,
            },
            |event| match event {
                SonioxEvent::Error { message } | SonioxEvent::Advisory { message } => Some(message),
                _ => None,
            },
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_provider_frame_ends_session_without_another_reconnect() {
        use std::sync::atomic::AtomicUsize;

        for (status, wire_type, code) in [
            (401, "unauthenticated", Code::CredentialRejected),
            (403, "permission_denied", Code::PermissionDenied),
            (403, "temp_api_key_session_expired", Code::CredentialExpired),
            (400, "invalid_request", Code::InvalidConfiguration),
            (400, "model_not_available", Code::InvalidConfiguration),
            (400, "connection_replaced", Code::Cancelled),
            (
                402,
                "organization_balance_exhausted",
                Code::CapacityExhausted,
            ),
            (
                402,
                "organization_monthly_budget_exhausted",
                Code::CapacityExhausted,
            ),
            (
                402,
                "project_monthly_budget_exhausted",
                Code::CapacityExhausted,
            ),
        ] {
            let (initial_url, initial_server) =
                ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
            let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
            let (reconnect_url, server) = ws_fixture::spawn_server(move |mut socket| async move {
                assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
                let frame =
                    json!({"error_code":status,"error_type":wire_type,"error_message":"private provider note"});
                socket
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
                // Keep the socket open. The diagnostic frame must end the session.
                while let Some(Ok(message)) = socket.next().await {
                    assert!(!matches!(message, Message::Text(_)));
                }
            })
            .await;
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&attempts);
            let opener: ReconnectOpener = Arc::new(move |config| {
                count.fetch_add(1, Ordering::SeqCst);
                let url = reconnect_url.clone();
                Box::pin(async move { open_ws_url(&config, &url).await })
            });
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, event_rx) = crossbeam_channel::bounded(16);
            tokio::time::timeout(
                Duration::from_secs(5),
                session_task_with_backoff(
                    SonioxSessionCtx {
                        writer,
                        reader,
                        config: test_config(),
                        audio_rx,
                        event_tx,
                        connected: Arc::new(AtomicBool::new(true)),
                        stop_signal: Arc::new(AsrSessionStop::default()),
                        pending_chunks: Arc::new(AtomicUsize::new(0)),
                        reconnect_opener: Some(opener),
                        run_io_entries: None,
                    },
                    |_| Duration::ZERO,
                    tokio::time::Instant::now,
                ),
            )
            .await
            .expect("terminal frame must end the session");
            initial_server.await.unwrap();
            server.await.unwrap();
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            let events: Vec<_> = event_rx.try_iter().collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        SonioxEvent::Reconnecting { attempt: 1, .. },
                        SonioxEvent::Disconnected,
                        SonioxEvent::Error { message },
                    ] if *message == websocket_diagnostic(code)
                ),
                "unexpected events: {events:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn duration_limit_allows_a_fresh_session() {
        let (initial_url, initial) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::send_text(
                r#"{"error_code":413,"error_type":"max_duration_reached","error_message":"private duration note"}"#,
            ),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let (url, peer) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_any_text(),
            ws_fixture::ServerStep::send_text(r#"{"tokens":[]}"#),
            ws_fixture::ServerStep::send_text(
                r#"{"error_code":400,"error_type":"connection_replaced"}"#,
            ),
        ])
        .await;
        let opener: ReconnectOpener = Arc::new(move |config| {
            let url = url.clone();
            Box::pin(async move { open_ws_url(&config, &url).await })
        });
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        tokio::time::timeout(
            Duration::from_secs(5),
            session_task_with_backoff(
                SonioxSessionCtx {
                    writer,
                    reader,
                    config: test_config(),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                tokio::time::Instant::now,
            ),
        )
        .await
        .expect("duration rollover must connect to a fresh session");
        initial.await.unwrap();
        peer.await.unwrap();
        let events: Vec<_> = event_rx.try_iter().collect();
        assert!(matches!(
            events.as_slice(),
            [
                SonioxEvent::Reconnecting {
                    attempt: 1,
                    reason: AsrReconnectReason::SessionRollover,
                    ..
                },
                SonioxEvent::Reconnected,
                SonioxEvent::Disconnected,
                SonioxEvent::Error { message: replaced },
            ] if *replaced == websocket_diagnostic(Code::Cancelled)
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_duration_rollover_reports_the_last_reconnect_diagnostic() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrades};
        use audio_graph_ipc_contract::runtime_diagnostic::{
            RuntimeSafeRecoveryAction as Action, RuntimeStatusClass::ClientError,
        };

        let (initial_url, initial) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::send_text(
                r#"{"error_code":413,"error_type":"max_duration_reached"}"#,
            ),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let budget = crate::reconnect::DEFAULT_BACKOFF_SECONDS.len();
        let mut statuses = vec![(503, None); budget - 1];
        statuses.push((408, None));
        let (url, rejections) = reject_upgrades(statuses, true).await;
        let opener: ReconnectOpener = Arc::new(move |config| {
            let url = url.clone();
            Box::pin(async move { open_ws_url(&config, &url).await })
        });
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        tokio::time::timeout(
            Duration::from_secs(5),
            session_task_with_backoff(
                SonioxSessionCtx {
                    writer,
                    reader,
                    config: test_config(),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                tokio::time::Instant::now,
            ),
        )
        .await
        .expect("failed rollover must exhaust the reconnect budget");
        initial.await.unwrap();
        rejections.await.unwrap();
        let events: Vec<_> = event_rx.try_iter().collect();
        assert!(matches!(
            events.first(),
            Some(SonioxEvent::Reconnecting { attempt: 1, .. })
        ));
        assert!(
            events
                .iter()
                .filter_map(|event| match event {
                    SonioxEvent::Reconnecting { attempt, .. } => Some(*attempt),
                    _ => None,
                })
                .eq(1..=budget as u32)
        );
        let [
            ..,
            SonioxEvent::Disconnected,
            SonioxEvent::Error { message },
        ] = events.as_slice()
        else {
            panic!("expected terminal reconnect diagnostic: {events:?}");
        };
        assert_outcome(
            message,
            (Code::Timeout, true, Action::Retry, Some(ClientError)),
        );
    }

    #[test]
    fn only_the_exact_duration_error_type_rolls_over() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut parser = SonioxRealtimeParser::new("sample source");
        for (status, error_type, code) in [
            (413, "max_duration_reached_extra", Code::Internal),
            (503, "service_unavailable", Code::ProviderUnavailable),
        ] {
            let frame = json!({"error_code":status,"error_type":error_type,"error_message":"private duration lookalike"});
            assert!(!handle_server_message(&frame.to_string(), &tx, &mut parser).unwrap());
            let event = rx.try_recv().expect("non-rollover error event");
            assert!(
                matches!(event, SonioxEvent::Advisory { message } if message == websocket_diagnostic(code))
            );
        }
        assert!(rx.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_stops_on_terminal_upgrade_error() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrades};
        use audio_graph_ipc_contract::runtime_diagnostic::{
            RuntimeSafeRecoveryAction as Action, RuntimeStatusClass::ClientError,
        };
        use std::sync::atomic::AtomicUsize;

        for statuses in [&[403][..], &[429, 403], &[]] {
            let (url, initial) = ws_fixture::spawn_server(|mut websocket| async move {
                websocket.close(None).await.unwrap();
            })
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (reconnect_url, upgrade_server) = reject_upgrades(
                statuses.iter().map(|&status| (status, None)).collect(),
                true,
            )
            .await;
            let attempts = Arc::new(AtomicUsize::new(0));
            let calls = Arc::clone(&attempts);
            let opener: ReconnectOpener = Arc::new(move |config| {
                calls.fetch_add(1, Ordering::SeqCst);
                let url = reconnect_url.clone();
                Box::pin(async move { open_ws_url(&config, &url).await })
            });

            let mut config = test_config();
            if statuses.is_empty() {
                config.api_key.clear();
            }
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, event_rx) = crossbeam_channel::bounded(16);
            let task = tokio::spawn(session_task_with_backoff(
                SonioxSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                tokio::time::Instant::now,
            ));
            tokio::time::timeout(Duration::from_secs(8), task)
                .await
                .expect("reconnect must end on a terminal failure")
                .unwrap();
            assert_eq!(attempts.load(Ordering::SeqCst), statuses.len());
            initial.await.unwrap();
            upgrade_server.await.unwrap();
            let events: Vec<_> = event_rx.try_iter().collect();
            assert!(
                matches!(events.as_slice(), [.., SonioxEvent::Error { .. }]),
                "unexpected events: {events:?}"
            );
            if statuses == [429, 403] {
                assert!(events.iter().any(|event| matches!(
                    event,
                    SonioxEvent::Reconnecting {
                        attempt: 2,
                        reason: AsrReconnectReason::ProviderRetryLater,
                        ..
                    }
                )));
            }
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        SonioxEvent::Reconnecting { attempt, .. } => Some(*attempt),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                (1..=statuses.len() as u32).collect::<Vec<_>>(),
            );
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    SonioxEvent::Error { message } | SonioxEvent::Advisory { message } => {
                        Some(message)
                    }
                    _ => None,
                })
                .collect();
            match statuses.len() {
                0 => {
                    assert_eq!(
                        errors,
                        [&super::super::missing_provider_credential(
                            BuiltInCredentialSetId::Soniox
                        )]
                    );
                }
                1 | 2 => {
                    assert_eq!(errors.len(), statuses.len());
                    if statuses.len() == 2 {
                        assert_outcome(
                            errors[0],
                            (
                                Code::RateLimited,
                                true,
                                Action::RetryAfterDelay,
                                Some(ClientError),
                            ),
                        );
                    }
                    assert_outcome(
                        errors[statuses.len() - 1],
                        (
                            Code::PermissionDenied,
                            false,
                            Action::ReviewConfiguration,
                            Some(ClientError),
                        ),
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn upgrade_and_provider_error_outcomes() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrade};
        use audio_graph_ipc_contract::runtime_diagnostic::{
            RuntimeSafeRecoveryAction as Action,
            RuntimeStatusClass::{ClientError, ServerError},
        };

        let mut config = test_config();
        config.api_key = "sample credential".into();
        for (status, code, retryable, action, status_class) in [
            (
                400,
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                Some(ClientError),
            ),
            (
                401,
                Code::CredentialRejected,
                false,
                Action::ReenterCredential,
                Some(ClientError),
            ),
            (
                403,
                Code::PermissionDenied,
                false,
                Action::ReviewConfiguration,
                Some(ClientError),
            ),
            (408, Code::Timeout, true, Action::Retry, Some(ClientError)),
            (
                429,
                Code::RateLimited,
                true,
                Action::RetryAfterDelay,
                Some(ClientError),
            ),
            (
                503,
                Code::ProviderUnavailable,
                true,
                Action::Retry,
                Some(ServerError),
            ),
        ] {
            let (url, server) = reject_upgrade(status, true).await;
            let diagnostic = open_ws_url(&config, &url).await.unwrap_err();
            server.await.unwrap();
            assert_outcome(&diagnostic, (code, retryable, action, status_class));
        }

        for (wire_code, code, retryable, action, status_class) in [
            (
                (401, "unauthenticated"),
                Code::CredentialRejected,
                false,
                Action::ReenterCredential,
                None,
            ),
            (
                (403, "temp_api_key_session_expired"),
                Code::CredentialExpired,
                false,
                Action::RefreshCredential,
                None,
            ),
            (
                (403, "permission_denied"),
                Code::PermissionDenied,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (
                (403, "unknown denial"),
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (
                (499, "permission_denied extra"),
                Code::Internal,
                false,
                Action::None,
                None,
            ),
        ] {
            let diagnostic = serde_json::from_value::<SonioxResponse>(serde_json::json!({
                "error_code": wire_code.0,
                "error_type": wire_code.1,
            }))
            .unwrap()
            .diagnostic()
            .unwrap();
            assert_outcome(&diagnostic, (code, retryable, action, status_class));
        }
    }
    use crate::asr::ws_fixture;

    #[tokio::test]
    #[ignore = "runs in the isolated ASR log-capture subprocess"]
    async fn close_diagnostic_log_canary() {
        use crate::asr::diagnostic_tests::{CLOSE_REASON, LogCapture, assert_safe};
        use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

        for locally_closed in [false, true] {
            let (url, server) = ws_fixture::spawn_server(|mut socket| async move {
                socket
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Library(4763),
                        reason: CLOSE_REASON.into(),
                    })))
                    .await
                    .unwrap();
            })
            .await;
            let (mut writer, mut reader) = ws_fixture::connect_client(&url).await.split();
            let (_audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, _) = crossbeam_channel::unbounded();
            let stop_signal = AsrSessionStop::default();
            if locally_closed {
                stop_signal.request(AsrStopReason::UserRequested);
            }
            let capture = LogCapture::start();
            let disconnect = run_io(
                &mut writer,
                &mut reader,
                &mut audio_rx,
                &event_tx,
                &stop_signal,
                &Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                &mut SonioxRealtimeParser::new("source"),
                &AsrWsWriteGuard::new(
                    "asr.soniox",
                    crate::asr::ProviderContentEgressPolicy::allow(),
                ),
                None::<fn()>,
            )
            .await;
            assert_safe(&format!("{disconnect:?}"));
            let expected = if locally_closed {
                assert!(matches!(disconnect, DisconnectKind::UserRequested));
                "Soniox: server closed connection runtime/cancelled"
            } else {
                let DisconnectKind::ServerClose(diagnostic) = disconnect else {
                    panic!("expected a server close");
                };
                assert_eq!(diagnostic, websocket_diagnostic(Code::Internal));
                "Soniox: server closed connection runtime/internal"
            };
            let logs = capture.finish().join("\n");
            assert!(logs.contains(expected));
            assert!(!logs.contains("4763"));
            assert_safe(&logs);
            server.await.unwrap();
        }
    }
    use crate::projections::{TranscriptEvent, TranscriptLedger};

    #[test]
    fn emit_disconnected_once_dedupes_and_re_arms() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let guard = Arc::new(AtomicBool::new(false));

        // First call emits; subsequent calls on the same (un-re-armed) guard do
        // not — so a teardown reaching this from multiple arms emits once.
        assert!(emit_disconnected_once(&tx, &guard));
        assert!(!emit_disconnected_once(&tx, &guard));
        assert!(!emit_disconnected_once(&tx, &guard));
        assert!(matches!(rx.try_recv(), Ok(SonioxEvent::Disconnected)));
        assert!(rx.try_recv().is_err(), "only one Disconnected must be sent");

        // Re-arming (as the reconnect path does) lets the next session emit once.
        guard.store(false, Ordering::SeqCst);
        assert!(emit_disconnected_once(&tx, &guard));
        assert!(matches!(rx.try_recv(), Ok(SonioxEvent::Disconnected)));
        assert!(rx.try_recv().is_err());
    }

    fn test_config() -> SonioxConfig {
        SonioxConfig {
            api_key: "soniox-test-key".into(),
            model: DEFAULT_MODEL.into(),
            source_id: "mixed".into(),
            enable_diarization: true,
            enable_language_identification: true,
            language_hints: vec!["en".into(), "es".into()],
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        }
    }

    #[tokio::test]
    async fn blank_api_key_reports_missing_credential() {
        use super::super::{CredentialErrorCode, CredentialSafeRecoveryAction, CredentialSetId};

        let mut config = test_config();
        config.api_key = " ".into();
        let Err(AppError::RuntimeDiagnostic(RuntimeDiagnostic::Credential(error))) =
            SonioxClient::new(config)
                .connect(&tokio::runtime::Handle::current())
                .await
        else {
            panic!("expected credential error");
        };
        assert_eq!(error.code, CredentialErrorCode::Missing);
        assert!(!error.retryable);
        assert_eq!(
            error.recovery_action,
            CredentialSafeRecoveryAction::ReenterCredential
        );
        assert_eq!(
            error.set_id,
            Some(CredentialSetId::BuiltIn(BuiltInCredentialSetId::Soniox))
        );
    }

    fn with_blocked_content_egress(mut config: SonioxConfig) -> SonioxConfig {
        config.api_key = "soniox-private-api-key".into();
        config.content_egress_policy = crate::asr::ProviderContentEgressPolicy::block("local_only");
        config
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ClientContentFrame {
        Text,
        Binary { byte_len: usize },
    }

    async fn first_client_content_frame(
        mut websocket: ws_fixture::ServerSocket,
    ) -> Option<ClientContentFrame> {
        match tokio::time::timeout(Duration::from_millis(250), websocket.next()).await {
            Ok(Some(Ok(Message::Text(_)))) => Some(ClientContentFrame::Text),
            Ok(Some(Ok(Message::Binary(bytes)))) => Some(ClientContentFrame::Binary {
                byte_len: bytes.len(),
            }),
            Ok(Some(Ok(Message::Close(_))))
            | Ok(Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))))
            | Ok(Some(Err(_)))
            | Ok(None)
            | Err(_) => None,
        }
    }

    async fn recv_event(
        rx: &crossbeam_channel::Receiver<SonioxEvent>,
        timeout: Duration,
    ) -> SonioxEvent {
        tokio::time::timeout(timeout, async {
            loop {
                if let Ok(event) = rx.try_recv() {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for Soniox event")
    }

    #[test]
    fn soniox_config_debug_redacts_api_key() {
        let config = SonioxConfig {
            api_key: "soniox-debug-secret".into(),
            model: DEFAULT_MODEL.into(),
            source_id: "mixed".into(),
            enable_diarization: true,
            enable_language_identification: true,
            language_hints: vec!["en".into()],
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        };

        let debug = format!("{config:?}");

        assert!(!debug.contains("soniox-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains(DEFAULT_MODEL));
    }

    #[test]
    fn blocked_policy_rejects_non_empty_audio_before_channel_initialization() {
        let client = SonioxClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        assert_eq!(error, "runtime/policy_blocked");
    }

    #[test]
    fn blocked_policy_allows_empty_audio_without_channel_initialization() {
        let client = SonioxClient::new(with_blocked_content_egress(test_config()));

        assert!(client.send_audio(&[]).is_ok());
    }

    #[test]
    fn blocked_policy_error_redacts_secret_audio_and_transcript_like_values() {
        let client = SonioxClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        for forbidden in [
            "soniox-private-api-key",
            "0.5",
            "-0.3",
            "patient said private diagnosis",
        ] {
            assert!(
                !error.contains(forbidden),
                "privacy error leaked {forbidden}: {error}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(
        clippy::result_large_err,
        reason = "tungstenite's server callback returns an HTTP response on rejection"
    )]
    async fn open_ws_authenticates_on_upgrade_and_sends_keyless_config() {
        use tungstenite::handshake::server::{Request, Response};

        let (config_tx, config_rx) = tokio::sync::oneshot::channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/transcribe-websocket",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &Request, response: Response| {
                    assert!(
                        request
                            .headers()
                            .get("authorization")
                            .is_some_and(
                                |header| header.as_bytes() == b"Bearer example wire phrase"
                            )
                    );
                    assert!(!request.headers().contains_key("sec-websocket-protocol"));
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let first = websocket
                .next()
                .await
                .expect("first Soniox client frame")
                .expect("first frame ok");
            let Message::Text(text) = first else {
                panic!("first Soniox frame should be text config, got {first:?}");
            };
            let parsed: Value = serde_json::from_str(&text).expect("config json");
            let _ = config_tx.send(parsed);
            let _ = websocket.close(None).await;
        });

        let mut client_config = test_config();
        client_config.api_key = "\nexample wire phrase\r\n".into();
        let (mut writer, _reader) = open_ws_url(&client_config, &url)
            .await
            .expect("connect to fake Soniox server");
        let _ = writer.close().await;

        let config = tokio::time::timeout(Duration::from_secs(1), config_rx)
            .await
            .expect("server should receive config")
            .expect("config channel should not drop");
        assert!(config.get("api_key").is_none());
        assert_eq!(
            config.get("model").and_then(Value::as_str),
            Some(DEFAULT_MODEL)
        );
        assert_eq!(
            config.get("audio_format").and_then(Value::as_str),
            Some("pcm_s16le")
        );
        assert_eq!(
            config.get("sample_rate").and_then(Value::as_u64),
            Some(16_000)
        );
        assert_eq!(config.get("num_channels").and_then(Value::as_u64), Some(1));
        assert_eq!(
            config
                .get("enable_speaker_diarization")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            config
                .get("enable_language_identification")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            config
                .get("enable_endpoint_detection")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            config
                .get("language_hints")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_ws_blocked_policy_writes_no_session_config_frame() {
        let (frame_tx, frame_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |websocket| async move {
            let _ = frame_tx.send(first_client_content_frame(websocket).await);
        })
        .await;

        let config = with_blocked_content_egress(test_config());
        let error = open_ws_url(&config, &url)
            .await
            .expect_err("blocked policy should reject Soniox session config write");

        assert_eq!(error, websocket_diagnostic(Code::PolicyBlocked));
        assert!(!error.to_string().contains("soniox-private-api-key"));

        let observed = tokio::time::timeout(Duration::from_secs(1), frame_rx)
            .await
            .expect("server should report whether a content frame arrived")
            .expect("server frame channel should not drop");
        assert_eq!(
            observed, None,
            "blocked session config must not write a text or binary content frame"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_writes_binary_audio_reads_revision_and_finalizes_with_empty_frame() {
        let (client_frames_tx, client_frames_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |mut websocket| async move {
            let mut frames = Vec::new();
            while let Some(frame) = websocket.next().await {
                match frame.expect("server frame") {
                    Message::Text(text) if text.is_empty() => {
                        websocket
                            .send(Message::Text(
                                r#"{"tokens":[],"final_audio_proc_ms":220,"total_audio_proc_ms":240,"finished":true}"#
                                    .into(),
                            ))
                            .await
                            .expect("send finished response");
                        break;
                    }
                    Message::Binary(bytes) => {
                        frames.push(bytes.to_vec());
                        websocket
                            .send(Message::Text(
                                r#"{"tokens":[{"text":"hello","start_ms":100,"end_ms":220,"confidence":0.91,"is_final":false,"speaker":"1","language":"en"}],"total_audio_proc_ms":240}"#
                                    .into(),
                            ))
                            .await
                            .expect("send partial response");
                    }
                    Message::Close(_) => break,
                    other => panic!("unexpected client frame: {other:?}"),
                }
            }
            let _ = client_frames_tx.send(frames);
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let mut parser = SonioxRealtimeParser::new("mixed");
        let write_guard = AsrWsWriteGuard::new(
            "asr.soniox",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &mut parser,
                    &write_guard,
                    None::<fn()>,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![1, 2, 3, 4]))
            .expect("queue binary audio");
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Revision(revision) => {
                assert_eq!(revision.payload.provider, "soniox");
                assert_eq!(revision.payload.source_id, "mixed");
                assert_eq!(revision.payload.text, "hello");
                assert!(!revision.payload.is_final);
                assert_eq!(revision.language.as_deref(), Some("en"));
            }
            other => panic!("expected Soniox revision, got {other:?}"),
        }

        audio_tx.send(AudioCmd::Stop).expect("queue stop");
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Revision(revision) => {
                assert_eq!(revision.payload.text, "hello");
                assert!(revision.payload.is_final);
                assert_eq!(revision.payload.revision_number, 2);
                assert_eq!(
                    revision.payload.supersedes.as_deref(),
                    Some("soniox:mixed:turn-1@rev1")
                );
            }
            other => panic!("expected Soniox final revision, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Finished => {}
            other => panic!("expected Soniox finished event, got {other:?}"),
        }

        let disconnect = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run_io should exit after finished")
            .expect("run_io task panicked");
        assert!(
            matches!(disconnect, DisconnectKind::UserRequested),
            "stop + finished should be user-requested, got {disconnect:?}"
        );
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "sent audio chunk must decrement pending count"
        );
        let frames = tokio::time::timeout(Duration::from_secs(1), client_frames_rx)
            .await
            .expect("server should report client frames")
            .expect("server oneshot dropped");
        assert_eq!(frames, [vec![1, 2, 3, 4]]);

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_blocked_policy_writes_no_audio_frame() {
        let (frame_tx, frame_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |websocket| async move {
            let _ = frame_tx.send(first_client_content_frame(websocket).await);
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let mut parser = SonioxRealtimeParser::new("mixed");
        let write_guard = AsrWsWriteGuard::new(
            "asr.soniox",
            crate::asr::ProviderContentEgressPolicy::block("local_only"),
        );

        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &mut parser,
                    &write_guard,
                    None::<fn()>,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![1, 2, 3, 4]))
            .expect("queue binary audio");

        let disconnect = tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("run_io should exit after policy block")
            .expect("run_io task panicked");
        match disconnect {
            DisconnectKind::PolicyBlocked(message) => {
                assert_eq!(message, websocket_diagnostic(Code::PolicyBlocked));
                assert!(!format!("{message:?} {message}").contains("soniox-private-api-key"));
            }
            other => panic!("expected policy-blocked disconnect, got {other:?}"),
        }
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "blocked writer still consumed the queued chunk from the local buffer"
        );

        let observed = tokio::time::timeout(Duration::from_secs(1), frame_rx)
            .await
            .expect("server should report whether a content frame arrived")
            .expect("server frame channel should not drop");
        assert_eq!(
            observed, None,
            "blocked audio must not write a binary content frame"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_open_failure_does_not_reenter_run_io_on_stale_socket() {
        let (url, server) = ws_fixture::spawn_server(|mut websocket| async move {
            let _ = websocket.close(None).await;
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (writer, reader) = client_socket.split();
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let connected = Arc::new(AtomicBool::new(true));
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_io_entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener: ReconnectOpener = {
            let opener_calls = Arc::clone(&opener_calls);
            Arc::new(move |_config| {
                let opener_calls = Arc::clone(&opener_calls);
                Box::pin(async move {
                    opener_calls.fetch_add(1, Ordering::SeqCst);
                    Err(websocket_diagnostic(Code::NetworkUnreachable))
                })
            })
        };

        let handle = tokio::spawn(session_task(SonioxSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config(),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            pending_chunks,
            reconnect_opener: Some(opener),
            run_io_entries: Some(Arc::clone(&run_io_entries)),
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Reconnecting {
                attempt,
                backoff_secs,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff_secs, 1);
            }
            other => panic!("expected first Reconnecting event, got {other:?}"),
        }
        assert_eq!(
            run_io_entries.load(Ordering::SeqCst),
            1,
            "initial disconnect should have entered run_io once"
        );

        match recv_event(&event_rx, Duration::from_secs(2)).await {
            SonioxEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::NetworkUnreachable));
            }
            other => panic!("expected reconnect failure error, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Reconnecting {
                attempt,
                backoff_secs,
                ..
            } => {
                assert_eq!(attempt, 2);
                assert_eq!(backoff_secs, 2);
            }
            other => panic!("expected second Reconnecting event, got {other:?}"),
        }
        assert_eq!(opener_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            run_io_entries.load(Ordering::SeqCst),
            1,
            "failed reconnect must not re-enter run_io with stale socket halves"
        );

        stop_signal.request(AsrStopReason::UserRequested);
        match recv_event(&event_rx, Duration::from_secs(2)).await {
            SonioxEvent::Disconnected => {}
            other => panic!("expected cancellation disconnect, got {other:?}"),
        }
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("session task should exit during reconnect backoff")
            .expect("session task panicked");
        assert!(
            !connected.load(Ordering::SeqCst),
            "cancelled reconnect must leave connected=false"
        );
        assert_eq!(
            opener_calls.load(Ordering::SeqCst),
            1,
            "cancel during backoff must not start another reconnect open"
        );
        assert!(
            event_rx
                .try_iter()
                .all(|event| !matches!(event, SonioxEvent::Reconnected)),
            "cancel during backoff must not emit Reconnected"
        );

        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_task_successful_reconnect_resumes_run_io_on_fresh_socket() {
        let (initial_url, initial_server) = ws_fixture::spawn_server(|mut websocket| async move {
            let _ = websocket.close(None).await;
        })
        .await;

        let client_socket = ws_fixture::connect_client(&initial_url).await;
        let (writer, reader) = client_socket.split();
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(32);
        let connected = Arc::new(AtomicBool::new(true));
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_io_entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (reconnected_frames_tx, mut reconnected_frames_rx) =
            tokio::sync::mpsc::unbounded_channel::<(Value, Vec<Vec<u8>>)>();

        let opener: ReconnectOpener = {
            let opener_calls = Arc::clone(&opener_calls);
            Arc::new(move |config| {
                let opener_calls = Arc::clone(&opener_calls);
                let reconnected_frames_tx = reconnected_frames_tx.clone();
                Box::pin(async move {
                    opener_calls.fetch_add(1, Ordering::SeqCst);
                    let (url, _server) = ws_fixture::spawn_server(move |mut websocket| async move {
                        let config_frame = websocket
                            .next()
                            .await
                            .expect("reconnected Soniox config frame")
                            .expect("reconnected config frame ok");
                        let Message::Text(config_text) = config_frame else {
                            panic!(
                                "reconnected Soniox first frame should be config text, got {config_frame:?}"
                            );
                        };
                        let config_json: Value =
                            serde_json::from_str(&config_text).expect("Soniox config json");

                        websocket
                            .send(Message::Text(
                                r#"{"tokens":[{"text":"after","start_ms":100,"end_ms":180,"confidence":0.91,"is_final":true,"speaker":"1","language":"en"},{"text":" reconnect<end>","start_ms":180,"end_ms":360,"confidence":0.9,"is_final":true,"speaker":"1","language":"en"}],"final_audio_proc_ms":360,"total_audio_proc_ms":390}"#
                                    .into(),
                            ))
                            .await
                            .expect("send fake reconnected transcript");

                        let mut binary_frames = Vec::new();
                        while let Some(frame) = websocket.next().await {
                            match frame.expect("reconnected Soniox server frame") {
                                Message::Text(text) if text.is_empty() => {
                                    websocket
                                        .send(Message::Text(
                                            r#"{"tokens":[],"finished":true}"#.into(),
                                        ))
                                        .await
                                        .expect("send fake finished response");
                                    break;
                                }
                                Message::Binary(bytes) => {
                                    binary_frames.push(bytes.to_vec());
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        let _ = reconnected_frames_tx.send((config_json, binary_frames));
                    })
                    .await;

                    open_ws_url(&config, &url).await
                })
            })
        };

        let handle = tokio::spawn(session_task(SonioxSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config(),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            pending_chunks: Arc::clone(&pending_chunks),
            reconnect_opener: Some(opener),
            run_io_entries: Some(Arc::clone(&run_io_entries)),
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Reconnecting {
                attempt,
                backoff_secs,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff_secs, 1);
            }
            other => panic!("expected first Reconnecting event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(3)).await {
            SonioxEvent::Reconnected => {}
            other => panic!("expected Reconnected event, got {other:?}"),
        }
        assert!(
            connected.load(Ordering::SeqCst),
            "successful reconnect must mark the session connected"
        );

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Revision(revision) => {
                assert_eq!(revision.payload.text, "after reconnect");
                assert!(revision.payload.is_final);
                assert!(revision.payload.end_of_turn);
                assert_eq!(revision.language.as_deref(), Some("en"));
            }
            other => panic!("expected revision from reconnected socket, got {other:?}"),
        }

        pending_chunks.store(1, Ordering::SeqCst);
        audio_tx
            .send(AudioCmd::Chunk(vec![0x73, 0x6f, 0x6e]))
            .expect("queue audio after reconnect");
        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Finished => {}
            other => panic!("expected Soniox finished event after stop, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            SonioxEvent::Disconnected => {}
            other => panic!("expected final Disconnected after clean stop, got {other:?}"),
        }
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("session task should exit after stop")
            .expect("session task panicked");
        assert!(
            !connected.load(Ordering::SeqCst),
            "stopped session must leave connected=false"
        );
        assert_eq!(
            opener_calls.load(Ordering::SeqCst),
            1,
            "successful reconnect should use exactly one reconnect opener call"
        );
        assert_eq!(
            run_io_entries.load(Ordering::SeqCst),
            2,
            "session task must resume run_io with the fresh socket after reconnect"
        );
        assert_eq!(
            pending_chunks.load(Ordering::SeqCst),
            0,
            "audio sent on the reconnected socket must decrement pending count"
        );

        let (config_json, binary_frames) =
            tokio::time::timeout(Duration::from_secs(1), reconnected_frames_rx.recv())
                .await
                .expect("reconnected server should report frames")
                .expect("reconnected server sender dropped");
        assert_eq!(
            config_json.get("model").and_then(Value::as_str),
            Some(DEFAULT_MODEL)
        );
        assert_eq!(
            config_json
                .get("enable_endpoint_detection")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(binary_frames, [vec![0x73, 0x6f, 0x6e]]);

        tokio::time::timeout(Duration::from_secs(1), initial_server)
            .await
            .expect("initial server task should finish")
            .expect("initial server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires SONIOX_API_KEY and live Soniox network access"]
    async fn live_smoke_soniox_websocket_accepts_config_audio_and_finish() {
        let api_key = std::env::var("SONIOX_API_KEY")
            .expect("set SONIOX_API_KEY to run the ignored Soniox live smoke");
        let api_key = api_key.trim().to_string();
        assert!(
            !api_key.is_empty(),
            "SONIOX_API_KEY must not be empty for live smoke"
        );

        let config = SonioxConfig {
            api_key: api_key.clone(),
            model: DEFAULT_MODEL.to_string(),
            source_id: "live-smoke".to_string(),
            enable_diarization: false,
            enable_language_identification: true,
            language_hints: vec!["en".to_string()],
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        };
        let (mut writer, mut reader) = open_ws(&config)
            .await
            .unwrap_or_else(|error| panic!("Soniox live smoke connect/config failed: {}", error));

        let one_second_silence_pcm16 = vec![0_u8; 16_000 * 2];
        writer
            .send(Message::Binary(one_second_silence_pcm16.into()))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "Soniox live smoke audio send failed: {}",
                    websocket_error(&error)
                )
            });
        writer
            .send(Message::Text("".into()))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "Soniox live smoke finalization send failed: {}",
                    websocket_error(&error)
                )
            });

        let (event_tx, event_rx) = crossbeam_channel::bounded(32);
        let mut parser = SonioxRealtimeParser::new("live-smoke");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut saw_text_response = false;
        let mut saw_finished = false;

        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Some(message) = tokio::time::timeout(remaining, reader.next())
                .await
                .expect("timed out waiting for Soniox live smoke response")
            else {
                break;
            };

            match message.unwrap_or_else(|error| {
                panic!("Soniox live smoke read failed: {}", websocket_error(&error))
            }) {
                Message::Text(text) => {
                    saw_text_response = true;
                    if handle_server_message(&text, &event_tx, &mut parser).unwrap() {
                        saw_finished = true;
                    }
                    while let Ok(event) = event_rx.try_recv() {
                        match event {
                            SonioxEvent::Finished => saw_finished = true,
                            SonioxEvent::Error { message } | SonioxEvent::Advisory { message } => {
                                panic!("Soniox live smoke provider error: {}", message)
                            }
                            _ => {}
                        }
                    }
                    if saw_finished {
                        break;
                    }
                }
                Message::Close(frame) => {
                    if !saw_finished {
                        panic!(
                            "Soniox live smoke closed before finished response: {}",
                            websocket_close(frame.as_ref())
                        );
                    }
                    break;
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }

        let _ = writer.close().await;
        assert!(
            saw_text_response,
            "Soniox live smoke returned no text frames"
        );
        assert!(
            saw_finished,
            "Soniox live smoke returned no finished response"
        );
    }

    #[test]
    fn server_error_message_redacts_provider_credentials() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let api_key = "soniox-server-secret";
        let mut parser = SonioxRealtimeParser::new("mixed");

        handle_server_message(
            &format!(
                r#"{{"tokens":[],"error_code":401,"error_type":"unauthorized","error_message":"bad key {api_key} Authorization: Bearer bearer-soniox-secret wss://user:pass@example.com?api_key=url-soniox-secret"}}"#
            ),
            &tx,
            &mut parser,
        ).unwrap();

        match rx.recv().expect("error event") {
            SonioxEvent::Advisory { message } => {
                for leaked in [
                    api_key,
                    "bearer-soniox-secret",
                    "user:pass",
                    "url-soniox-secret",
                ] {
                    assert!(
                        !format!("{message:?} {message}").contains(leaked),
                        "Soniox server error leaked {leaked}: {message}"
                    );
                }
                assert_eq!(message, websocket_diagnostic(Code::RequestRejected));
            }
            other => panic!("expected error event, got {other:?}"),
        }
    }

    #[test]
    fn handle_invalid_json_emits_error_event() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut parser = SonioxRealtimeParser::new("mixed");

        assert!(!handle_server_message("{", &tx, &mut parser).unwrap());

        match rx.recv().expect("error event") {
            SonioxEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::InvalidResponse));
            }
            other => panic!("expected error event, got {other:?}"),
        }
    }

    #[test]
    fn backoff_schedule_matches_streaming_provider_spec() {
        // Shared crate-level ladder (review n2): fast head + cold-restart tail
        // (review m1).
        assert_eq!(backoff_for_attempt(1), Some(1));
        assert_eq!(backoff_for_attempt(4), Some(10));
        assert_eq!(backoff_for_attempt(5), Some(20));
        assert_eq!(backoff_for_attempt(11), None);
    }

    #[test]
    fn partial_then_final_revisions_share_turn_span_and_replay_without_duplicates() {
        let mut parser = SonioxRealtimeParser::new("mic-1");

        let partial = parser
            .parse_message(
                r#"{
                    "tokens": [
                        {
                            "text": "hello",
                            "start_ms": 600,
                            "end_ms": 760,
                            "confidence": 0.92,
                            "is_final": false,
                            "speaker": "1",
                            "language": "en"
                        }
                    ],
                    "total_audio_proc_ms": 820
                }"#,
                1_700_000_000_001,
            )
            .unwrap();

        let final_message = parser
            .parse_message(
                r#"{
                    "tokens": [
                        {
                            "text": "hello",
                            "start_ms": 600,
                            "end_ms": 760,
                            "confidence": 0.96,
                            "is_final": true,
                            "speaker": "1",
                            "language": "en"
                        },
                        { "text": "<end>", "is_final": true }
                    ],
                    "final_audio_proc_ms": 1040,
                    "total_audio_proc_ms": 1100
                }"#,
                1_700_000_000_002,
            )
            .unwrap();

        assert_eq!(partial.revisions.len(), 1);
        assert_eq!(final_message.revisions.len(), 1);

        let partial_revision = &partial.revisions[0];
        let final_revision = &final_message.revisions[0];
        let span_id = "soniox:mic-1:turn-1";

        assert_eq!(partial_revision.payload.span_id, span_id);
        assert_eq!(
            partial_revision.payload.provider_item_id.as_deref(),
            Some("turn-1")
        );
        assert_eq!(partial_revision.payload.revision_number, 1);
        assert_eq!(partial_revision.payload.supersedes, None);
        assert!(!partial_revision.payload.is_final);
        assert_eq!(partial_revision.payload.speaker_id.as_deref(), Some("1"));
        assert_eq!(partial_revision.language.as_deref(), Some("en"));
        assert_eq!(partial_revision.total_audio_proc_ms, Some(820));

        assert_eq!(final_revision.payload.span_id, span_id);
        assert_eq!(
            final_revision.payload.provider_item_id.as_deref(),
            Some("turn-1")
        );
        assert_eq!(final_revision.payload.revision_number, 2);
        assert_eq!(
            final_revision.payload.supersedes.as_deref(),
            Some("soniox:mic-1:turn-1@rev1")
        );
        assert!(final_revision.payload.is_final);
        assert!(final_revision.payload.end_of_turn);
        assert_eq!(final_revision.final_audio_proc_ms, Some(1040));

        let ledger = TranscriptLedger::replay(
            "session-1",
            [
                TranscriptEvent::from(partial_revision.payload.clone()),
                TranscriptEvent::from(final_revision.payload.clone()),
            ],
        )
        .unwrap();

        assert_eq!(ledger.accepted_event_count, 2);
        assert_eq!(ledger.latest_spans.len(), 1);
        assert_eq!(ledger.latest_spans[0].span_id, span_id);
        assert_eq!(ledger.latest_spans[0].revision_number, 2);
        assert!(ledger.latest_spans[0].is_final);
    }

    #[test]
    fn mixed_final_and_non_final_tokens_revise_one_active_turn() {
        let mut parser = SonioxRealtimeParser::new("system");

        let first = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "How", "start_ms": 100, "end_ms": 240, "confidence": 0.72, "is_final": false },
                        { "text": "'re", "start_ms": 240, "end_ms": 360, "confidence": 0.65, "is_final": false }
                    ],
                    "total_audio_proc_ms": 380
                }"#,
                1_700_000_000_010,
            )
            .unwrap();
        let second = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "How", "start_ms": 100, "end_ms": 240, "confidence": 0.95, "is_final": true },
                        { "text": " ", "start_ms": 240, "end_ms": 260, "confidence": 0.95, "is_final": true },
                        { "text": "are", "start_ms": 260, "end_ms": 440, "confidence": 0.85, "is_final": false }
                    ],
                    "final_audio_proc_ms": 260,
                    "total_audio_proc_ms": 460
                }"#,
                1_700_000_000_020,
            )
            .unwrap();
        let third = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "are", "start_ms": 260, "end_ms": 440, "confidence": 0.93, "is_final": true },
                        { "text": " ", "start_ms": 440, "end_ms": 460, "confidence": 0.94, "is_final": true },
                        { "text": "you", "start_ms": 460, "end_ms": 640, "confidence": 0.86, "is_final": false }
                    ],
                    "final_audio_proc_ms": 460,
                    "total_audio_proc_ms": 660
                }"#,
                1_700_000_000_030,
            )
            .unwrap();
        let endpoint = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "you", "start_ms": 460, "end_ms": 640, "confidence": 0.97, "is_final": true },
                        { "text": "?<end>", "start_ms": 640, "end_ms": 660, "confidence": 0.96, "is_final": true }
                    ],
                    "final_audio_proc_ms": 660,
                    "total_audio_proc_ms": 660
                }"#,
                1_700_000_000_040,
            )
            .unwrap();

        assert_eq!(first.revisions[0].payload.text, "How're");
        assert_eq!(first.revisions[0].payload.revision_number, 1);
        assert_eq!(second.revisions[0].payload.text, "How are");
        assert_eq!(second.revisions[0].payload.revision_number, 2);
        assert_eq!(third.revisions[0].payload.text, "How are you");
        assert_eq!(third.revisions[0].payload.revision_number, 3);
        assert_eq!(endpoint.revisions[0].payload.text, "How are you?");
        assert_eq!(endpoint.revisions[0].payload.revision_number, 4);
        assert!(endpoint.revisions[0].payload.is_final);
        assert_eq!(
            endpoint.revisions[0].payload.supersedes.as_deref(),
            Some("soniox:system:turn-1@rev3")
        );
    }

    #[test]
    fn starts_new_turn_after_endpoint_marker() {
        let mut parser = SonioxRealtimeParser::new("system");
        let parsed = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "done", "start_ms": 100, "end_ms": 280, "confidence": 0.91, "is_final": true, "speaker": "1", "language": "en" },
                        { "text": "<end>", "is_final": true },
                        { "text": "next", "start_ms": 420, "end_ms": 600, "confidence": 0.81, "is_final": false, "speaker": "2", "language": "en" }
                    ]
                }"#,
                1_700_000_000_050,
            )
            .unwrap();

        assert_eq!(parsed.revisions.len(), 2);
        assert_eq!(parsed.revisions[0].payload.text, "done");
        assert!(parsed.revisions[0].payload.is_final);
        assert_eq!(parsed.revisions[0].payload.span_id, "soniox:system:turn-1");
        assert_eq!(parsed.revisions[1].payload.text, "next");
        assert!(!parsed.revisions[1].payload.is_final);
        assert_eq!(parsed.revisions[1].payload.span_id, "soniox:system:turn-2");
        assert_eq!(parsed.revisions[1].payload.speaker_id.as_deref(), Some("2"));
    }

    #[test]
    fn reconnect_finalize_supersedes_orphaned_partial() {
        // A partial was emitted downstream (is_final=false, rev 1) for turn-1.
        let mut parser = SonioxRealtimeParser::new("mic-1");
        let partial = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "hello", "start_ms": 100, "end_ms": 300, "confidence": 0.9, "is_final": false, "speaker": "1", "language": "en" }
                    ],
                    "total_audio_proc_ms": 320
                }"#,
                1_700_000_000_200,
            )
            .unwrap();
        assert_eq!(partial.revisions.len(), 1);
        assert!(!partial.revisions[0].payload.is_final);
        let span_id = partial.revisions[0].payload.span_id.clone();
        assert_eq!(span_id, "soniox:mic-1:turn-1");

        // A reconnect finalizes that turn: emit a terminal revision that
        // supersedes the partial so the ledger doesn't strand it (M3).
        let finalize = parser
            .finalize_active_turn_for_reconnect(1_700_000_000_300)
            .expect("active turn with emitted text finalizes on reconnect");

        assert_eq!(finalize.payload.span_id, span_id);
        assert!(finalize.payload.is_final);
        assert!(finalize.payload.end_of_turn);
        assert_eq!(finalize.payload.revision_number, 2);
        assert_eq!(
            finalize.payload.supersedes.as_deref(),
            Some("soniox:mic-1:turn-1@rev1")
        );
        assert_eq!(finalize.payload.text, "hello");

        // A subsequent finalize is a no-op — the active turn is cleared, and a
        // fresh turn resumes under a new namespace.
        assert!(
            parser
                .finalize_active_turn_for_reconnect(1_700_000_000_400)
                .is_none()
        );

        // Replaying [partial, finalize] through the ledger leaves exactly one
        // span, now final — no orphaned never-finalized partial.
        let ledger = TranscriptLedger::replay(
            "session-reconnect",
            [
                TranscriptEvent::from(partial.revisions[0].payload.clone()),
                TranscriptEvent::from(finalize.payload.clone()),
            ],
        )
        .unwrap();
        assert_eq!(ledger.latest_spans.len(), 1);
        assert_eq!(ledger.latest_spans[0].span_id, span_id);
        assert!(ledger.latest_spans[0].is_final);
        assert_eq!(ledger.latest_spans[0].revision_number, 2);
    }

    #[test]
    fn reconnect_finalize_without_active_turn_is_noop() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        assert!(
            parser
                .finalize_active_turn_for_reconnect(1_700_000_000_500)
                .is_none()
        );
    }

    #[test]
    fn mixed_speaker_tokens_leave_span_speaker_unset() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        let parsed = parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "hello", "start_ms": 100, "end_ms": 300, "confidence": 0.91, "is_final": false, "speaker": "1" },
                        { "text": " there", "start_ms": 300, "end_ms": 520, "confidence": 0.9, "is_final": false, "speaker": "2" }
                    ]
                }"#,
                1_700_000_000_060,
            )
            .unwrap();

        assert_eq!(parsed.revisions.len(), 1);
        assert_eq!(parsed.revisions[0].payload.speaker_id, None);
        assert_eq!(parsed.revisions[0].payload.speaker_label, None);
    }

    #[test]
    fn finished_response_closes_active_turn() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        parser
            .parse_message(
                r#"{
                    "tokens": [
                        { "text": "bye", "start_ms": 100, "end_ms": 260, "confidence": 0.88, "is_final": false }
                    ]
                }"#,
                1_700_000_000_070,
            )
            .unwrap();

        let finished = parser
            .parse_message(
                r#"{
                    "tokens": [],
                    "final_audio_proc_ms": 300,
                    "total_audio_proc_ms": 320,
                    "finished": true
                }"#,
                1_700_000_000_080,
            )
            .unwrap();

        assert!(finished.finished);
        assert_eq!(finished.revisions.len(), 1);
        assert_eq!(finished.revisions[0].payload.text, "bye");
        assert!(finished.revisions[0].payload.is_final);
        assert!(finished.revisions[0].payload.end_of_turn);
    }

    #[test]
    fn preserves_provider_error_without_emitting_empty_transcript() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        let parsed = parser
            .parse_message(
                r#"{
                    "tokens": [],
                    "error_code": 503,
                    "error_type": "service_unavailable",
                    "error_message": "Cannot continue request",
                    "request_id": "req-123",
                    "more_info": "https://soniox.com/docs/api-reference/errors#service-unavailable"
                }"#,
                1_700_000_000_090,
            )
            .unwrap();

        assert!(parsed.revisions.is_empty());
        assert_eq!(
            parsed.error,
            Some(websocket_diagnostic(Code::ProviderUnavailable))
        );
    }

    #[test]
    fn empty_tokens_without_finished_are_ignored() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        let parsed = parser
            .parse_message(r#"{ "tokens": [] }"#, 1_700_000_000_100)
            .unwrap();

        assert!(parsed.revisions.is_empty());
        assert!(!parsed.finished);
    }

    #[test]
    fn invalid_json_is_reported_as_parse_error() {
        let mut parser = SonioxRealtimeParser::new("mic-1");
        let error = parser.parse_message("{", 1).unwrap_err();
        assert_eq!(error, SonioxParseError::InvalidJson);
    }

    // ---- #717: delivery without a blocking call on a runtime worker ----

    /// On a runtime with one worker, with the consumer's queue full and
    /// nobody reading it. The provider sends a result before the stop, so
    /// when the stop comes the session holds an event it cannot hand over.
    /// The session task must not be inside a blocking send: the stop has to
    /// reach it and go out on the wire, and `close` has to come back at its
    /// deadline with the task gone, saying that events were left behind.
    #[test]
    fn a_stalled_consumer_does_not_keep_close_from_ending_the_session() {
        crate::shared_runtime::run_on_one_worker(Duration::from_secs(30), false, || async {
            // Soniox ends a stream with an empty text frame; the server
            // hangs up when it sees it.
            let (url, server) = ws_fixture::spawn_server(|mut socket| async move {
                socket
                    .send(Message::Text(
                        r#"{"tokens":[{"text":"hello","start_ms":100,"end_ms":220,"confidence":0.91,"is_final":false,"speaker":"1","language":"en"}],"total_audio_proc_ms":240}"#.into(),
                    ))
                    .await
                    .unwrap();
                let mut finalized = false;
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(&message, Message::Text(text) if text.is_empty()) {
                        finalized = true;
                        break;
                    }
                }
                finalized
            })
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();

            let mut client = SonioxClient::new(test_config());
            client.connected.store(true, Ordering::SeqCst);
            // The consumer has stalled: its queue is full and nobody reads.
            while client.event_tx.try_send(SonioxEvent::Reconnected).is_ok() {}
            let dropped = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (handle, delivery) = crate::asr::spawn_session(
                &tokio::runtime::Handle::current(),
                client.event_tx.clone(),
                Arc::clone(&client.stop_signal),
                "SonioxClient",
                {
                    let dropped = Arc::clone(&dropped);
                    move |event: &SonioxEvent| {
                        dropped
                            .lock()
                            .unwrap()
                            .push(matches!(event, SonioxEvent::Revision(_)));
                    }
                },
                {
                    let connected = Arc::clone(&client.connected);
                    let stop_signal = Arc::clone(&client.stop_signal);
                    let pending_chunks = Arc::clone(&client.pending_chunks);
                    move |event_tx| {
                        session_task(SonioxSessionCtx {
                            writer,
                            reader,
                            audio_rx,
                            config: test_config(),
                            event_tx,
                            connected,
                            stop_signal,
                            pending_chunks,
                            reconnect_opener: None,
                            run_io_entries: None,
                        })
                    }
                },
            );
            client.audio_tx = Some(audio_tx);
            client.session_handle = Some(handle);
            client.delivery = Some(delivery.clone());
            // The session has read the provider's result and has nowhere to
            // put it: the event is staged and undelivered before the stop.
            delivery.until_waiting().await;

            let end = client.close().await;
            assert_eq!(
                end,
                crate::shared_runtime::TaskEnd::Undelivered,
                "the stop sequence ran and the consumer never took the events"
            );
            assert!(client.session_handle.is_none(), "the session task is gone");
            assert_eq!(
                dropped.lock().unwrap().first(),
                Some(&true),
                "the result sent before the stop was held, then dropped at the deadline"
            );
            assert!(
                server.await.expect("the server did not panic"),
                "the stop went out on the wire as the end-of-audio frame"
            );
        });
    }

    /// A `close` whose future is dropped part-way (an outer timeout, a
    /// cancelled command) must leave the session task owned, so the next
    /// `close` still ends it. Before the fix the first `close` took the
    /// handle out of the client, the task was detached, and the second
    /// `close` returned at once.
    #[tokio::test(start_paused = true)]
    async fn a_close_cancelled_part_way_can_be_called_again() {
        let mut client = SonioxClient::new(test_config());
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        client.session_handle = Some(task);

        let first = tokio::time::timeout(Duration::from_millis(10), client.close()).await;
        assert!(first.is_err(), "the first close is cancelled part-way");
        assert!(client.session_handle.is_some(), "the task is still owned");

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Cancelled
        );
        assert!(client.session_handle.is_none());
        dropped.await.expect("the second close ended the task");
    }

    /// A peer that accepts the socket and says nothing, with the client's
    /// halves of the open socket.
    async fn open_socket_to_a_silent_peer()
    -> ((AsrWsWriter, AsrWsReader), tokio::task::JoinHandle<()>) {
        let (url, server) = ws_fixture::spawn_server(|mut socket| async move {
            while let Some(Ok(_)) = socket.next().await {}
        })
        .await;
        (ws_fixture::connect_client(&url).await.split(), server)
    }

    /// The consumer's queue is full when the socket opens, and the caller
    /// gives up on `connect` after a while, as a cancelled command does.
    /// `connect` must not be waiting for the consumer at that point: a
    /// client that says it is connected has its session installed, and
    /// `Connected` is still the first thing the session reports.
    #[tokio::test]
    async fn a_connect_does_not_wait_for_the_consumer_before_it_installs_the_session() {
        let (halves, _server) = open_socket_to_a_silent_peer().await;
        tokio::time::pause();
        let mut client = SonioxClient::new(test_config());
        while client.event_tx.try_send(SonioxEvent::Reconnected).is_ok() {}
        let runtime = tokio::runtime::Handle::current();

        let connect = tokio::time::timeout(
            Duration::from_secs(1),
            client.connect_over(&runtime, async { Ok(halves) }),
        )
        .await;

        assert_eq!(
            client.is_connected(),
            client.session_handle.is_some(),
            "a client that says it is connected has a session"
        );
        assert!(
            connect
                .expect("connect does not wait for the consumer")
                .is_ok()
        );
        assert!(client.is_connected());

        // The consumer reads again: after what it already had, `Connected`.
        let first = loop {
            match client.event_rx.try_recv() {
                Ok(SonioxEvent::Reconnected) => {}
                Ok(event) => break event,
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        };
        assert!(matches!(first, SonioxEvent::Connected));
    }
}
