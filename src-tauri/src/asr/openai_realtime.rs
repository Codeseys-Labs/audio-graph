//! OpenAI Realtime transcription (STT) WebSocket client.
//!
//! Connects to the OpenAI Realtime API via WebSocket and streams audio for
//! low-latency speech-to-text using the `gpt-realtime-whisper` transcription
//! session type (ADR-0002 Wave A — the transcription leg only; voice
//! speech-to-speech is a separate provider, B18).
//!
//! # Protocol overview (GA — no `OpenAI-Beta` header)
//!
//! 1. Open WSS connection to
//!    `wss://api.openai.com/v1/realtime?model=<model>` with an
//!    `Authorization: Bearer {api_key}` header on the upgrade request.
//! 2. Immediately send a `session.update` configuring a transcription session
//!    with an `audio.input.format` **object** `{"type":"audio/pcm","rate":24000}`
//!    plus `transcription.model` (+ optional `language`). Wait for the server
//!    `session.updated` before streaming.
//! 3. Stream audio as `input_audio_buffer.append` text frames whose `audio`
//!    field is base64 of PCM16 LE, 24 kHz mono.
//! 4. End an utterance with `input_audio_buffer.commit` (manual commit —
//!    `gpt-realtime-whisper` does not support server VAD / `turn_detection`).
//! 5. Read transcript events keyed by `item_id`:
//!    `conversation.item.input_audio_transcription.delta` (accumulate),
//!    `.completed` (replace with the final transcript), `.failed`, and a
//!    top-level `error` frame.
//!
//! # Threading model
//!
//! Identical to the Deepgram / AssemblyAI clients: `connect` and `close` are
//! `async`, and the session task that drives the WebSocket runs on the
//! runtime whose handle `connect` is given (#717; the client builds none).
//! `send_audio`, `commit` and `event_rx` are synchronous and never block:
//! audio is forwarded from the caller's thread to the session task via an
//! unbounded `tokio::sync::mpsc` channel, and events flow back through a
//! `crossbeam_channel` that the speech processor consumes.
//!
//! # Reconnect policy
//!
//! Realtime sessions are capped at 60 minutes and have **no resume**: on a
//! drop we open a fresh socket, re-send `session.update`, and treat all
//! `item_id`s as a new namespace (the parser's accumulator is reset). Reconnect
//! uses the same 1s/2s/5s/10s exponential backoff ladder as the other
//! streaming clients (`backoff_for_attempt`).

use super::{
    AsrReconnectReason, AsrSessionStop, AsrStopReason, BuiltInCredentialSetId,
    SESSION_SETUP_TIMEOUT, is_terminal_reconnect_error, required_api_key, websocket_close,
    websocket_diagnostic, websocket_error, websocket_upgrade_error, websocket_write_error,
};
use crate::error::AppError;
use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};

#[cfg(test)]
use super::reconnect::backoff_for_attempt;
use super::reconnect::{ReconnectStep, next_reconnect_step};
use super::transport::{AsrTransportPayloadKind, AsrWsWriteGuard};
use base64::Engine as _;
#[cfg(test)]
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
#[cfg(test)]
use std::{future::Future, pin::Pin};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Default OpenAI Realtime transcription model (native streaming whisper).
pub const DEFAULT_MODEL: &str = "gpt-realtime-whisper";
/// The only sample rate the GA realtime audio input accepts: 24 kHz mono.
pub const REALTIME_SAMPLE_RATE: u32 = 24_000;
const OPENAI_REALTIME_ASR_PROVIDER: &str = "asr.openai_realtime_transcription";
/// Idle keepalive cadence (M2 / audio-graph-63be). The OpenAI Realtime GA
/// protocol documents no application-level idle no-op frame (an unexpected
/// client event would surface as an `error`), so we send a WebSocket `Ping`
/// control frame during quiet periods to keep the server from tearing down an
/// idle transcription session. The mixer normally keeps `last_outbound` warm
/// with a continuous silence-padded stream, so this only fires when the audio
/// cadence actually stalls.
const KEEPALIVE_INTERVAL_SECS: u64 = 8;
const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Events emitted by the OpenAI Realtime transcription client to downstream
/// consumers. Mirrors [`crate::asr::deepgram::DeepgramEvent`] in shape so the
/// speech processor can drive it with the same control flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum OpenAiRealtimeEvent {
    /// A transcript result correlated to a provider `item_id`.
    ///
    /// `is_final` is `false` for accumulated `delta` events (interim display)
    /// and `true` for the `completed` event carrying the full transcript.
    #[serde(rename = "transcript")]
    Transcript {
        text: String,
        item_id: String,
        is_final: bool,
    },
    /// A non-fatal error occurred (top-level `error` frame, a transcription
    /// `failed` event, or a local parse failure). The socket stays open.
    #[serde(rename = "error")]
    Error { message: RuntimeDiagnostic },
    /// A diagnostic that leaves streaming or reconnecting active.
    #[serde(rename = "advisory")]
    Advisory { message: RuntimeDiagnostic },
    /// The connection has been established and the transcription session has
    /// been configured (`session.updated` received).
    #[serde(rename = "connected")]
    Connected,
    /// The WebSocket connection was closed.
    #[serde(rename = "disconnected")]
    Disconnected,
    /// The client detected a disconnect and is attempting to reconnect.
    ///
    /// `attempt` is 1-based: attempt 1 is the first retry after the initial
    /// loss.
    #[serde(rename = "reconnecting")]
    Reconnecting {
        attempt: u32,
        // The speech worker maps this scheduling value to an IPC delay bucket.
        #[serde(skip_serializing, default)]
        backoff_secs: u64,
        reason: AsrReconnectReason,
    },
    /// The client successfully re-established the WebSocket after a disconnect
    /// (and re-sent `session.update`).
    #[serde(rename = "reconnected")]
    Reconnected,
}

/// Configuration for an OpenAI Realtime transcription session.
#[derive(Clone)]
pub struct OpenAiRealtimeConfig {
    /// OpenAI API key (Bearer token). Hydrated at runtime from
    /// `credentials.yaml` (`openai_api_key`) — never persisted in settings.
    pub api_key: String,
    /// Transcription model id. Defaults to [`DEFAULT_MODEL`].
    pub model: String,
    /// Optional BCP-47 language hint (e.g. `"en"`). `None` lets the model
    /// auto-detect.
    pub language: Option<String>,
    /// Sample rate advertised to the provider. GA only supports 24 kHz; the
    /// client resamples the pipeline's 16 kHz audio up to this rate before
    /// sending.
    pub sample_rate: u32,
    /// Runtime privacy guard for session audio egress.
    pub content_egress_policy: crate::asr::ProviderContentEgressPolicy,
}

impl std::fmt::Debug for OpenAiRealtimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiRealtimeConfig")
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            .field("model", &self.model)
            .field("language", &self.language)
            .field("sample_rate", &self.sample_rate)
            .field("content_egress_policy", &self.content_egress_policy)
            .finish()
    }
}

impl Default for OpenAiRealtimeConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: DEFAULT_MODEL.to_string(),
            language: None,
            sample_rate: REALTIME_SAMPLE_RATE,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal message passed from sync send_audio()/commit() -> async writer task
// ---------------------------------------------------------------------------

/// Steady-state cap on the audio-chunk backlog (see `pending_chunks` on
/// [`OpenAiRealtimeClient`]). ~6.4s worth of 32ms chunks — mirrors the Deepgram
/// / AssemblyAI clients. Overflow is **fail-fast** (flip `stop_signal`,
/// end the session) — the shared ASR overflow policy documented on
/// `asr::deepgram::AUDIO_BUFFER_MAX_CHUNKS` (deliberately the opposite of
/// Gemini's lossy-drop; review m2). While a reconnect is climbing the ladder
/// `send_audio` uses the wider `RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` (Codex P2).
const AUDIO_BUFFER_MAX_CHUNKS: usize = 200;
/// Reconnect-scoped audio-backlog cap, derived from the reconnect ladder budget
/// so a long capture survives a multi-minute partition instead of fail-fasting
/// ~6s in. See `asr::deepgram::RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` (Codex P2 /
/// review m1).
const RECONNECT_AUDIO_BUFFER_MAX_CHUNKS: usize =
    crate::reconnect::reconnect_backlog_cap_chunks_with_setup(
        crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS,
        SESSION_SETUP_TIMEOUT.saturating_add(SOCKET_CLOSE_TIMEOUT),
    );

#[derive(Debug)]
enum AudioCmd {
    /// Base64-encoded PCM16 24 kHz chunk ready to send as
    /// `input_audio_buffer.append`.
    Chunk(String),
    /// Commit the buffered audio as an utterance (`input_audio_buffer.commit`).
    Commit,
    /// Signal end of audio stream and close.
    Stop,
}

// ---------------------------------------------------------------------------
// Type aliases for the split WebSocket halves
// ---------------------------------------------------------------------------

type WsWriter = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

type WsReader = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// An OpenAI Realtime transcription (STT) client.
///
/// `connect` and `close` are `async`; `connect` takes the handle of the
/// runtime the session task runs on. `send_audio`, `commit` and `event_rx`
/// are synchronous and never block, so the speech processor's `std::thread`
/// workers call them directly.
pub struct OpenAiRealtimeClient {
    config: OpenAiRealtimeConfig,
    /// crossbeam event channel — writer side (background reader task pushes here).
    event_tx: crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    /// crossbeam event channel — reader side (speech processor consumes this).
    event_rx: crossbeam_channel::Receiver<OpenAiRealtimeEvent>,
    /// Whether the WebSocket is connected **and the transcription session has
    /// been confirmed** by the server (`session.updated`). Set to `true` only
    /// when the readiness frame is parsed — never merely on socket open — so it
    /// matches the contract of [`OpenAiRealtimeEvent::Connected`].
    connected: Arc<AtomicBool>,
    /// Set to `true` when the user has explicitly called `close()`.
    ///
    /// Used by the session task to distinguish a user-initiated teardown (do
    /// not auto-reconnect) from a network error or server close (auto-reconnect
    /// with exponential backoff).
    stop_signal: Arc<AsrSessionStop>,
    /// One-shot guard ensuring `Disconnected` is emitted **at most once** per
    /// teardown. `close()`/`Drop` and the session task can both observe the
    /// same shutdown; routing every `Disconnected` emission through this guard
    /// (via [`emit_disconnected_once`]) collapses the duplicate so downstream
    /// state machines see a single teardown event.
    disconnected_emitted: Arc<AtomicBool>,
    /// Sender for audio commands -> async writer task.
    audio_tx: Option<tokio_mpsc::UnboundedSender<AudioCmd>>,
    /// Approximate count of audio chunks buffered in `audio_tx` awaiting
    /// transmission. See [`AUDIO_BUFFER_MAX_CHUNKS`] for the rationale; mirrors
    /// the Deepgram client's `pending_chunks` backlog cap.
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    /// Latch for the reconnect-scoped backlog cap; see
    /// `reconnect::active_audio_backlog_cap` (Codex P2).
    reconnect_backlog_active: std::sync::atomic::AtomicBool,
    /// Handle to the session task (for join on shutdown).
    _session_handle: Option<tokio::task::JoinHandle<()>>,
    /// The session's outbox as this client sees it: what is still waiting
    /// for the consumer, and what was dropped.
    delivery: Option<crate::session_events::OutboxState<OpenAiRealtimeEvent>>,
}

impl OpenAiRealtimeClient {
    /// Create a new (disconnected) OpenAI Realtime transcription client.
    pub fn new(config: OpenAiRealtimeConfig) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::bounded(256);
        Self {
            config,
            event_tx,
            event_rx,
            connected: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::new(AsrSessionStop::default()),
            disconnected_emitted: Arc::new(AtomicBool::new(false)),
            audio_tx: None,
            pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reconnect_backlog_active: std::sync::atomic::AtomicBool::new(false),
            _session_handle: None,
            delivery: None,
        }
    }

    // ------------------------------------------------------------------
    // Connect
    // ------------------------------------------------------------------

    /// Connect to the OpenAI Realtime transcription API.
    ///
    /// Resolves once the WebSocket is open and the transcription session has
    /// been configured (`session.update` sent), having spawned the session
    /// task on `runtime`. The session task handles audio writing, server
    /// message reading, and automatic reconnect with exponential backoff
    /// (re-sending `session.update` on each reconnect).
    pub async fn connect(&mut self, runtime: &tokio::runtime::Handle) -> Result<(), AppError> {
        required_api_key(&self.config.api_key, BuiltInCredentialSetId::Openai)?;

        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let connected = Arc::clone(&self.connected);
        let stop_signal = Arc::clone(&self.stop_signal);
        let disconnected_emitted = Arc::clone(&self.disconnected_emitted);
        // Reset on (re)connect so any prior teardown flag does not poison a
        // fresh session.
        stop_signal.reset();
        // A fresh session has not been confirmed yet — `connected` flips to
        // `true` only when the reader parses `session.updated`.
        connected.store(false, Ordering::SeqCst);
        // Re-arm the one-shot `Disconnected` guard for this session.
        disconnected_emitted.store(false, Ordering::SeqCst);
        self.pending_chunks
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // Disarm the reconnect-scoped backlog latch for the fresh session.
        self.reconnect_backlog_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pending_chunks = Arc::clone(&self.pending_chunks);

        // Await the initial connect + session.update here so the caller sees
        // auth / network errors immediately rather than through the reconnect
        // loop. NOTE: we deliberately do **not** emit `Connected` here — the
        // socket is merely open and the `session.update` has been sent but
        // not yet acknowledged. The session task emits `Connected` once the
        // server confirms with `session.updated`, matching the event's
        // documented contract.
        let (writer, reader) = open_ws(&config).await?;

        log::info!("OpenAI Realtime: WebSocket open; awaiting session.updated");

        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel::<AudioCmd>();

        let (session_handle, delivery) = super::spawn_session(
            runtime,
            event_tx,
            Arc::clone(&stop_signal),
            "OpenAiRealtimeClient",
            disconnected_dropped(&disconnected_emitted),
            move |event_tx| {
                session_task(OpenAiRealtimeSessionCtx {
                    writer,
                    reader,
                    audio_rx,
                    config,
                    event_tx,
                    connected,
                    stop_signal,
                    disconnected_emitted,
                    pending_chunks,
                    #[cfg(test)]
                    reconnect_opener: None,
                    #[cfg(test)]
                    run_io_entries: None,
                })
            },
        );

        self.audio_tx = Some(audio_tx);
        self._session_handle = Some(session_handle);
        self.delivery = Some(delivery);

        Ok(())
    }

    // ------------------------------------------------------------------
    // Send audio
    // ------------------------------------------------------------------

    /// Send PCM audio data to OpenAI for transcription.
    ///
    /// The audio should be **f32 mono 16 kHz** (matching the pipeline output).
    /// The method resamples to the configured 24 kHz rate, converts to 16-bit
    /// LE PCM, base64-encodes, and queues an `input_audio_buffer.append`.
    /// Returns immediately (non-blocking).
    ///
    /// # Behaviour during auto-reconnect
    ///
    /// The stop signal is checked independently of the transient `connected`
    /// flag — so the caller can keep streaming audio during a reconnect cycle.
    /// Queued chunks flush as soon as the new socket is open.
    pub fn send_audio(&self, audio: &[f32]) -> Result<(), String> {
        match self.stop_signal.reason() {
            Some(AsrStopReason::UserRequested) => {
                return Err("OpenAI Realtime client has been disconnected".to_string());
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
            .check_audio(OPENAI_REALTIME_ASR_PROVIDER)
            .map_err(|_| websocket_diagnostic(Code::PolicyBlocked).to_string())?;

        let tx = self
            .audio_tx
            .as_ref()
            .ok_or_else(|| "Audio channel not initialized".to_string())?;

        // Bail when the backlog is past the active safety cap (steady-state, or
        // the wider reconnect-scoped cap while reconnecting) — mirrors the
        // Deepgram client; see its comment for rationale.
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

        // f32 16 kHz -> 24 kHz -> i16 LE PCM -> base64.
        let resampled = resample_linear(audio, PIPELINE_SAMPLE_RATE, self.config.sample_rate);
        let pcm_bytes = f32_to_i16_le_bytes(&resampled);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&pcm_bytes);

        self.pending_chunks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx.send(AudioCmd::Chunk(b64)).map_err(|_| {
            self.pending_chunks
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            "Audio channel closed".to_string()
        })
    }

    /// Commit the buffered audio as an utterance boundary
    /// (`input_audio_buffer.commit`).
    ///
    /// `gpt-realtime-whisper` has no server VAD, so the caller drives turns by
    /// calling this at the end of each utterance. Non-blocking.
    pub fn commit(&self) -> Result<(), String> {
        match self.stop_signal.reason() {
            Some(AsrStopReason::UserRequested) => {
                return Err("OpenAI Realtime client has been disconnected".to_string());
            }
            Some(AsrStopReason::BacklogTimeout) => {
                return Err(websocket_diagnostic(Code::Timeout).to_string());
            }
            None => {}
        }
        let tx = self
            .audio_tx
            .as_ref()
            .ok_or_else(|| "Audio channel not initialized".to_string())?;
        tx.send(AudioCmd::Commit)
            .map_err(|_| "Audio channel closed".to_string())
    }

    // ------------------------------------------------------------------
    // Event receiver
    // ------------------------------------------------------------------

    /// Get a clone of the event receiver channel.
    ///
    /// The speech processor uses this to read `OpenAiRealtimeEvent`s.
    pub fn event_rx(&self) -> crossbeam_channel::Receiver<OpenAiRealtimeEvent> {
        self.event_rx.clone()
    }

    // ------------------------------------------------------------------
    // Status
    // ------------------------------------------------------------------

    /// Check if the client is currently connected.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    // ------------------------------------------------------------------
    // Disconnect
    // ------------------------------------------------------------------

    /// Disconnect from OpenAI and clean up resources.
    ///
    /// Commits the trailing audio, sends a close frame and waits for the
    /// session task to end.
    ///
    /// Takes at most [`crate::shared_runtime::SESSION_CLOSE_TIMEOUT`] (3 s)
    /// in all, against one deadline fixed when it starts. Until 100 ms
    /// before it the session task may finish its stop sequence and hand over
    /// what it has sent; a task that has not ended by then is cancelled and
    /// what it still held is dropped. A `Disconnected` that nobody delivered
    /// is then sent from here, in what is left before the same deadline. The
    /// return value says how it went: `Finished` only if the task ended by
    /// itself and everything, `Disconnected` included, is with the consumer.
    /// The client owns the task until this returns, so a `close` that is
    /// itself cancelled part-way can be called again.
    pub async fn close(&mut self) -> crate::shared_runtime::TaskEnd {
        const LABEL: &str = "OpenAiRealtimeClient";
        log::info!("{LABEL}: disconnecting");
        let deadline =
            crate::shared_runtime::close_deadline(crate::shared_runtime::SESSION_CLOSE_TIMEOUT);
        self.request_stop();
        let end = super::close_session(
            &mut self._session_handle,
            self.delivery.as_ref(),
            deadline,
            LABEL,
        )
        .await;

        // `request_stop` reports `Disconnected` only if it can do so in
        // order and the consumer has room, and the session task reports it
        // when it ends. The task is gone now, so the mark says whether the
        // consumer has it. If not, it is sent here and the mark is set only
        // once it is in the queue.
        if super::deliver_terminal_once(
            &self.event_tx,
            OpenAiRealtimeEvent::Disconnected,
            &self.disconnected_emitted,
            deadline,
        )
        .await
        {
            end
        } else {
            super::terminal_undelivered(end, LABEL)
        }
    }

    /// Ask the session task to stop, without waiting for it. Setting
    /// `stop_signal` prevents the session task from attempting to
    /// auto-reconnect.
    fn request_stop(&self) {
        self.stop_signal.request(AsrStopReason::UserRequested);
        self.connected.store(false, Ordering::SeqCst);

        if let Some(ref tx) = self.audio_tx {
            let _ = tx.send(AudioCmd::Stop);
        }

        // Emit `Disconnected` through the one-shot guard so the session task —
        // which will independently observe this teardown via the `Stop` command
        // / `stop_signal` flag — does not emit a second one. Never waits for
        // room: this runs in `close`, on a runtime thread. With no room, or
        // while events the session sent earlier are still on their way to
        // the consumer, the guard is left open: the session task or `close`
        // reports it after them, so it cannot overtake them.
        if !self
            .delivery
            .as_ref()
            .is_some_and(crate::session_events::OutboxState::has_waiting)
        {
            try_emit_disconnected_once(&self.event_tx, &self.disconnected_emitted);
        }
    }
}

impl Drop for OpenAiRealtimeClient {
    fn drop(&mut self) {
        // Mark teardown as user-initiated so the session task exits cleanly
        // instead of trying to reconnect.
        self.stop_signal.request(AsrStopReason::UserRequested);
        self.connected.store(false, Ordering::SeqCst);

        if let Some(ref tx) = self.audio_tx {
            let _ = tx.send(AudioCmd::Stop);
        }
        self.audio_tx = None;

        // Cancel what is left of the session task. Never blocks, so the
        // client can be dropped on a runtime thread.
        if let Some(session) = self._session_handle.take() {
            session.abort();
            crate::worker_group::retiring_providers().retain_task(session);
        }

        log::info!("OpenAiRealtimeClient: dropped");
    }
}

// ===========================================================================
// Free functions — async building blocks
// ===========================================================================

/// Classifies *why* the session dropped so downstream logs / events can be
/// precise without the caller re-parsing error strings. See the matching
/// comment on Deepgram's `DisconnectKind` — the inner String is consumed
/// through `Debug` formatting, which the dead-code lint doesn't track.
#[derive(Debug)]
#[allow(dead_code)]
enum DisconnectKind {
    ServerClose(RuntimeDiagnostic),
    NetworkError(RuntimeDiagnostic),
    ProtocolError(RuntimeDiagnostic),
    PolicyBlocked(RuntimeDiagnostic),
    TerminalError(RuntimeDiagnostic),
    SessionExpired,
    SetupTimeout,
    UserRequested,
    WriterEnded,
}

// Each socket sends exactly one update. OpenAI echoes its ID in errors
// attributed to that update, which lets us identify a rejected configuration.
const SESSION_UPDATE_EVENT_ID: &str = "transcription-session-update";

/// Build the `session.update` client event that configures a transcription
/// session per the GA wire protocol (research §4.1).
///
/// The audio format is the **object** form `{"type":"audio/pcm","rate":24000}`
/// — sending the legacy string form yields
/// `expected an object, but got a string`. `turn_detection` is intentionally
/// omitted (`gpt-realtime-whisper` does not support server VAD; the caller
/// drives turns with manual `input_audio_buffer.commit`).
fn session_update_payload(config: &OpenAiRealtimeConfig) -> Value {
    let mut transcription = json!({ "model": config.model });
    if let Some(lang) = config
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        transcription["language"] = json!(lang);
    }

    json!({
        "type": "session.update",
        "event_id": SESSION_UPDATE_EVENT_ID,
        "session": {
            "type": "transcription",
            "audio": {
                "input": {
                    "format": { "type": "audio/pcm", "rate": config.sample_rate },
                    "transcription": transcription
                }
            }
        }
    })
}

/// The realtime transcription WebSocket URL.
///
/// The URL uses `?intent=transcription` to select a transcription session.
/// The model is NOT included as a query param — OpenAI's native
/// `/v1/realtime` endpoint interprets `?model=` as selecting a
/// speech-to-speech CONVERSATION session and then rejects the subsequent
/// transcription `session.update` with `invalid_model` (close code 4000).
/// The model is instead conveyed via `session.update →
/// session.audio.input.transcription.model`. See LiveKit agents-js PR
/// #1767 for the identical bug and OpenAI's realtime-transcription guide.
fn realtime_url() -> String {
    "wss://api.openai.com/v1/realtime?intent=transcription".to_string()
}

/// Open a fresh OpenAI Realtime WebSocket and send the initial
/// `session.update`.
///
/// Used both for the initial connect and for each reconnect attempt. Realtime
/// sessions cannot resume, so the transcription config must be re-sent on every
/// (re)connect — hence `session.update` lives here rather than only at connect
/// time. We do **not** wait synchronously for `session.updated`; the server
/// buffers `input_audio_buffer.append` frames sent right after, and the reader
/// loop surfaces `session.updated`/`error` as they arrive.
async fn open_ws(config: &OpenAiRealtimeConfig) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    let url = realtime_url();
    open_ws_url(config, &url).await
}

async fn open_ws_url(
    config: &OpenAiRealtimeConfig,
    url_str: &str,
) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    let api_key = required_api_key(&config.api_key, BuiltInCredentialSetId::Openai)?;
    // `IntoClientRequest` fills in the mandatory WebSocket upgrade headers; we
    // only layer `Authorization` on top. NO `OpenAI-Beta` header (GA only).
    let mut request = url_str
        .into_client_request()
        .map_err(|_| websocket_diagnostic(Code::RequestRejected))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {api_key}")
            .parse()
            .map_err(|_| websocket_diagnostic(Code::RequestRejected))?,
    );

    // Bounded connect so a stalled TLS/HTTP-upgrade handshake surfaces as an
    // ordinary connect error instead of hanging the reconnect ladder forever.
    let (ws_stream, _response) = crate::ws_request::connect_async_bounded(request)
        .await
        .map_err(|error| websocket_upgrade_error(&error, true))?;

    let (mut writer, reader) = ws_stream.split();

    // Configure the transcription session immediately after connect.
    let update = session_update_payload(config).to_string();
    AsrWsWriteGuard::new(OPENAI_REALTIME_ASR_PROVIDER, config.content_egress_policy)
        .send_text(&mut writer, AsrTransportPayloadKind::SessionJson, update)
        .await
        .map_err(|error| websocket_write_error(&error))?;

    Ok((writer, reader))
}

#[cfg(test)]
type ReconnectOpenFuture =
    Pin<Box<dyn Future<Output = Result<(WsWriter, WsReader), RuntimeDiagnostic>> + Send>>;

#[cfg(test)]
type ReconnectOpener = Arc<dyn Fn(OpenAiRealtimeConfig) -> ReconnectOpenFuture + Send + Sync>;

#[cfg(test)]
async fn open_reconnect_ws(
    config: &OpenAiRealtimeConfig,
    opener: Option<&ReconnectOpener>,
) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    if let Some(opener) = opener {
        opener(config.clone()).await
    } else {
        open_ws(config).await
    }
}

/// Bundles everything `session_task` owns for a single OpenAI Realtime session.
/// Collapses a long function signature to one — mirrors Deepgram's
/// `DeepgramSessionCtx`.
struct OpenAiRealtimeSessionCtx {
    writer: WsWriter,
    reader: WsReader,
    audio_rx: tokio_mpsc::UnboundedReceiver<AudioCmd>,
    config: OpenAiRealtimeConfig,
    event_tx: crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    connected: Arc<AtomicBool>,
    stop_signal: Arc<AsrSessionStop>,
    /// One-shot guard shared with the client; see [`emit_disconnected_once`].
    disconnected_emitted: Arc<AtomicBool>,
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    reconnect_opener: Option<ReconnectOpener>,
    #[cfg(test)]
    run_io_entries: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// Emit [`OpenAiRealtimeEvent::Disconnected`] exactly once across all the
/// places that can observe a single teardown (`close()`/`Drop` and the
/// session task's exit/reconnect paths). Returns `true` if this call was the
/// one that actually emitted, `false` if a previous call already did.
fn emit_disconnected_once(
    event_tx: &crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    disconnected_emitted: &Arc<AtomicBool>,
) -> bool {
    // `swap` makes the check-and-set atomic so concurrent observers race to a
    // single winner.
    if disconnected_emitted.swap(true, Ordering::SeqCst) {
        return false;
    }
    let _ = event_tx.send(OpenAiRealtimeEvent::Disconnected);
    true
}

/// What the session's outbox does with an event it drops undelivered: a
/// dropped `Disconnected` takes the one-shot mark back, so `close` sends it.
fn disconnected_dropped(
    disconnected_emitted: &Arc<AtomicBool>,
) -> impl FnMut(&OpenAiRealtimeEvent) + Send + 'static {
    let disconnected_emitted = Arc::clone(disconnected_emitted);
    move |event| {
        if matches!(event, OpenAiRealtimeEvent::Disconnected) {
            disconnected_emitted.store(false, Ordering::SeqCst);
        }
    }
}

/// [`emit_disconnected_once`] for a caller that must not wait: it emits only
/// if the consumer has room, and leaves the guard open otherwise so a later
/// observer of the same teardown still reports it.
fn try_emit_disconnected_once(
    event_tx: &crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    disconnected_emitted: &Arc<AtomicBool>,
) -> bool {
    if disconnected_emitted.swap(true, Ordering::SeqCst) {
        return false;
    }
    match event_tx.try_send(OpenAiRealtimeEvent::Disconnected) {
        Ok(()) => true,
        Err(crossbeam_channel::TrySendError::Full(_)) => {
            disconnected_emitted.store(false, Ordering::SeqCst);
            false
        }
        Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
    }
}

/// Background task owning a single OpenAI Realtime WebSocket session, including
/// reconnect logic. Mirrors the Deepgram `session_task` structure — see the
/// comments there for the full design rationale. The one OpenAI-specific
/// detail is that `open_ws` re-sends `session.update` on each reconnect (no
/// resume), and the per-session transcript accumulator (in `run_io`) starts
/// fresh because `item_id`s are a new namespace after a reconnect.
async fn session_task(ctx: OpenAiRealtimeSessionCtx) {
    session_task_with_timing(
        ctx,
        Duration::from_secs,
        SESSION_SETUP_TIMEOUT,
        tokio::time::Instant::now,
    )
    .await;
}

async fn session_task_with_timing(
    ctx: OpenAiRealtimeSessionCtx,
    backoff_duration: impl Fn(u64) -> Duration,
    setup_timeout: Duration,
    now: impl Fn() -> tokio::time::Instant,
) {
    let mut socket = Some((ctx.writer, ctx.reader));
    let mut audio_rx = ctx.audio_rx;
    let config = ctx.config;
    let event_tx = ctx.event_tx;
    let connected = ctx.connected;
    let stop_signal = ctx.stop_signal;
    let disconnected_emitted = ctx.disconnected_emitted;
    let pending_chunks = ctx.pending_chunks;
    #[cfg(test)]
    let reconnect_opener = ctx.reconnect_opener;
    #[cfg(test)]
    let run_io_entries = ctx.run_io_entries;
    let mut reconnect_attempts: u32 = 0;
    let mut last_open_error = None;
    // The readiness event `run_io` should emit when the server confirms the
    // session (`session.updated`): `Connected` for the first session, then
    // `Reconnected` after each successful reconnect.
    let mut ready_event = OpenAiRealtimeEvent::Connected;
    let mut answers_pings = false;
    // Keep commands returned by ordinary send errors for replay. A timeout or
    // cancellation has ambiguous delivery and retires the in-flight command.
    let mut pending_cmd: Option<AudioCmd> = None;
    let write_guard =
        AsrWsWriteGuard::new(OPENAI_REALTIME_ASR_PROVIDER, config.content_egress_policy);

    while let Some((mut writer, mut reader)) = socket.take() {
        #[cfg(test)]
        if let Some(entries) = &run_io_entries {
            entries.fetch_add(1, Ordering::SeqCst);
        }

        let mut ready_at = None;
        let disconnect = run_io(
            RunIoCtx {
                writer: &mut writer,
                reader: &mut reader,
                audio_rx: &mut audio_rx,
                event_tx: &event_tx,
                connected: &connected,
                stop_signal: &stop_signal,
                pending_chunks: &pending_chunks,
                write_guard: &write_guard,
                ready_event: &ready_event,
                disconnected_emitted: &disconnected_emitted,
                pending_cmd: &mut pending_cmd,
                keepalive_interval: Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
                ready_at: &mut ready_at,
                answers_pings: &mut answers_pings,
                setup_timeout,
            },
            &now,
        )
        .await;
        // An abandoned frame must never be flushed on the next connection.
        drop((writer, reader));

        // A confirmed session only earns a fresh budget after it stays up
        // long enough. An immediate close or expiry still counts as a flap.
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
                log::info!("OpenAI Realtime session: ending ({disconnect:?})");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                break;
            }
            DisconnectKind::PolicyBlocked(message) => {
                log::warn!("OpenAI Realtime session: content egress blocked: {message}");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                emit_error(&event_tx, message);
                break;
            }
            DisconnectKind::TerminalError(message) => {
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                emit_error(&event_tx, message);
                break;
            }
            _ => {
                if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                    emit_disconnected_once(&event_tx, &disconnected_emitted);
                    break;
                }

                log::warn!("OpenAI Realtime session: disconnected — {disconnect:?}");
                emit_disconnected_once(&event_tx, &disconnected_emitted);

                if let Err(message) =
                    required_api_key(&config.api_key, BuiltInCredentialSetId::Openai)
                {
                    emit_error(&event_tx, message);
                    break;
                }

                let initial_reason = match &disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic) => {
                        AsrReconnectReason::from_diagnostic(diagnostic)
                    }
                    DisconnectKind::SessionExpired => AsrReconnectReason::SessionRollover,
                    _ => AsrReconnectReason::ConnectionLost,
                };
                let reconnected = loop {
                    match stop_signal.reason() {
                        Some(AsrStopReason::UserRequested) => break false,
                        Some(AsrStopReason::BacklogTimeout) => {
                            emit_error(&event_tx, websocket_diagnostic(Code::Timeout));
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
                                "OpenAI Realtime session: reconnect budget exhausted after {attempted} attempts"
                            );
                            let message = last_open_error
                                .take()
                                .unwrap_or_else(|| websocket_diagnostic(Code::ProviderUnavailable));
                            emit_error(&event_tx, message);
                            break false;
                        }
                    };

                    log::info!("OpenAI Realtime session: reconnecting (attempt {attempt})");
                    let _ = event_tx.send(OpenAiRealtimeEvent::Reconnecting {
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

                    // Reconnect: `open_ws` re-sends `session.update` (no resume).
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
                            last_open_error = None;
                            // Do NOT flip `connected` / emit `Reconnected` here: the
                            // socket is open but the session is not yet confirmed.
                            // `run_io` emits `ready_event` on `session.updated`.
                            ready_event = OpenAiRealtimeEvent::Reconnected;
                            log::info!(
                                "OpenAI Realtime session: socket reopened on attempt {attempt}; awaiting session.updated"
                            );
                            break true;
                        }
                        Err(diag) => {
                            log::warn!("OpenAI Realtime session: {diag}");
                            if is_terminal_reconnect_error(&diag) {
                                emit_error(&event_tx, diag);
                                break false;
                            }
                            last_open_error = Some(diag.clone());
                            emit_advisory(&event_tx, diag);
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
    log::info!("OpenAI Realtime: session task exited");
}

/// Everything a single [`run_io`] invocation borrows from its owning
/// [`session_task`]. Bundled into one struct to keep the signature readable and
/// to thread the cross-`run_io` state (readiness event, in-flight command).
struct RunIoCtx<'a> {
    writer: &'a mut WsWriter,
    reader: &'a mut WsReader,
    audio_rx: &'a mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &'a crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    /// Flipped to `true` when this socket's `session.updated` is parsed.
    connected: &'a Arc<AtomicBool>,
    stop_signal: &'a AsrSessionStop,
    pending_chunks: &'a Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &'a AsrWsWriteGuard<'a>,
    /// The event to emit once the server confirms the session (`Connected` on
    /// the first socket, `Reconnected` after a reconnect).
    ready_event: &'a OpenAiRealtimeEvent,
    /// Re-armed when readiness is confirmed so a later terminal stop after a
    /// successful reconnect can emit a fresh `Disconnected` event.
    disconnected_emitted: &'a Arc<AtomicBool>,
    /// A command popped from `audio_rx` on a *previous* socket whose write
    /// failed. It is replayed first on this socket so reconnects never drop an
    /// audio chunk or utterance commit. Holds the surviving command back out
    /// again if this socket's replay also fails.
    pending_cmd: &'a mut Option<AudioCmd>,
    /// Idle keepalive cadence for the WS `Ping` control frame (M2 /
    /// audio-graph-63be). Injectable so tests can drive the timing without a
    /// real 8s wait.
    keepalive_interval: Duration,
    ready_at: &'a mut Option<tokio::time::Instant>,
    answers_pings: &'a mut bool,
    setup_timeout: Duration,
}

enum AudioWriteError {
    PolicyBlocked(RuntimeDiagnostic),
    Unsent(AudioCmd, RuntimeDiagnostic),
    Abandoned(RuntimeDiagnostic),
}

/// Serialize and write a single [`AudioCmd`] to the socket.
///
/// On success a `Chunk` decrements the `pending_chunks` backlog counter (the
/// chunk is no longer awaiting transmission). On a returned transport error the command is
/// returned to the caller as `Err(cmd)` so it can be preserved and replayed on
/// the reconnected socket — the `pending_chunks` decrement is intentionally
/// *not* applied so the held chunk still counts against the backlog cap.
/// A timed-out or interrupted send has uncertain delivery. Retire that command
/// exactly once and keep subsequent queued commands for the next session.
///
/// `Stop` / `None` are terminal and handled by the caller, never passed here.
async fn write_audio_cmd(
    writer: &mut WsWriter,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &AsrWsWriteGuard<'_>,
    cmd: AudioCmd,
) -> Result<(), AudioWriteError> {
    let (payload, payload_kind, is_chunk) = match &cmd {
        AudioCmd::Chunk(b64) => (
            json!({ "type": "input_audio_buffer.append", "audio": b64 }),
            AsrTransportPayloadKind::Audio,
            true,
        ),
        AudioCmd::Commit => (
            json!({ "type": "input_audio_buffer.commit" }),
            AsrTransportPayloadKind::Terminal,
            false,
        ),
        // Terminal commands are handled inline by `run_io`; never reach here.
        AudioCmd::Stop => return Ok(()),
    };

    match write_guard
        .send_text(writer, payload_kind, payload.to_string())
        .await
    {
        Ok(()) => {
            if is_chunk {
                pending_chunks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        }
        Err(e) => {
            let policy_blocked = e.is_policy_blocked();
            let message = websocket_write_error(&e);
            if is_chunk {
                log::error!("OpenAI Realtime: failed to send audio: {message}");
            } else {
                log::error!("OpenAI Realtime: failed to send commit: {message}");
            }
            if policy_blocked || matches!(e, super::transport::AsrTransportWriteError::Abandoned(_))
            {
                if is_chunk {
                    pending_chunks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
                if policy_blocked {
                    Err(AudioWriteError::PolicyBlocked(message))
                } else {
                    Err(AudioWriteError::Abandoned(message))
                }
            } else {
                // Preserve the unsent command for replay on the next socket.
                Err(AudioWriteError::Unsent(cmd, message))
            }
        }
    }
}

/// Pumps audio out and transcripts back for a single WebSocket instance.
///
/// Owns the per-session transcript accumulator (delta text keyed by `item_id`),
/// which is intentionally local: after a reconnect a fresh `run_io` starts with
/// an empty accumulator because realtime sessions don't resume and `item_id`s
/// are a new namespace.
///
/// Returns the classified [`DisconnectKind`] when the socket breaks or the
/// caller asks to stop.
async fn run_io(ctx: RunIoCtx<'_>, now: impl Fn() -> tokio::time::Instant) -> DisconnectKind {
    let RunIoCtx {
        writer,
        reader,
        audio_rx,
        event_tx,
        connected,
        stop_signal,
        pending_chunks,
        write_guard,
        ready_event,
        disconnected_emitted,
        pending_cmd,
        keepalive_interval,
        ready_at,
        answers_pings,
        setup_timeout,
    } = ctx;

    let mut accumulator: HashMap<String, String> = HashMap::new();
    // Tracks whether this socket's `session.updated` has been seen so the
    // readiness event (`Connected`/`Reconnected`) and the `connected` flag are
    // raised exactly once — and only after the server confirms the config.
    let setup_deadline = tokio::time::sleep(setup_timeout);
    tokio::pin!(setup_deadline);

    let mut keep_alive = tokio::time::interval(keepalive_interval);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let write_guard = write_guard.interruptible(stop_signal);
    let mut peer = super::transport::PeerLiveness::learn_control_pong(answers_pings);
    let mut last_outbound = tokio::time::Instant::now();

    loop {
        // Leave the audio queue alone during setup. A blocked write on an
        // unconfirmed socket must not prevent the setup deadline from firing.
        if ready_at.is_some()
            && let Some(cmd) = pending_cmd.take()
        {
            if let Err(error) = write_audio_cmd(writer, pending_chunks, &write_guard, cmd).await {
                return match error {
                    AudioWriteError::PolicyBlocked(message) => {
                        DisconnectKind::PolicyBlocked(message)
                    }
                    AudioWriteError::Abandoned(message) => DisconnectKind::NetworkError(message),
                    AudioWriteError::Unsent(unsent, message) => {
                        *pending_cmd = Some(unsent);
                        DisconnectKind::NetworkError(message)
                    }
                };
            }
            last_outbound = tokio::time::Instant::now();
        }

        tokio::select! {
            _ = &mut setup_deadline, if ready_at.is_none() => {
                let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, write_guard.close(writer)).await;
                if stop_signal.reason().is_some() || audio_rx.is_closed() {
                    return DisconnectKind::UserRequested;
                }
                emit_advisory(event_tx, websocket_diagnostic(Code::Timeout));
                return DisconnectKind::SetupTimeout;
            }

            _ = tokio::time::sleep(Duration::from_millis(100)), if ready_at.is_none() => {
                if stop_signal.reason().is_some() || audio_rx.is_closed() {
                    let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, write_guard.close(writer)).await;
                    return DisconnectKind::UserRequested;
                }
            }

            // Idle keepalive: a WS Ping control frame during quiet periods keeps
            // the OpenAI Realtime transcription session from idle-closing when
            // the audio cadence stalls (M2 / audio-graph-63be). Guarded by
            // `last_outbound` so it never fires while audio/commits are flowing.
            _ = keep_alive.tick(), if ready_at.is_some() => {
                if last_outbound.elapsed() >= keepalive_interval {
                    if let Err(e) = peer.send_tracked_ping(write_guard.send_ping(writer, super::transport::PROBE_PAYLOAD.to_vec())).await {
                        let message = websocket_write_error(&e);
                        log::error!("OpenAI Realtime: failed to send keepalive: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                    last_outbound = tokio::time::Instant::now();
                }
            }

            cmd = audio_rx.recv(), if ready_at.is_some() => {
                match cmd {
                    Some(cmd @ (AudioCmd::Chunk(_) | AudioCmd::Commit)) => {
                        if let Err(error) =
                            write_audio_cmd(writer, pending_chunks, &write_guard, cmd).await
                        {
                            return match error {
                                AudioWriteError::PolicyBlocked(message) => {
                                    DisconnectKind::PolicyBlocked(message)
                                }
                                AudioWriteError::Abandoned(message) => DisconnectKind::NetworkError(message),
                                AudioWriteError::Unsent(unsent, message) => {
                                    // Hold the unsent command so the reconnected socket
                                    // replays it instead of silently dropping audio or
                                    // the utterance commit.
                                    *pending_cmd = Some(unsent);
                                    DisconnectKind::NetworkError(message)
                                }
                            };
                        }
                        last_outbound = tokio::time::Instant::now();
                    }
                    Some(AudioCmd::Stop) => {
                        // Graceful user-initiated close: commit any buffered
                        // audio so the trailing utterance still transcribes,
                        // then close.
                        let commit = json!({ "type": "input_audio_buffer.commit" });
                        if let Err(e) = write_guard
                            .send_text(
                                writer,
                                AsrTransportPayloadKind::Terminal,
                                commit.to_string(),
                            )
                            .await
                        {
                            let message = websocket_write_error(&e);
                            log::debug!("OpenAI Realtime: terminal commit skipped: {message}");
                            if matches!(e, super::transport::AsrTransportWriteError::Abandoned(_)) {
                                return DisconnectKind::UserRequested;
                            }
                        }
                        let _ = write_guard.close(writer).await;
                        return DisconnectKind::UserRequested;
                    }
                    None => {
                        // Caller dropped the sender — end without reconnecting.
                        let _ = write_guard.close(writer).await;
                        return DisconnectKind::WriterEnded;
                    }
                }
            }

            incoming = peer.read_or_probe(reader.next(), ready_at.is_some()) => {
                let Some(result) = incoming else {
                    if let Err(message) = peer.probe(write_guard.send_ping(writer, super::transport::PROBE_PAYLOAD.to_vec())).await {
                        return DisconnectKind::NetworkError(message);
                    }
                    continue;
                };
                let Some(result) = result else {
                    return DisconnectKind::NetworkError(websocket_diagnostic(Code::NetworkUnreachable));
                };

                peer.received_ws(&result);
                match result {
                    Ok(Message::Text(text)) => {
                        match handle_server_message(&text, event_tx, &mut accumulator) {
                            ServerMessage::SessionUpdated if ready_at.is_none() => {
                                *ready_at = Some(now());
                                connected.store(true, Ordering::SeqCst);
                                disconnected_emitted.store(false, Ordering::SeqCst);
                                let _ = event_tx.send(ready_event.clone());
                            }
                            ServerMessage::TerminalError(message) => {
                                if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                                    log::warn!("OpenAI Realtime: terminal response during teardown {message}");
                                    return DisconnectKind::UserRequested;
                                }
                                return DisconnectKind::TerminalError(message);
                            }
                            ServerMessage::SessionExpired => {
                                let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, write_guard.close(writer)).await;
                                return DisconnectKind::SessionExpired;
                            }
                            _ => {}
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        let locally_closed = stop_signal.reason() == Some(AsrStopReason::UserRequested);
                        let diagnostic = if locally_closed {
                            websocket_diagnostic(Code::Cancelled)
                        } else {
                            websocket_close(frame.as_ref())
                        };
                        log::info!("OpenAI Realtime: server closed connection {diagnostic}");
                        if locally_closed {
                            return DisconnectKind::UserRequested;
                        }
                        return DisconnectKind::ServerClose(diagnostic);
                    }
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {
                        // Protocol-level frames; nothing to do.
                    }
                    Ok(Message::Binary(_)) => {
                        log::debug!("OpenAI Realtime: unexpected binary message");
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
                        log::error!("OpenAI Realtime: WebSocket read error: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                }
            }
        }
    }
}

/// Parse a single OpenAI Realtime server JSON message and emit appropriate
/// events.
///
/// Correlates transcription events by `item_id`:
/// - `...transcription.delta` accumulates `delta` text per `item_id` and emits
///   a non-final `Transcript` carrying the accumulated text so far.
/// - `...transcription.completed` replaces the accumulated text with the
///   provider's full `transcript`, emits a final `Transcript`, and clears the
///   accumulator entry.
/// - `...transcription.failed` and the top-level `error` frame emit `Error`.
///
/// `accumulator` holds in-progress delta text keyed by `item_id`. Cross-turn
/// `completed` ordering is not guaranteed, so each `item_id` is reconciled
/// independently.
///
/// The caller emits readiness and handles session-ending errors.
pub(super) fn handle_server_message(
    text: &str,
    tx: &crossbeam_channel::Sender<OpenAiRealtimeEvent>,
    accumulator: &mut HashMap<String, String>,
) -> ServerMessage {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            let message = websocket_diagnostic(Code::InvalidResponse);
            log::warn!("OpenAI Realtime: {message}");
            emit_advisory(tx, message);
            return ServerMessage::Continue;
        }
    };

    let msg_type = parsed.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match msg_type {
        "conversation.item.input_audio_transcription.delta" => {
            let item_id = parsed
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let delta = parsed.get("delta").and_then(|v| v.as_str()).unwrap_or("");
            if item_id.is_empty() || delta.is_empty() {
                return ServerMessage::Continue;
            }
            let acc = accumulator.entry(item_id.clone()).or_default();
            acc.push_str(delta);
            let _ = tx.send(OpenAiRealtimeEvent::Transcript {
                text: acc.clone(),
                item_id,
                is_final: false,
            });
            ServerMessage::Continue
        }
        "conversation.item.input_audio_transcription.completed" => {
            let item_id = parsed
                .get("item_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // Prefer the authoritative full transcript; fall back to whatever
            // we accumulated if the field is absent.
            let transcript = parsed
                .get("transcript")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| accumulator.get(&item_id).cloned())
                .unwrap_or_default();
            accumulator.remove(&item_id);
            if transcript.is_empty() {
                return ServerMessage::Continue;
            }
            let _ = tx.send(OpenAiRealtimeEvent::Transcript {
                text: transcript,
                item_id,
                is_final: true,
            });
            ServerMessage::Continue
        }
        "conversation.item.input_audio_transcription.failed" | "error" => {
            if msg_type != "error"
                && let Some(item_id) = parsed.get("item_id").and_then(Value::as_str)
            {
                accumulator.remove(item_id);
            }
            let error = parsed.get("error");
            let message = openai_realtime_error_diagnostic(error);
            if is_terminal_reconnect_error(&message) {
                return ServerMessage::TerminalError(message);
            }
            emit_advisory(tx, message);
            if msg_type == "error"
                && error
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    == Some("session_expired")
            {
                ServerMessage::SessionExpired
            } else {
                ServerMessage::Continue
            }
        }
        "session.updated" => {
            log::debug!("OpenAI Realtime: session configured");
            ServerMessage::SessionUpdated
        }
        "session.created" => ServerMessage::Continue,
        _ => {
            // Many informational events (speech_started/stopped, item.added,
            // rate_limits.updated, etc.) are expected and not actionable on the
            // STT-only path.
            log::debug!("OpenAI Realtime: unhandled message type");
            ServerMessage::Continue
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ServerMessage {
    Continue,
    SessionUpdated,
    TerminalError(RuntimeDiagnostic),
    SessionExpired,
}

fn emit_advisory(tx: &crossbeam_channel::Sender<OpenAiRealtimeEvent>, message: RuntimeDiagnostic) {
    let _ = tx.send(OpenAiRealtimeEvent::Advisory { message });
}

fn emit_error(tx: &crossbeam_channel::Sender<OpenAiRealtimeEvent>, message: RuntimeDiagnostic) {
    let _ = tx.send(OpenAiRealtimeEvent::Error { message });
}

fn openai_realtime_error_diagnostic(error: Option<&Value>) -> RuntimeDiagnostic {
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str);
    websocket_diagnostic(match code {
        // https://developers.openai.com/api/docs/guides/error-codes
        _ if error
            .and_then(|error| error.get("type"))
            .and_then(Value::as_str)
            == Some("insufficient_quota") =>
        {
            Code::CapacityExhausted
        }
        Some(
            "insufficient_quota"
            | "billing_hard_limit_reached"
            | "credit_balance_exhausted"
            | "organization_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_usage_limit_exceeded",
        ) => Code::CapacityExhausted,
        Some("rate_limit_exceeded") => Code::RateLimited,
        // https://developers.openai.com/api/docs/guides/rate-limits
        Some("model_not_found") => Code::InvalidConfiguration,
        // A Realtime session has its own duration limit.
        // https://developers.openai.com/api/docs/guides/realtime-conversations
        Some("session_expired") => Code::Timeout,
        // The documented event_id identifies which client event was rejected.
        // https://developers.openai.com/api/reference/resources/realtime/client-events#session-update
        _ if error.is_some_and(|error| {
            error.get("type").and_then(Value::as_str) == Some("invalid_request_error")
                && error.get("event_id").and_then(Value::as_str) == Some(SESSION_UPDATE_EVENT_ID)
        }) =>
        {
            Code::InvalidConfiguration
        }
        Some("invalid_value") => Code::RequestRejected,
        _ => Code::Internal,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Sample rate of the audio handed to [`OpenAiRealtimeClient::send_audio`] —
/// the speech pipeline's mixed mono output (see `audio::pipeline`).
const PIPELINE_SAMPLE_RATE: u32 = 16_000;

/// Convert f32 PCM samples (range -1.0 ... +1.0) to little-endian i16 bytes.
fn f32_to_i16_le_bytes(samples: &[f32]) -> Vec<u8> {
    crate::audio::pcm::f32_mono_to_pcm_s16le_bytes(samples)
}

/// Linear-interpolation resampler from `from_rate` to `to_rate` (mono f32).
///
/// OpenAI Realtime accepts only 24 kHz, while the pipeline tap is 16 kHz, so we
/// upsample each chunk. A linear resampler is intentionally chosen over the
/// pipeline's heavier rubato sinc resampler: the audio is already
/// ASR-conditioned 16 kHz mono, the cloud model is robust to the mild aliasing
/// from linear interpolation, and a stateless per-chunk transform keeps the
/// hot path simple and unit-testable. Returns the input unchanged when the
/// rates are equal or either rate is zero.
fn resample_linear(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || from_rate == 0 || to_rate == 0 || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = to_rate as f64 / from_rate as f64;
    let out_len = ((samples.len() as f64) * ratio).round() as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(out_len);
    // Map each output index back to a fractional source position and linearly
    // interpolate between the two neighbouring input samples.
    let step = (from_rate as f64) / (to_rate as f64);
    for i in 0..out_len {
        let src_pos = i as f64 * step;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let a = samples.get(idx).copied().unwrap_or(0.0);
        let b = samples.get(idx + 1).copied().unwrap_or(a);
        out.push(a + (b - a) * frac);
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_type_and_documented_billing_codes_are_terminal() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut accumulator = HashMap::new();
        for (code, error_type) in [
            ("insufficient_quota", "unknown"),
            ("billing_hard_limit_reached", "unknown"),
            ("credit_balance_exhausted", "unknown"),
            ("organization_spend_limit_exceeded", "unknown"),
            ("project_spend_limit_exceeded", "unknown"),
            ("organization_usage_limit_exceeded", "unknown"),
            ("future_billing_code", "insufficient_quota"),
            ("rate_limit_exceeded", "insufficient_quota"),
        ] {
            let frame = json!({"type":"error", "error":{"code":code,"type":error_type}});
            assert_eq!(
                handle_server_message(&frame.to_string(), &tx, &mut accumulator),
                ServerMessage::TerminalError(websocket_diagnostic(Code::CapacityExhausted)),
            );
        }
        assert!(rx.is_empty());
        let frame = json!({"type":"error", "error":{"code":"rate_limit_exceeded","type":"rate_limit_error"}});
        assert_eq!(
            handle_server_message(&frame.to_string(), &tx, &mut accumulator),
            ServerMessage::Continue
        );
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), OpenAiRealtimeEvent::Advisory { message }
            if message == websocket_diagnostic(Code::RateLimited))
        );
    }

    #[test]
    fn reconnect_backlog_includes_setup_and_reports_typed_overflow() {
        use crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS;
        use crate::reconnect::{DEFAULT_BACKOFF_SECONDS, total_disconnected_budget_secs};

        let extra_per_attempt = SESSION_SETUP_TIMEOUT.as_secs() + SOCKET_CLOSE_TIMEOUT.as_secs();
        let full_budget = total_disconnected_budget_secs()
            + DEFAULT_BACKOFF_SECONDS.len() as u64 * extra_per_attempt;
        assert!(
            RECONNECT_AUDIO_BUFFER_MAX_CHUNKS as u64
                >= (full_budget * 1000).div_ceil(PROCESSED_AUDIO_CHUNK_DURATION_MS)
        );
        let mut client = OpenAiRealtimeClient::new(test_config());
        let (audio_tx, _audio_rx) = tokio_mpsc::unbounded_channel();
        client.audio_tx = Some(audio_tx);
        client
            .pending_chunks
            .store(RECONNECT_AUDIO_BUFFER_MAX_CHUNKS, Ordering::SeqCst);
        assert_eq!(
            client.send_audio(&[0.0]).unwrap_err(),
            websocket_diagnostic(Code::Timeout).to_string(),
        );
        assert!(client.stop_signal.reason() == Some(AsrStopReason::BacklogTimeout));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn permanent_setup_error_ends_the_socket_once_without_readiness() {
        for (wire, expected) in [
            ("insufficient_quota", Code::CapacityExhausted),
            ("billing_hard_limit_reached", Code::CapacityExhausted),
            ("credit_balance_exhausted", Code::CapacityExhausted),
            ("organization_spend_limit_exceeded", Code::CapacityExhausted),
            ("project_spend_limit_exceeded", Code::CapacityExhausted),
            ("organization_usage_limit_exceeded", Code::CapacityExhausted),
            ("model_not_found", Code::InvalidConfiguration),
        ] {
            let (url, peer) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::expect_any_text(),
                ws_fixture::ServerStep::send_text(r#"{"type":"session.created"}"#),
                ws_fixture::ServerStep::send_text(format!(
                    r#"{{"type":"error","error":{{"code":"{wire}"}}}}"#
                )),
            ])
            .await;
            let config = test_config();
            let (writer, reader) = open_ws_url(&config, &url).await.unwrap();
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, events) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(5),
                session_task_with_timing(
                    OpenAiRealtimeSessionCtx {
                        writer,
                        reader,
                        audio_rx,
                        event_tx,
                        config,
                        connected: Arc::default(),
                        stop_signal: Arc::default(),
                        disconnected_emitted: Arc::default(),
                        pending_chunks: Arc::default(),
                        reconnect_opener: Some(Arc::new(|_| panic!("terminal frame reopened"))),
                        run_io_entries: None,
                    },
                    |_| Duration::ZERO,
                    SESSION_SETUP_TIMEOUT,
                    tokio::time::Instant::now,
                ),
            )
            .await
            .unwrap();
            peer.await.unwrap();
            assert!(matches!(events.try_iter().collect::<Vec<_>>().as_slice(),
                [OpenAiRealtimeEvent::Disconnected, OpenAiRealtimeEvent::Error {message}]
                    if *message == websocket_diagnostic(expected)
                        && matches!(message, RuntimeDiagnostic::Runtime(error) if !error.retryable)));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn backlog_timeout_preserves_a_terminal_provider_frame() {
        for (frame, expected) in [
            (
                ws_fixture::ServerStep::send_text(
                    r#"{"type":"error","error":{"code":"credit_balance_exhausted","message":"private rollover note"}}"#,
                ),
                Code::CapacityExhausted,
            ),
            (ws_fixture::ServerStep::send_close(), Code::Timeout),
        ] {
            let (url, peer) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::expect_any_text(),
                frame,
            ])
            .await;
            let config = test_config();
            let (writer, reader) = open_ws_url(&config, &url).await.unwrap();
            let mut client = OpenAiRealtimeClient::new(config.clone());
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            client.audio_tx = Some(audio_tx);
            client
                .pending_chunks
                .store(RECONNECT_AUDIO_BUFFER_MAX_CHUNKS, Ordering::SeqCst);
            assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
            // Model the caller cleaning up after the failed audio send.
            client.request_stop();
            assert_eq!(client.commit().unwrap_err(), "runtime/timeout");

            peer.await.unwrap();
            let (event_tx, event_rx) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(3),
                session_task(OpenAiRealtimeSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(false)),
                    stop_signal: Arc::clone(&client.stop_signal),
                    disconnected_emitted: Arc::new(AtomicBool::new(false)),
                    pending_chunks: Arc::clone(&client.pending_chunks),
                    reconnect_opener: Some(Arc::new(|_| {
                        panic!("backlog timeout must not reconnect")
                    })),
                    run_io_entries: None,
                }),
            )
            .await
            .expect("backlog timeout must end the session");
            let events: Vec<_> = event_rx.try_iter().collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [OpenAiRealtimeEvent::Disconnected, OpenAiRealtimeEvent::Error { message }]
                        if *message == websocket_diagnostic(expected)
                ),
                "unexpected events: {events:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_frame_during_user_stop_logs_only_the_closed_code() {
        use crate::test_log_capture::ThreadLogCapture;

        let (url, peer) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_any_text(),
            ws_fixture::ServerStep::send_text(
                r#"{"type":"error","error":{"code":"credit_balance_exhausted","message":"private stop balance note"}}"#,
            ),
        ])
        .await;
        let config = test_config();
        let (writer, reader) = open_ws_url(&config, &url).await.unwrap();
        peer.await.unwrap();
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let stop_signal = Arc::new(AsrSessionStop::default());
        stop_signal.request(AsrStopReason::UserRequested);
        let capture = ThreadLogCapture::start();
        tokio::time::timeout(
            Duration::from_secs(3),
            session_task(OpenAiRealtimeSessionCtx {
                writer,
                reader,
                config,
                audio_rx,
                event_tx,
                connected: Arc::new(AtomicBool::new(false)),
                stop_signal,
                disconnected_emitted: Arc::new(AtomicBool::new(false)),
                pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                reconnect_opener: Some(Arc::new(|_| panic!("user stop must not reconnect"))),
                run_io_entries: None,
            }),
        )
        .await
        .expect("terminal frame must complete teardown");
        let records = capture.finish();
        let terminal: Vec<_> = records
            .iter()
            .filter(|record| {
                record
                    .message
                    .starts_with("OpenAI Realtime: terminal response during teardown")
            })
            .map(|record| record.message.as_str())
            .collect();
        assert_eq!(
            terminal,
            ["OpenAI Realtime: terminal response during teardown runtime/capacity_exhausted"]
        );
        assert!(!crate::test_log_capture::render(&records).contains("private stop balance note"));
        let events: Vec<_> = event_rx.try_iter().collect();
        assert_eq!(events, [OpenAiRealtimeEvent::Disconnected]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn user_stop_during_setup_sends_close_without_reconnecting() {
        let (setup_seen, setup_received) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(|mut socket| async move {
            assert!(matches!(socket.next().await, Some(Ok(Message::Text(_)))));
            setup_seen.send(()).unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        })
        .await;
        let config = test_config();
        let (writer, reader) = open_ws_url(&config, &url).await.unwrap();
        let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let stop_signal = Arc::new(AsrSessionStop::default());
        let task = tokio::spawn(session_task(OpenAiRealtimeSessionCtx {
            writer,
            reader,
            config,
            audio_rx,
            event_tx,
            connected: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::clone(&stop_signal),
            disconnected_emitted: Arc::new(AtomicBool::new(false)),
            pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reconnect_opener: Some(Arc::new(|_| panic!("stop must not reconnect"))),
            run_io_entries: None,
        }));

        tokio::time::timeout(Duration::from_secs(5), async {
            setup_received.await.unwrap();
            stop_signal.request(AsrStopReason::UserRequested);
            task.await.unwrap();
            server.await.unwrap();
        })
        .await
        .expect("setup stop must close the WebSocket");
        let events: Vec<_> = event_rx.try_iter().collect();
        assert_eq!(events, [OpenAiRealtimeEvent::Disconnected]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_budget_survives_setup_timeouts_and_confirmed_flaps() {
        use super::super::diagnostic_tests::reject_upgrade;
        use std::sync::atomic::AtomicUsize;

        enum Failure {
            SetupTimeout,
            Expiry,
            ServerClose,
        }

        for failure in [Failure::SetupTimeout, Failure::Expiry, Failure::ServerClose] {
            let setup_times_out = matches!(failure, Failure::SetupTimeout);
            let server_closes = matches!(failure, Failure::ServerClose);
            let budget = crate::reconnect::DEFAULT_BACKOFF_SECONDS.len();
            let (initial_url, initial) =
                ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
            let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
            let mut endpoints = Vec::new();
            let mut servers = Vec::new();
            let rejection = if setup_times_out {
                let (url, server) = reject_upgrade(429, true).await;
                endpoints.push(url);
                Some(server)
            } else {
                None
            };
            while endpoints.len() < budget {
                let mut steps = vec![ws_fixture::ServerStep::expect_any_text()];
                if !setup_times_out {
                    steps.push(ws_fixture::ServerStep::send_text(
                        r#"{"type":"session.updated"}"#,
                    ));
                }
                if matches!(failure, Failure::Expiry) {
                    steps.push(ws_fixture::ServerStep::send_text(
                        r#"{"type":"error","error":{"code":"session_expired"}}"#,
                    ));
                }
                steps.push(if server_closes {
                    ws_fixture::ServerStep::send_close()
                } else {
                    ws_fixture::ServerStep::expect_close()
                });
                let (url, server) = ws_fixture::spawn_scripted_server(steps).await;
                endpoints.push(url);
                servers.push(server);
            }
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&attempts);
            let opener: ReconnectOpener = Arc::new(move |config| {
                let url = endpoints[count.fetch_add(1, Ordering::SeqCst)].clone();
                Box::pin(async move { open_ws_url(&config, &url).await })
            });
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let pending_chunks = Arc::new(AtomicUsize::new(usize::from(setup_times_out)));
            if setup_times_out {
                audio_tx
                    .send(AudioCmd::Chunk("sample audio".into()))
                    .unwrap();
            }
            let (event_tx, event_rx) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(8),
                session_task_with_timing(
                    OpenAiRealtimeSessionCtx {
                        writer,
                        reader,
                        config: test_config(),
                        audio_rx,
                        event_tx,
                        connected: Arc::new(AtomicBool::new(false)),
                        stop_signal: Arc::new(AsrSessionStop::default()),
                        disconnected_emitted: Arc::new(AtomicBool::new(false)),
                        pending_chunks: Arc::clone(&pending_chunks),
                        reconnect_opener: Some(opener),
                        run_io_entries: None,
                    },
                    |_| Duration::ZERO,
                    if setup_times_out {
                        Duration::ZERO
                    } else {
                        SESSION_SETUP_TIMEOUT
                    },
                    tokio::time::Instant::now,
                ),
            )
            .await
            .expect("unhealthy connections must exhaust the reconnect budget");
            assert_eq!(attempts.load(Ordering::SeqCst), budget);
            initial.await.unwrap();
            if let Some(server) = rejection {
                server.await.unwrap();
                assert_eq!(
                    pending_chunks.load(Ordering::SeqCst),
                    1,
                    "audio must remain queued during setup"
                );
            }
            for server in servers {
                assert_eq!(
                    server.await.unwrap().len(),
                    if server_closes { 1 } else { 2 }
                );
            }
            let events: Vec<_> = event_rx.try_iter().collect();
            assert!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        OpenAiRealtimeEvent::Reconnecting { attempt, .. } => Some(*attempt),
                        _ => None,
                    })
                    .eq(1..=budget as u32)
            );
            let ready_events = events
                .iter()
                .filter(|event| matches!(event, OpenAiRealtimeEvent::Reconnected))
                .count();
            assert_eq!(ready_events, if setup_times_out { 0 } else { budget });
            assert!(
                matches!(
                    events.last(),
                    Some(OpenAiRealtimeEvent::Error { message })
                        if *message == websocket_diagnostic(Code::ProviderUnavailable)
                ),
                "exhaustion after a successful upgrade must not report stale 429"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_expiry_reaches_ready_and_exhausts_fresh_budget_with_last_diagnostic() {
        use super::super::diagnostic_tests::{assert_fresh_outage, fresh_outage, session_clock};
        use std::sync::atomic::AtomicUsize;

        let (initial_url, initial) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_any_text(),
            ws_fixture::ServerStep::send_text(r#"{"type":"session.updated"}"#),
            ws_fixture::ServerStep::send_text(
                r#"{"type":"error","error":{"code":"session_expired"}}"#,
            ),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;
        let config = test_config();
        let (writer, reader) = open_ws_url(&config, &initial_url).await.unwrap();
        let script = fresh_outage(
            vec![
                ws_fixture::ServerStep::expect_any_text(),
                ws_fixture::ServerStep::send_text(r#"{"type":"session.updated"}"#),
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
            session_task_with_timing(
                OpenAiRealtimeSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(false)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    disconnected_emitted: Arc::new(AtomicBool::new(false)),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                SESSION_SETUP_TIMEOUT,
                session_clock(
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
        assert!(matches!(events.as_slice(), [
            OpenAiRealtimeEvent::Connected,
            OpenAiRealtimeEvent::Advisory { message },
            OpenAiRealtimeEvent::Disconnected,
            ..,
        ] if *message == websocket_diagnostic(Code::Timeout)));
        assert_fresh_outage(
            &events,
            |event| matches!(event, OpenAiRealtimeEvent::Reconnected),
            |event| match event {
                OpenAiRealtimeEvent::Reconnecting { attempt, .. } => Some(*attempt),
                _ => None,
            },
            |event| match event {
                OpenAiRealtimeEvent::Error { message }
                | OpenAiRealtimeEvent::Advisory { message } => Some(message),
                _ => None,
            },
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_expiry_reconnects_and_configuration_rejection_stops() {
        use std::sync::atomic::AtomicUsize;

        for expires in [true, false] {
            let mut initial_steps = vec![ws_fixture::ServerStep::expect_any_text()];
            if expires {
                initial_steps.extend([
                    ws_fixture::ServerStep::send_text(r#"{"type":"session.updated"}"#),
                    ws_fixture::ServerStep::send_text(
                        r#"{"type":"error","error":{"code":"session_expired"}}"#,
                    ),
                    // The server never initiates a close in this case.
                    ws_fixture::ServerStep::expect_close(),
                ]);
            } else {
                initial_steps.push(ws_fixture::ServerStep::send_close());
            }
            let (initial_url, initial) = ws_fixture::spawn_scripted_server(initial_steps).await;
            let (url, unconfirmed) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::expect_any_text(),
                ws_fixture::ServerStep::send_text(r#"{"type":"session.created"}"#),
                ws_fixture::ServerStep::send_close(),
            ])
            .await;
            let (reject_url, rejecting) = ws_fixture::spawn_server(|mut socket| async move {
                let Some(Ok(Message::Text(update))) = socket.next().await else {
                    panic!("expected session update");
                };
                let update: Value = serde_json::from_str(&update).unwrap();
                assert_eq!(update["type"], "session.update");
                assert_eq!(update["event_id"], SESSION_UPDATE_EVENT_ID);
                socket
                    .send(Message::Text(r#"{"type":"session.created"}"#.into()))
                    .await
                    .unwrap();
                let frame = json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_value",
                        "event_id": update["event_id"],
                        "message": "private provider note",
                    },
                });
                socket
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
                // The server stays open, so the client must act on the rejection.
                while let Some(Ok(message)) = socket.next().await {
                    assert!(!matches!(message, Message::Text(_)));
                }
            })
            .await;
            let config = test_config();
            let (writer, reader) = open_ws_url(&config, &initial_url).await.unwrap();
            let attempts = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&attempts);
            let opener: ReconnectOpener = Arc::new(move |config| {
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                let url = if !expires && attempt == 0 {
                    url.clone()
                } else {
                    reject_url.clone()
                };
                Box::pin(async move { open_ws_url(&config, &url).await })
            });
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, event_rx) = crossbeam_channel::bounded(16);
            tokio::time::timeout(
                Duration::from_secs(8),
                session_task(OpenAiRealtimeSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(false)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    disconnected_emitted: Arc::new(AtomicBool::new(false)),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                }),
            )
            .await
            .expect("terminal setup frame must end the session");
            initial.await.unwrap();
            rejecting.await.unwrap();
            if expires {
                unconfirmed.abort();
            } else {
                unconfirmed.await.unwrap();
            }
            let events: Vec<_> = event_rx.try_iter().collect();
            let terminal = websocket_diagnostic(Code::InvalidConfiguration);
            if expires {
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
                assert!(
                    matches!(
                        events.as_slice(),
                        [
                            OpenAiRealtimeEvent::Connected,
                            OpenAiRealtimeEvent::Advisory { message: expiry },
                            OpenAiRealtimeEvent::Disconnected,
                            OpenAiRealtimeEvent::Reconnecting {
                                attempt: 1,
                                reason: AsrReconnectReason::SessionRollover,
                                ..
                            },
                            OpenAiRealtimeEvent::Error { message },
                        ] if *expiry == websocket_diagnostic(Code::Timeout) && *message == terminal
                    ),
                    "unexpected events: {events:?}"
                );
            } else {
                assert_eq!(attempts.load(Ordering::SeqCst), 2);
                assert!(
                    matches!(
                        events.as_slice(),
                        [
                            OpenAiRealtimeEvent::Disconnected,
                            OpenAiRealtimeEvent::Reconnecting { attempt: 1, .. },
                            OpenAiRealtimeEvent::Reconnecting { attempt: 2, .. },
                            OpenAiRealtimeEvent::Error { message },
                        ] if *message == terminal
                    ),
                    "unexpected events: {events:?}"
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_stops_on_terminal_upgrade_error() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrades};
        use audio_graph_ipc_contract::runtime_diagnostic::{
            RuntimeSafeRecoveryAction as Action, RuntimeStatusClass::ClientError,
        };
        use std::sync::atomic::AtomicUsize;

        for statuses in [&[401][..], &[429, 401], &[]] {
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
            let task = tokio::spawn(session_task_with_timing(
                OpenAiRealtimeSessionCtx {
                    writer,
                    reader,
                    config,
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::new(AsrSessionStop::default()),
                    disconnected_emitted: Arc::new(AtomicBool::new(false)),
                    pending_chunks: Arc::new(AtomicUsize::new(0)),
                    reconnect_opener: Some(opener),
                    run_io_entries: None,
                },
                |_| Duration::ZERO,
                SESSION_SETUP_TIMEOUT,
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
                matches!(events.as_slice(), [.., OpenAiRealtimeEvent::Error { .. }]),
                "unexpected events: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        OpenAiRealtimeEvent::Reconnecting { attempt, .. } => Some(*attempt),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                (1..=statuses.len() as u32).collect::<Vec<_>>(),
            );
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    OpenAiRealtimeEvent::Error { message }
                    | OpenAiRealtimeEvent::Advisory { message } => Some(message),
                    _ => None,
                })
                .collect();
            match statuses.len() {
                0 => {
                    assert_eq!(
                        errors,
                        [&super::super::missing_provider_credential(
                            BuiltInCredentialSetId::Openai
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
                            Code::CredentialRejected,
                            false,
                            Action::ReenterCredential,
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
            ("invalid_api_key", Code::Internal, false, Action::None, None),
            ("session_expired", Code::Timeout, true, Action::Retry, None),
            (
                "invalid_value",
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (
                "invalid_api_key extra",
                Code::Internal,
                false,
                Action::None,
                None,
            ),
        ] {
            let diagnostic =
                openai_realtime_error_diagnostic(Some(&serde_json::json!({"code": wire_code})));
            assert_outcome(&diagnostic, (code, retryable, action, status_class));
        }
    }
    use crate::asr::ws_fixture;

    fn test_config() -> OpenAiRealtimeConfig {
        OpenAiRealtimeConfig {
            api_key: "sk-test".into(),
            model: DEFAULT_MODEL.into(),
            language: Some("en".into()),
            sample_rate: REALTIME_SAMPLE_RATE,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        }
    }

    fn with_blocked_content_egress(mut config: OpenAiRealtimeConfig) -> OpenAiRealtimeConfig {
        config.api_key = "sk-private-realtime-key".into();
        config.content_egress_policy = crate::asr::ProviderContentEgressPolicy::block("local_only");
        config
    }

    #[tokio::test]
    async fn keepalive_pong_arms_silence_detection_on_an_idle_session() {
        let (release, released) = tokio::sync::oneshot::channel();
        let (url, peer) = ws_fixture::spawn_server(|mut socket| async move {
            assert!(matches!(socket.next().await, Some(Ok(Message::Ping(bytes))) if bytes.as_ref() == super::super::transport::PROBE_PAYLOAD));
            socket.flush().await.unwrap(); // echo this keepalive's payload, then stay silent
            released.await.unwrap();
        }).await;
        let (mut writer, mut reader) = ws_fixture::connect_client(&url).await.split();
        let (_audio, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _events) = crossbeam_channel::unbounded();
        let mut answers_pings = false;
        let disconnect = super::super::transport::with_test_liveness_timings(
            Duration::from_millis(250),
            Duration::from_millis(100),
            tokio::time::timeout(
                Duration::from_secs(5),
                run_io(
                    RunIoCtx {
                        writer: &mut writer,
                        reader: &mut reader,
                        audio_rx: &mut audio_rx,
                        event_tx: &event_tx,
                        connected: &Arc::default(),
                        stop_signal: &AsrSessionStop::default(),
                        pending_chunks: &Arc::default(),
                        write_guard: &allow_write_guard(),
                        ready_event: &OpenAiRealtimeEvent::Connected,
                        disconnected_emitted: &Arc::default(),
                        pending_cmd: &mut None,
                        keepalive_interval: Duration::from_millis(100),
                        ready_at: &mut Some(tokio::time::Instant::now()),
                        answers_pings: &mut answers_pings,
                        setup_timeout: SESSION_SETUP_TIMEOUT,
                    },
                    tokio::time::Instant::now,
                ),
            ),
        )
        .await
        .expect("silent peer should be dropped");
        assert!(answers_pings);
        assert!(
            matches!(disconnect, DisconnectKind::NetworkError(error) if error == websocket_diagnostic(Code::NetworkUnreachable))
        );
        release.send(()).unwrap();
        peer.await.unwrap();
    }

    fn allow_write_guard() -> AsrWsWriteGuard<'static> {
        AsrWsWriteGuard::new(
            OPENAI_REALTIME_ASR_PROVIDER,
            crate::asr::ProviderContentEgressPolicy::allow(),
        )
    }

    #[tokio::test]
    #[ignore = "runs in the isolated ASR log-capture subprocess"]
    async fn loopback_io_diagnostic_log_canary() {
        use crate::asr::diagnostic_tests::{
            REQUEST_ID, SECRET, UNKNOWN, assert_loopback_io, collect_io_errors, wire_prose,
        };
        let error =
            serde_json::json!({"type": "error", "error": {"code": UNKNOWN, "message": wire_prose(),
            "event_id": REQUEST_ID, "param": SECRET}})
            .to_string();
        assert_loopback_io(
            error,
            async |socket: ws_fixture::ClientSocket, audio: Option<String>, keepalive_interval| {
                let (mut writer, mut reader) = socket.split();
                let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
                let (event_tx, event_rx) = crossbeam_channel::unbounded();
                let stop_signal = Arc::new(AsrSessionStop::default());
                let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(usize::from(
                    audio.is_some(),
                )));
                let write_guard = AsrWsWriteGuard::new(
                    OPENAI_REALTIME_ASR_PROVIDER,
                    crate::asr::ProviderContentEgressPolicy::allow(),
                );
                if let Some(audio) = audio {
                    audio_tx.send(AudioCmd::Chunk(audio)).unwrap();
                }
                let disconnect = run_io(
                    RunIoCtx {
                        writer: &mut writer,
                        reader: &mut reader,
                        audio_rx: &mut audio_rx,
                        event_tx: &event_tx,
                        connected: &Arc::new(AtomicBool::new(false)),
                        stop_signal: &stop_signal,
                        pending_chunks: &pending_chunks,
                        write_guard: &write_guard,
                        ready_event: &OpenAiRealtimeEvent::Connected,
                        disconnected_emitted: &Arc::new(AtomicBool::new(false)),
                        pending_cmd: &mut None,
                        keepalive_interval,
                        ready_at: &mut Some(tokio::time::Instant::now()),
                        answers_pings: &mut false,
                        setup_timeout: SESSION_SETUP_TIMEOUT,
                    },
                    tokio::time::Instant::now,
                )
                .await;
                let diagnostic = match disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic) => diagnostic,
                    _ => panic!("expected a peer close or IO failure"),
                };
                let events = collect_io_errors(event_rx, |event| {
                    let OpenAiRealtimeEvent::Advisory { message } = event else {
                        panic!("expected only provider error events");
                    };
                    message
                });
                (diagnostic, events)
            },
        )
        .await;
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
        rx: &crossbeam_channel::Receiver<OpenAiRealtimeEvent>,
        timeout: Duration,
    ) -> OpenAiRealtimeEvent {
        tokio::time::timeout(timeout, async {
            loop {
                if let Ok(event) = rx.try_recv() {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for OpenAI Realtime event")
    }

    #[test]
    fn openai_realtime_config_debug_redacts_api_key() {
        let mut config = test_config();
        config.api_key = "sk-realtime-debug-secret".into();

        let debug = format!("{config:?}");

        assert!(!debug.contains("sk-realtime-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains(DEFAULT_MODEL));
        assert!(debug.contains("sample_rate"));
    }

    #[test]
    fn server_error_message_redacts_provider_credentials() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let api_key = "sk-realtime-server-secret";
        let mut acc = HashMap::new();

        handle_server_message(
            &format!(
                r#"{{"type":"error","error":{{"message":"bad key {api_key} Authorization: Bearer bearer-realtime-secret-12345 wss://user:pass@example.com?api_key=url-realtime-secret-12345 AKIA1234567890ABCDEF"}}}}"#
            ),
            &tx,
            &mut acc,
        );

        match rx.recv().expect("error event") {
            OpenAiRealtimeEvent::Advisory { message } => {
                for leaked in [
                    api_key,
                    "bad key",
                    "bearer-realtime-secret-12345",
                    "user:pass",
                    "url-realtime-secret-12345",
                    "AKIA1234567890ABCDEF",
                ] {
                    assert!(
                        !format!("{message:?} {message}").contains(leaked),
                        "OpenAI Realtime server error leaked {leaked}: {message}"
                    );
                }
                assert_eq!(message, websocket_diagnostic(Code::Internal));
            }
            other => panic!("expected error event, got {other:?}"),
        }
    }

    #[test]
    fn defaults_match_ga_protocol() {
        let cfg = OpenAiRealtimeConfig::default();
        assert_eq!(cfg.model, "gpt-realtime-whisper");
        assert_eq!(cfg.sample_rate, 24_000);
        assert!(cfg.language.is_none());
        let error = cfg
            .content_egress_policy
            .check_audio("asr.openai_realtime")
            .expect_err("default realtime config must require explicit content-egress allow");
        assert!(error.contains("explicit_policy_required"));
    }

    #[test]
    fn client_new_is_disconnected() {
        let client = OpenAiRealtimeClient::new(test_config());
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn connect_fails_without_api_key() {
        let mut config = test_config();
        config.api_key.clear();
        let mut client = OpenAiRealtimeClient::new(config);
        let result = client.connect(&tokio::runtime::Handle::current()).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            AppError::RuntimeDiagnostic(RuntimeDiagnostic::Credential(error))
                if error.code == super::super::CredentialErrorCode::Missing
                    && !error.retryable
                    && error.recovery_action == super::super::CredentialSafeRecoveryAction::ReenterCredential
                    && error.set_id == Some(super::super::CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai))
        ));
    }

    #[tokio::test]
    async fn connect_fails_with_whitespace_api_key() {
        let mut config = test_config();
        config.api_key = "   ".into();
        let mut client = OpenAiRealtimeClient::new(config);
        assert!(
            client
                .connect(&tokio::runtime::Handle::current())
                .await
                .is_err()
        );
    }

    #[test]
    fn send_audio_fails_when_disconnected() {
        let client = OpenAiRealtimeClient::new(test_config());
        let result = client.send_audio(&[0.5, -0.3]);
        assert!(result.is_err());
    }

    #[test]
    fn blocked_policy_rejects_non_empty_audio_before_channel_initialization() {
        let client = OpenAiRealtimeClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        assert_eq!(error, "runtime/policy_blocked");
    }

    #[test]
    fn blocked_policy_allows_empty_audio_without_channel_initialization() {
        let client = OpenAiRealtimeClient::new(with_blocked_content_egress(test_config()));

        assert!(client.send_audio(&[]).is_ok());
    }

    #[test]
    fn blocked_policy_error_redacts_secret_audio_and_transcript_like_values() {
        let client = OpenAiRealtimeClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        for forbidden in [
            "sk-private-realtime-key",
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

    #[test]
    fn commit_fails_when_channel_uninitialized() {
        let client = OpenAiRealtimeClient::new(test_config());
        // Not connected -> no audio channel.
        assert!(client.commit().is_err());
    }

    #[test]
    fn f32_to_i16_conversion_silence() {
        let silence = [0.0f32; 4];
        let bytes = f32_to_i16_le_bytes(&silence);
        assert_eq!(bytes.len(), 8);
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[test]
    fn f32_to_i16_conversion_full_scale() {
        let samples = [1.0f32, -1.0];
        let bytes = f32_to_i16_le_bytes(&samples);
        assert_eq!(&bytes[0..2], &i16::MAX.to_le_bytes());
        assert_eq!(&bytes[2..4], &i16::MIN.to_le_bytes());
    }

    #[test]
    fn resample_identity_when_rates_match() {
        let samples = [0.1, 0.2, -0.3, 0.4];
        let out = resample_linear(&samples, 24_000, 24_000);
        assert_eq!(out, samples);
    }

    #[test]
    fn resample_16k_to_24k_lengthens_by_ratio() {
        // 16 kHz -> 24 kHz is a 1.5x upsample.
        let samples = vec![0.0f32; 160]; // 10 ms @ 16 kHz
        let out = resample_linear(&samples, 16_000, 24_000);
        assert_eq!(out.len(), 240); // 10 ms @ 24 kHz
    }

    #[test]
    fn resample_interpolates_between_samples() {
        // Two samples upsampled 2x: midpoint should be the average.
        let samples = [0.0f32, 1.0];
        let out = resample_linear(&samples, 1, 2);
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn resample_empty_is_empty() {
        assert!(resample_linear(&[], 16_000, 24_000).is_empty());
    }

    #[test]
    fn session_update_payload_matches_research_verbatim() {
        // Verbatim shape from research §4.1.
        let cfg = test_config();
        let payload = session_update_payload(&cfg);
        let session = &payload["session"];
        assert_eq!(payload["type"], "session.update");
        assert_eq!(session["type"], "transcription");
        // Format MUST be the object form, not a string.
        assert!(session["audio"]["input"]["format"].is_object());
        assert_eq!(session["audio"]["input"]["format"]["type"], "audio/pcm");
        assert_eq!(session["audio"]["input"]["format"]["rate"], 24_000);
        assert_eq!(
            session["audio"]["input"]["transcription"]["model"],
            "gpt-realtime-whisper"
        );
        assert_eq!(session["audio"]["input"]["transcription"]["language"], "en");
        // No turn_detection for whisper (manual commit).
        assert!(session["audio"]["input"].get("turn_detection").is_none());
    }

    #[test]
    fn session_update_omits_language_when_none() {
        let mut cfg = test_config();
        cfg.language = None;
        let payload = session_update_payload(&cfg);
        assert!(
            payload["session"]["audio"]["input"]["transcription"]
                .get("language")
                .is_none()
        );
    }

    #[test]
    fn realtime_url_uses_transcription_intent() {
        let url = realtime_url();
        assert_eq!(url, "wss://api.openai.com/v1/realtime?intent=transcription");
        // The model must NOT be in the URL — OpenAI treats `?model=` as
        // selecting a speech-to-speech conversation session, which then
        // rejects the transcription `session.update`. The model is sent
        // via `session.update` instead.
        assert!(!url.contains("?model="));
        assert!(!url.contains("model="));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_ws_blocked_policy_writes_no_session_update_frame() {
        let (frame_tx, frame_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |websocket| async move {
            let _ = frame_tx.send(first_client_content_frame(websocket).await);
        })
        .await;

        let config = with_blocked_content_egress(test_config());
        let error = open_ws_url(&config, &url)
            .await
            .expect_err("blocked policy should reject OpenAI Realtime session.update write");

        assert_eq!(error, websocket_diagnostic(Code::PolicyBlocked));
        assert!(!error.to_string().contains("sk-private-realtime-key"));

        let observed = tokio::time::timeout(Duration::from_secs(1), frame_rx)
            .await
            .expect("server should report whether a content frame arrived")
            .expect("server frame channel should not drop");
        assert_eq!(
            observed, None,
            "blocked session.update must not write a text or binary content frame"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[test]
    fn handle_delta_accumulates_per_item() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();

        // Verbatim from research §4 (delta).
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "item_003", "content_index": 0, "delta": "Hello," }"#,
            &tx,
            &mut acc,
        );
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "item_003", "content_index": 0, "delta": " how" }"#,
            &tx,
            &mut acc,
        );

        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Transcript {
                text,
                item_id,
                is_final,
            } => {
                assert_eq!(text, "Hello,");
                assert_eq!(item_id, "item_003");
                assert!(!is_final);
            }
            other => panic!("Expected interim Transcript, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "Hello, how");
                assert!(!is_final);
            }
            other => panic!("Expected accumulated interim Transcript, got {other:?}"),
        }
        assert_eq!(acc.get("item_003").map(String::as_str), Some("Hello, how"));
    }

    #[test]
    fn handle_completed_emits_final_and_clears_accumulator() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();

        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "item_003", "content_index": 0, "delta": "Hello," }"#,
            &tx,
            &mut acc,
        );
        let _interim = rx.try_recv().unwrap();

        // Verbatim from research §4 (completed) — full transcript replaces deltas.
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.completed",
                 "item_id": "item_003", "content_index": 0,
                 "transcript": "Hello, how are you?" }"#,
            &tx,
            &mut acc,
        );

        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Transcript {
                text,
                item_id,
                is_final,
            } => {
                assert_eq!(text, "Hello, how are you?");
                assert_eq!(item_id, "item_003");
                assert!(is_final);
            }
            other => panic!("Expected final Transcript, got {other:?}"),
        }
        assert!(
            !acc.contains_key("item_003"),
            "accumulator entry should be cleared on completed"
        );
    }

    #[test]
    fn completed_without_transcript_falls_back_to_accumulated() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "x", "delta": "partial text" }"#,
            &tx,
            &mut acc,
        );
        let _interim = rx.try_recv().unwrap();
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.completed",
                 "item_id": "x" }"#,
            &tx,
            &mut acc,
        );
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "partial text");
                assert!(is_final);
            }
            other => panic!("Expected fallback final Transcript, got {other:?}"),
        }
    }

    #[test]
    fn out_of_order_items_are_reconciled_independently() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        // Two interleaved items; completion arrives out of start order.
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "a", "delta": "one" }"#,
            &tx,
            &mut acc,
        );
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.delta",
                 "item_id": "b", "delta": "two" }"#,
            &tx,
            &mut acc,
        );
        // Drain the two interim events.
        let _ = rx.try_recv().unwrap();
        let _ = rx.try_recv().unwrap();

        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.completed",
                 "item_id": "b", "transcript": "two done" }"#,
            &tx,
            &mut acc,
        );
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Transcript {
                text,
                item_id,
                is_final,
            } => {
                assert_eq!(item_id, "b");
                assert_eq!(text, "two done");
                assert!(is_final);
            }
            other => panic!("Expected item b final, got {other:?}"),
        }
        // Item a is untouched and still accumulating.
        assert_eq!(acc.get("a").map(String::as_str), Some("one"));
        assert!(!acc.contains_key("b"));
    }

    #[test]
    fn handle_failed_emits_error_and_clears_item() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        acc.insert("item_003".to_string(), "partial".to_string());
        // Verbatim failure shape from research §4.
        handle_server_message(
            r#"{ "type": "conversation.item.input_audio_transcription.failed",
                 "item_id": "item_003", "content_index": 0,
                 "error": { "type": "invalid_request_error", "code": "rate_limit_exceeded",
                            "message": "Rate limit reached", "param": null } }"#,
            &tx,
            &mut acc,
        );
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::RateLimited));
            }
            other => panic!("Expected Error, got {other:?}"),
        }
        assert!(!acc.contains_key("item_003"));
    }

    #[test]
    fn handle_top_level_error_frame() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        handle_server_message(
            r#"{ "type": "error",
                 "error": { "type": "server_error", "code": "internal",
                            "message": "Something went wrong", "param": null,
                            "event_id": "evt_1" } }"#,
            &tx,
            &mut acc,
        );
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::Internal));
            }
            other => panic!("Expected Error, got {other:?}"),
        }
    }

    #[test]
    fn invalid_json_emits_error() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        handle_server_message("not json", &tx, &mut acc);
        match rx.try_recv().unwrap() {
            OpenAiRealtimeEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::InvalidResponse));
            }
            other => panic!("Expected Error, got {other:?}"),
        }
    }

    #[test]
    fn informational_events_are_ignored() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        handle_server_message(r#"{"type":"session.updated","session":{}}"#, &tx, &mut acc);
        handle_server_message(
            r#"{"type":"input_audio_buffer.committed","item_id":"item_1"}"#,
            &tx,
            &mut acc,
        );
        handle_server_message(r#"{"type":"rate_limits.updated"}"#, &tx, &mut acc);
        assert!(
            rx.try_recv().is_err(),
            "informational events should not emit transcript/error events"
        );
    }

    #[test]
    fn empty_delta_not_emitted() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        handle_server_message(
            r#"{"type":"conversation.item.input_audio_transcription.delta",
                "item_id":"item_1","delta":""}"#,
            &tx,
            &mut acc,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn backoff_schedule_matches_spec() {
        // Shared crate-level ladder (review n2): fast head + cold-restart tail
        // (review m1).
        assert_eq!(backoff_for_attempt(1), Some(1));
        assert_eq!(backoff_for_attempt(4), Some(10));
        assert_eq!(backoff_for_attempt(5), Some(20));
        assert_eq!(backoff_for_attempt(11), None);
    }

    #[test]
    fn next_reconnect_step_increments_exactly_once_per_attempt() {
        assert_eq!(
            next_reconnect_step(0),
            ReconnectStep::Retry {
                attempt: 1,
                backoff_secs: 1
            }
        );
        assert_eq!(
            next_reconnect_step(1),
            ReconnectStep::Retry {
                attempt: 2,
                backoff_secs: 2
            }
        );
        // Continues into the cold-restart tail past attempt 4 (review m1).
        assert_eq!(
            next_reconnect_step(4),
            ReconnectStep::Retry {
                attempt: 5,
                backoff_secs: 20
            }
        );
        assert_eq!(
            next_reconnect_step(10),
            ReconnectStep::GiveUp { attempted: 10 }
        );
    }

    #[test]
    fn event_serialization_roundtrip() {
        let events = vec![
            OpenAiRealtimeEvent::Transcript {
                text: "hello".into(),
                item_id: "item_1".into(),
                is_final: true,
            },
            OpenAiRealtimeEvent::Error {
                message: websocket_diagnostic(Code::Internal),
            },
            OpenAiRealtimeEvent::Connected,
            OpenAiRealtimeEvent::Disconnected,
            OpenAiRealtimeEvent::Reconnecting {
                attempt: 2,
                backoff_secs: 2,
                reason: AsrReconnectReason::ConnectionLost,
            },
            OpenAiRealtimeEvent::Reconnected,
        ];

        for event in &events {
            let json = serde_json::to_string(event).unwrap();
            let parsed: Value = serde_json::from_str(&json).unwrap();
            assert!(parsed.get("type").is_some(), "tagged on type: {json}");
            // Round-trip back into the enum.
            let _back: OpenAiRealtimeEvent = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn transcript_event_tag_is_type() {
        let json = serde_json::to_value(OpenAiRealtimeEvent::Transcript {
            text: "hi".into(),
            item_id: "i".into(),
            is_final: false,
        })
        .unwrap();
        assert_eq!(json["type"], "transcript");
        assert_eq!(json["text"], "hi");
        assert_eq!(json["item_id"], "i");
        assert_eq!(json["is_final"], false);
    }

    // --- Finding openai_realtime.rs:265 — Connected only after session.updated ---

    #[test]
    fn session_updated_signals_readiness() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        let confirmed =
            handle_server_message(r#"{"type":"session.updated","session":{}}"#, &tx, &mut acc);
        assert_eq!(confirmed, ServerMessage::SessionUpdated);
        // The parser itself emits no event — the readiness event is the caller's
        // responsibility (so the once-only gating lives next to `connected`).
        assert!(
            rx.try_recv().is_err(),
            "parser must not emit a readiness event itself"
        );
    }

    #[test]
    fn session_created_does_not_signal_readiness() {
        let (tx, _rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        let confirmed =
            handle_server_message(r#"{"type":"session.created","session":{}}"#, &tx, &mut acc);
        assert_eq!(confirmed, ServerMessage::Continue);
    }

    #[test]
    fn non_session_messages_do_not_signal_readiness() {
        let (tx, _rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        // Transcript delta, error, informational, and unknown frames must all
        // leave the connection unchanged.
        assert_eq!(
            handle_server_message(
                r#"{"type":"conversation.item.input_audio_transcription.delta",
                "item_id":"i","delta":"hi"}"#,
                &tx,
                &mut acc,
            ),
            ServerMessage::Continue
        );
        assert_eq!(
            handle_server_message(
                r#"{"type":"error","error":{"message":"boom"}}"#,
                &tx,
                &mut acc,
            ),
            ServerMessage::Continue
        );
        assert_eq!(
            handle_server_message(r#"{"type":"rate_limits.updated"}"#, &tx, &mut acc,),
            ServerMessage::Continue
        );
        assert_eq!(
            handle_server_message("not json", &tx, &mut acc),
            ServerMessage::Continue
        );
    }

    /// Reproduces the `run_io` readiness gating in isolation: the readiness
    /// event (`Connected`/`Reconnected`) is emitted exactly once, only after a
    /// `session.updated`, and the `connected` flag flips at the same moment.
    #[test]
    fn readiness_event_emitted_once_after_session_updated() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut acc = HashMap::new();
        let connected = Arc::new(AtomicBool::new(false));
        let ready_event = OpenAiRealtimeEvent::Connected;
        let mut session_confirmed = false;

        // Mirror the run_io reader-arm gating logic.
        let mut feed = |text: &str| {
            if handle_server_message(text, &tx, &mut acc) == ServerMessage::SessionUpdated
                && !session_confirmed
            {
                session_confirmed = true;
                connected.store(true, Ordering::SeqCst);
                let _ = tx.send(ready_event.clone());
            }
        };

        // A transcript before session.updated must NOT mark connected.
        feed(
            r#"{"type":"conversation.item.input_audio_transcription.delta",
                 "item_id":"i","delta":"hi"}"#,
        );
        assert!(
            !connected.load(Ordering::SeqCst),
            "must not be connected before session.updated"
        );
        let _ = rx.try_recv().expect("interim transcript"); // drain the delta

        // First session.updated -> Connected emitted, connected flips true.
        feed(r#"{"type":"session.updated","session":{}}"#);
        assert!(connected.load(Ordering::SeqCst));
        assert!(matches!(
            rx.try_recv().unwrap(),
            OpenAiRealtimeEvent::Connected
        ));

        // A second session.updated must NOT emit a duplicate Connected.
        feed(r#"{"type":"session.updated","session":{}}"#);
        assert!(
            rx.try_recv().is_err(),
            "Connected must be emitted at most once per session"
        );
    }

    // --- Finding openai_realtime.rs:403 — Disconnected emitted at most once ---

    #[test]
    fn emit_disconnected_once_dedupes() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let guard = Arc::new(AtomicBool::new(false));

        // First caller wins and emits.
        assert!(emit_disconnected_once(&tx, &guard));
        // All subsequent callers (close() + session task) are no-ops.
        assert!(!emit_disconnected_once(&tx, &guard));
        assert!(!emit_disconnected_once(&tx, &guard));

        assert!(matches!(
            rx.try_recv().unwrap(),
            OpenAiRealtimeEvent::Disconnected
        ));
        assert!(
            rx.try_recv().is_err(),
            "exactly one Disconnected event must be sent"
        );
    }

    #[test]
    fn emit_disconnected_once_re_arms_per_session() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let guard = Arc::new(AtomicBool::new(false));

        assert!(emit_disconnected_once(&tx, &guard));
        assert!(matches!(
            rx.try_recv().unwrap(),
            OpenAiRealtimeEvent::Disconnected
        ));

        // connect() re-arms the guard for a fresh session.
        guard.store(false, Ordering::SeqCst);
        assert!(emit_disconnected_once(&tx, &guard));
        assert!(matches!(
            rx.try_recv().unwrap(),
            OpenAiRealtimeEvent::Disconnected
        ));
    }

    // --- Finding openai_realtime.rs:713 — in-flight command preserved ---

    /// Open a real in-process WebSocket and hand back the split writer (the
    /// exact `WsWriter` type `write_audio_cmd` takes) plus a handle to close the
    /// server side so writes fail deterministically.
    async fn connect_local_ws() -> (WsWriter, tokio::task::JoinHandle<()>) {
        let (url, server) = ws_fixture::spawn_server(|ws| async move {
            // Close the server end right away.
            let (mut w, _r) = ws.split();
            let _ = w.close().await;
        })
        .await;

        let ws_stream = ws_fixture::connect_client(&url).await;
        let (writer, _reader) = ws_stream.split();
        (writer, server)
    }

    #[tokio::test]
    async fn abandoned_audio_write_retires_one_chunk_without_replaying_it() {
        let (client, _nonreading_peer) = ws_fixture::backpressured_pair().await;
        let (mut writer, _reader) = client.split();
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let guard = allow_write_guard();
        let send = write_audio_cmd(
            &mut writer,
            &pending,
            &guard,
            AudioCmd::Chunk("a".repeat(1024 * 1024)),
        );
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());
        assert_eq!(pending.load(Ordering::SeqCst), 2);
        let outcome = tokio::time::timeout(Duration::from_secs(6), send)
            .await
            .expect("an undrained real write must terminate");
        assert!(matches!(outcome, Err(AudioWriteError::Abandoned(message))
            if message == websocket_diagnostic(Code::NetworkUnreachable)));
        assert_eq!(pending.load(Ordering::SeqCst), 1);
    }

    /// A successful write consumes the command and decrements the chunk backlog
    /// counter so `send_audio`'s cap stays accurate.
    #[tokio::test]
    async fn write_audio_cmd_decrements_chunk_on_success() {
        // Server stays open and drains frames so the write succeeds.
        let (url, server) = ws_fixture::spawn_server(|ws| async move {
            let (_w, mut r) = ws.split();
            // Read until the client closes.
            while let Some(Ok(msg)) = r.next().await {
                if msg.is_close() {
                    break;
                }
            }
        })
        .await;
        let ws_stream = ws_fixture::connect_client(&url).await;
        let (mut writer, _reader) = ws_stream.split();

        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let write_guard = allow_write_guard();
        let res = write_audio_cmd(
            &mut writer,
            &pending,
            &write_guard,
            AudioCmd::Chunk("YWJj".into()),
        )
        .await;
        assert!(res.is_ok(), "write to an open socket must succeed");
        assert_eq!(
            pending.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a successfully sent chunk must leave the backlog counter"
        );
        let _ = writer.close().await;
        let _ = server.await;
    }

    /// On a returned transport error the command is returned intact (`Err(cmd)`) so the
    /// session task can replay it on the reconnected socket — and the chunk
    /// counter is *not* decremented, so the held chunk still counts against the
    /// backlog cap. This is the core of the in-flight-loss finding.
    #[tokio::test]
    async fn write_audio_cmd_preserves_command_on_failure() {
        use std::sync::atomic::Ordering::Relaxed;
        let (mut writer, server) = connect_local_ws().await;
        // Ensure the server has closed before we attempt to write.
        let _ = server.await;
        // Seed the backlog high enough that no early *successful* write (each of
        // which legitimately decrements) underflows it before the failure path
        // is exercised. The first write may buffer locally; flush-on-next forces
        // the error, so loop until the closed-socket error is observed.
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(100));
        let write_guard = allow_write_guard();
        let mut last = Ok(());
        let mut count_before_fail = 0usize;
        for _ in 0..50 {
            // Snapshot the counter immediately *before* each call so we can
            // assert the failing call specifically leaves it untouched.
            count_before_fail = pending.load(Relaxed);
            last = write_audio_cmd(
                &mut writer,
                &pending,
                &write_guard,
                AudioCmd::Chunk("YWJj".into()),
            )
            .await;
            if last.is_err() {
                break;
            }
        }
        let returned = last.expect_err("write to a closed socket must eventually fail");
        // The exact command is handed back for replay.
        match returned {
            AudioWriteError::Unsent(AudioCmd::Chunk(b64), _) => assert_eq!(b64, "YWJj"),
            _ => panic!("expected the chunk to be preserved"),
        }
        // The *failing* call must not have decremented the counter: a held chunk
        // still counts toward the backlog cap and is never under-counted.
        assert_eq!(
            pending.load(Relaxed),
            count_before_fail,
            "a failed chunk write must not decrement the backlog counter"
        );
    }

    /// A failed `Commit` is likewise preserved — losing an utterance commit is
    /// the worst case the finding calls out (the trailing turn never finalizes).
    #[tokio::test]
    async fn write_audio_cmd_preserves_commit_on_failure() {
        let (mut writer, server) = connect_local_ws().await;
        let _ = server.await;
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_guard = allow_write_guard();
        let mut last = Ok(());
        for _ in 0..50 {
            last = write_audio_cmd(&mut writer, &pending, &write_guard, AudioCmd::Commit).await;
            if last.is_err() {
                break;
            }
        }
        let returned = last.expect_err("commit to a closed socket must eventually fail");
        assert!(
            matches!(returned, AudioWriteError::Unsent(AudioCmd::Commit, _)),
            "the utterance commit must be preserved for replay"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_blocked_policy_writes_no_audio_append_frame() {
        let (frame_tx, frame_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |websocket| async move {
            let _ = frame_tx.send(first_client_content_frame(websocket).await);
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = crossbeam_channel::bounded(16);
        let connected = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new(AsrSessionStop::default());
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let config = with_blocked_content_egress(test_config());
        let write_guard =
            AsrWsWriteGuard::new(OPENAI_REALTIME_ASR_PROVIDER, config.content_egress_policy);
        let ready_event = OpenAiRealtimeEvent::Connected;
        let mut pending_cmd = None;

        audio_tx
            .send(AudioCmd::Chunk("YWJj".into()))
            .expect("queue base64 audio");

        let disconnect = tokio::time::timeout(
            Duration::from_secs(1),
            run_io(
                RunIoCtx {
                    writer: &mut writer,
                    reader: &mut reader,
                    audio_rx: &mut audio_rx,
                    event_tx: &event_tx,
                    connected: &connected,
                    stop_signal: &stop_signal,
                    pending_chunks: &pending_chunks,
                    write_guard: &write_guard,
                    ready_event: &ready_event,
                    disconnected_emitted: &disconnected_emitted,
                    pending_cmd: &mut pending_cmd,
                    keepalive_interval: Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
                    ready_at: &mut Some(tokio::time::Instant::now()),
                    answers_pings: &mut false,
                    setup_timeout: SESSION_SETUP_TIMEOUT,
                },
                tokio::time::Instant::now,
            ),
        )
        .await
        .expect("run_io should exit after policy block");

        match disconnect {
            DisconnectKind::PolicyBlocked(message) => {
                assert_eq!(message, websocket_diagnostic(Code::PolicyBlocked));
                for forbidden in ["sk-private-realtime-key", "YWJj"] {
                    assert!(
                        !format!("{message:?} {message}").contains(forbidden),
                        "policy error leaked {forbidden}: {message}"
                    );
                }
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
            "blocked policy must prevent OpenAI Realtime audio content from reaching the socket"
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
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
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

        let handle = tokio::spawn(session_task(OpenAiRealtimeSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config(),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            disconnected_emitted,
            pending_chunks,
            reconnect_opener: Some(opener),
            run_io_entries: Some(Arc::clone(&run_io_entries)),
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Disconnected => {}
            other => panic!("expected initial Disconnected event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Reconnecting {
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
            OpenAiRealtimeEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::NetworkUnreachable));
            }
            other => panic!("expected reconnect failure error, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Reconnecting {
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
            "failed reconnect must stay in the reconnect ladder, not re-enter run_io with stale socket halves"
        );

        stop_signal.request(AsrStopReason::UserRequested);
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
                .all(|event| !matches!(event, OpenAiRealtimeEvent::Reconnected)),
            "cancel during backoff must not emit Reconnected"
        );

        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_task_successful_reconnect_rearms_disconnected_guard_after_readiness() {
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
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_io_entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (text_frames_tx, mut text_frames_rx) =
            tokio::sync::mpsc::unbounded_channel::<Vec<String>>();

        let opener: ReconnectOpener = {
            let opener_calls = Arc::clone(&opener_calls);
            Arc::new(move |config| {
                let opener_calls = Arc::clone(&opener_calls);
                let text_frames_tx = text_frames_tx.clone();
                Box::pin(async move {
                    opener_calls.fetch_add(1, Ordering::SeqCst);
                    let (url, _server) = ws_fixture::spawn_server(move |mut websocket| async move {
                        let mut text_frames = Vec::new();
                        while let Some(frame) = websocket.next().await {
                            match frame.expect("reconnected OpenAI server frame") {
                                Message::Text(text) => {
                                    let text = text.to_string();
                                    let message_type = serde_json::from_str::<Value>(&text)
                                        .ok()
                                        .and_then(|value| {
                                            value
                                                .get("type")
                                                .and_then(Value::as_str)
                                                .map(str::to_string)
                                        });
                                    text_frames.push(text);
                                    match message_type.as_deref() {
                                        Some("session.update") => {
                                            websocket
                                                .send(Message::Text(
                                                    r#"{"type":"session.updated","session":{}}"#
                                                        .into(),
                                                ))
                                                .await
                                                .expect("send session.updated");
                                            websocket
                                                .send(Message::Text(
                                                    r#"{"type":"conversation.item.input_audio_transcription.delta","item_id":"reconnected_item","delta":"reconnected partial"}"#
                                                        .into(),
                                                ))
                                                .await
                                                .expect("send transcript delta");
                                            websocket
                                                .send(Message::Text(
                                                    r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"reconnected_item","transcript":"reconnected final"}"#
                                                        .into(),
                                                ))
                                                .await
                                                .expect("send final transcript");
                                        }
                                        Some("input_audio_buffer.commit") => break,
                                        _ => {}
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        let _ = text_frames_tx.send(text_frames);
                    })
                    .await;

                    let socket = ws_fixture::connect_client(&url).await;
                    let (mut writer, reader) = socket.split();
                    let update = session_update_payload(&config).to_string();
                    AsrWsWriteGuard::new(
                        OPENAI_REALTIME_ASR_PROVIDER,
                        config.content_egress_policy,
                    )
                    .send_text(&mut writer, AsrTransportPayloadKind::SessionJson, update)
                    .await
                    .map_err(|error| websocket_write_error(&error))?;

                    Ok((writer, reader))
                })
            })
        };

        let handle = tokio::spawn(session_task(OpenAiRealtimeSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config(),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            disconnected_emitted,
            pending_chunks: Arc::clone(&pending_chunks),
            reconnect_opener: Some(opener),
            run_io_entries: Some(Arc::clone(&run_io_entries)),
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Disconnected => {}
            other => panic!("expected initial Disconnected event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Reconnecting {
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
            OpenAiRealtimeEvent::Reconnected => {}
            other => panic!("expected readiness-gated Reconnected event, got {other:?}"),
        }
        assert!(
            connected.load(Ordering::SeqCst),
            "session.updated after reconnect must mark the session connected"
        );

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Transcript {
                text,
                is_final,
                item_id,
            } => {
                assert_eq!(item_id, "reconnected_item");
                assert_eq!(text, "reconnected partial");
                assert!(!is_final);
            }
            other => panic!("expected interim transcript after reconnect, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Transcript {
                text,
                is_final,
                item_id,
            } => {
                assert_eq!(item_id, "reconnected_item");
                assert_eq!(text, "reconnected final");
                assert!(is_final);
            }
            other => panic!("expected final transcript after reconnect, got {other:?}"),
        }

        pending_chunks.store(1, Ordering::SeqCst);
        audio_tx
            .send(AudioCmd::Chunk("YWJj".into()))
            .expect("queue audio after reconnect");
        audio_tx.send(AudioCmd::Stop).expect("queue stop");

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
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            OpenAiRealtimeEvent::Disconnected => {}
            other => panic!("expected final Disconnected after clean stop, got {other:?}"),
        }

        let text_frames = tokio::time::timeout(Duration::from_secs(1), text_frames_rx.recv())
            .await
            .expect("reconnected server should report text frames")
            .expect("reconnected server sender dropped");
        assert!(
            text_frames
                .iter()
                .any(|frame| frame.contains(r#""type":"session.update""#)),
            "fake reconnect opener must send session.update before readiness"
        );
        assert!(
            text_frames.iter().any(
                |frame| frame.contains(r#""type":"input_audio_buffer.append""#)
                    && frame.contains(r#""audio":"YWJj""#)
            ),
            "reconnected socket should receive the queued audio append"
        );
        assert!(
            text_frames
                .iter()
                .any(|frame| frame.contains(r#""type":"input_audio_buffer.commit""#)),
            "stop should commit the trailing utterance on the reconnected socket"
        );

        tokio::time::timeout(Duration::from_secs(1), initial_server)
            .await
            .expect("initial server task should finish")
            .expect("initial server task panicked");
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
            let (url, server) = ws_fixture::spawn_server(|mut socket| async move {
                socket
                    .send(Message::Text(
                        r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"item_1","transcript":"no room"}"#.into(),
                    ))
                    .await
                    .unwrap();
                let mut closed = false;
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(message, Message::Close(_)) {
                        closed = true;
                        break;
                    }
                }
                closed
            })
            .await;
            let (writer, reader) = open_ws_url(&test_config(), &url).await.unwrap();
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();

            let mut client = OpenAiRealtimeClient::new(test_config());
            client.connected.store(true, Ordering::SeqCst);
            // The consumer has stalled: its queue is full and nobody reads.
            while client
                .event_tx
                .try_send(OpenAiRealtimeEvent::Connected)
                .is_ok()
            {}
            let dropped = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (handle, delivery) = crate::asr::spawn_session(
                &tokio::runtime::Handle::current(),
                client.event_tx.clone(),
                Arc::clone(&client.stop_signal),
                "OpenAiRealtimeClient",
                {
                    let dropped = Arc::clone(&dropped);
                    let mut take_back = disconnected_dropped(&client.disconnected_emitted);
                    move |event: &OpenAiRealtimeEvent| {
                        take_back(event);
                        dropped
                            .lock()
                            .unwrap()
                            .push(matches!(event, OpenAiRealtimeEvent::Transcript { .. }));
                    }
                },
                {
                    let connected = Arc::clone(&client.connected);
                    let stop_signal = Arc::clone(&client.stop_signal);
                    let pending_chunks = Arc::clone(&client.pending_chunks);
                    let disconnected_emitted = Arc::clone(&client.disconnected_emitted);
                    move |event_tx| {
                        session_task(OpenAiRealtimeSessionCtx {
                            writer,
                            reader,
                            audio_rx,
                            config: test_config(),
                            event_tx,
                            connected,
                            stop_signal,
                            pending_chunks,
                            disconnected_emitted,
                            reconnect_opener: None,
                            run_io_entries: None,
                        })
                    }
                },
            );
            client.audio_tx = Some(audio_tx);
            client._session_handle = Some(handle);
            client.delivery = Some(delivery.clone());
            // The session has read the provider's transcript and has nowhere
            // to put it: the event is staged and undelivered before the
            // stop.
            delivery.until_waiting().await;

            let end = client.close().await;
            assert_eq!(
                end,
                crate::shared_runtime::TaskEnd::Undelivered,
                "the stop sequence ran and the consumer never took the events"
            );
            assert!(client._session_handle.is_none(), "the session task is gone");
            assert_eq!(
                dropped.lock().unwrap().first(),
                Some(&true),
                "the transcript sent before the stop was held, then dropped at the deadline"
            );
            assert!(
                !client.disconnected_emitted.load(Ordering::SeqCst),
                "`Disconnected` did not reach the consumer and is not marked as delivered"
            );
            assert!(
                server.await.expect("the server did not panic"),
                "the stop went out on the wire as a close"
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
        let mut client = OpenAiRealtimeClient::new(test_config());
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        client._session_handle = Some(task);

        let first = tokio::time::timeout(Duration::from_millis(10), client.close()).await;
        assert!(first.is_err(), "the first close is cancelled part-way");
        assert!(client._session_handle.is_some(), "the task is still owned");

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Cancelled
        );
        assert!(client._session_handle.is_none());
        dropped.await.expect("the second close ended the task");
    }

    /// With the queue full and a task that never ends, `close` takes its one
    /// bound and no longer: the task is cancelled, and the terminal event
    /// that found no room is not waited for past the same deadline.
    #[tokio::test(start_paused = true)]
    async fn close_keeps_to_one_deadline_when_nothing_can_be_delivered() {
        let mut client = OpenAiRealtimeClient::new(test_config());
        while client
            .event_tx
            .try_send(OpenAiRealtimeEvent::Connected)
            .is_ok()
        {}
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        client._session_handle = Some(task);

        let started = tokio::time::Instant::now();
        let end = client.close().await;
        assert_eq!(end, crate::shared_runtime::TaskEnd::Cancelled);
        assert!(
            started.elapsed() <= crate::shared_runtime::SESSION_CLOSE_TIMEOUT,
            "close took {:?}",
            started.elapsed()
        );
        assert!(
            !client.disconnected_emitted.load(Ordering::SeqCst),
            "`Disconnected` is still owed"
        );
        dropped.await.expect("the session task was cancelled");
    }

    /// The first `close` is dropped while it waits for room to report
    /// `Disconnected`. The event is not in the queue, so it is not marked as
    /// delivered, and the next `close` reports it: exactly once.
    #[tokio::test(start_paused = true)]
    async fn a_close_cancelled_while_it_reports_disconnected_reports_it_on_the_next_close() {
        let mut client = OpenAiRealtimeClient::new(test_config());
        while client
            .event_tx
            .try_send(OpenAiRealtimeEvent::Connected)
            .is_ok()
        {}

        let first = tokio::time::timeout(Duration::from_millis(10), client.close()).await;
        assert!(
            first.is_err(),
            "the first close is dropped while it waits for room"
        );

        // The consumer reads again.
        assert!(
            client
                .event_rx
                .try_iter()
                .all(|event| event == OpenAiRealtimeEvent::Connected)
        );
        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Finished
        );
        let seen: Vec<_> = client.event_rx.try_iter().collect();
        assert_eq!(
            seen,
            vec![OpenAiRealtimeEvent::Disconnected],
            "exactly one Disconnected after the second close"
        );

        // And a third reports nothing more.
        client.close().await;
        assert!(client.event_rx.try_recv().is_err());
    }

    /// A stop from the caller's side does not put `Disconnected` ahead of
    /// events the session sent earlier that the consumer has not taken yet.
    #[test]
    fn a_stop_does_not_report_disconnected_ahead_of_events_still_on_their_way() {
        let mut client = OpenAiRealtimeClient::new(test_config());
        let (events, outbox) = crate::session_events::outbox();
        client.delivery = Some(outbox.state(&events));
        events
            .send(OpenAiRealtimeEvent::Transcript {
                text: "earlier".into(),
                item_id: "item".into(),
                is_final: true,
            })
            .unwrap();

        client.request_stop();
        assert!(
            client.event_rx.try_recv().is_err(),
            "nothing overtakes the event that is still waiting"
        );
        assert!(
            !client.disconnected_emitted.load(Ordering::SeqCst),
            "the terminal event is still owed, to follow it"
        );

        // With nothing waiting, the same stop reports it at once.
        let mut client = OpenAiRealtimeClient::new(test_config());
        let (events, outbox) = crate::session_events::outbox();
        client.delivery = Some(outbox.state(&events));
        client.request_stop();
        assert_eq!(
            client.event_rx.try_recv(),
            Ok(OpenAiRealtimeEvent::Disconnected)
        );
    }

    #[test]
    fn a_stop_reports_disconnected_once_when_the_consumer_has_room() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let guard = Arc::new(AtomicBool::new(false));
        assert!(try_emit_disconnected_once(&tx, &guard));
        assert!(!try_emit_disconnected_once(&tx, &guard));
        assert_eq!(rx.try_recv(), Ok(OpenAiRealtimeEvent::Disconnected));

        // With no room the guard stays open for whoever reports it next.
        let guard = Arc::new(AtomicBool::new(false));
        tx.try_send(OpenAiRealtimeEvent::Connected).unwrap();
        assert!(!try_emit_disconnected_once(&tx, &guard));
        assert!(!guard.load(Ordering::SeqCst));
    }
}
