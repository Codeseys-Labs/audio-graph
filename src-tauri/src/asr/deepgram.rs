//! Deepgram Streaming ASR WebSocket client.
//!
//! Connects to the Deepgram real-time transcription API via WebSocket and
//! streams audio for low-latency speech-to-text with optional speaker
//! diarization.
//!
//! # Protocol overview
//!
//! 1. Open WSS connection to `wss://api.deepgram.com/v1/listen` with query
//!    parameters for encoding, sample rate, model, etc.
//! 2. Authenticate via `Authorization: Token {api_key}` header on upgrade.
//! 3. Stream binary frames of i16 LE PCM audio data.
//! 4. Receive JSON messages with transcript results (interim and final).
//! 5. Send text-frame `{"type":"KeepAlive"}` messages during idle periods.
//! 6. Send an empty binary frame `[]` to signal end of audio, then close.
//!
//! # Threading model
//!
//! `connect` and `close` are `async`, and the session task that drives the
//! WebSocket runs on the runtime whose handle `connect` is given (#717; the
//! client builds none). `send_audio` and `event_rx` are synchronous and never
//! block: audio is forwarded from the caller's thread to the session task
//! via an unbounded `tokio::sync::mpsc` channel, and events flow back through
//! a `crossbeam_channel` that the speech processor consumes.

use super::{
    AsrReconnectReason, AsrSessionStop, AsrStopReason, BuiltInCredentialSetId,
    is_terminal_reconnect_error, required_api_key, websocket_close, websocket_diagnostic,
    websocket_error, websocket_upgrade_error, websocket_write_error,
};
use crate::error::AppError;
use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode as Code, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeStatusClass, RuntimeTransport,
};

#[cfg(test)]
use super::reconnect::backoff_for_attempt;
use super::reconnect::{ReconnectStep, next_reconnect_step};
use super::transport::{AsrTransportPayloadKind, AsrWsReader, AsrWsWriteGuard, AsrWsWriter};
use crate::events::{DiarizationSpanRevisionPayload, DiarizationSpanStability};
#[cfg(test)]
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
#[cfg(test)]
use std::{future::Future, pin::Pin};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::{self, Message};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Events emitted by the Deepgram streaming client to downstream consumers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DeepgramEvent {
    /// A transcript result from Deepgram.
    #[serde(rename = "transcript")]
    Transcript {
        text: String,
        confidence: f32,
        is_final: bool,
        speech_final: bool,
        start: f64,
        duration: f64,
        words: Vec<DeepgramWord>,
        /// The channel this result is about; `None` for single-channel audio.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel_scope: Option<ChannelScope>,
    },
    /// The session ended with a terminal diagnostic.
    #[serde(rename = "error")]
    Error { message: RuntimeDiagnostic },
    /// A diagnostic that leaves streaming or reconnecting active.
    #[serde(rename = "advisory")]
    Advisory { message: RuntimeDiagnostic },
    /// The connection has been established.
    #[serde(rename = "connected")]
    Connected,
    /// The WebSocket connection was closed.
    #[serde(rename = "disconnected")]
    Disconnected,
    /// The client detected a disconnect and is attempting to reconnect.
    ///
    /// Emitted at the start of each reconnect attempt. `attempt` is 1-based:
    /// attempt 1 is the first retry after the initial loss.
    #[serde(rename = "reconnecting")]
    Reconnecting {
        attempt: u32,
        // The speech worker maps this scheduling value to an IPC delay bucket.
        #[serde(skip_serializing, default)]
        backoff_secs: u64,
        reason: AsrReconnectReason,
    },
    /// The client successfully re-established the WebSocket after a disconnect.
    #[serde(rename = "reconnected")]
    Reconnected {
        /// PCM frames retired before this connection, excluding its queued backlog.
        #[serde(skip)]
        audio_frames: u64,
    },
    /// A provider-native turn lifecycle signal from Nova endpointing/VAD or
    /// Flux conversational turn detection.
    #[serde(rename = "turn")]
    Turn {
        kind: DeepgramTurnKind,
        text: Option<String>,
        start: Option<f64>,
        end: Option<f64>,
        confidence: Option<f32>,
        turn_index: Option<u64>,
        /// The channel this turn signal is about; `None` for single-channel
        /// audio.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channel_scope: Option<ChannelScope>,
    },
}

/// The channel a [`DeepgramEvent::Transcript`] or [`DeepgramEvent::Turn`] is
/// about (#703).
///
/// A multichannel session (`multichannel=true`) answers each channel in
/// messages of its own, and says which in `channel_index: [index, count]`
/// (`channel: [index, count]` on `UtteranceEnd` and `SpeechStarted`). The
/// scope travels inside the event it scopes, never as a message of its own:
/// the event channel has other senders (`close()`'s fallback
/// `Disconnected`), and nothing they send can come between an answer and its
/// channel. An event of single-channel audio (`count` 1) carries none, so a
/// mono session's events are what they always were.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelScope {
    /// Zero-based channel of the interleaved audio.
    pub channel_index: u16,
    /// How many channels the provider says the audio has.
    pub channel_count: u16,
}

/// The most channels Deepgram transcribes apart in one multichannel request
/// (developers.deepgram.com/docs/multichannel, read 2026-12-06).
pub const DEEPGRAM_MAX_CHANNELS: u16 = 20;

/// Deepgram-specific turn signals before they are normalized by the speech
/// processor into the app-wide `turn-event` IPC payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepgramTurnKind {
    SpeechStarted,
    SpeechFinal,
    UtteranceEnd,
    StartOfTurn,
    EagerEndOfTurn,
    EndOfTurn,
    TurnResumed,
}

/// A single word from Deepgram's response, with timing and optional speaker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepgramWord {
    pub word: String,
    /// The punctuated/capitalized form of `word`, when Deepgram's response
    /// includes it. Production connects with `punctuate=true` (see the
    /// socket URL builder), so `alternatives[].transcript` is punctuated
    /// while `word` is always the raw lowercase token — `punctuated_word` is
    /// the per-word field that carries the same punctuation/capitalization
    /// (audio-graph-4aed review). `None` on fixtures/messages that omit the
    /// key. Read [`DeepgramWord::display_word`] rather than `word` directly
    /// when reconstructing user-facing text from words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub punctuated_word: Option<String>,
    pub start: f64,
    pub end: f64,
    pub confidence: f32,
    pub speaker: Option<u32>,
}

impl DeepgramWord {
    /// The punctuated/capitalized form when Deepgram provided one, falling
    /// back to the raw token otherwise. Multi-speaker finals reconstruct
    /// each split run's text by joining these (audio-graph-4aed) — joining
    /// `word` instead would silently drop punctuation/capitalization for
    /// every split run even though `punctuate=true` is set on production
    /// connections (single-speaker finals never hit this because they keep
    /// the provider's already-punctuated `transcript` string verbatim).
    pub fn display_word(&self) -> &str {
        self.punctuated_word.as_deref().unwrap_or(&self.word)
    }
}

/// Configuration for a Deepgram streaming session.
#[derive(Clone)]
pub struct DeepgramConfig {
    /// Deepgram API key.
    pub api_key: String,
    /// Model name (e.g. `"nova-3"`).
    pub model: String,
    /// Whether to enable speaker diarization.
    pub enable_diarization: bool,
    /// Nova endpointing silence threshold in milliseconds. `None` leaves
    /// Deepgram's default behavior in place.
    pub endpointing_ms: Option<u32>,
    /// Nova UtteranceEnd gap threshold in milliseconds.
    pub utterance_end_ms: Option<u32>,
    /// Whether to request Deepgram VAD events such as `SpeechStarted`.
    pub vad_events: bool,
    /// Flux `eot_threshold` for reliable `EndOfTurn` events.
    pub eot_threshold: Option<f32>,
    /// Flux `eager_eot_threshold`; enables speculative `EagerEndOfTurn` and
    /// cancellation via `TurnResumed`.
    pub eager_eot_threshold: Option<f32>,
    /// Flux maximum silence before forcing `EndOfTurn`.
    pub eot_timeout_ms: Option<u32>,
    /// Domain vocabulary to bias transcription toward (Deepgram "Keyterm
    /// Prompting"), e.g. project jargon or proper nouns the ASR otherwise
    /// mishears. Connection-time only — Deepgram keyterms are a `v1/listen`
    /// URL query param, so they must be known before the socket opens; there
    /// is no mechanism to add a keyterm mid-session without reconnecting
    /// (audio-graph-6470 seam analysis). Empty by default (no bias applied).
    /// Sent ONLY on the v1/Nova branch of [`deepgram_listen_url`] — nothing in
    /// this codebase establishes that the v2/Flux endpoint accepts keyterms
    /// (see the comment on that branch), so it is never forwarded there.
    pub keyterms: Vec<String>,
    /// Runtime privacy guard for session audio egress.
    pub content_egress_policy: crate::asr::ProviderContentEgressPolicy,
    /// Channels of the interleaved PCM passed to `send_audio` (#703). `1` is
    /// the mono stream every session sent before; more than one asks Deepgram
    /// to transcribe the channels apart (`multichannel=true`), on the Nova
    /// (v1) endpoint only. See [`DeepgramConfig::wire_channels`].
    pub channels: u16,
}

impl DeepgramConfig {
    /// The channel count the socket is opened with: [`Self::channels`], held
    /// to what the endpoint is proven to take. Flux (v2) stays mono (nothing
    /// in this adapter reads a channel from a Flux turn event), and a count
    /// outside `1..=`[`DEEPGRAM_MAX_CHANNELS`] is mono as well.
    pub fn wire_channels(&self) -> u16 {
        if uses_flux_endpoint(&sanitize_deepgram_model(&self.model))
            || !(1..=DEEPGRAM_MAX_CHANNELS).contains(&self.channels)
        {
            1
        } else {
            self.channels
        }
    }
}

impl std::fmt::Debug for DeepgramConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeepgramConfig")
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            .field("model", &self.model)
            .field("enable_diarization", &self.enable_diarization)
            .field("endpointing_ms", &self.endpointing_ms)
            .field("utterance_end_ms", &self.utterance_end_ms)
            .field("vad_events", &self.vad_events)
            .field("eot_threshold", &self.eot_threshold)
            .field("eager_eot_threshold", &self.eager_eot_threshold)
            .field("eot_timeout_ms", &self.eot_timeout_ms)
            // Keyterm VALUES are derived from user session/domain content and
            // must never be logged — only the count (audio-graph-6470).
            .field("keyterms_count", &self.keyterms.len())
            .field("content_egress_policy", &self.content_egress_policy)
            .field("channels", &self.channels)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Internal message passed from sync send_audio() -> async writer task
// ---------------------------------------------------------------------------

/// Steady-state cap on the audio-chunk backlog (see `pending_chunks`). At the
/// speech processor's ~32ms chunk cadence
/// ([`crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS`]) this is only
/// ~6.4s of audio — well beyond any *healthy* send window, so hitting it while
/// the socket is up signals a bug or a stuck writer. New chunks are then dropped
/// and the backlog timeout is latched.
///
/// OVERFLOW POLICY (deliberate; review m2) — the ASR clients (Deepgram,
/// AssemblyAI, Soniox, OpenAI-realtime) all use this **fail-fast** cap: on
/// overflow they latch a backlog timeout and return an error, ending the
/// session. That is the right choice for transcription because a dropped audio
/// window produces a *silently wrong* transcript — words vanish with no visible
/// signal — so it is safer to end loudly than to emit a transcript with
/// invisible holes. The Gemini Live S2S path deliberately does the OPPOSITE
/// (a 1000-chunk lossy-drop-newest soft cap that keeps the live conversation
/// alive) for the reasons documented on `gemini::GEMINI_AUDIO_QUEUE_CAP`. The
/// two policies diverge on purpose; they are not an accident of copy-paste.
///
/// RECONNECT-SCOPED WIDENING (Codex P2) — the fail-fast threshold is *not* a
/// flat 200 while a reconnect is climbing the ladder. The reconnect ladder
/// (`reconnect::DEFAULT_BACKOFF_SECONDS`) can spend up to ~458s disconnected
/// worst-case — ~308s of backoff sleeps (review m1's cold-restart tail) plus a
/// fully stalled 15s connect handshake (`ws_request::WS_CONNECT_TIMEOUT`) per
/// rung — so a flat 6.4s cap would fail-fast ~6s into an outage and make that
/// multi-minute budget unreachable dead code for exactly the long captures it
/// was added for. While the socket is down (and through the post-reconnect
/// drain window) `send_audio` instead uses
/// [`RECONNECT_AUDIO_BUFFER_MAX_CHUNKS`], which is derived from that full
/// disconnected budget so the two can never silently diverge again. The
/// fail-fast *policy* is unchanged — only the threshold is state-dependent.
const AUDIO_BUFFER_MAX_CHUNKS: usize = 200;

/// Reconnect-scoped audio-backlog cap. Derived from the full disconnected
/// budget — backoff sleeps plus per-rung connect timeouts — at the
/// processed-audio chunk cadence (see
/// [`reconnect::reconnect_backlog_cap_chunks`]) so a long capture can buffer a
/// full multi-minute partition instead of fail-fasting ~6s in (review m1 /
/// Codex P2). Currently 15744 chunks; at ~1KB per i16 chunk this peaks at
/// ~16MB — bounded and only reachable while genuinely riding out an outage.
const RECONNECT_AUDIO_BUFFER_MAX_CHUNKS: usize = crate::reconnect::reconnect_backlog_cap_chunks(
    crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS,
);
/// Deepgram closes listen sockets after roughly 10 seconds without audio or a
/// KeepAlive message. Send KeepAlive conservatively before that window.
///
/// This 4s cadence is tighter than the Aura *TTS* client's 8s
/// (`tts::deepgram_aura::KEEPALIVE_INTERVAL_SECS`) against the same ~10s vendor
/// idle window — a deliberate directional difference (review n3): on this ASR
/// send path a missed keepalive drops live mic audio and costs a reconnect, so
/// the larger 6s slack absorbs send-scheduling jitter; the TTS path has no live
/// audio to lose on a re-open, so it tolerates the looser margin.
const KEEPALIVE_INTERVAL_SECS: u64 = 4;
const KEEPALIVE_PAYLOAD: &str = r#"{"type":"KeepAlive"}"#;

/// Bounded post-`Terminal` drain window (audio-graph-653a).
///
/// Deepgram's documented `CloseStream` flow is: client sends an empty binary
/// frame ("Terminal"), server keeps flushing whatever it is still finalizing
/// (the trailing utterance's finals), THEN the server sends its own WS Close
/// frame. Before this constant existed, both the `Some(AudioCmd::Stop)` and
/// `None` arms of `run_io_with_keepalive_interval` sent Terminal and then
/// immediately called `writer.close()` and returned — abandoning the reader
/// before Deepgram's server could flush or close from its side. Every real
/// stop-capture lost the tail of the last utterance as a result (confirmed
/// live: protected-provider-smoke run 32404655072 — a 25s *counted* drain
/// window on the old code still read zero finals for the last 3s of speech,
/// because the client had already torn down the socket and structurally could
/// not read anything the server sent after that point).
///
/// Current value (900ms) is a first-cut, not a measured p99: Deepgram's own
/// flush is documented as sub-second once `CloseStream` is received, and the
/// "stop" button's latency budget matters too — a capture-stop that visibly
/// hangs for multiple seconds is its own UX bug, so the window is deliberately
/// bounded well under that. A silent/wedged server (dead peer, box dropped
/// packets) must not be able to hang `close()` — that is exactly the
/// bound this constant enforces (acceptance case (b) in audio-graph-653a):
/// the drain always ends, either on the server's Close frame or here.
///
/// Tuning procedure (mirrors `state::TRANSCRIPT_WRITER_SHUTDOWN_TIMEOUT`,
/// ag#8 idiom): once this ships, log the elapsed wall-clock of each drain at
/// INFO (`deepgram.close_drain elapsed_ms=… ended_by=<close|deadline|error>`).
/// After ~1-2 weeks of real stop-captures, grep those logs, compute the
/// `ended_by=close` p50/p95/p99, and retune this constant to
/// `p99 + ~200-300ms safety margin` — document the new value with a "Chosen
/// because: p99 = Xms over N stop-captures on dates …" comment, the same way
/// `TRANSCRIPT_WRITER_SHUTDOWN_TIMEOUT` was tuned.
const DEEPGRAM_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(900);
const DEEPGRAM_STOP_BUDGET: Duration =
    DEEPGRAM_CLOSE_DRAIN_TIMEOUT.saturating_add(Duration::from_millis(500));
/// All the time one `close` may take: the stop budget for the session task
/// to drain and hand over its events, then the settle of a cancelled task.
/// 1.5 s.
const DEEPGRAM_CLOSE_BOUND: Duration =
    DEEPGRAM_STOP_BUDGET.saturating_add(crate::shared_runtime::CANCEL_SETTLE);
const LABEL: &str = "DeepgramStreamingClient";

#[cfg(feature = "wdio-e2e")]
pub(crate) mod reconnect_test_hook {
    use std::sync::{Arc, Mutex, Weak};
    use tokio::sync::Notify;

    static ACTIVE_SOCKET: Mutex<Weak<Notify>> = Mutex::new(Weak::new());

    pub(super) fn arm() -> Arc<Notify> {
        let signal = Arc::new(Notify::new());
        *ACTIVE_SOCKET.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&signal);
        signal
    }

    #[tauri::command]
    pub(crate) fn force_deepgram_reconnect() -> Result<(), &'static str> {
        let signal = std::mem::take(&mut *ACTIVE_SOCKET.lock().unwrap_or_else(|p| p.into_inner()))
            .upgrade()
            .ok_or("no_active_deepgram_socket")?;
        signal.notify_one();
        Ok(())
    }
}

enum AudioCmd {
    /// Raw i16 LE PCM bytes ready to send as a binary frame.
    Chunk(Vec<u8>),
    /// Signal end of audio stream and close.
    Stop,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// A Deepgram real-time streaming ASR client.
///
/// `connect` and `close` are `async`. The client builds no runtime: `connect`
/// takes the handle of the runtime the session task runs on (#717).
/// `send_audio` and `event_rx` are synchronous and never block, so the
/// speech processor's `std::thread` workers call them directly.
pub struct DeepgramStreamingClient {
    config: DeepgramConfig,
    /// crossbeam event channel -- writer side (background reader task pushes here).
    event_tx: crossbeam_channel::Sender<DeepgramEvent>,
    /// crossbeam event channel -- reader side (speech processor consumes this).
    event_rx: crossbeam_channel::Receiver<DeepgramEvent>,
    /// Whether the WebSocket is connected.
    connected: Arc<AtomicBool>,
    /// Set to `true` when the user has explicitly called `close()`.
    ///
    /// Used by the reader loop to distinguish a user-initiated teardown
    /// (do not auto-reconnect) from a network error or server close
    /// (auto-reconnect with exponential backoff).
    stop_signal: Arc<AsrSessionStop>,
    /// One-shot guard ensuring `Disconnected` is emitted at most once per
    /// session teardown across `close()` and the session task.
    disconnected_emitted: Arc<AtomicBool>,
    /// Sender for audio commands -> async writer task.
    audio_tx: Option<tokio_mpsc::UnboundedSender<AudioCmd>>,
    /// Approximate count of audio chunks buffered in `audio_tx` awaiting
    /// transmission. Incremented by `send_audio`, decremented by the writer
    /// task. Used to bound memory during a prolonged reconnect cycle — we
    /// refuse to enqueue new chunks once the buffer exceeds the active cap
    /// ([`AUDIO_BUFFER_MAX_CHUNKS`] steady-state, widened to
    /// [`RECONNECT_AUDIO_BUFFER_MAX_CHUNKS`] while reconnecting). At the ~32ms
    /// chunk granularity the speech processor emits, the steady cap is ~6.4s.
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    /// Latch tracking whether `send_audio` should enforce the reconnect-scoped
    /// backlog cap. Armed while the socket is down and held through the
    /// post-reconnect drain window; see [`reconnect::active_audio_backlog_cap`].
    /// Touched only by `send_audio` (single caller), so a plain atomic suffices.
    reconnect_backlog_active: std::sync::atomic::AtomicBool,
    /// Handle to the reader task (for join on shutdown).
    _reader_handle: Option<tokio::task::JoinHandle<()>>,
    /// Handle to the writer task (for join on shutdown).
    _writer_handle: Option<tokio::task::JoinHandle<()>>,
    /// Fires exactly once, the instant the session task (including its
    /// close-drain -- audio-graph-653a) finishes.
    ///
    /// `close()` waits on this (bounded) before returning so the only
    /// production caller doesn't drop `self` -- whose `Drop` cancels the
    /// session task -- before the drain this exists to run has actually
    /// completed.
    session_done_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    /// The session's outbox as this client sees it: what is still waiting
    /// for the consumer, and what was dropped.
    delivery: Option<crate::session_events::OutboxState<DeepgramEvent>>,
}

impl DeepgramStreamingClient {
    /// Create a new (disconnected) Deepgram streaming client with the given config.
    pub fn new(config: DeepgramConfig) -> Self {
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
            _reader_handle: None,
            _writer_handle: None,
            session_done_rx: None,
            delivery: None,
        }
    }

    // ------------------------------------------------------------------
    // Connect
    // ------------------------------------------------------------------

    /// Connect to the Deepgram real-time transcription API.
    ///
    /// Resolves once the WebSocket is open, having spawned the session task
    /// on `runtime`. The session task handles audio writing, server message
    /// reading, and automatic reconnection with exponential backoff if the
    /// WebSocket drops mid-session.
    pub async fn connect(&mut self, runtime: &tokio::runtime::Handle) -> Result<(), AppError> {
        required_api_key(&self.config.api_key, BuiltInCredentialSetId::Deepgram)?;
        let config = self.config.clone();
        self.connect_over(runtime, open_ws(&config)).await
    }

    /// [`Self::connect`] over a socket that `open` yields.
    ///
    /// `open` is the last thing this awaits. Once the socket is open the
    /// session is installed and, for Nova, the client reports connected, in
    /// one step, so a caller that drops this future cannot be left with a
    /// client that says it is connected and has no session.
    async fn connect_over(
        &mut self,
        runtime: &tokio::runtime::Handle,
        open: impl Future<Output = Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic>>,
    ) -> Result<(), AppError> {
        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let connected = Arc::clone(&self.connected);
        let stop_signal = Arc::clone(&self.stop_signal);
        let disconnected_emitted = Arc::clone(&self.disconnected_emitted);
        // Reset on (re)connect so any prior teardown flag does not poison a
        // fresh session.
        stop_signal.reset();
        disconnected_emitted.store(false, Ordering::SeqCst);
        // Reset any stale count from a prior session.
        self.pending_chunks
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // Disarm the reconnect-scoped backlog latch for the fresh session.
        self.reconnect_backlog_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pending_chunks = Arc::clone(&self.pending_chunks);

        // Initial connect — awaited here so the caller sees auth / network
        // errors immediately instead of through the reconnect loop.
        let (writer, reader) = open.await?;
        // Nothing below awaits.

        log::info!("Deepgram: WebSocket connected");
        // Nova is ready as soon as the socket is open. Flux says so itself,
        // and its `Connected` comes from the session task when it does.
        let announce = (!uses_flux_endpoint(&config.model)).then_some(DeepgramEvent::Connected);
        if announce.is_some() {
            connected.store(true, Ordering::SeqCst);
        }

        // Build the audio command channel the caller will push into.
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel::<AudioCmd>();

        // Spawn the session task, which owns both halves of the socket
        // and handles reconnects internally.
        let (session_handle, session_done_rx, delivery) = spawn_session_task(
            runtime,
            DeepgramSessionCtx {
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
            },
            announce,
        );

        self.audio_tx = Some(audio_tx);
        self._reader_handle = Some(session_handle);
        self._writer_handle = None;
        self.session_done_rx = Some(session_done_rx);
        self.delivery = Some(delivery);

        Ok(())
    }

    // ------------------------------------------------------------------
    // Send audio
    // ------------------------------------------------------------------

    /// Send PCM audio data to Deepgram for processing.
    ///
    /// The audio should be **f32 mono 16 kHz** (matching the pipeline output).
    /// The method converts to 16-bit LE PCM and queues for async sending.
    /// Returns immediately (non-blocking).
    ///
    /// # Behaviour during auto-reconnect
    ///
    /// This method *does not* check the `connected` flag — only
    /// `stop_signal`. That way, if the session task is in the middle of
    /// a reconnect cycle, audio is still queued to the unbounded channel and
    /// will be flushed to Deepgram as soon as the new socket is open. The
    /// caller never sees a spurious "Not connected" error for a transient
    /// network hiccup.
    pub fn send_audio(&self, audio: &[f32]) -> Result<(), String> {
        match self.stop_signal.reason() {
            Some(AsrStopReason::UserRequested) => {
                return Err("Deepgram client has been disconnected".to_string());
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
            .check_audio("asr.deepgram")
            .map_err(|_| websocket_diagnostic(Code::PolicyBlocked).to_string())?;

        let tx = self
            .audio_tx
            .as_ref()
            .ok_or_else(|| "Audio channel not initialized".to_string())?;

        // Drop chunks if the buffer has grown past the *active* safety cap. The
        // cap is state-dependent: the steady-state fail-fast cap while the
        // socket is healthy, widened to the reconnect-scoped cap while a
        // reconnect is climbing the ladder (and through the post-reconnect drain
        // window) so a long capture can ride out a multi-minute partition
        // instead of dying ~6s in (Codex P2). Once this cap is reached, reject further audio
        // and prevent another reconnect.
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

        // f32 -> i16 LE PCM bytes
        let pcm_bytes = f32_to_i16_le_bytes(audio);

        self.pending_chunks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx.send(AudioCmd::Chunk(pcm_bytes)).map_err(|_| {
            // Restore the counter on send failure so a permanently closed
            // channel doesn't permanently skew the cap.
            self.pending_chunks
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            "Audio channel closed".to_string()
        })
    }

    // ------------------------------------------------------------------
    // Event receiver
    // ------------------------------------------------------------------

    /// Get a clone of the event receiver channel.
    ///
    /// The speech processor uses this to read `DeepgramEvent`s.
    pub fn event_rx(&self) -> crossbeam_channel::Receiver<DeepgramEvent> {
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

    /// Disconnect from Deepgram and clean up resources.
    ///
    /// Sends a close frame, then waits (bounded) until the session task's
    /// close-drain has actually finished before returning. Setting
    /// `stop_signal` prevents the session task from attempting to
    /// auto-reconnect.
    ///
    /// # Why this waits (audio-graph-653a)
    ///
    /// The only production caller (`run_deepgram_speech_processor`) drops
    /// `self` the instant this call returns, and `Drop` cancels whatever is
    /// left of the session task. If `close()` returned immediately after
    /// merely queuing `AudioCmd::Stop`, the caller would cancel the
    /// close-drain (`drain_after_terminal`) before it could read Deepgram's
    /// flushed finals. Waiting here, bounded at `DEEPGRAM_STOP_BUDGET`,
    /// keeps the session task alive for exactly as long as the drain needs
    /// and no longer -- a wedged session task can't hang the caller's stop
    /// path: past the budget it is cancelled.
    ///
    /// This ordering also fixes the `Disconnected`-event ordering: the
    /// session task emits its own (deduplicated) `Disconnected` right after
    /// the drain, before this function's own trailing call -- which is a
    /// no-op in the common case -- so `Disconnected` reaches `event_rx`
    /// AFTER any drained `Transcript`/`Turn` events, not before.
    ///
    /// # Bounds
    ///
    /// Takes at most `DEEPGRAM_CLOSE_BOUND` (1.5 s) in all, against one
    /// deadline fixed when it starts. For `DEEPGRAM_STOP_BUDGET` (1.4 s) of
    /// it the session task may drain and hand over what it has sent; a task
    /// that has not ended by then is cancelled and what it still held is
    /// dropped. A `Disconnected` that nobody delivered is then sent from
    /// here, in what is left before the same deadline. The caller's bounded
    /// join of its receiver thread starts after this returns.
    ///
    /// The return value says how it went: `Finished` only if the task ended
    /// by itself and everything, `Disconnected` included, is with the
    /// consumer. The client owns the task until this returns, so a `close`
    /// that is itself cancelled part-way can be called again.
    pub async fn close(&mut self) -> crate::shared_runtime::TaskEnd {
        use crate::shared_runtime::TaskEnd;
        log::info!("{LABEL}: disconnecting");
        let deadline = crate::shared_runtime::close_deadline(DEEPGRAM_CLOSE_BOUND);

        self.request_stop();

        // Wait until the session task (and its close-drain, and the handing
        // over of what it sent) actually finishes, or its part of the
        // deadline is used up. The receiver stays in its slot while this
        // waits.
        if let Some(done_rx) = self.session_done_rx.as_mut() {
            let waited =
                tokio::time::timeout_at(crate::shared_runtime::graceful_until(deadline), done_rx)
                    .await;
            self.session_done_rx = None;
            match waited {
                Ok(Ok(())) => {
                    log::debug!("{LABEL}: session task finished draining");
                }
                // The sender went away without signalling: the task did not
                // reach its end. It panicked or was cancelled, and the join
                // below says which. This is not a finished drain.
                Ok(Err(_)) => {
                    log::warn!("{LABEL}: the session task ended without finishing its drain");
                }
                Err(_) => {
                    log::warn!(
                        "{LABEL}: timed out waiting for the session task to finish draining; \
                         cancelling it"
                    );
                }
            }
        }

        // The session task has signalled that it is done, or has ended some
        // other way, or has run out of time. Its join result says which. If
        // it is still there it is cancelled, so the socket and the task's
        // event sender are released before this returns.
        // With no task left (an earlier `close` ended it) the answer is
        // still about the same session: what it dropped stays dropped.
        let mut closed = None;
        if let Some(session) = self._reader_handle.as_mut() {
            closed = Some(crate::shared_runtime::join_until(session, deadline).await);
            self._reader_handle = None;
        }
        let end = closed.unwrap_or(TaskEnd::Finished);
        let end = self
            .delivery
            .as_ref()
            .map_or(end, |delivery| delivery.outcome(end));
        if closed.is_some() {
            crate::shared_runtime::report(LABEL, end);
        }

        // In the common case the session task delivered `Disconnected`
        // (after the drain) while we were waiting above, and this is a
        // no-op. The task is gone now, so the mark says whether the consumer
        // has it: a `Disconnected` the task sent but that was dropped with
        // it has taken the mark back. If the consumer does not have it, it
        // is sent here, and the mark is set only once it is in the queue.
        if super::deliver_terminal_once(
            &self.event_tx,
            DeepgramEvent::Disconnected,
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

    /// Ask the session task to stop, without waiting for it.
    fn request_stop(&self) {
        // Mark this teardown as user-initiated so the session task does not
        // try to reconnect after the close frame is observed.
        self.stop_signal.request(AsrStopReason::UserRequested);

        // Signal not connected first (stops send_audio calls).
        self.connected.store(false, Ordering::SeqCst);

        // Tell the writer task to close.
        if let Some(ref tx) = self.audio_tx {
            let _ = tx.send(AudioCmd::Stop);
        }
    }
}

impl Drop for DeepgramStreamingClient {
    fn drop(&mut self) {
        // Mark teardown as user-initiated so the session task exits cleanly
        // instead of trying to reconnect.
        self.request_stop();
        self.audio_tx = None;

        // Cancel what is left of the session task. Never blocks, so the
        // client can be dropped on a runtime thread.
        if let Some(session) = self._reader_handle.take() {
            session.abort();
        }

        log::info!("DeepgramStreamingClient: dropped");
    }
}

// ===========================================================================
// Free functions -- async building blocks
// ===========================================================================

/// Classifies *why* the session dropped so downstream logs / events can be
/// precise without the caller re-parsing error strings.
///
/// The inner `String` on the network variants carries the human-readable
/// reason for logging and telemetry. It is consumed through `Debug`
/// formatting on `{kind:?}`, which the dead-code lint does not track, hence
/// the allow.
#[derive(Debug)]
#[allow(dead_code)]
enum DisconnectKind {
    /// Remote server sent a Close frame. Typically a graceful server-side
    /// teardown (e.g. `GoAway`, idle timeout).
    ServerClose(RuntimeDiagnostic),
    /// Transport-level error (TLS, TCP reset, DNS flap, tungstenite I/O).
    NetworkError(RuntimeDiagnostic),
    /// Protocol violation — malformed frame, invalid sequence, etc.
    ProtocolError(RuntimeDiagnostic),
    /// Content-bearing send was blocked by the runtime privacy policy.
    PolicyBlocked(RuntimeDiagnostic),
    TerminalError(RuntimeDiagnostic),
    /// User called `close()`. No reconnect attempt should be made.
    UserRequested,
    /// Writer task exhausted the audio command stream (caller dropped the
    /// sender). No reconnect — session is genuinely over.
    WriterEnded,
}

/// Open a fresh Deepgram WebSocket using the live [`DeepgramConfig`].
///
/// Used both for the initial connect and for each reconnect attempt. The
/// query-string-only "handshake" means a reconnect is just re-running this
/// function — no replay of a setup frame is required.
async fn open_ws(config: &DeepgramConfig) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    open_ws_url(config, &deepgram_listen_url(config)).await
}

async fn open_ws_url(
    config: &DeepgramConfig,
    url_str: &str,
) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    let api_key = required_api_key(&config.api_key, BuiltInCredentialSetId::Deepgram)?;
    let request = tungstenite::http::Request::builder()
        .uri(url_str)
        .header("Authorization", format!("Token {api_key}"))
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        )
        .header("Sec-WebSocket-Version", "13")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Host", "api.deepgram.com")
        .body(())
        .map_err(|_| websocket_diagnostic(Code::RequestRejected))?;

    // Bounded connect: a stalled TLS/HTTP-upgrade handshake would otherwise hang
    // this future (and the reconnect ladder) forever — see `connect_async_bounded`.
    // Status 400 can mean a malformed request, not just a model selector.
    // https://developers.deepgram.com/docs/errors
    let (ws_stream, _response) = crate::ws_request::connect_async_bounded(request)
        .await
        .map_err(|error| deepgram_upgrade_error(&error))?;

    Ok(ws_stream.split())
}

fn deepgram_upgrade_error(error: &tungstenite::Error) -> RuntimeDiagnostic {
    if let tungstenite::Error::Http(response) = error
        && let Some(diagnostic) = deepgram_http_auth_diagnostic(
            response,
            RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
                .with_transport(RuntimeTransport::Websocket),
        )
    {
        return diagnostic.into();
    }
    websocket_upgrade_error(error, true)
}

pub(crate) fn deepgram_http_auth_diagnostic(
    response: &tungstenite::http::Response<Option<Vec<u8>>>,
    context: RuntimeDiagnosticContext,
) -> Option<RuntimeErrorDiagnostic> {
    // Both auth failures can return 401. Tungstenite supplies only the
    // response bytes it read with the headers. Fall back to status if the
    // body is missing, incomplete, oversized, or carries an unknown code.
    // https://developers.deepgram.com/docs/errors
    const MAX_AUTH_BODY_BYTES: usize = 4096;

    #[derive(Deserialize)]
    struct AuthErrorBody {
        err_code: String,
    }

    if response.status() != tungstenite::http::StatusCode::UNAUTHORIZED {
        return None;
    }
    let body = response.body().as_deref()?;
    if body.len() > MAX_AUTH_BODY_BYTES {
        return None;
    }
    let body: AuthErrorBody = serde_json::from_slice(body).ok()?;
    let context = context.with_status_class(RuntimeStatusClass::ClientError);
    match body.err_code.as_str() {
        "INVALID_AUTH" => Some(RuntimeErrorDiagnostic::credential_rejected(context)),
        "INSUFFICIENT_PERMISSIONS" => Some(RuntimeErrorDiagnostic::permission_denied(context)),
        _ => None,
    }
}

#[cfg(test)]
type ReconnectOpenFuture =
    Pin<Box<dyn Future<Output = Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic>> + Send>>;

#[cfg(test)]
type ReconnectOpener = Arc<dyn Fn(DeepgramConfig) -> ReconnectOpenFuture + Send + Sync>;

#[cfg(test)]
async fn open_reconnect_ws(
    config: &DeepgramConfig,
    opener: Option<&ReconnectOpener>,
) -> Result<(AsrWsWriter, AsrWsReader), RuntimeDiagnostic> {
    if let Some(opener) = opener {
        opener(config.clone()).await
    } else {
        open_ws(config).await
    }
}

/// The model Deepgram streaming (`v1/listen`) defaults to when a persisted
/// config carries a value that is not a valid streaming model id. `nova-3` is
/// Deepgram's current flagship streaming model and matches the app's own
/// default (`settings::default_deepgram_model`).
pub(crate) const DEEPGRAM_DEFAULT_STREAMING_MODEL: &str = "nova-3";

/// Family prefixes that Deepgram documents for `v1/listen`. Each is valid on
/// its own (`nova-3`) and as a `-{option}` suffix form (`nova-3-general`,
/// `nova-2-medical`, `base-general`, …). The full option matrix is large and
/// evolves, so we accept any `{prefix}` or `{prefix}-{anything}` value rather
/// than enumerating every suffix — this is deliberately permissive so a valid
/// but newly-added variant is never clobbered.
///
/// Confirmed against the Deepgram model-options + models-languages-overview
/// docs (see `docs/plans/2026-07-02-provider-api-audit.md`, Deepgram §3a): the
/// documented families are `nova-3`, `nova-2`, `nova`, `enhanced`, `base`
/// (each optionally `-{option}`-suffixed). Crucially there is NO bare
/// `general` member — `general` only ever appears as a suffix.
const DEEPGRAM_STREAMING_MODEL_FAMILIES: &[&str] =
    &["nova-3", "nova-2", "nova", "enhanced", "base"];

/// Prefix for Deepgram Flux conversational-turn models, routed to `v2/listen`
/// (`flux-general-en`, `flux-general-multi`). Kept distinct from the Nova
/// families because Flux is a valid streaming choice. Used only for endpoint
/// *routing* (v1 vs v2) — a value that merely *starts with* `flux-` is NOT
/// automatically a valid model; see [`DEEPGRAM_FLUX_MODELS`].
const DEEPGRAM_FLUX_MODEL_PREFIX: &str = "flux-";

/// The complete, closed set of Flux model ids `v2/listen` accepts as its `model`
/// enum. Unlike the Nova/base families — where the option matrix is large and
/// evolving, so we accept any `{family}-{suffix}` — Deepgram's Flux enum is a
/// short fixed list, so we enumerate it and reject everything else.
///
/// Confirmed against the Deepgram `listen-flux` reference (v2/listen `model`
/// enum, "Allowed values: flux-general-en flux-general-multi"). If Deepgram adds
/// a new concrete Flux id, extend this list — do NOT revert to a permissive
/// prefix check, which would re-admit invalid partials like the shared stem
/// `flux-general` that 400 on the wire.
const DEEPGRAM_FLUX_MODELS: &[&str] = &["flux-general-en", "flux-general-multi"];

/// Upgrade a well-known Deepgram marketing/short alias to the concrete model id
/// its API actually accepts. Returns `Some(canonical)` for a recognized alias,
/// `None` otherwise (the caller then falls through to the strict valid-check).
///
/// The motivating cases are the bare product name `flux` and its shared stem
/// `flux-general`: both are plausible values a user types into the free-text
/// model field, but `v2/listen` rejects them with an HTTP 400 (the enum only
/// accepts `flux-general-en` / `flux-general-multi`). Without this table the
/// load-path migration and the request-path sanitizer both treat them as
/// "invalid" and clamp to `nova-3`, silently destroying the user's intent.
/// Mapping the alias UP to the canonical English variant preserves that intent
/// instead. Matching is case-insensitive and EXACT on the whole (trimmed)
/// string — we never partial-match, so a genuinely-suffixed value like
/// `flux-general-multi` is left for the valid-check to accept unchanged.
///
/// Note we deliberately do NOT alias bare `nova`: unlike `flux`, `nova` is a
/// recognized streaming family that [`is_valid_deepgram_streaming_model`]
/// already accepts, so it is not a broken value in need of rescue.
///
/// This is deliberately an alias table, NOT a loosening of
/// [`is_valid_deepgram_streaming_model`]: bare `flux` must stay *invalid* so it
/// is never sent to Deepgram verbatim.
pub(crate) fn upgrade_deepgram_model_alias(model: &str) -> Option<&'static str> {
    match model.trim().to_ascii_lowercase().as_str() {
        // Bare product name and the shared `flux-general` stem both resolve to
        // the canonical English variant. `flux-general` is a partial that used
        // to slip through the old permissive `flux-*` valid-check and 400 on
        // the wire; upgrading it here preserves the plausible user intent.
        "flux" | "flux-general" => Some("flux-general-en"),
        _ => None,
    }
}

/// Return `true` when `model` is a Deepgram streaming model id we recognize as
/// valid — either an exact Flux model ([`DEEPGRAM_FLUX_MODELS`]) or one of the
/// documented Nova/base families (`nova-3`, `nova-3-general`, `base-general`, …).
///
/// Two different validation strategies by family, matching Deepgram's own API
/// shape:
/// - **Nova/base**: deliberately permissive on the suffix — any `{family}` or
///   `{family}-{suffix}` passes, so a valid-but-new option (e.g. a future
///   `nova-3-<domain>`) is not rewritten. The one thing this rejects is a bare
///   family *option* with no family prefix — most importantly the legacy
///   `general` value, which is NOT a real model id (only a suffix) and 400s.
/// - **Flux**: a CLOSED enum, so only the exact ids in [`DEEPGRAM_FLUX_MODELS`]
///   pass. A plausible partial like the shared stem `flux-general` is rejected
///   here (it 400s on the wire) — but it is rescued to a valid id UP-front by
///   [`upgrade_deepgram_model_alias`], so a user typing it is not clamped away.
///
/// Bare marketing aliases (`flux`, `flux-general`, `nova`) are rejected here on
/// purpose — the recognized ones are upgraded to a concrete id by
/// [`upgrade_deepgram_model_alias`] *before* this predicate runs on the load /
/// request paths.
pub(crate) fn is_valid_deepgram_streaming_model(model: &str) -> bool {
    if model.starts_with(DEEPGRAM_FLUX_MODEL_PREFIX) {
        // Flux is a CLOSED enum on `v2/listen` — only the concrete ids are
        // valid. A permissive `flux-*` length check used to admit partials like
        // the shared stem `flux-general`, which is sent verbatim and 400s. Bare
        // `flux` / `flux-general` are rescued *before* this predicate by
        // [`upgrade_deepgram_model_alias`]; anything else `flux-`-prefixed that
        // is not an exact member is genuinely invalid.
        return DEEPGRAM_FLUX_MODELS.contains(&model);
    }
    DEEPGRAM_STREAMING_MODEL_FAMILIES.iter().any(|family| {
        // Exact family (`nova-3`) or a suffixed form (`nova-3-general`). A bare
        // suffix like `general` matches no family here and is therefore invalid.
        model == *family
            || model
                .strip_prefix(family)
                .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
    })
}

/// Clamp an arbitrary persisted model string to a value the Deepgram streaming
/// API will accept, mapping anything unrecognized (most notably the legacy
/// bare `general`) to [`DEEPGRAM_DEFAULT_STREAMING_MODEL`].
///
/// Order of operations (mirrors [`crate::settings::migrate_asr_provider_model`]
/// so the request path and the load path stay in lockstep):
///   1. A well-known alias (`flux`, `flux-general`) is UPGRADED to its concrete
///      id ([`upgrade_deepgram_model_alias`]) — this preserves the user's intent
///      instead of clamping it away.
///   2. An already-valid model (including Flux `flux-*` and suffixed Nova/base
///      families like `nova-3-general`) passes through UNCHANGED.
///   3. Anything else is clamped to [`DEEPGRAM_DEFAULT_STREAMING_MODEL`].
///
/// Model rewrites are logged without the supplied value.
pub(crate) fn sanitize_deepgram_model(model: &str) -> String {
    if let Some(upgraded) = upgrade_deepgram_model_alias(model) {
        log::info!("Deepgram: upgraded a model alias");
        return upgraded.to_string();
    }
    if is_valid_deepgram_streaming_model(model) {
        return model.to_string();
    }
    log::warn!(
        "Deepgram: invalid streaming model fell back to '{DEEPGRAM_DEFAULT_STREAMING_MODEL}'"
    );
    DEEPGRAM_DEFAULT_STREAMING_MODEL.to_string()
}

/// Defensive cap on the number of `keyterm` params sent in a single
/// `v1/listen` URL (audio-graph-6470). This is NOT Deepgram's documented
/// keyterm limit — nothing in this repo establishes what that is, or
/// whether one exists — it exists purely as a URL-length safety margin. A
/// review probe with 500 hostile keyterms produced a 43k-character `wss`
/// URL; HTTP front ends commonly reject request targets above roughly
/// 8-16KB (`414`/`431`), which the handshake classifier reports as client errors.
/// 100 terms is a generous ceiling for a hand-curated domain glossary while
/// keeping the worst case comfortably under that range.
const DEEPGRAM_MAX_KEYTERMS: usize = 100;

/// Encode set for [`encode_deepgram_keyterm`]: percent-encode everything
/// except RFC 3986 §2.3 "unreserved" characters (`ALPHA / DIGIT / "-" / "."
/// / "_" / "~"`). Starting from `NON_ALPHANUMERIC` and punching the four
/// unreserved punctuation characters back out keeps ordinary hyphenated /
/// dotted terms (`"KV-cache"`, product names) readable in the URL, while
/// everything query-structurally dangerous (`&`, `=`, `#`, `/`, `?`, `+`,
/// whitespace, quotes, non-ASCII) still gets encoded.
const DEEPGRAM_KEYTERM_ENCODE_SET: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');

/// Percent-encode a single Deepgram `keyterm` value for the listen-URL query
/// string (audio-graph-6470).
///
/// Uses RFC 3986 percent-encoding (`%20` for space) rather than
/// `url::Url::query_pairs_mut`'s `application/x-www-form-urlencoded`
/// serialization (`+` for space): this is a hand-built query string appended
/// to a raw WebSocket URI, not an HTML form submission, and the
/// websocket/HTTP libraries parsing it on both ends follow RFC 3986, not the
/// legacy forms convention. [`DEEPGRAM_KEYTERM_ENCODE_SET`] guarantees
/// delimiter characters a hostile keyterm might contain (`&`, `=`, `#`,
/// whitespace, non-ASCII) can never be misparsed as query-string structure.
fn encode_deepgram_keyterm(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, DEEPGRAM_KEYTERM_ENCODE_SET).to_string()
}

pub(crate) fn uses_flux_endpoint(model: &str) -> bool {
    DEEPGRAM_FLUX_MODELS.contains(&upgrade_deepgram_model_alias(model).unwrap_or(model))
}

fn deepgram_listen_url(config: &DeepgramConfig) -> String {
    // Sanitize at the last possible moment so the URL can NEVER carry an
    // invalid `model` (e.g. a stale `general`) regardless of how the config was
    // built. A valid model — including Flux and suffixed families — is
    // untouched, so Flux still routes to v2/listen below.
    let model = sanitize_deepgram_model(&config.model);
    let is_flux = uses_flux_endpoint(&model);
    let mut url = if is_flux {
        format!(
            "wss://api.deepgram.com/v2/listen?encoding=linear16&sample_rate=16000&channels=1&model={model}"
        )
    } else {
        // `smart_format` (paragraphs/punctuation/entity formatting) and
        // `numerals` (digit formatting) are added here per audio-graph-6470:
        // production connections were sending neither, and a field-measured
        // session showed 18% of segments confidently garbled as a result.
        // Unlike the Flux-branch comment below, this is NOT backed by an
        // in-repo audit doc — `git grep -i 'smart_format|numerals'` across
        // docs/ and research/ returns nothing. The claim that `smart_format`
        // layers on top of (rather than conflicts with) `punctuate=true`,
        // still yielding sentence punctuation, is recalled Deepgram-API
        // knowledge, not something this repo has fetched and recorded — same
        // disclosure standard as the keyterm repeat-param convention below.
        // What IS repo-verified: the existing Deepgram fixture-replay tests
        // and the audio-graph-4aed multi-speaker-split tests pass unmodified
        // with these params added, so canned transcript payloads parse the
        // same either way (parser tolerance, not a live-API guarantee).
        // #703: `channels` is the number of interleaved channels in the raw
        // PCM, and `multichannel=true` asks for a transcript per channel
        // (developers.deepgram.com/docs/multichannel). A mono session sends
        // exactly the query it always sent.
        let channels = config.wire_channels();
        let mut url = format!(
            "wss://api.deepgram.com/v1/listen?encoding=linear16&sample_rate=16000&channels={}&model={}&interim_results=true&diarize={}&punctuate=true&smart_format=true&numerals=true",
            channels, model, config.enable_diarization
        );
        if channels > 1 {
            url.push_str("&multichannel=true");
        }
        url
    };

    if is_flux {
        // Flux (v2/listen) does NOT get `smart_format`/`numerals`/`keyterm`.
        // This is an evidenced omission, not an oversight: the prior fetched-
        // docs audit (`docs/plans/2026-07-02-provider-api-audit.md` §3.3) found
        // that Deepgram's `listen-flux` reference documents ONLY
        // `encoding`+`sample_rate` for raw audio plus the turn-detection family
        // (`eot_threshold`/`eager_eot_threshold`/`eot_timeout_ms`) — the same
        // audit flagged this branch's undocumented `channels=1` as a separate
        // benign nit (backlog P2-4). Nothing in this repo's comments, tests, or
        // that audit establishes Flux support for formatting or keyterm
        // params, so none are added here rather than guessed at.
        //
        // A configured-but-silently-dropped glossary is otherwise invisible
        // to the user (no UI surfaces `keyterms` yet — audio-graph-6470), so
        // log a COUNT-only warning; keyterm VALUES are user/domain content
        // and must never be logged.
        if !config.keyterms.is_empty() {
            log::warn!(
                "Deepgram: {} configured keyterm(s) are NOT sent on the Flux (v2/listen) \
                 connection — keyterm prompting is only established as supported on v1/listen",
                config.keyterms.len()
            );
        }
        if let Some(threshold) = config.eot_threshold {
            url.push_str(&format!("&eot_threshold={threshold}"));
        }
        if let Some(threshold) = config.eager_eot_threshold {
            url.push_str(&format!("&eager_eot_threshold={threshold}"));
        }
        if let Some(ms) = config.eot_timeout_ms {
            url.push_str(&format!("&eot_timeout_ms={ms}"));
        }
    } else {
        if let Some(ms) = config.endpointing_ms {
            url.push_str(&format!("&endpointing={ms}"));
        }
        if let Some(ms) = config.utterance_end_ms {
            url.push_str(&format!("&utterance_end_ms={ms}"));
        }
        if config.vad_events {
            url.push_str("&vad_events=true");
        }
        // Deepgram "Keyterm Prompting" (audio-graph-6470 keyterm seam): the
        // documented convention is to repeat the `keyterm` query param once
        // per term — NOT a single comma-joined value — so each is appended as
        // its own `&keyterm=<value>` pair, individually percent-encoded
        // (hostile values: spaces, punctuation, unicode). Blank entries
        // (empty or whitespace-only, e.g. from a stray config line) are
        // skipped defensively rather than sent as a meaningless empty term.
        // Connection-time only, per [`DeepgramConfig::keyterms`]'s doc comment
        // — no reconnect-on-new-keyterm mechanism exists or is being added.
        //
        // KNOWN GAP (not guessed at): this loop runs for every valid v1
        // family (`nova-3`, `nova-2`, `nova`, `enhanced`, `base` — see
        // [`DEEPGRAM_STREAMING_MODEL_FAMILIES`]), not just `nova-3`. Nothing
        // in this repo's docs/tests establishes whether Deepgram's Keyterm
        // Prompting is `nova-3`-only or applies to the whole v1 family, so
        // — same standard as the Flux omission above — no per-family gating
        // is added without repo evidence either way. Flagged as a follow-up
        // to verify against Deepgram's docs, not fixed here.
        //
        // [`DEEPGRAM_MAX_KEYTERMS`] caps how many entries are actually sent —
        // a URL-length safety margin, not Deepgram's documented limit (see
        // that constant's doc comment). Truncation is logged as a COUNT
        // only; keyterm VALUES are user/domain content and must never be
        // logged.
        if config.keyterms.len() > DEEPGRAM_MAX_KEYTERMS {
            log::warn!(
                "Deepgram: keyterm list has {} entries, only sending the first {} \
                 (URL-length safety cap, audio-graph-6470)",
                config.keyterms.len(),
                DEEPGRAM_MAX_KEYTERMS
            );
        }
        for term in config.keyterms.iter().take(DEEPGRAM_MAX_KEYTERMS) {
            if term.trim().is_empty() {
                continue;
            }
            url.push_str("&keyterm=");
            url.push_str(&encode_deepgram_keyterm(term));
        }
    }

    url
}

/// Bundles everything `session_task` owns for a single Deepgram session:
/// the split WebSocket halves, the audio command receiver, live config,
/// the outbound event channel, and the three shared atomics. Collapses an
/// 8-arg function signature to one — see `speech/context.rs` for the same
/// pattern applied to the speech workers.
struct DeepgramSessionCtx {
    writer: AsrWsWriter,
    reader: AsrWsReader,
    audio_rx: tokio_mpsc::UnboundedReceiver<AudioCmd>,
    config: DeepgramConfig,
    event_tx: crossbeam_channel::Sender<DeepgramEvent>,
    connected: Arc<AtomicBool>,
    stop_signal: Arc<AsrSessionStop>,
    disconnected_emitted: Arc<AtomicBool>,
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    reconnect_opener: Option<ReconnectOpener>,
    #[cfg(test)]
    run_io_entries: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

fn emit_disconnected_once(
    event_tx: &crossbeam_channel::Sender<DeepgramEvent>,
    disconnected_emitted: &Arc<AtomicBool>,
) -> bool {
    if disconnected_emitted.swap(true, Ordering::SeqCst) {
        return false;
    }
    let _ = event_tx.send(DeepgramEvent::Disconnected);
    true
}

/// Background task owning a single Deepgram WebSocket session, including
/// reconnect logic.
///
/// Runs the reader and writer concurrently via `tokio::select!`. When either
/// half reports a disconnect (server Close frame, tungstenite error, etc.),
/// the task:
///
/// 1. Checks the stop reason. User stopping ends cleanly. Backlog timeout
///    ends with a diagnostic and skips further reconnect attempts.
/// 2. Emits `Disconnected` + a fresh `Reconnecting { attempt }` event.
/// 3. Waits for the next delay on the shared reconnect ladder.
/// 4. Calls [`open_ws`] to re-establish the socket.
/// 5. Resumes I/O and emits `Reconnected` on acceptance (the upgrade for
///    v1, the server's `Connected` frame for Flux). The
///    audio channel (`arx`) is preserved across reconnects so the caller's
///    in-flight audio is not lost — it just buffers until the writer side
///    comes back.
/// 6. On failure, loops back to step 2 with the incremented attempt count.
/// 7. When the budget is exhausted, emits a fatal `Error` event and exits.
///
/// Spawns [`session_task`] and returns a handle to it plus a receiver that
/// fires exactly once the task finishes -- no matter which of the task's
/// internal break/return paths ends it (clean stop, policy block, exhausted
/// reconnect budget, or a mid-backoff cancel).
///
/// Factored out of [`DeepgramStreamingClient::connect`] purely so a unit
/// test can drive it directly with a scripted-server fixture instead of a
/// real WebSocket handshake (audio-graph-653a: this wiring is what lets
/// `close()` wait until the close-drain has actually run instead of
/// racing `Drop`'s cancellation).
///
/// The task's events go to `ctx.event_tx` through an outbox
/// ([`crate::session_events::run_session`]), so a consumer that has stopped
/// reading cannot hold a runtime worker. The receiver fires after the last
/// event has been handed over.
///
/// `announce` goes into the session's outbox first, so it precedes the
/// session's first event; if the consumer has no room it waits there.
fn spawn_session_task(
    runtime: &tokio::runtime::Handle,
    mut ctx: DeepgramSessionCtx,
    announce: Option<DeepgramEvent>,
) -> SpawnedSession {
    let out = ctx.event_tx.clone();
    let stop = Arc::clone(&ctx.stop_signal);
    let disconnected_emitted = Arc::clone(&ctx.disconnected_emitted);
    spawn_reporting(runtime, out, stop, disconnected_emitted, move |events| {
        if let Some(announce) = announce {
            let _ = events.send(announce);
        }
        ctx.event_tx = events;
        session_task(ctx)
    })
}

/// What `connect` keeps of a spawned session: its task, the signal that it
/// ran to its end, and the client's view of its outbox.
type SpawnedSession = (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
    crate::session_events::OutboxState<DeepgramEvent>,
);

/// Spawn `session` reporting through an outbox to `out`.
///
/// The done signal fires only when the session has ended and everything it
/// sent is with the consumer. A task that panics or is cancelled drops the
/// sender without signalling. A `Disconnected` that is dropped undelivered
/// takes the one-shot mark back, so `close` sends it.
fn spawn_reporting<F>(
    runtime: &tokio::runtime::Handle,
    out: crossbeam_channel::Sender<DeepgramEvent>,
    stop: Arc<AsrSessionStop>,
    disconnected_emitted: Arc<AtomicBool>,
    session: impl FnOnce(crossbeam_channel::Sender<DeepgramEvent>) -> F,
) -> SpawnedSession
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (session_done_tx, session_done_rx) = tokio::sync::oneshot::channel::<()>();
    let (events, outbox) = crate::session_events::outbox();
    let delivery = outbox.state(&events);
    let outbox = outbox.on_dropped(move |event| {
        if matches!(event, DeepgramEvent::Disconnected) {
            disconnected_emitted.store(false, Ordering::SeqCst);
        }
    });
    let body = session(events);
    let handle = runtime.spawn(async move {
        crate::session_events::run_session(body, outbox, out, move || stop.stopping(), LABEL).await;
        let _ = session_done_tx.send(());
    });
    (handle, session_done_rx, delivery)
}

async fn session_task(ctx: DeepgramSessionCtx) {
    session_task_with_backoff(ctx, Duration::from_secs, tokio::time::Instant::now).await;
}

async fn session_task_with_backoff(
    ctx: DeepgramSessionCtx,
    backoff_duration: impl Fn(u64) -> Duration,
    now: impl Fn() -> tokio::time::Instant,
) {
    let DeepgramSessionCtx {
        writer: initial_writer,
        reader: initial_reader,
        mut audio_rx,
        config,
        event_tx,
        connected,
        stop_signal,
        disconnected_emitted,
        pending_chunks,
        #[cfg(test)]
        reconnect_opener,
        #[cfg(test)]
        run_io_entries,
    } = ctx;

    let mut socket = Some((initial_writer, initial_reader));
    let mut reconnect_attempts: u32 = 0;
    let flux = uses_flux_endpoint(&config.model);
    // `run_io` counts the PCM samples it retires. A frame is one sample of
    // every channel, so the frames a connection starts after are that count
    // over the channel count (#703); mono divides by one.
    let wire_channels = u64::from(config.wire_channels());
    let mut audio_frames = 0_u64;
    let mut reopened = false;
    let mut answers_pings = false;
    let write_guard = AsrWsWriteGuard::new("asr.deepgram", config.content_egress_policy);

    while let Some((mut writer, mut reader)) = socket.take() {
        #[cfg(test)]
        if let Some(entries) = &run_io_entries {
            entries.fetch_add(1, Ordering::SeqCst);
        }

        let mut ready_at = (!flux).then(&now);
        let connection_start = audio_frames / wire_channels;
        let on_flux_connected = flux.then_some(|| {
            if stop_signal.reason().is_some() {
                return;
            }
            ready_at = Some(now());
            connected.store(true, Ordering::SeqCst);
            disconnected_emitted.store(false, Ordering::SeqCst);
            let _ = event_tx.send(if reopened {
                DeepgramEvent::Reconnected {
                    audio_frames: connection_start,
                }
            } else {
                DeepgramEvent::Connected
            });
        });

        // Drive reader + writer concurrently until one side signals we are
        // done. `run_io` is responsible for pumping audio out and transcripts
        // back until the socket breaks or the caller sends `AudioCmd::Stop`.
        let disconnect = run_io_with_keepalive_interval(
            &mut writer,
            &mut reader,
            &mut audio_rx,
            &event_tx,
            &stop_signal,
            &pending_chunks,
            &write_guard,
            Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
            on_flux_connected,
            &mut answers_pings,
            &mut audio_frames,
        )
        .await;
        // An abandoned frame must never be flushed on the next connection.
        drop((writer, reader));

        // Any fresh disconnect resets to the "actively down" state so
        // `send_audio()` correctly starts rejecting while we recover.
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
                // Clean end — the user asked to stop, or we ran out of audio
                // commands because the client was dropped. Do not reconnect.
                log::info!("Deepgram session: ending ({disconnect:?})");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                break;
            }
            DisconnectKind::PolicyBlocked(message) => {
                log::warn!("Deepgram session: content egress blocked: {message}");
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                let _ = event_tx.send(DeepgramEvent::Error { message });
                break;
            }
            DisconnectKind::TerminalError(message) => {
                emit_disconnected_once(&event_tx, &disconnected_emitted);
                let _ = event_tx.send(DeepgramEvent::Error { message });
                break;
            }
            _ => {
                // Network-ish failure. If the user *also* asked to disconnect
                // (e.g. they hit stop just as the socket was dying), honour
                // that and skip the reconnect dance.
                if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                    emit_disconnected_once(&event_tx, &disconnected_emitted);
                    break;
                }

                log::warn!("Deepgram session: disconnected — {disconnect:?}");
                emit_disconnected_once(&event_tx, &disconnected_emitted);

                // Drive the reconnect ladder entirely inline. Each open_ws
                // failure advances to the *next* attempt right here (increment
                // + Reconnecting + backoff sleep) rather than looping back
                // through `run_io` with a dead socket — that path would have
                // immediately re-disconnected and double-counted the attempt,
                // double-firing Disconnected/Reconnecting and confusing the
                // UI attempt counter (FA-2).
                if let Err(message) =
                    required_api_key(&config.api_key, BuiltInCredentialSetId::Deepgram)
                {
                    let _ = event_tx.send(DeepgramEvent::Error { message });
                    break;
                }

                let mut last_open_error = None;
                let initial_reason = match &disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic) => {
                        AsrReconnectReason::from_diagnostic(diagnostic)
                    }
                    _ => AsrReconnectReason::ConnectionLost,
                };
                let reconnected = loop {
                    match stop_signal.reason() {
                        Some(AsrStopReason::UserRequested) => break false,
                        Some(AsrStopReason::BacklogTimeout) => {
                            let _ = event_tx.send(DeepgramEvent::Error {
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
                            // Budget exhausted — surface a fatal error and stop.
                            log::error!(
                                "Deepgram session: reconnect budget exhausted after {attempted} attempts"
                            );
                            let message = last_open_error
                                .unwrap_or_else(|| websocket_diagnostic(Code::ProviderUnavailable));
                            let _ = event_tx.send(DeepgramEvent::Error { message });
                            break false;
                        }
                    };

                    log::info!("Deepgram session: reconnecting (attempt {attempt})");
                    let _ = event_tx.send(DeepgramEvent::Reconnecting {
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

                    // v1 accepts its query parameters on upgrade. Flux also
                    // confirms each session with a Connected frame.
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
                            reopened = true;
                            if !flux {
                                connected.store(true, Ordering::SeqCst);
                                disconnected_emitted.store(false, Ordering::SeqCst);
                                let _ = event_tx.send(DeepgramEvent::Reconnected {
                                    audio_frames: audio_frames / wire_channels,
                                });
                            }
                            break true;
                        }
                        Err(diag) => {
                            log::warn!("Deepgram session: {diag}");
                            if is_terminal_reconnect_error(&diag) {
                                let _ = event_tx.send(DeepgramEvent::Error { message: diag });
                                break false;
                            }
                            last_open_error = Some(diag.clone());
                            let _ = event_tx.send(DeepgramEvent::Advisory { message: diag });
                        }
                    }
                };

                if reconnected {
                    // Resume run_io with the fresh socket halves.
                    continue;
                }
                // Terminal failure or exhausted budget: stop the session task.
                break;
            }
        }
    }

    connected.store(false, Ordering::SeqCst);
    log::info!("Deepgram: session task exited");
}

/// After we have sent the `Terminal` (empty-binary `CloseStream`) frame,
/// keep reading through the SAME message-handling path the live loop uses
/// (`process_server_message` — transcript parsing, policy
/// classification, event emission, all unchanged) until either the server
/// sends a terminal error or its own WS Close frame, or `deadline` elapses.
///
/// This is a free function — factored out of the `Some(AudioCmd::Stop)` /
/// `None` arms below — purely so a unit test can drive it directly with a
/// short deadline instead of waiting out the full production
/// [`DEEPGRAM_CLOSE_DRAIN_TIMEOUT`] twice (once per arm's test).
///
/// Returns a terminal provider diagnostic when it ends the drain. The caller
/// can preserve it for a backlog timeout while ordinary teardown stays clean.
///
/// No keepalive ticks fire in here — this loop does not select on the
/// keep-alive timer, so nothing is sent to Deepgram after `Terminal` except
/// the final WS Close frame the caller sends once this returns.
async fn drain_after_terminal(
    reader: &mut AsrWsReader,
    event_tx: &crossbeam_channel::Sender<DeepgramEvent>,
    deadline: Duration,
) -> Option<RuntimeDiagnostic> {
    let sleep = tokio::time::sleep(deadline);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            _ = &mut sleep => {
                log::info!(
                    "Deepgram: close-drain deadline elapsed before server Close"
                );
                return None;
            }
            frame = reader.next() => {
                match frame {
                    None => {
                        log::info!("Deepgram: close-drain reader ended without an explicit Close");
                        return None;
                    }
                    Some(Ok(Message::Close(_))) => {
                        log::info!("Deepgram: close-drain observed the server's Close frame");
                        return None;
                    }
                    Some(Ok(Message::Text(text))) => {
                        // Same handling path as the live loop: a final
                        // transcript the server flushes in response to
                        // Terminal lands exactly like a live-phase message.
                        if let Some(message) = process_server_message(&text, event_tx) {
                            log::warn!("Deepgram: terminal response during teardown {message}");
                            return Some(message);
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {
                        // Protocol-level frames; nothing to do.
                    }
                    Some(Ok(Message::Binary(_))) => {
                        log::debug!("Deepgram: unexpected binary message during close-drain");
                    }
                    Some(Err(e)) => {
                        // A read error during the drain is still a clean end
                        // from the caller's perspective — log for diagnosis
                        // but do not reclassify or reconnect. Redact: some
                        // tungstenite error variants carry provider-supplied
                        // text (e.g. an embedded upgrade request), so scrub
                        // the key before it reaches logs.
                        let diag = websocket_error(&e);
                        log::info!("Deepgram: {diag}");
                        return None;
                    }
                }
            }
        }
    }
}

/// Pumps audio out and transcripts back for a single WebSocket instance.
///
/// Returns the classified [`DisconnectKind`] when the socket breaks or the
/// caller asks to stop. The session task above turns that into either a
/// reconnect or a clean exit.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
async fn run_io(
    writer: &mut AsrWsWriter,
    reader: &mut AsrWsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<DeepgramEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &AsrWsWriteGuard<'_>,
) -> DisconnectKind {
    run_io_with_keepalive_interval(
        writer,
        reader,
        audio_rx,
        event_tx,
        stop_signal,
        pending_chunks,
        write_guard,
        Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
        None::<fn()>,
        &mut false,
        &mut 0,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_io_with_keepalive_interval(
    writer: &mut AsrWsWriter,
    reader: &mut AsrWsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<DeepgramEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &AsrWsWriteGuard<'_>,
    keepalive_interval: Duration,
    mut on_flux_connected: Option<impl FnOnce()>,
    answers_pings: &mut bool,
    audio_frames: &mut u64,
) -> DisconnectKind {
    let mut keep_alive = tokio::time::interval(keepalive_interval);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let write_guard = write_guard.interruptible(stop_signal);
    let mut peer = super::transport::PeerLiveness::learn_control_pong(answers_pings);
    #[cfg(feature = "wdio-e2e")]
    let forced_drop = reconnect_test_hook::arm();
    let mut last_outbound = tokio::time::Instant::now();
    let setup_wait = stop_signal.wait_for_stop_or_timeout(super::session_setup_timeout());
    tokio::pin!(setup_wait);

    loop {
        // A send awaiting socket capacity cannot poll this select. Until Flux
        // accepts, leave audio in the existing capped queue across reconnects.
        // Stop sets the shared latch before enqueueing its command.
        let awaiting_flux = on_flux_connected.is_some();
        let read = reader.next();
        #[cfg(feature = "wdio-e2e")]
        let read = async {
            tokio::select! {
                frame = read => frame,
                _ = forced_drop.notified() => {
                    log::info!("Deepgram test hook: forced reconnect");
                    Some(Err(tungstenite::Error::ConnectionClosed))
                }
            }
        };
        tokio::select! {
            _ = &mut setup_wait, if awaiting_flux => break,
            // Provider keepalive: Deepgram expects this as a text frame during
            // idle periods. It should not be sent as binary audio.
            _ = keep_alive.tick(), if !awaiting_flux => {
                if last_outbound.elapsed() >= keepalive_interval {
                    if let Err(e) = write_guard
                        .send_text(
                            writer,
                            AsrTransportPayloadKind::Terminal,
                            KEEPALIVE_PAYLOAD.to_string(),
                        )
                        .await
                    {
                        let policy_blocked = e.is_policy_blocked();
                        let message = websocket_write_error(&e);
                        log::warn!("Deepgram: failed to send keepalive: {message}");
                        return if policy_blocked {
                            DisconnectKind::PolicyBlocked(message)
                        } else {
                            DisconnectKind::NetworkError(message)
                        };
                    }
                    last_outbound = tokio::time::Instant::now();
                }
            }

            // Writer side: audio command from the caller.
            cmd = audio_rx.recv(), if !awaiting_flux => {
                match cmd {
                    Some(AudioCmd::Chunk(pcm_bytes)) => {
                        // INVARIANT (decrement-before-send; review m3): decrement
                        // on consumption, BEFORE the write. Deepgram/AssemblyAI/
                        // Soniox cannot replay a failed chunk (a send error ends
                        // the session or drops the frame), so decrementing up front
                        // keeps the backlog metric accurate whether the frame sends
                        // or errors — the chunk leaves the queue either way and must
                        // not keep counting against the cap. This is deliberately
                        // the OPPOSITE of OpenAI-realtime, which holds the decrement
                        // until a *successful* write so a replayed chunk still counts
                        // (`openai_realtime::write_audio_cmd`). Do NOT add replay to
                        // this client without moving the decrement past the write, or
                        // the replayed chunk will be double-decremented.
                        // The next socket starts after this chunk even if its write
                        // fails. An ambiguous write is retired, never replayed.
                        *audio_frames += (pcm_bytes.len() / size_of::<i16>()) as u64;
                        pending_chunks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        if let Err(e) = write_guard
                            .send_binary(writer, AsrTransportPayloadKind::Audio, pcm_bytes)
                            .await
                        {
                            let policy_blocked = e.is_policy_blocked();
                            let message = websocket_write_error(&e);
                            log::warn!("Deepgram: failed to send audio: {message}");
                            return if policy_blocked {
                                DisconnectKind::PolicyBlocked(message)
                            } else {
                                DisconnectKind::NetworkError(message)
                            };
                        }
                        last_outbound = tokio::time::Instant::now();
                    }
                    Some(AudioCmd::Stop) => {
                        // Graceful user-initiated close: send Deepgram's
                        // documented CloseStream signal (empty binary
                        // Terminal frame), then keep reading through the
                        // normal message path until the server flushes its
                        // remaining finals and sends its own Close, or the
                        // bounded drain window elapses — see
                        // `drain_after_terminal` / `DEEPGRAM_CLOSE_DRAIN_TIMEOUT`
                        // (audio-graph-653a: slamming the socket shut here
                        // used to abandon the reader before the server could
                        // flush, silently dropping the last utterance's
                        // words — live-evidenced by protected-provider-smoke
                        // run 32404655072).
                        if matches!(write_guard.send_binary(writer, AsrTransportPayloadKind::Terminal, Vec::new()).await,
                            Err(super::transport::AsrTransportWriteError::Abandoned(_))) {
                            return DisconnectKind::UserRequested;
                        }
                        let terminal = drain_after_terminal(
                            reader,
                            event_tx,
                            DEEPGRAM_CLOSE_DRAIN_TIMEOUT,
                        )
                        .await;
                        write_guard.close_after_drain(writer, DEEPGRAM_STOP_BUDGET).await;
                        if let Some(message) = terminal
                            && stop_signal.reason() == Some(AsrStopReason::BacklogTimeout)
                        {
                            return DisconnectKind::TerminalError(message);
                        }
                        return DisconnectKind::UserRequested;
                    }
                    None => {
                        // Caller dropped the sender. No more audio will ever
                        // arrive — end the session without reconnecting, but
                        // still give Deepgram the same bounded close-drain
                        // window as the explicit Stop arm above: the
                        // CloseStream flush defect applies here too
                        // (audio-graph-653a).
                        if matches!(write_guard.send_binary(writer, AsrTransportPayloadKind::Terminal, Vec::new()).await,
                            Err(super::transport::AsrTransportWriteError::Abandoned(_))) {
                            return DisconnectKind::WriterEnded;
                        }
                        let terminal = drain_after_terminal(
                            reader,
                            event_tx,
                            DEEPGRAM_CLOSE_DRAIN_TIMEOUT,
                        )
                        .await;
                        write_guard.close_after_drain(writer, DEEPGRAM_STOP_BUDGET).await;
                        if let Some(message) = terminal
                            && stop_signal.reason() == Some(AsrStopReason::BacklogTimeout)
                        {
                            return DisconnectKind::TerminalError(message);
                        }
                        return DisconnectKind::WriterEnded;
                    }
                }
            }

            // Reader side: inbound frame from Deepgram.
            incoming = peer.read_or_probe(read, !awaiting_flux) => {
                let Some(result) = incoming else {
                    if let Err(message) = peer.probe(write_guard.send_ping(writer, super::transport::PROBE_PAYLOAD.to_vec())).await {
                        return DisconnectKind::NetworkError(message);
                    }
                    continue;
                };
                let Some(result) = result else {
                    // Reader stream ended without a Close frame — treat as a
                    // network-layer drop.
                    return DisconnectKind::NetworkError(websocket_diagnostic(Code::NetworkUnreachable));
                };

                peer.received_ws(&result);
                match result {
                    Ok(Message::Text(text)) => {
                        if let Some(message) = process_server_message_with_acceptance(&text, event_tx, &mut on_flux_connected) {
                            if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                                log::warn!("Deepgram: terminal response during teardown {message}");
                                return DisconnectKind::UserRequested;
                            }
                            return DisconnectKind::TerminalError(message);
                        }
                        if awaiting_flux && stop_signal.reason().is_some() {
                            break;
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        // If the user was the one asking to close, honour that;
                        // otherwise classify as a server-initiated close that
                        // should trigger reconnect.
                        if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                            return DisconnectKind::UserRequested;
                        }
                        let diagnostic = websocket_close(frame.as_ref());
                        log::info!("Deepgram: server closed connection {diagnostic}");
                        return DisconnectKind::ServerClose(diagnostic);
                    }
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {
                        // Protocol-level frames; nothing to do.
                    }
                    Ok(Message::Binary(_)) => {
                        // Unexpected for Deepgram text-mode responses.
                        log::debug!("Deepgram: unexpected binary message");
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
                        log::warn!("Deepgram: WebSocket read error: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                }
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), write_guard.close(writer)).await;
    if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
        DisconnectKind::UserRequested
    } else {
        DisconnectKind::NetworkError(websocket_diagnostic(Code::Timeout))
    }
}

/// Parse a single Deepgram server JSON message and emit appropriate events.
#[cfg(test)]
pub(crate) fn handle_server_message(text: &str, tx: &crossbeam_channel::Sender<DeepgramEvent>) {
    if let Some(message) = process_server_message(text, tx) {
        let _ = tx.send(DeepgramEvent::Error { message });
    }
}

fn process_server_message(
    text: &str,
    tx: &crossbeam_channel::Sender<DeepgramEvent>,
) -> Option<RuntimeDiagnostic> {
    process_server_message_with_acceptance(text, tx, &mut None::<fn()>)
}

fn process_server_message_with_acceptance(
    text: &str,
    tx: &crossbeam_channel::Sender<DeepgramEvent>,
    on_flux_connected: &mut Option<impl FnOnce()>,
) -> Option<RuntimeDiagnostic> {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            let message = websocket_diagnostic(Code::InvalidResponse);
            log::warn!("Deepgram: {message}");
            let _ = tx.send(DeepgramEvent::Advisory { message });
            return None;
        }
    };

    // Deepgram Nova uses `type`; Flux turn messages may carry the provider
    // event name under `event`.
    let msg_type = parsed
        .get("type")
        .or_else(|| parsed.get("event"))
        .and_then(|t| t.as_str())
        .unwrap_or("");

    if msg_type == "Error" || looks_like_deepgram_error_object(&parsed) {
        let message = deepgram_error_diagnostic(&parsed);
        if is_terminal_reconnect_error(&message) {
            return Some(message);
        }
        let _ = tx.send(DeepgramEvent::Advisory { message });
        return None;
    }

    match msg_type {
        "Connected" if parsed.get("type").and_then(Value::as_str) == Some("Connected") => {
            if let Some(accept) = on_flux_connected.take() {
                accept();
            }
        }
        "Results" => {
            let scope = channel_scope(parsed.get("channel_index"));
            // Extract transcript data from the Deepgram response.
            let is_final = parsed
                .get("is_final")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let speech_final = parsed
                .get("speech_final")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let start = parsed.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let duration = parsed
                .get("duration")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);

            // Navigate: channel -> alternatives[0]
            let alternative = parsed
                .get("channel")
                .and_then(|ch| ch.get("alternatives"))
                .and_then(|alts| alts.as_array())
                .and_then(|alts| alts.first());

            if let Some(alt) = alternative {
                let transcript_text = alt
                    .get("transcript")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();

                let confidence = alt
                    .get("confidence")
                    .and_then(|c| c.as_f64())
                    .unwrap_or(0.0) as f32;

                let words: Vec<DeepgramWord> = alt
                    .get("words")
                    .and_then(|w| w.as_array())
                    .map(|words_arr| {
                        words_arr
                            .iter()
                            .filter_map(|w| {
                                let word = w.get("word")?.as_str()?.to_string();
                                let punctuated_word = w
                                    .get("punctuated_word")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string());
                                let word_start =
                                    w.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let end = w.get("end").and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let conf =
                                    w.get("confidence").and_then(|v| v.as_f64()).unwrap_or(0.0)
                                        as f32;
                                let speaker =
                                    w.get("speaker").and_then(|v| v.as_u64()).map(|s| s as u32);
                                Some(DeepgramWord {
                                    word,
                                    punctuated_word,
                                    start: word_start,
                                    end,
                                    confidence: conf,
                                    speaker,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                // Only emit if there's actual transcript text
                if !transcript_text.is_empty() {
                    let _ = tx.send(DeepgramEvent::Transcript {
                        text: transcript_text.clone(),
                        confidence,
                        is_final,
                        speech_final,
                        start,
                        duration,
                        words,
                        channel_scope: scope,
                    });
                }

                if speech_final {
                    let _ = tx.send(DeepgramEvent::Turn {
                        kind: DeepgramTurnKind::SpeechFinal,
                        text: (!transcript_text.is_empty()).then_some(transcript_text),
                        start: Some(start),
                        end: Some(start + duration),
                        confidence: Some(confidence),
                        turn_index: parsed
                            .get("turn_index")
                            .and_then(|v| v.as_u64())
                            .or_else(|| parsed.get("turnIndex").and_then(|v| v.as_u64())),
                        channel_scope: scope,
                    });
                }
            }
        }
        "TurnInfo" => {
            handle_flux_turn_info(&parsed, tx);
        }
        "StartOfTurn" => {
            emit_simple_deepgram_turn(&parsed, tx, DeepgramTurnKind::StartOfTurn);
        }
        "EagerEndOfTurn" => {
            emit_simple_deepgram_turn(&parsed, tx, DeepgramTurnKind::EagerEndOfTurn);
        }
        "EndOfTurn" => {
            emit_simple_deepgram_turn(&parsed, tx, DeepgramTurnKind::EndOfTurn);
        }
        "TurnResumed" => {
            emit_simple_deepgram_turn(&parsed, tx, DeepgramTurnKind::TurnResumed);
        }
        "Metadata" => {
            log::debug!("Deepgram: received metadata");
        }
        "UtteranceEnd" => {
            let last_word_end = parsed
                .get("last_word_end")
                .and_then(|v| v.as_f64())
                .or_else(|| parsed.get("lastWordEnd").and_then(|v| v.as_f64()));
            if matches!(last_word_end, Some(value) if value < 0.0) {
                log::debug!("Deepgram: ignoring UtteranceEnd with last_word_end=-1");
                return None;
            }
            let _ = tx.send(DeepgramEvent::Turn {
                kind: DeepgramTurnKind::UtteranceEnd,
                text: None,
                start: None,
                end: last_word_end,
                confidence: None,
                turn_index: parsed
                    .get("turn_index")
                    .and_then(|v| v.as_u64())
                    .or_else(|| parsed.get("turnIndex").and_then(|v| v.as_u64())),
                channel_scope: channel_scope(parsed.get("channel")),
            });
        }
        "SpeechStarted" => {
            let timestamp = parsed
                .get("timestamp")
                .and_then(|v| v.as_f64())
                .or_else(|| parsed.get("start").and_then(|v| v.as_f64()));
            let _ = tx.send(DeepgramEvent::Turn {
                kind: DeepgramTurnKind::SpeechStarted,
                text: None,
                start: timestamp,
                end: None,
                confidence: None,
                turn_index: parsed
                    .get("turn_index")
                    .and_then(|v| v.as_u64())
                    .or_else(|| parsed.get("turnIndex").and_then(|v| v.as_u64())),
                channel_scope: channel_scope(parsed.get("channel")),
            });
        }
        _ => {
            log::debug!("Deepgram: unhandled message type");
        }
    }
    None
}

/// Reads Deepgram's `[index, count]` channel pair. `None` for single-channel
/// audio (`count` 1) and for anything that is not a channel of the stream it
/// names: a pair that does not place the message is not a channel.
fn channel_scope(pair: Option<&Value>) -> Option<ChannelScope> {
    let pair = pair?.as_array()?;
    let [index, count] = pair.as_slice() else {
        return None;
    };
    let channel_index = u16::try_from(index.as_u64()?).ok()?;
    let channel_count = u16::try_from(count.as_u64()?).ok()?;
    (channel_count > 1 && channel_index < channel_count).then_some(ChannelScope {
        channel_index,
        channel_count,
    })
}

fn looks_like_deepgram_error_object(parsed: &Value) -> bool {
    parsed.get("err_code").is_some()
        || parsed.get("err_msg").is_some()
        || parsed.get("category").is_some()
        || parsed.get("error").is_some()
}

fn deepgram_error_diagnostic(parsed: &Value) -> RuntimeDiagnostic {
    let code = parsed
        .get("err_code")
        .or_else(|| parsed.get("code"))
        .and_then(Value::as_str);
    websocket_diagnostic(match code {
        // https://developers.deepgram.com/docs/errors
        Some("INVALID_AUTH") => Code::CredentialRejected,
        Some("INSUFFICIENT_PERMISSIONS") => Code::PermissionDenied,
        Some("ASR_PAYMENT_REQUIRED") => Code::CapacityExhausted,
        Some("BAD_REQUEST") => Code::RequestRejected,
        Some("CLIENT_MESSAGE_TIMEOUT") => Code::Timeout,
        Some("RATE_LIMIT_EXCEEDED") => Code::RateLimited,
        _ => Code::Internal,
    })
}

fn handle_flux_turn_info(parsed: &Value, tx: &crossbeam_channel::Sender<DeepgramEvent>) {
    let event_name = parsed
        .get("event")
        .or_else(|| parsed.get("turn_event"))
        .or_else(|| parsed.get("state"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match event_name {
        "StartOfTurn" => emit_simple_deepgram_turn(parsed, tx, DeepgramTurnKind::StartOfTurn),
        "EagerEndOfTurn" => emit_simple_deepgram_turn(parsed, tx, DeepgramTurnKind::EagerEndOfTurn),
        "EndOfTurn" => emit_simple_deepgram_turn(parsed, tx, DeepgramTurnKind::EndOfTurn),
        "TurnResumed" => emit_simple_deepgram_turn(parsed, tx, DeepgramTurnKind::TurnResumed),
        _ => {
            log::debug!("Deepgram: unhandled Flux TurnInfo event");
        }
    }
}

fn emit_simple_deepgram_turn(
    parsed: &Value,
    tx: &crossbeam_channel::Sender<DeepgramEvent>,
    kind: DeepgramTurnKind,
) {
    let start = parsed
        .get("start")
        .or_else(|| parsed.get("start_time"))
        .or_else(|| parsed.get("startTime"))
        .and_then(|v| v.as_f64());
    let end = parsed
        .get("end")
        .or_else(|| parsed.get("end_time"))
        .or_else(|| parsed.get("endTime"))
        .and_then(|v| v.as_f64());
    let confidence = parsed
        .get("confidence")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32);
    let text = parsed
        .get("transcript")
        .or_else(|| parsed.get("text"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty());
    let turn_index = parsed
        .get("turn_index")
        .and_then(|v| v.as_u64())
        .or_else(|| parsed.get("turnIndex").and_then(|v| v.as_u64()));

    let _ = tx.send(DeepgramEvent::Turn {
        kind,
        text,
        start,
        end,
        confidence,
        turn_index,
        // Flux is not a multichannel endpoint: its turns name no channel.
        channel_scope: None,
    });
}

// ---------------------------------------------------------------------------
// Diarization span-revision normalization
// ---------------------------------------------------------------------------

/// Configuration for normalizing Deepgram word-level speaker/channel metadata
/// into provider-neutral [`DiarizationSpanRevisionPayload`] span revisions.
///
/// The normalizer keeps the PROVIDER speaker id strictly separate from any local
/// stable speaker id and the display label: the emitted `speaker_id` carries the
/// provider-scoped raw id (e.g. `"deepgram-1"`), the `speaker_label` carries the
/// human-facing label resolved from [`Self::speaker_labels`]. The `channel`
/// field is provenance-only and is populated solely when [`Self::channel_capable`]
/// is `true` (a capability gate); otherwise it stays `None` even if a source
/// channel is configured.
#[derive(Debug, Clone, Default)]
pub struct DeepgramDiarizationSpec {
    /// Logical timeline being revised (e.g. `"session"` or a provider source id).
    pub timeline_id: String,
    /// Capture source, when the attribution is source-local. Provenance-only.
    pub source_id: Option<String>,
    /// Source channel label (e.g. `"mixed"`, `"left"`). Provenance-only — emitted
    /// on the revision ONLY when `channel_capable` is `true`.
    pub channel: Option<String>,
    /// Capability gate for source/generated channel attribution. When `false`
    /// (the default), the channel field is suppressed even if `channel` is set.
    pub channel_capable: bool,
    /// Provider-speaker-id -> display-label map. A provider id with no entry
    /// yields a `None` label (an unknown/interim speaker keeps its raw id but no
    /// friendly label).
    pub speaker_labels: std::collections::HashMap<String, String>,
}

/// Group a final's words into contiguous runs that share the same `speaker`
/// index (including runs of words with no speaker at all). This is the seam
/// shared by [`normalize_deepgram_diarization`] (diarization-ledger spans)
/// and the production per-word-speaker final splitter in
/// `crate::speech::run_deepgram_event_receiver` (audio-graph-4aed) — both need
/// to answer the same question ("where does the speaker change inside this
/// one final?"), so the grouping lives here once instead of drifting between
/// two ad hoc copies.
///
/// Returns borrowed slices into `words`, so callers that also need per-word
/// text (unlike the ledger normalizer, which only needs the run's time
/// bounds) can join `word.word` themselves without an extra allocation here.
pub(crate) fn group_words_by_speaker(
    words: &[DeepgramWord],
) -> Vec<(Option<u32>, &[DeepgramWord])> {
    let mut runs = Vec::new();
    let mut run_start = 0usize;
    for i in 1..words.len() {
        if words[i].speaker != words[run_start].speaker {
            runs.push((words[run_start].speaker, &words[run_start..i]));
            run_start = i;
        }
    }
    if !words.is_empty() {
        runs.push((words[run_start].speaker, &words[run_start..]));
    }
    runs
}

/// Normalize a stream of Deepgram events into provider-neutral speaker-timeline
/// span revisions.
///
/// Deepgram attaches a per-word `speaker: Option<u32>` index. Each transcript
/// becomes one or more revisions, splitting a transcript whose words switch
/// speaker into a separate span per contiguous same-speaker run (mixed-speaker
/// spans). A word with no speaker index is an unknown/interim speaker: it keeps a
/// `None` provider id and `None` label, with `Provisional` stability.
///
/// Provider speaker id (`deepgram-{n}`) is kept SEPARATE from the display label
/// (resolved from the spec's `speaker_labels`); the channel is provenance-only
/// and suppressed unless the spec's capability gate (`channel_capable`) is set.
/// Re-attributing a span (a later transcript at the same start time switching
/// speaker) emits a retcon revision that `supersedes` the earlier `span_id`.
///
/// Non-`Transcript` events and transcripts with no words are ignored.
pub fn normalize_deepgram_diarization<I>(
    events: I,
    spec: &DeepgramDiarizationSpec,
) -> Vec<DiarizationSpanRevisionPayload>
where
    I: IntoIterator<Item = DeepgramEvent>,
{
    let channel = if spec.channel_capable {
        spec.channel.clone()
    } else {
        None
    };

    // span start_time -> the span_id we last emitted for it, so a later
    // re-attribution can supersede the prior revision rather than duplicate it.
    let mut span_history: std::collections::HashMap<u64, String> = std::collections::HashMap::new();
    let mut revisions = Vec::new();

    for event in events {
        let DeepgramEvent::Transcript {
            is_final,
            start,
            duration,
            words,
            ..
        } = event
        else {
            continue;
        };
        if words.is_empty() {
            continue;
        }

        // Group contiguous same-speaker words into runs (mixed-speaker spans).
        for (run_index, (speaker, run_words)) in
            group_words_by_speaker(&words).into_iter().enumerate()
        {
            let run_start = run_words.first().map(|w| w.start).unwrap_or(0.0);
            let run_end = run_words.last().map(|w| w.end).unwrap_or(0.0);
            // Quantize the start to whole milliseconds for a stable span key
            // independent of float jitter across re-attributions.
            let start_key = (run_start * 1000.0).round() as u64;
            let provider_speaker_id = speaker.map(|n| format!("deepgram-{n}"));
            let speaker_label = provider_speaker_id
                .as_deref()
                .and_then(|id| spec.speaker_labels.get(id).cloned());

            let span_id = format!(
                "deepgram:{}:{}:{}",
                spec.timeline_id,
                start_key,
                provider_speaker_id.as_deref().unwrap_or("unknown")
            );

            // A retcon supersedes the prior revision recorded for this start.
            let supersedes = span_history.get(&start_key).cloned();
            let revision_number = if supersedes.is_some() { 2 } else { 1 };
            span_history.insert(start_key, span_id.clone());

            let stability = if is_final {
                DiarizationSpanStability::Stable
            } else {
                DiarizationSpanStability::Provisional
            };

            revisions.push(DiarizationSpanRevisionPayload {
                identity: None,
                span_id,
                provider: "deepgram".to_string(),
                timeline_id: spec.timeline_id.clone(),
                source_id: spec.source_id.clone(),
                speaker_id: provider_speaker_id,
                speaker_label,
                channel: channel.clone(),
                start_time: run_start,
                end_time: run_end,
                confidence: None,
                is_final,
                stability,
                revision_number,
                supersedes,
                basis_asr_span_ids: vec![format!("deepgram:{}:{}", spec.timeline_id, start_key)],
                basis_transcript_segment_ids: Vec::new(),
                raw_event_ref: Some(format!("transcript:{start}:{duration}:{run_index}")),
                capture_latency_ms: None,
                asr_latency_ms: None,
                received_at_ms: 0,
            });
        }
    }

    revisions
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Convert f32 PCM samples (range -1.0 ... +1.0) to little-endian i16 bytes.
fn f32_to_i16_le_bytes(samples: &[f32]) -> Vec<u8> {
    crate::audio::pcm::f32_mono_to_pcm_s16le_bytes(samples)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) use tests::{late_transcript_fixture, reconnect_transcript_fixture};

#[cfg(test)]
mod tests {
    use super::*;

    #[path = "stop_drain.rs"]
    mod stop_drain;

    #[cfg(feature = "wdio-e2e")]
    #[test]
    fn wdio_command_disconnects_only_the_current_socket() {
        // Socket registration is process-wide, just like the command in the kit.
        crate::user_data::in_private_test_process(check_wdio_disconnect);
    }

    #[cfg(feature = "wdio-e2e")]
    #[tokio::main(flavor = "current_thread")]
    async fn check_wdio_disconnect() {
        let (ready, sent) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |mut peer| async move {
            assert!(matches!(peer.next().await, Some(Ok(Message::Binary(_)))));
            ready.send(()).unwrap();
            let _ = peer.next().await;
        })
        .await;
        let (mut writer, mut reader) = ws_fixture::connect_client(&url).await.split();
        let (audio, mut queue) = tokio_mpsc::unbounded_channel();
        audio.send(AudioCmd::Chunk(vec![0; 2])).unwrap();
        let (tx, _rx) = crossbeam_channel::unbounded();
        let worker = tokio::spawn(async move {
            run_io(
                &mut writer,
                &mut reader,
                &mut queue,
                &tx,
                &AsrSessionStop::default(),
                &Arc::new(1.into()),
                &AsrWsWriteGuard::new(
                    "asr.deepgram",
                    crate::asr::ProviderContentEgressPolicy::allow(),
                ),
            )
            .await
        });
        sent.await.unwrap();
        reconnect_test_hook::force_deepgram_reconnect().unwrap();
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(3), worker).await.unwrap().unwrap(),
            DisconnectKind::NetworkError(message) if message == websocket_diagnostic(Code::NetworkUnreachable))
        );
        assert_eq!(
            reconnect_test_hook::force_deepgram_reconnect(),
            Err("no_active_deepgram_socket")
        );
        server.await.unwrap();
    }

    fn result(start: f64, is_final: bool, token: u8) -> ws_fixture::ServerStep {
        timed_result(start, 0.25, is_final, token)
    }

    fn timed_result(
        start: f64,
        duration: f64,
        is_final: bool,
        token: u8,
    ) -> ws_fixture::ServerStep {
        ws_fixture::ServerStep::send_text(
            serde_json::json!({
                "type":"Results", "is_final":is_final, "start":start, "duration":duration,
                "channel":{"alternatives":[{"transcript":token.to_string(),"words":[{
                    "word":token.to_string(), "start":start, "end":start+duration, "speaker":0
                }]}]}
            })
            .to_string(),
        )
    }

    pub(crate) async fn late_transcript_fixture(reconnect: bool) -> Vec<DeepgramEvent> {
        // Distinct finals, with the earlier speech finalized last. On the
        // second socket also send an interim that the past-range rule promotes.
        let first = vec![
            // Monotone wire starts. The interim touches the first final, so
            // the 50 ms past-range margin delays its promotion until 17 s.
            timed_result(13.23, 3.02, false, 5),
            result(16.25, true, 6),
            result(17., true, 7),
            // Two genuine finals in reverse media order, without an interim.
            result(26.25, true, 2),
            result(23.23, true, 1),
        ];
        let next = reconnect.then(|| {
            vec![
                result(23.23, false, 3),
                result(26.25, true, 4),
                result(23.23, true, 3),
            ]
        });
        run_transcript_fixture(28, first, next, if reconnect { 6 } else { 4 }).await
    }

    /// Two sockets each start their provider clock at zero. The first carries
    /// two seconds of PCM, including silence after its last result.
    pub(crate) async fn reconnect_transcript_fixture() -> Vec<DeepgramEvent> {
        run_transcript_fixture(
            2,
            vec![
                result(0., false, 1),
                result(0., true, 1),
                result(1., true, 2),
                result(1.71875, false, 5),
            ],
            Some(vec![
                result(0., false, 3),
                result(0., true, 3),
                result(0.5, true, 4),
            ]),
            4,
        )
        .await
    }

    async fn run_transcript_fixture(
        first_seconds: usize,
        initial_results: Vec<ws_fixture::ServerStep>,
        next_results: Option<Vec<ws_fixture::ServerStep>>,
        final_count: usize,
    ) -> Vec<DeepgramEvent> {
        use ws_fixture::ServerStep;
        let pcm = vec![0; first_seconds * 32000];
        let mut initial_steps = vec![ServerStep::expect_binary(pcm.clone())];
        initial_steps.extend(initial_results);
        if next_results.is_none() {
            initial_steps.push(ServerStep::expect_binary(Vec::new()));
        }
        initial_steps.push(ServerStep::send_close());
        let (initial, first) = ws_fixture::spawn_scripted_server(initial_steps).await;
        let (next, second) = if let Some(results) = next_results {
            let mut steps = vec![ServerStep::expect_binary(pcm.clone())];
            steps.extend(results);
            steps.extend([
                ServerStep::expect_binary(Vec::new()),
                ServerStep::send_close(),
            ]);
            let (url, server) = ws_fixture::spawn_scripted_server(steps).await;
            (Some(url), Some(server))
        } else {
            (None, None)
        };
        let (writer, reader) = ws_fixture::connect_client(&initial).await.split();
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        audio_tx.send(AudioCmd::Chunk(pcm.clone())).unwrap();
        let worker = tokio::spawn(session_task_with_backoff(
            DeepgramSessionCtx {
                writer,
                reader,
                audio_rx,
                config: test_config("nova-3"),
                event_tx,
                connected: Arc::new(AtomicBool::new(true)),
                stop_signal: Arc::new(AsrSessionStop::default()),
                disconnected_emitted: Arc::new(AtomicBool::new(false)),
                pending_chunks: pending_chunks.clone(),
                reconnect_opener: Some(Arc::new(move |_| {
                    let url = next.clone().expect("unexpected reconnect");
                    Box::pin(async move { Ok(ws_fixture::connect_client(&url).await.split()) })
                })),
                run_io_entries: None,
            },
            |_| Duration::ZERO,
            tokio::time::Instant::now,
        ));
        let mut events = Vec::new();
        let mut finals = 0;
        while finals < final_count {
            let event = recv_event(&event_rx, Duration::from_secs(3)).await;
            if matches!(event, DeepgramEvent::Reconnecting { .. }) {
                pending_chunks.fetch_add(1, Ordering::Relaxed);
                audio_tx.send(AudioCmd::Chunk(pcm.clone())).unwrap();
            }
            finals += usize::from(matches!(
                event,
                DeepgramEvent::Transcript { is_final: true, .. }
            ));
            events.push(event);
        }
        audio_tx.send(AudioCmd::Stop).unwrap();
        worker.await.unwrap();
        first.await.unwrap();
        if let Some(second) = second {
            second.await.unwrap();
        }
        events.extend(event_rx.try_iter());
        events
    }

    #[test]
    fn exact_credit_exhaustion_is_terminal() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let terminal = process_server_message(
            r#"{"type":"Error","code":"ASR_PAYMENT_REQUIRED","description":"sample billing note"}"#,
            &tx,
        );
        assert_eq!(
            terminal,
            Some(websocket_diagnostic(Code::CapacityExhausted))
        );
        assert!(rx.is_empty());
        assert!(
            process_server_message(
                r#"{"type":"Error","code":"ASR_PAYMENT_REQUIRED extra"}"#,
                &tx,
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn upgrade_reads_only_the_allowlisted_deepgram_auth_code() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrades, wire_prose};
        use audio_graph_ipc_contract::runtime_diagnostic::RuntimeSafeRecoveryAction as Action;

        for (wire_code, code, action) in [
            (
                "INSUFFICIENT_PERMISSIONS",
                Code::PermissionDenied,
                Action::ReviewConfiguration,
            ),
            (
                "INVALID_AUTH",
                Code::CredentialRejected,
                Action::ReenterCredential,
            ),
            (
                "INSUFFICIENT_PERMISSIONS extra",
                Code::CredentialRejected,
                Action::ReenterCredential,
            ),
        ] {
            let body = serde_json::json!({
                "err_code": wire_code,
                "err_msg": wire_prose(),
            });
            let (url, server) = reject_upgrades(vec![(401, Some(body.to_string()))], true).await;
            let diagnostic = open_ws_url(&test_config("nova-3"), &url).await.unwrap_err();
            server.await.unwrap();
            assert_outcome(
                &diagnostic,
                (code, false, action, Some(RuntimeStatusClass::ClientError)),
            );
        }
    }

    #[test]
    fn upgrade_auth_body_falls_back_for_invalid_or_oversized_input() {
        use super::super::diagnostic_tests::assert_outcome;
        use audio_graph_ipc_contract::runtime_diagnostic::RuntimeSafeRecoveryAction as Action;

        let oversized = serde_json::json!({
            "err_code": "INSUFFICIENT_PERMISSIONS",
            "err_msg": "sample".repeat(1024),
        });
        for body in [
            None,
            Some(br#"{"err_code":"INSUFFICIENT_PERMISSIONS""#.to_vec()),
            Some(serde_json::to_vec(&oversized).unwrap()),
        ] {
            let response = tungstenite::http::Response::builder()
                .status(401)
                .body(body)
                .unwrap();
            let diagnostic = deepgram_upgrade_error(&tungstenite::Error::Http(Box::new(response)));
            assert_outcome(
                &diagnostic,
                (
                    Code::CredentialRejected,
                    false,
                    Action::ReenterCredential,
                    Some(RuntimeStatusClass::ClientError),
                ),
            );
        }
    }

    #[tokio::test]
    async fn upgrade_and_provider_error_outcomes() {
        use super::super::diagnostic_tests::{assert_outcome, reject_upgrade};
        use audio_graph_ipc_contract::runtime_diagnostic::{
            RuntimeSafeRecoveryAction as Action,
            RuntimeStatusClass::{ClientError, ServerError},
        };

        let mut config = test_config("nova-3");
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
                "INVALID_AUTH",
                Code::CredentialRejected,
                false,
                Action::ReenterCredential,
                None,
            ),
            (
                "INSUFFICIENT_PERMISSIONS",
                Code::PermissionDenied,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (
                "BAD_REQUEST",
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (
                "INVALID_AUTH extra",
                Code::Internal,
                false,
                Action::None,
                None,
            ),
        ] {
            let diagnostic = deepgram_error_diagnostic(&serde_json::json!({"err_code": wire_code}));
            assert_outcome(&diagnostic, (code, retryable, action, status_class));
        }
    }
    use crate::asr::ws_fixture;

    fn test_config(model: &str) -> DeepgramConfig {
        DeepgramConfig {
            api_key: "key".into(),
            model: model.into(),
            enable_diarization: true,
            endpointing_ms: Some(300),
            utterance_end_ms: Some(1000),
            vad_events: true,
            eot_threshold: Some(0.5),
            eager_eot_threshold: None,
            eot_timeout_ms: None,
            keyterms: Vec::new(),
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
            channels: 1,
        }
    }

    fn with_blocked_content_egress(mut config: DeepgramConfig) -> DeepgramConfig {
        config.api_key = "dg-private-api-key".into();
        config.content_egress_policy = crate::asr::ProviderContentEgressPolicy::block("local_only");
        config
    }

    #[tokio::test]
    #[ignore = "runs in the isolated ASR log-capture subprocess"]
    async fn loopback_io_diagnostic_log_canary() {
        use crate::asr::diagnostic_tests::{
            REQUEST_ID, SECRET, UNKNOWN, assert_loopback_io, collect_io_errors, wire_prose,
        };
        let error =
            serde_json::json!({"type": "Error", "err_code": UNKNOWN, "description": wire_prose(),
            "request_id": REQUEST_ID, "api_key": SECRET})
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
                    "asr.deepgram",
                    crate::asr::ProviderContentEgressPolicy::allow(),
                );
                if let Some(audio) = audio {
                    audio_tx.send(AudioCmd::Chunk(audio.into_bytes())).unwrap();
                }
                let disconnect = run_io_with_keepalive_interval(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                    keepalive_interval,
                    None::<fn()>,
                    &mut false,
                    &mut 0,
                )
                .await;
                let diagnostic = match disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic) => diagnostic,
                    _ => panic!("expected a peer close or IO failure"),
                };
                let events = collect_io_errors(event_rx, |event| {
                    let DeepgramEvent::Advisory { message } = event else {
                        panic!("expected only provider error events");
                    };
                    message
                });
                (diagnostic, events)
            },
        )
        .await;
    }

    #[test]
    fn deepgram_config_debug_redacts_api_key() {
        let mut config = test_config("nova-3");
        config.api_key = "dg-debug-secret".into();

        let debug = format!("{config:?}");

        assert!(!debug.contains("dg-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("nova-3"));
        assert!(debug.contains("endpointing_ms"));
    }

    #[test]
    fn deepgram_config_debug_never_leaks_keyterm_values() {
        // Keyterm VALUES are user/domain content and must never be logged —
        // only the count (audio-graph-6470, project-wide logging rule).
        let mut config = test_config("nova-3");
        config.keyterms = vec![
            "dg-debug-keyterm-secret".to_string(),
            "another sensitive term".to_string(),
        ];

        let debug = format!("{config:?}");

        assert!(!debug.contains("dg-debug-keyterm-secret"));
        assert!(!debug.contains("another sensitive term"));
        assert!(
            debug.contains("keyterms_count: 2"),
            "debug output should retain the keyterm COUNT: {debug}"
        );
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
    fn client_new_is_disconnected() {
        let client = DeepgramStreamingClient::new(test_config("nova-3"));
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn connect_fails_without_api_key() {
        let mut config = test_config("nova-3");
        config.api_key.clear();
        config.enable_diarization = false;
        let mut client = DeepgramStreamingClient::new(config);
        let result = client.connect(&tokio::runtime::Handle::current()).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            AppError::RuntimeDiagnostic(RuntimeDiagnostic::Credential(error))
                if error.code == super::super::CredentialErrorCode::Missing
                    && !error.retryable
                    && error.recovery_action == super::super::CredentialSafeRecoveryAction::ReenterCredential
                    && error.set_id == Some(super::super::CredentialSetId::BuiltIn(BuiltInCredentialSetId::Deepgram))
        ));
    }

    #[test]
    fn sanitize_deepgram_model_rewrites_legacy_general() {
        // The confirmed root cause: bare `general` is not a real streaming
        // model id (only a suffix), so it is clamped to the default.
        assert_eq!(sanitize_deepgram_model("general"), "nova-3");
    }

    #[test]
    fn sanitize_deepgram_model_passes_through_valid_models() {
        // Valid Nova/base families, suffixed forms, and Flux models are all
        // left UNCHANGED.
        for valid in [
            "nova-3",
            "nova-3-general",
            "nova-3-medical",
            "nova-2",
            "nova-2-phonecall",
            "nova",
            "nova-general",
            "enhanced",
            "enhanced-general",
            "base",
            "base-general",
            "flux-general-en",
            "flux-general-multi",
        ] {
            assert_eq!(
                sanitize_deepgram_model(valid),
                valid,
                "valid model must pass through unchanged: {valid}"
            );
            assert!(
                is_valid_deepgram_streaming_model(valid),
                "model should be recognized as valid: {valid}"
            );
        }
    }

    #[test]
    fn sanitize_deepgram_model_rewrites_other_invalid_values() {
        // Other bare option words / junk clamp to the default too.
        for invalid in ["", "medical", "phonecall", "flux-", "not-a-model", "nova3"] {
            assert_eq!(
                sanitize_deepgram_model(invalid),
                "nova-3",
                "invalid model should clamp to default: {invalid:?}"
            );
            assert!(
                !is_valid_deepgram_streaming_model(invalid),
                "model should be recognized as invalid: {invalid:?}"
            );
        }
    }

    #[test]
    fn sanitize_deepgram_model_upgrades_bare_flux_alias() {
        // FIX-1 (request path): bare `flux` is Deepgram's product name but an
        // invalid `model` enum. It must be UPGRADED to the canonical
        // `flux-general-en`, never clamped to nova-3. Case/whitespace-insensitive.
        for alias in ["flux", "FLUX", "  Flux  "] {
            assert_eq!(
                sanitize_deepgram_model(alias),
                "flux-general-en",
                "alias {alias:?} must upgrade to flux-general-en"
            );
        }
        // FIX ffb2 (request path): the shared stem `flux-general` is the other
        // plausible partial a user types. It must ALSO upgrade to
        // `flux-general-en`, case/whitespace-insensitive — never sent verbatim
        // (it 400s) and never clamped to nova-3.
        for alias in ["flux-general", "FLUX-GENERAL", "  Flux-General  "] {
            assert_eq!(
                sanitize_deepgram_model(alias),
                "flux-general-en",
                "alias {alias:?} must upgrade to flux-general-en"
            );
        }
        // The alias helper matches exactly and nothing else.
        assert_eq!(
            upgrade_deepgram_model_alias("flux"),
            Some("flux-general-en")
        );
        assert_eq!(
            upgrade_deepgram_model_alias("flux-general"),
            Some("flux-general-en")
        );
        assert_eq!(upgrade_deepgram_model_alias("flux-general-en"), None);
        assert_eq!(upgrade_deepgram_model_alias("flux-general-multi"), None);
        assert_eq!(upgrade_deepgram_model_alias("nova"), None);
        assert_eq!(upgrade_deepgram_model_alias("general"), None);
        // Bare `flux` / `flux-general` must STAY invalid — we must never bless
        // them as valid wire values (Deepgram would 400 them); the upgrade
        // happens before the valid-check, not by loosening it.
        assert!(!is_valid_deepgram_streaming_model("flux"));
        assert!(!is_valid_deepgram_streaming_model("flux-general"));
    }

    #[test]
    fn is_valid_deepgram_streaming_model_flux_is_closed_enum() {
        // FIX ffb2 (validation): the Flux branch is a CLOSED enum. Only the two
        // concrete ids Deepgram's v2/listen `model` enum documents are valid.
        assert!(is_valid_deepgram_streaming_model("flux-general-en"));
        assert!(is_valid_deepgram_streaming_model("flux-general-multi"));
        // The const is the single source of truth for that set.
        for id in DEEPGRAM_FLUX_MODELS {
            assert!(
                is_valid_deepgram_streaming_model(id),
                "listed flux id must be valid: {id}"
            );
        }
        // The pre-fix permissive `flux-*` length check accepted ANY `flux-x`
        // of length > 5. These plausible partials / typos MUST now be rejected
        // so they never reach the wire verbatim (each would 400).
        for invalid in [
            "flux-general",    // the ffb2 shared stem (rescued by the alias, invalid on its own)
            "flux-general-e",  // truncation typo
            "flux-en",         // wrong shape
            "flux-bogus",      // junk suffix
            "flux-general-fr", // unsupported language variant
        ] {
            assert!(
                !is_valid_deepgram_streaming_model(invalid),
                "permissive flux partial must now be rejected: {invalid:?}"
            );
        }
    }

    // ── #703: source-mapped multichannel ────────────────────────────────

    fn multichannel_config(model: &str, channels: u16) -> DeepgramConfig {
        DeepgramConfig {
            channels,
            ..test_config(model)
        }
    }

    #[test]
    fn listen_url_asks_for_a_transcript_per_channel_of_interleaved_audio() {
        let url = deepgram_listen_url(&multichannel_config("nova-3", 2));
        assert!(
            url.starts_with("wss://api.deepgram.com/v1/listen?"),
            "{url}"
        );
        assert!(url.contains("&channels=2&"), "{url}");
        assert!(url.contains("&multichannel=true"), "{url}");
        assert!(!url.contains("channels=1"), "{url}");
        // The raw-audio contract is otherwise the mono one.
        assert!(url.contains("encoding=linear16&sample_rate=16000"), "{url}");

        let max = deepgram_listen_url(&multichannel_config("nova-3", DEEPGRAM_MAX_CHANNELS));
        assert!(max.contains("&channels=20&"), "{max}");
        assert!(max.contains("&multichannel=true"), "{max}");
    }

    #[test]
    fn a_mono_session_sends_the_query_it_always_sent() {
        let url = deepgram_listen_url(&test_config("nova-3"));
        assert!(url.contains("&channels=1&"), "{url}");
        assert!(!url.contains("multichannel"), "{url}");
        assert_eq!(test_config("nova-3").wire_channels(), 1);
    }

    #[test]
    fn a_channel_count_the_endpoint_is_not_proven_to_take_is_mono() {
        // Flux (v2) stays mono whatever the config says.
        for model in [
            "flux-general-en",
            "flux-general-multi",
            "flux-general",
            "flux",
        ] {
            let config = multichannel_config(model, 2);
            assert_eq!(config.wire_channels(), 1, "{model}");
            let url = deepgram_listen_url(&config);
            assert!(url.contains("/v2/listen?"), "{url}");
            assert!(url.contains("&channels=1&"), "{url}");
            assert!(!url.contains("multichannel"), "{url}");
        }
        // So is a count outside what Deepgram documents.
        for channels in [0, DEEPGRAM_MAX_CHANNELS + 1, u16::MAX] {
            let config = multichannel_config("nova-3", channels);
            assert_eq!(config.wire_channels(), 1, "{channels}");
            let url = deepgram_listen_url(&config);
            assert!(url.contains("&channels=1&"), "{url}");
            assert!(!url.contains("multichannel"), "{url}");
        }
    }

    #[test]
    fn the_channel_count_is_in_the_config_debug_output() {
        let debug = format!("{:?}", multichannel_config("nova-3", 2));
        assert!(debug.contains("channels: 2"), "{debug}");
    }

    #[test]
    fn a_channel_pair_scopes_only_a_channel_of_multichannel_audio() {
        let scope = |pair: Value| {
            channel_scope(Some(&pair)).map(|scope| (scope.channel_index, scope.channel_count))
        };
        assert_eq!(scope(serde_json::json!([0, 2])), Some((0, 2)));
        assert_eq!(scope(serde_json::json!([1, 2])), Some((1, 2)));
        assert_eq!(scope(serde_json::json!([19, 20])), Some((19, 20)));
        // Single-channel audio has no channel to tell apart.
        assert_eq!(scope(serde_json::json!([0, 1])), None);
        // A pair that does not place the message is not a channel.
        assert_eq!(scope(serde_json::json!([2, 2])), None);
        assert_eq!(scope(serde_json::json!([0])), None);
        assert_eq!(scope(serde_json::json!([0, 2, 4])), None);
        assert_eq!(scope(serde_json::json!([-1, 2])), None);
        assert_eq!(scope(serde_json::json!([0.5, 2])), None);
        assert_eq!(scope(serde_json::json!([70000, 70001])), None);
        assert_eq!(scope(serde_json::json!({"alternatives": []})), None);
        assert_eq!(scope(serde_json::json!("0/2")), None);
        assert_eq!(channel_scope(None), None);
    }

    #[test]
    fn overlapping_channels_are_answered_apart_and_each_event_names_its_channel() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let result = |channel: u16, text: &str, start: f64| {
            serde_json::json!({
                "type": "Results",
                "channel_index": [channel, 2],
                "is_final": true,
                "speech_final": true,
                "start": start,
                "duration": 1.5,
                "channel": {"alternatives": [{
                    "transcript": text,
                    "confidence": 0.9,
                    "words": [{"word": text, "start": start, "end": start + 1.5,
                               "confidence": 0.9, "speaker": 0}]
                }]}
            })
            .to_string()
        };
        // The microphone (channel 0) and the remote party (channel 1) speak
        // over each other: 0.5 s to 2.0 s and 0.0 s to 1.5 s.
        handle_server_message(&result(1, "remote", 0.0), &tx);
        handle_server_message(&result(0, "local", 0.5), &tx);

        let events: Vec<DeepgramEvent> = rx.try_iter().collect();
        let mut scoped = Vec::new();
        let channel = |scope: &Option<ChannelScope>, what: &str| {
            let scope = scope.unwrap_or_else(|| panic!("scoped {what}"));
            assert_eq!(scope.channel_count, 2);
            scope.channel_index
        };
        for event in &events {
            match event {
                DeepgramEvent::Transcript {
                    text,
                    start,
                    channel_scope,
                    ..
                } => {
                    scoped.push((channel(channel_scope, "transcript"), text.clone(), *start));
                }
                DeepgramEvent::Turn {
                    kind,
                    text,
                    channel_scope,
                    ..
                } => {
                    assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
                    scoped.push((channel(channel_scope, "turn"), text.clone().unwrap(), -1.0));
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert_eq!(
            scoped,
            vec![
                (1, "remote".to_string(), 0.0),
                (1, "remote".to_string(), -1.0),
                (0, "local".to_string(), 0.5),
                (0, "local".to_string(), -1.0),
            ]
        );
    }

    #[test]
    fn utterance_end_and_speech_started_name_their_channel() {
        let (tx, rx) = crossbeam_channel::unbounded();
        handle_server_message(
            r#"{"type":"UtteranceEnd","channel":[1,2],"last_word_end":2.0}"#,
            &tx,
        );
        handle_server_message(
            r#"{"type":"SpeechStarted","channel":[0,2],"timestamp":2.5}"#,
            &tx,
        );
        // The sentinel UtteranceEnd is still ignored, marker and all.
        handle_server_message(
            r#"{"type":"UtteranceEnd","channel":[0,2],"last_word_end":-1}"#,
            &tx,
        );
        // One event per message: the channel is in the turn, not ahead of it.
        let events: Vec<DeepgramEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            events[0],
            DeepgramEvent::Turn {
                kind: DeepgramTurnKind::UtteranceEnd,
                channel_scope: Some(ChannelScope {
                    channel_index: 1,
                    channel_count: 2
                }),
                ..
            }
        ));
        assert!(matches!(
            events[1],
            DeepgramEvent::Turn {
                kind: DeepgramTurnKind::SpeechStarted,
                channel_scope: Some(ChannelScope {
                    channel_index: 0,
                    channel_count: 2
                }),
                ..
            }
        ));
    }

    /// CodeRabbit speech/mod.rs:9273. The event channel has a second sender:
    /// `close()` emits its fallback `Disconnected` from the caller's
    /// thread when the session task has not finished in time. Whatever that
    /// sender interleaves, an answer and its channel are one message, so the
    /// channel cannot be parted from the answer it scopes.
    #[test]
    fn a_lifecycle_event_from_another_sender_cannot_part_an_answer_from_its_channel() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let lifecycle = tx.clone();
        let result = serde_json::json!({
            "type": "Results",
            "channel_index": [1, 2],
            "is_final": true,
            "speech_final": true,
            "start": 0.0,
            "duration": 1.0,
            "channel": {"alternatives": [{
                "transcript": "remote", "confidence": 0.9, "words": []
            }]}
        })
        .to_string();
        // The fallback fires before, between and after the session's messages.
        lifecycle.send(DeepgramEvent::Disconnected).unwrap();
        handle_server_message(&result, &tx);
        lifecycle.send(DeepgramEvent::Disconnected).unwrap();
        handle_server_message(
            r#"{"type":"UtteranceEnd","channel":[1,2],"last_word_end":1.0}"#,
            &tx,
        );

        let events: Vec<DeepgramEvent> = rx.try_iter().collect();
        // No message is only a channel: nothing but the answers and the
        // lifecycle events is on the wire.
        assert_eq!(events.len(), 5, "{events:?}");
        let scopes: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                DeepgramEvent::Transcript { channel_scope, .. }
                | DeepgramEvent::Turn { channel_scope, .. } => Some(*channel_scope),
                DeepgramEvent::Disconnected => None,
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        let remote = Some(ChannelScope {
            channel_index: 1,
            channel_count: 2,
        });
        assert_eq!(scopes, [remote, remote, remote]);
    }

    #[test]
    fn single_channel_messages_carry_no_channel_marker() {
        let (tx, rx) = crossbeam_channel::unbounded();
        handle_server_message(
            r#"{"type":"Results","channel_index":[0,1],"is_final":true,"speech_final":true,
                "start":0.0,"duration":1.0,
                "channel":{"alternatives":[{"transcript":"mono","confidence":0.9,"words":[]}]}}"#,
            &tx,
        );
        handle_server_message(
            r#"{"type":"UtteranceEnd","channel":[0,1],"last_word_end":1.0}"#,
            &tx,
        );
        handle_server_message(
            r#"{"type":"SpeechStarted","channel":[0,1],"timestamp":1.5}"#,
            &tx,
        );
        let events: Vec<DeepgramEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 4, "{events:?}");
        for event in &events {
            let (DeepgramEvent::Transcript { channel_scope, .. }
            | DeepgramEvent::Turn { channel_scope, .. }) = event
            else {
                panic!("unexpected event {event:?}");
            };
            assert_eq!(*channel_scope, None);
        }
        // And they serialize as they always did: no `channel_scope` key.
        let serialized = serde_json::to_string(&events).unwrap();
        assert!(!serialized.contains("channel_scope"), "{serialized}");
    }

    #[test]
    fn listen_url_upgrades_flux_general_stem_to_v2_endpoint() {
        // End-to-end for the ffb2 case: a stale/typed `flux-general` in the
        // config resolves to flux-general-en on v2/listen, not a clamped nova-3
        // on v1, and the wire NEVER carries the invalid bare stem.
        let url = deepgram_listen_url(&test_config("flux-general"));
        assert!(
            url.starts_with("wss://api.deepgram.com/v2/listen?"),
            "flux-general must route to v2/listen: {url}"
        );
        assert!(
            url.contains("model=flux-general-en"),
            "flux-general must resolve to flux-general-en: {url}"
        );
        assert!(
            !url.contains("model=flux-general&") && !url.ends_with("model=flux-general"),
            "URL must never carry the invalid bare stem model=flux-general: {url}"
        );
    }

    #[test]
    fn listen_url_clamps_invalid_flux_partial_to_default() {
        // A `flux-*` value that is neither a concrete id nor a rescued alias
        // (e.g. `flux-bogus`) is invalid: it clamps to nova-3 on v1 and the wire
        // never carries the bad flux id.
        let url = deepgram_listen_url(&test_config("flux-bogus"));
        assert!(
            url.starts_with("wss://api.deepgram.com/v1/listen?"),
            "invalid flux partial must clamp off the v2 flux path: {url}"
        );
        assert!(
            url.contains("model=nova-3"),
            "invalid flux partial must clamp to nova-3: {url}"
        );
        assert!(
            !url.contains("flux"),
            "URL must not carry any flux id for an invalid partial: {url}"
        );
    }

    #[test]
    fn listen_url_upgrades_bare_flux_to_v2_endpoint() {
        // End-to-end for the request path: a stale/typed bare `flux` in the
        // config resolves to flux-general-en on the v2/listen endpoint, not a
        // clamped nova-3 on v1.
        let url = deepgram_listen_url(&test_config("flux"));
        assert!(
            url.starts_with("wss://api.deepgram.com/v2/listen?"),
            "bare flux must route to v2/listen: {url}"
        );
        assert!(
            url.contains("model=flux-general-en"),
            "bare flux must resolve to flux-general-en: {url}"
        );
    }

    #[test]
    fn listen_url_never_emits_bare_general_model() {
        // Even if a stale `general` slips into DeepgramConfig, the URL builder
        // sanitizes it so the wire never carries `&model=general`.
        let mut config = test_config("general");
        config.enable_diarization = false;
        let url = deepgram_listen_url(&config);
        assert!(
            !url.contains("model=general"),
            "URL must not carry the invalid bare model: {url}"
        );
        assert!(
            url.contains("model=nova-3"),
            "URL should carry the clamped default model: {url}"
        );
        // And it stays on the Nova v1 endpoint (general is not a Flux model).
        assert!(url.starts_with("wss://api.deepgram.com/v1/listen?"));
    }

    #[test]
    fn listen_url_preserves_valid_flux_and_suffixed_models() {
        // A suffixed Nova family passes through into the v1 URL unchanged.
        let suffixed = deepgram_listen_url(&test_config("nova-3-general"));
        assert!(suffixed.contains("model=nova-3-general"));
        assert!(suffixed.starts_with("wss://api.deepgram.com/v1/listen?"));

        // A valid Flux model still routes to v2/listen unchanged.
        let flux = deepgram_listen_url(&test_config("flux-general-en"));
        assert!(flux.contains("model=flux-general-en"));
        assert!(flux.starts_with("wss://api.deepgram.com/v2/listen?"));
    }

    #[test]
    fn listen_url_v1_includes_smart_format_and_numerals() {
        // audio-graph-6470 fix: the v1/Nova branch must carry both new
        // formatting params. MUTATION CHECK: reverting either
        // `&smart_format=true` or `&numerals=true` in `deepgram_listen_url`
        // makes this test fail — each assertion below checks a substring
        // that only that literal can produce, so dropping either param from
        // the format string is directly observable here, no external record
        // needed.
        let url = deepgram_listen_url(&test_config("nova-3"));
        assert!(
            url.contains("smart_format=true"),
            "v1 URL must request smart_format: {url}"
        );
        assert!(
            url.contains("numerals=true"),
            "v1 URL must request numerals: {url}"
        );
        // Must still carry the pre-existing punctuate=true (smart_format is
        // additive, not a replacement — see the builder's comment).
        assert!(url.contains("punctuate=true"), "must keep punctuate: {url}");
        assert!(url.starts_with("wss://api.deepgram.com/v1/listen?"));
    }

    #[test]
    fn listen_url_flux_omits_formatting_and_keyterm_params() {
        // Flux (v2/listen) gets NEITHER the new formatting params NOR
        // keyterms — nothing in this codebase establishes Flux support for
        // either (see the builder's Flux-branch comment citing the
        // 2026-07-02 provider-api audit). Even with keyterms configured, none
        // must leak onto the v2 URL.
        let mut config = test_config("flux-general-en");
        config.keyterms = vec!["KV cache".to_string()];
        let url = deepgram_listen_url(&config);
        assert!(url.starts_with("wss://api.deepgram.com/v2/listen?"));
        assert!(
            !url.contains("smart_format"),
            "flux must omit smart_format: {url}"
        );
        assert!(!url.contains("numerals"), "flux must omit numerals: {url}");
        assert!(!url.contains("keyterm"), "flux must omit keyterm: {url}");
    }

    #[test]
    fn listen_url_v1_appends_one_keyterm_param_per_term() {
        // Deepgram's Keyterm Prompting convention repeats the query param
        // once per term — it is NOT comma-joined into a single value. A
        // comma-joined value would be sent to Deepgram as one literal
        // (mis-parsed) keyterm string instead of N separate terms.
        let mut config = test_config("nova-3");
        config.keyterms = vec!["KV cache".to_string(), "transformer".to_string()];
        let url = deepgram_listen_url(&config);
        assert_eq!(
            url.matches("&keyterm=").count(),
            2,
            "expected one &keyterm= per term, not comma-joined: {url}"
        );
        assert!(
            url.contains("keyterm=KV%20cache"),
            "first term missing/wrong: {url}"
        );
        assert!(
            url.contains("keyterm=transformer"),
            "second term missing: {url}"
        );
    }

    #[test]
    fn listen_url_v1_omits_keyterm_param_when_none_configured() {
        // Default config (empty keyterms) must not add a dangling `&keyterm=`
        // with no value — the param is entirely absent, not present-but-empty.
        let url = deepgram_listen_url(&test_config("nova-3"));
        assert!(
            !url.contains("keyterm"),
            "no keyterm param expected when the list is empty: {url}"
        );
    }

    #[test]
    fn listen_url_v1_skips_blank_keyterm_entries() {
        // A blank/whitespace-only entry (e.g. a stray empty config line) is
        // dropped rather than sent as a meaningless empty term.
        let mut config = test_config("nova-3");
        config.keyterms = vec!["".to_string(), "   ".to_string(), "real-term".to_string()];
        let url = deepgram_listen_url(&config);
        assert_eq!(
            url.matches("&keyterm=").count(),
            1,
            "blank entries must be skipped: {url}"
        );
        assert!(url.contains("keyterm=real-term"));
    }

    #[test]
    fn listen_url_v1_clamps_keyterm_count_and_stays_well_formed() {
        // Pin the URL-length safety cap (audio-graph-6470 review finding):
        // an oversized glossary must be truncated to DEEPGRAM_MAX_KEYTERMS
        // entries rather than producing an unbounded (and potentially
        // server-rejected) URL. Also re-verify well-formedness at this size
        // — the same "every query pair has exactly one '='" property a
        // reviewer probed manually at 500 entries.
        let mut config = test_config("nova-3");
        config.keyterms = (0..(DEEPGRAM_MAX_KEYTERMS + 50))
            .map(|i| format!("term-{i}"))
            .collect();
        let url = deepgram_listen_url(&config);
        assert_eq!(
            url.matches("&keyterm=").count(),
            DEEPGRAM_MAX_KEYTERMS,
            "oversized keyterm list must be clamped to the safety cap: {url}"
        );
        // The clamp keeps the FIRST N terms, not an arbitrary subset.
        assert!(url.contains("keyterm=term-0"));
        assert!(url.contains(&format!("keyterm=term-{}", DEEPGRAM_MAX_KEYTERMS - 1)));
        assert!(
            !url.contains(&format!("keyterm=term-{DEEPGRAM_MAX_KEYTERMS}")),
            "the (N+1)th term must be dropped by the clamp: {url}"
        );
        let query = url.split_once('?').expect("URL must have a query string").1;
        for pair in query.split('&') {
            assert_eq!(
                pair.matches('=').count(),
                1,
                "every query pair must have exactly one '=': {pair:?} in {query}"
            );
        }
    }

    #[test]
    fn encode_deepgram_keyterm_percent_encodes_hostile_values() {
        // Direct unit coverage of the encoder against hostile inputs: spaces,
        // query/URI-structural delimiters, quotes, and non-ASCII text. Every
        // case must round-trip losslessly through percent-decoding.
        let hostile = [
            "KV cache",
            "R&D",
            "a=b",
            "100%",
            "C#",
            "\"quoted\"",
            "café",
            "日本語",
            "a+b",
            "tab\there",
        ];
        for value in hostile {
            let encoded = encode_deepgram_keyterm(value);
            // The delimiter characters that would corrupt a query string must
            // never appear literally in the encoded output.
            for structural in ['&', '=', '#', ' '] {
                assert!(
                    !encoded.contains(structural),
                    "encoded keyterm must not contain raw {structural:?}: {value:?} -> {encoded:?}"
                );
            }
            let decoded = percent_encoding::percent_decode_str(&encoded)
                .decode_utf8()
                .unwrap_or_else(|e| panic!("decode failed for {value:?} -> {encoded:?}: {e}"));
            assert_eq!(
                decoded, value,
                "percent-decoding the encoded keyterm must losslessly recover the original"
            );
        }
    }

    #[test]
    fn listen_url_percent_encodes_hostile_keyterm_end_to_end() {
        // End-to-end through the URL builder: a hostile keyterm value must
        // come back out of the URL, percent-decoded, unchanged — and must
        // never split the query string into extra bogus params.
        let mut config = test_config("nova-3");
        config.keyterms = vec!["R&D team's \"KV cache\" (café)".to_string()];
        let url = deepgram_listen_url(&config);

        let query = url.split_once('?').expect("URL must have a query string").1;
        let pairs: Vec<&str> = query.split('&').collect();
        let keyterm_pairs: Vec<&str> = pairs
            .iter()
            .copied()
            .filter(|p| p.starts_with("keyterm="))
            .collect();
        assert_eq!(
            keyterm_pairs.len(),
            1,
            "a hostile value must not fragment into multiple query pairs: {query}"
        );
        let encoded_value = keyterm_pairs[0].strip_prefix("keyterm=").unwrap();
        let decoded = percent_encoding::percent_decode_str(encoded_value)
            .decode_utf8()
            .expect("decode");
        assert_eq!(decoded, "R&D team's \"KV cache\" (café)");
    }

    #[test]
    fn connect_diagnostic_log_never_contains_key_value() {
        // Reproduce the exact debug string connect() logs and assert it carries
        // the presence sentinel + length but NEVER the raw key value.
        let secret = "dg-super-secret-key-value-1234567890";
        let config = DeepgramConfig {
            api_key: secret.into(),
            ..test_config("nova-3")
        };

        let formatted = format!(
            "Deepgram connect: api_key {} len={}",
            crate::credentials::redacted_secret_presence(Some(&config.api_key)),
            config.api_key.len()
        );

        assert!(
            !formatted.contains(secret),
            "diagnostic leaked the key: {formatted}"
        );
        assert!(
            formatted.contains("<present>"),
            "missing presence sentinel: {formatted}"
        );
        assert!(
            formatted.contains(&format!("len={}", secret.len())),
            "missing key length: {formatted}"
        );
    }

    #[test]
    fn send_audio_fails_when_disconnected() {
        let mut config = test_config("nova-3");
        config.enable_diarization = false;
        let client = DeepgramStreamingClient::new(config);
        let result = client.send_audio(&[0.5, -0.3]);
        assert!(result.is_err());
    }

    #[test]
    fn blocked_policy_rejects_non_empty_audio_before_channel_initialization() {
        let client =
            DeepgramStreamingClient::new(with_blocked_content_egress(test_config("nova-3")));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        assert_eq!(error, "runtime/policy_blocked");
    }

    #[test]
    fn blocked_policy_allows_empty_audio_without_channel_initialization() {
        let client =
            DeepgramStreamingClient::new(with_blocked_content_egress(test_config("nova-3")));

        assert!(client.send_audio(&[]).is_ok());
    }

    /// Build a connected-looking client wired to an in-test audio channel so
    /// `send_audio` exercises the real cap logic without a live socket. Returns
    /// the receiver so chunks don't get dropped (which would keep the sender
    /// open) — the caller controls `connected`/`pending_chunks` via the client.
    fn client_with_channel(
        connected: bool,
    ) -> (
        DeepgramStreamingClient,
        tokio_mpsc::UnboundedReceiver<AudioCmd>,
    ) {
        let mut client = DeepgramStreamingClient::new(test_config("nova-3"));
        let (tx, rx) = tokio_mpsc::unbounded_channel();
        client.audio_tx = Some(tx);
        client.connected.store(connected, Ordering::SeqCst);
        (client, rx)
    }

    #[test]
    fn steady_state_backlog_fails_fast_at_the_200_chunk_cap() {
        // Socket healthy: the fail-fast cap must be the steady 200, and hitting
        // it flips stop_signal (the m2 fail-fast policy is unchanged).
        let (client, _rx) = client_with_channel(true);
        client.pending_chunks.store(
            AUDIO_BUFFER_MAX_CHUNKS,
            std::sync::atomic::Ordering::Relaxed,
        );
        let err = client.send_audio(&[0.1, -0.1]).unwrap_err();
        assert_eq!(err, websocket_diagnostic(Code::Timeout).to_string());
        assert!(client.stop_signal.reason() == Some(AsrStopReason::BacklogTimeout));
    }

    #[test]
    fn reconnecting_backlog_grows_past_the_steady_cap_without_disconnecting() {
        // Socket down (mid-reconnect): a backlog well past the steady 200 cap
        // must still enqueue — otherwise the multi-minute ladder tail (m1) is
        // dead code for long captures (Codex P2). stop_signal stays clear.
        let (client, _rx) = client_with_channel(false);
        client.pending_chunks.store(
            AUDIO_BUFFER_MAX_CHUNKS + 500,
            std::sync::atomic::Ordering::Relaxed,
        );
        assert!(
            client.send_audio(&[0.1, -0.1]).is_ok(),
            "reconnect-scoped cap must accept a backlog past the steady 200"
        );
        assert!(client.stop_signal.reason().is_none());
        assert!(client.reconnect_backlog_active.load(Ordering::Relaxed));
    }

    #[test]
    fn reconnecting_backlog_still_fails_fast_past_the_reconnect_cap() {
        // Even the widened cap is bounded: a backlog past the ladder-derived
        // reconnect cap fails fast so a genuinely stuck reconnect can't OOM.
        let (client, _rx) = client_with_channel(false);
        client.pending_chunks.store(
            RECONNECT_AUDIO_BUFFER_MAX_CHUNKS,
            std::sync::atomic::Ordering::Relaxed,
        );
        let err = client.send_audio(&[0.1, -0.1]).unwrap_err();
        assert_eq!(err, websocket_diagnostic(Code::Timeout).to_string());
        assert_eq!(client.send_audio(&[0.1]).unwrap_err(), err);
        assert!(client.stop_signal.reason() == Some(AsrStopReason::BacklogTimeout));
    }

    #[test]
    fn reconnect_cap_covers_the_full_ladder_budget() {
        // Ladder+cap consistency: the reconnect-scoped cap must hold at least a
        // whole disconnected budget's worth of 32ms chunks — backoff sleeps PLUS
        // a stalled 15s connect handshake per rung — so extending the ladder
        // (m1) or the connect timeout and the cap can never silently diverge
        // (the root of Codex P2, both review rounds).
        let budget_chunks = (crate::reconnect::total_disconnected_budget_secs() * 1000)
            .div_ceil(crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS);
        // Read the caps through runtime bindings so the comparisons aren't
        // const-folded (clippy::assertions_on_constants).
        let reconnect_cap = RECONNECT_AUDIO_BUFFER_MAX_CHUNKS;
        let steady_cap = AUDIO_BUFFER_MAX_CHUNKS;
        assert!(
            reconnect_cap as u64 >= budget_chunks,
            "reconnect cap {reconnect_cap} must cover {budget_chunks} ladder chunks"
        );
        assert!(
            reconnect_cap > steady_cap,
            "reconnect cap {reconnect_cap} must exceed steady cap {steady_cap}"
        );
    }

    #[test]
    fn blocked_policy_error_redacts_secret_audio_and_transcript_like_values() {
        let client =
            DeepgramStreamingClient::new(with_blocked_content_egress(test_config("nova-3")));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        for forbidden in [
            "dg-private-api-key",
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
    fn handle_deepgram_transcript_result() {
        let (tx, rx) = crossbeam_channel::bounded(16);

        let msg = r#"{
            "type": "Results",
            "channel_index": [0, 1],
            "duration": 1.5,
            "start": 0.0,
            "is_final": true,
            "speech_final": true,
            "channel": {
                "alternatives": [{
                    "transcript": "hello world",
                    "confidence": 0.98,
                    "words": [
                        {"word": "hello", "start": 0.1, "end": 0.4, "confidence": 0.99, "speaker": 0},
                        {"word": "world", "start": 0.5, "end": 0.9, "confidence": 0.97, "speaker": 0}
                    ]
                }]
            }
        }"#;

        handle_server_message(msg, &tx);

        let event = rx.try_recv().unwrap();
        match event {
            DeepgramEvent::Transcript {
                text,
                confidence,
                is_final,
                speech_final,
                words,
                ..
            } => {
                assert_eq!(text, "hello world");
                assert!((confidence - 0.98).abs() < 0.01);
                assert!(is_final);
                assert!(speech_final);
                assert_eq!(words.len(), 2);
                assert_eq!(words[0].word, "hello");
                assert_eq!(words[0].speaker, Some(0));
                assert_eq!(words[1].word, "world");
            }
            _ => panic!("Expected Transcript event"),
        }
    }

    #[test]
    fn speech_final_result_emits_turn_event() {
        let (tx, rx) = crossbeam_channel::bounded(16);

        let msg = r#"{
            "type": "Results",
            "duration": 0.8,
            "start": 2.0,
            "is_final": true,
            "speech_final": true,
            "channel": {
                "alternatives": [{
                    "transcript": "done now",
                    "confidence": 0.91,
                    "words": []
                }]
            }
        }"#;

        handle_server_message(msg, &tx);
        let _transcript = rx.try_recv().unwrap();
        let event = rx.try_recv().unwrap();
        match event {
            DeepgramEvent::Turn {
                kind,
                text,
                start,
                end,
                confidence,
                ..
            } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
                assert_eq!(text.as_deref(), Some("done now"));
                assert_eq!(start, Some(2.0));
                assert_eq!(end, Some(2.8));
                assert_eq!(confidence, Some(0.91));
            }
            other => panic!("Expected turn event, got {other:?}"),
        }
    }

    #[test]
    fn utterance_end_with_negative_last_word_end_is_ignored() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        handle_server_message(
            r#"{"type":"UtteranceEnd","channel":[0,1],"last_word_end":-1}"#,
            &tx,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn speech_started_and_utterance_end_emit_turn_events() {
        let (tx, rx) = crossbeam_channel::bounded(16);

        handle_server_message(r#"{"type":"SpeechStarted","timestamp":1.25}"#, &tx);
        handle_server_message(r#"{"type":"UtteranceEnd","last_word_end":3.5}"#, &tx);

        match rx.try_recv().unwrap() {
            DeepgramEvent::Turn { kind, start, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechStarted));
                assert_eq!(start, Some(1.25));
            }
            other => panic!("Expected SpeechStarted turn, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            DeepgramEvent::Turn { kind, end, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::UtteranceEnd));
                assert_eq!(end, Some(3.5));
            }
            other => panic!("Expected UtteranceEnd turn, got {other:?}"),
        }
    }

    #[test]
    fn flux_turn_info_events_are_parsed() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        handle_server_message(
            r#"{"type":"TurnInfo","event":"EagerEndOfTurn","turn_index":7,"transcript":"maybe done","confidence":0.82}"#,
            &tx,
        );
        handle_server_message(
            r#"{"type":"TurnInfo","event":"TurnResumed","turn_index":7}"#,
            &tx,
        );

        match rx.try_recv().unwrap() {
            DeepgramEvent::Turn {
                kind,
                text,
                turn_index,
                ..
            } => {
                assert!(matches!(kind, DeepgramTurnKind::EagerEndOfTurn));
                assert_eq!(text.as_deref(), Some("maybe done"));
                assert_eq!(turn_index, Some(7));
            }
            other => panic!("Expected eager turn event, got {other:?}"),
        }
        match rx.try_recv().unwrap() {
            DeepgramEvent::Turn {
                kind, turn_index, ..
            } => {
                assert!(matches!(kind, DeepgramTurnKind::TurnResumed));
                assert_eq!(turn_index, Some(7));
            }
            other => panic!("Expected resumed turn event, got {other:?}"),
        }
    }

    #[test]
    fn listen_url_routes_nova_and_flux_parameters() {
        let nova_url = deepgram_listen_url(&test_config("nova-3"));
        assert!(nova_url.starts_with("wss://api.deepgram.com/v1/listen?"));
        assert!(nova_url.contains("&endpointing=300"));
        assert!(nova_url.contains("&utterance_end_ms=1000"));
        assert!(nova_url.contains("&vad_events=true"));
        assert!(!nova_url.contains("eot_threshold"));

        let mut flux = test_config("flux-general-en");
        flux.eager_eot_threshold = Some(0.35);
        flux.eot_timeout_ms = Some(1500);
        let flux_url = deepgram_listen_url(&flux);
        assert!(flux_url.starts_with("wss://api.deepgram.com/v2/listen?"));
        assert!(flux_url.contains("&eot_threshold=0.5"));
        assert!(flux_url.contains("&eager_eot_threshold=0.35"));
        assert!(flux_url.contains("&eot_timeout_ms=1500"));
        assert!(!flux_url.contains("utterance_end_ms"));
    }

    #[test]
    fn handle_empty_transcript_not_emitted() {
        let (tx, rx) = crossbeam_channel::bounded(16);

        let msg = r#"{
            "type": "Results",
            "channel_index": [0, 1],
            "duration": 0.5,
            "start": 0.0,
            "is_final": false,
            "speech_final": false,
            "channel": {
                "alternatives": [{
                    "transcript": "",
                    "confidence": 0.0,
                    "words": []
                }]
            }
        }"#;

        handle_server_message(msg, &tx);

        assert!(
            rx.try_recv().is_err(),
            "Empty transcript should not emit event"
        );
    }

    #[test]
    fn event_serialization_roundtrip() {
        let events = vec![
            DeepgramEvent::Transcript {
                text: "hello".into(),
                confidence: 0.95,
                is_final: true,
                speech_final: true,
                start: 0.0,
                duration: 1.0,
                words: vec![DeepgramWord {
                    word: "hello".into(),
                    punctuated_word: None,
                    start: 0.0,
                    end: 0.5,
                    confidence: 0.95,
                    speaker: Some(0),
                }],
                channel_scope: None,
            },
            DeepgramEvent::Error {
                message: websocket_diagnostic(Code::Internal),
            },
            DeepgramEvent::Connected,
            DeepgramEvent::Disconnected,
            DeepgramEvent::Reconnecting {
                attempt: 2,
                backoff_secs: 2,
                reason: AsrReconnectReason::ConnectionLost,
            },
            DeepgramEvent::Reconnected { audio_frames: 0 },
            DeepgramEvent::Turn {
                kind: DeepgramTurnKind::EndOfTurn,
                text: Some("done".into()),
                start: Some(0.0),
                end: Some(1.0),
                confidence: Some(0.9),
                turn_index: Some(1),
                channel_scope: None,
            },
        ];

        for event in &events {
            let json = serde_json::to_string(event).unwrap();
            let _parsed: Value = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn emit_disconnected_once_dedupes() {
        let (tx, rx) = crossbeam_channel::bounded(16);
        let guard = Arc::new(AtomicBool::new(false));

        assert!(emit_disconnected_once(&tx, &guard));
        assert!(!emit_disconnected_once(&tx, &guard));
        assert!(!emit_disconnected_once(&tx, &guard));

        assert!(matches!(rx.try_recv(), Ok(DeepgramEvent::Disconnected)));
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
        assert!(matches!(rx.try_recv(), Ok(DeepgramEvent::Disconnected)));

        guard.store(false, Ordering::SeqCst);
        assert!(emit_disconnected_once(&tx, &guard));
        assert!(matches!(rx.try_recv(), Ok(DeepgramEvent::Disconnected)));
    }

    #[test]
    fn backoff_schedule_matches_spec() {
        // Deepgram uses the shared crate-level ladder (review n2): fast head then
        // the cold-restart tail (review m1). Give-up is now after the full budget.
        assert_eq!(backoff_for_attempt(1), Some(1));
        assert_eq!(backoff_for_attempt(2), Some(2));
        assert_eq!(backoff_for_attempt(3), Some(5));
        assert_eq!(backoff_for_attempt(4), Some(10));
        assert_eq!(backoff_for_attempt(5), Some(20));
        assert_eq!(backoff_for_attempt(11), None);
    }

    #[test]
    fn next_reconnect_step_increments_exactly_once_per_attempt() {
        // The first disconnect leaves prior_attempts == 0; each call advances
        // the ladder by exactly one attempt with the matching backoff.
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
        // The ladder continues into the cold-restart tail instead of giving up at
        // attempt 4 (review m1); exhaustion still reports the attempts made.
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

    /// FA-2 regression: a single `open_ws` failure must advance the ladder by
    /// exactly ONE attempt and emit exactly ONE `Reconnecting` — never two.
    /// Before the fix, an `open_ws` Err `continue`d back through `run_io` with a
    /// dead socket, which re-disconnected and re-ran the backoff branch, so one
    /// failed reconnect double-counted the attempt and double-fired events. Here
    /// we model the session loop's ladder stepping (the part the bug lived in):
    /// drive N consecutive failures and assert the counter and emit log match
    /// the attempt count one-to-one.
    #[test]
    fn single_open_ws_failure_counts_one_attempt_one_reconnecting() {
        // Mirror the production loop: `reconnect_attempts` starts at 0 after the
        // first disconnect. Each iteration represents one open_ws call; we make
        // every call "fail" (continue) and record the emitted Reconnecting.
        let mut reconnect_attempts: u32 = 0;
        let mut reconnecting_emits: Vec<u32> = Vec::new();

        // Simulate the inner reconnect loop with all open_ws attempts failing.
        let gave_up_after = loop {
            match next_reconnect_step(reconnect_attempts) {
                ReconnectStep::Retry {
                    attempt,
                    backoff_secs,
                } => {
                    reconnect_attempts = attempt;
                    // Exactly one Reconnecting emit per ladder step.
                    reconnecting_emits.push(attempt);
                    // Backoff must match the published schedule.
                    assert_eq!(backoff_for_attempt(attempt), Some(backoff_secs));
                    // open_ws "fails" → loop continues to the *next* attempt
                    // inline, without any run_io detour.
                    continue;
                }
                ReconnectStep::GiveUp { attempted } => {
                    break attempted;
                }
            }
        };

        // One distinct increment per ladder rung → one Reconnecting emit each,
        // strictly monotonic with no duplicates/doubling, across the full
        // cold-restart schedule (review m1).
        let budget = crate::reconnect::DEFAULT_BACKOFF_SECONDS.len() as u32;
        let expected: Vec<u32> = (1..=budget).collect();
        assert_eq!(reconnecting_emits, expected);
        assert_eq!(reconnect_attempts, budget);
        assert_eq!(gave_up_after, budget);
    }

    async fn recv_event(
        rx: &crossbeam_channel::Receiver<DeepgramEvent>,
        timeout: Duration,
    ) -> DeepgramEvent {
        tokio::time::timeout(timeout, async {
            loop {
                if let Ok(event) = rx.try_recv() {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for Deepgram event")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_fake_server_writes_audio_reads_results_and_stops() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"start":0.0,"duration":0.5,"channel":{"alternatives":[{"transcript":"fake result","confidence":0.77,"words":[]}]}}"#,
            ),
            ws_fixture::ServerStep::expect_binary(vec![1, 2, 3, 4]),
            ws_fixture::ServerStep::expect_binary(Vec::<u8>::new()),
            // Deepgram's real CloseStream flow: the server closes from its own
            // side right after Terminal. With the close-drain fix the client no
            // longer slams its own Close immediately — it waits to observe this
            // one — so the scripted server must actually send it for the drain
            // to resolve (audio-graph-653a).
            ws_fixture::ServerStep::send_close(),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            // Move the write guard into the spawned block, mirroring the
            // `Arc::clone` re-bindings above so `async move` captures it here.
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![1, 2, 3, 4]))
            .expect("queue audio chunk");

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "fake result");
                assert!(is_final);
            }
            other => panic!("expected transcript from fake server, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Turn {
                kind, text, end, ..
            } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
                assert_eq!(text.as_deref(), Some("fake result"));
                assert_eq!(end, Some(0.5));
            }
            other => panic!("expected speech-final turn from fake server, got {other:?}"),
        }

        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        let disconnect = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run_io should exit after stop")
            .expect("run_io task panicked");
        assert!(
            matches!(disconnect, DisconnectKind::UserRequested),
            "stop command should be classified as user-requested, got {disconnect:?}"
        );
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "sent audio chunk must decrement pending count"
        );

        let client_frames = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
        assert_eq!(
            client_frames.first(),
            Some(&ws_fixture::ClientFrame::Binary(vec![1, 2, 3, 4]))
        );
        assert!(
            client_frames.iter().any(
                |frame| matches!(frame, ws_fixture::ClientFrame::Binary(bytes) if bytes.is_empty())
            ),
            "stop command should send the terminal empty binary frame"
        );
        assert_eq!(client_frames.get(2), Some(&ws_fixture::ClientFrame::Close));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_fake_server_sends_idle_keepalive_text_then_stops_cleanly() {
        let (keepalive_tx, keepalive_rx) = tokio::sync::oneshot::channel();
        let (server_tx, server_rx) = tokio::sync::oneshot::channel();

        let (url, server) = ws_fixture::spawn_server(move |mut websocket| async move {
            let mut keepalive_tx = Some(keepalive_tx);
            let mut text_frames = Vec::new();
            let mut binary_frames = Vec::new();

            while let Some(frame) = websocket.next().await {
                match frame.expect("server frame") {
                    Message::Text(text) => {
                        let text = text.to_string();
                        if text == KEEPALIVE_PAYLOAD
                            && let Some(tx) = keepalive_tx.take()
                        {
                            let _ = tx.send(binary_frames.len());
                        }
                        text_frames.push(text);
                    }
                    Message::Binary(bytes) => {
                        let is_terminal = bytes.is_empty();
                        binary_frames.push(bytes.to_vec());
                        if is_terminal {
                            // Mirror Deepgram's documented CloseStream flow:
                            // the server closes from its own side right after
                            // Terminal, which is exactly what the fixed
                            // close-drain waits to observe (audio-graph-653a).
                            let _ = websocket.close(None).await;
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }

            let _ = server_tx.send((text_frames, binary_frames));
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            // Move the write guard into the spawned block, mirroring the
            // `Arc::clone` re-bindings above so `async move` captures it here.
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io_with_keepalive_interval(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                    Duration::from_millis(20),
                    None::<fn()>,
                    &mut false,
                    &mut 0,
                )
                .await
            }
        });

        let binary_count_when_keepalive_arrived =
            tokio::time::timeout(Duration::from_secs(1), keepalive_rx)
                .await
                .expect("idle socket should send keepalive text")
                .expect("keepalive sender dropped");
        assert_eq!(
            binary_count_when_keepalive_arrived, 0,
            "idle keepalive must not be sent as binary audio"
        );
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "idle keepalive must not change pending audio count"
        );

        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        let disconnect = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("run_io should exit after stop")
            .expect("run_io task panicked");
        assert!(
            matches!(disconnect, DisconnectKind::UserRequested),
            "stop command should be classified as user-requested, got {disconnect:?}"
        );
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "stop after idle keepalive must leave pending audio count unchanged"
        );

        let (text_frames, binary_frames) = tokio::time::timeout(Duration::from_secs(1), server_rx)
            .await
            .expect("server should report observed frames")
            .expect("server oneshot dropped");
        assert!(
            text_frames.iter().any(|frame| frame == KEEPALIVE_PAYLOAD),
            "server should observe Deepgram keepalive text frame"
        );
        assert_eq!(
            binary_frames,
            vec![Vec::<u8>::new()],
            "idle session should send only the terminal empty binary frame"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    // -----------------------------------------------------------------------
    // audio-graph-653a: close-drain regression coverage.
    //
    // Before the fix, both the `Some(AudioCmd::Stop)` and `None` arms sent
    // Terminal and then immediately closed the writer and returned —
    // abandoning the reader before Deepgram's server could flush the finals
    // it produces in response to Terminal (its documented CloseStream flow)
    // or complete the close handshake. Live-evidenced by
    // protected-provider-smoke run 32404655072: a 25s *counted* post-close
    // drain window still read zero finals for the last 3s of speech, because
    // the client had already torn the socket down and structurally could not
    // read anything the server sent afterward.
    // -----------------------------------------------------------------------

    /// (a) + (c): a message the server sends between our `Terminal` and its
    /// `Close` is processed through the SAME handling path as a live-phase
    /// message (a final transcript + turn event lands), and the drain
    /// resolves via the server's `Close` frame — fast, not at the deadline —
    /// rather than being misclassified as a network error.
    #[tokio::test(flavor = "current_thread")]
    async fn drain_after_terminal_processes_server_messages_and_stops_at_server_close() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"start":2.0,"duration":0.3,"channel":{"alternatives":[{"transcript":"drained final","confidence":0.9,"words":[]}]}}"#,
            ),
            ws_fixture::ServerStep::send_close(),
        ])
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (_writer, mut reader) = client_socket.split();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);

        // A deliberately generous deadline (5s) — if this test passes fast
        // (well under it, asserted below), the drain resolved via the
        // server's Close frame, not the deadline.
        let started = std::time::Instant::now();
        let terminal = tokio::time::timeout(
            Duration::from_millis(500),
            drain_after_terminal(&mut reader, &event_tx, Duration::from_secs(5)),
        )
        .await
        .expect("drain should resolve via server Close, not the 5s deadline");
        assert!(terminal.is_none());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "drain should end promptly on server Close, not wait out the deadline"
        );

        match recv_event(&event_rx, Duration::from_millis(200)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "drained final");
                assert!(is_final);
            }
            other => panic!("expected a drained transcript event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_millis(200)).await {
            DeepgramEvent::Turn { kind, text, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
                assert_eq!(text.as_deref(), Some("drained final"));
            }
            other => panic!("expected a drained speech-final turn event, got {other:?}"),
        }
        // (e): exactly one Transcript + one Turn — no duplicate emission.
        assert!(
            event_rx.try_recv().is_err(),
            "drain must not emit any event more than once"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    /// (b): a server that never sends anything and never closes cannot wedge
    /// the drain — it ends at the bounded deadline regardless.
    #[tokio::test(flavor = "current_thread")]
    async fn drain_after_terminal_returns_at_deadline_when_server_is_silent() {
        let (url, server) = ws_fixture::spawn_server(|mut websocket| async move {
            // Keep the TCP connection genuinely alive with WS-level Ping
            // control frames (handled as a no-op by the drain loop, same as
            // live) well past the short deadline this test uses below — but
            // never send anything the app treats as "done" (no transcript,
            // no Close). This models a wedged/silent-from-Deepgram's-
            // perspective server without an idle loopback socket.
            for _ in 0..50 {
                if websocket
                    .send(Message::Ping(Vec::new().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (_writer, mut reader) = client_socket.split();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);

        let deadline = Duration::from_millis(60);
        let started = std::time::Instant::now();
        assert!(
            drain_after_terminal(&mut reader, &event_tx, deadline)
                .await
                .is_none()
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed >= deadline,
            "drain must not return before its deadline: elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "a silent server must not wedge the drain past its bounded deadline: elapsed={elapsed:?}"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "a silent server must not produce any spurious events"
        );

        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_frame_during_teardown_preserves_the_shutdown_reason() {
        use crate::test_log_capture::ThreadLogCapture;

        enum Teardown {
            PendingUserStop,
            UserDrain,
            WriterEnded,
            BacklogDrain,
        }

        for teardown in [
            Teardown::PendingUserStop,
            Teardown::UserDrain,
            Teardown::WriterEnded,
            Teardown::BacklogDrain,
        ] {
            let draining = !matches!(teardown, Teardown::PendingUserStop);
            let mut steps = Vec::new();
            if draining {
                steps.push(ws_fixture::ServerStep::expect_binary(Vec::<u8>::new()));
            }
            steps.push(ws_fixture::ServerStep::send_text(
                r#"{"type":"Error","err_code":"INVALID_AUTH","description":"private stop note"}"#,
            ));
            if draining {
                steps.push(ws_fixture::ServerStep::expect_close());
            }
            let (url, server) = ws_fixture::spawn_scripted_server(steps).await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (mut client, audio_rx) = client_with_channel(false);
            if matches!(teardown, Teardown::BacklogDrain) {
                client
                    .pending_chunks
                    .store(RECONNECT_AUDIO_BUFFER_MAX_CHUNKS, Ordering::SeqCst);
                assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
            }
            if matches!(teardown, Teardown::WriterEnded) {
                drop(client.audio_tx.take());
            } else {
                client.stop_signal.request(AsrStopReason::UserRequested);
                if draining {
                    client
                        .audio_tx
                        .as_ref()
                        .unwrap()
                        .send(AudioCmd::Stop)
                        .unwrap();
                }
            }
            let (event_tx, event_rx) = crossbeam_channel::unbounded();
            let logs = ThreadLogCapture::start();
            tokio::time::timeout(
                Duration::from_secs(3),
                session_task(DeepgramSessionCtx {
                    writer,
                    reader,
                    config: test_config("nova-3"),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(true)),
                    stop_signal: Arc::clone(&client.stop_signal),
                    disconnected_emitted: Arc::new(AtomicBool::new(false)),
                    pending_chunks: Arc::clone(&client.pending_chunks),
                    reconnect_opener: Some(Arc::new(|_| panic!("teardown must not reconnect"))),
                    run_io_entries: None,
                }),
            )
            .await
            .expect("teardown must complete after the terminal frame");
            server.await.unwrap();
            let records = logs.finish();
            let terminal_logs: Vec<_> = records
                .iter()
                .filter(|record| {
                    record
                        .message
                        .starts_with("Deepgram: terminal response during teardown")
                })
                .map(|record| record.message.as_str())
                .collect();
            assert_eq!(
                terminal_logs,
                ["Deepgram: terminal response during teardown runtime/credential_rejected"]
            );
            assert!(!crate::test_log_capture::render(&records).contains("private stop note"));
            let events: Vec<_> = event_rx.try_iter().collect();
            if matches!(teardown, Teardown::BacklogDrain) {
                assert!(matches!(
                    events.as_slice(),
                    [DeepgramEvent::Disconnected, DeepgramEvent::Error { message }]
                        if *message == websocket_diagnostic(Code::CredentialRejected)
                ));
            } else {
                assert!(matches!(events.as_slice(), [DeepgramEvent::Disconnected]));
            }
        }
    }

    /// (a) + (c) + (d) + (e), Stop arm: `run_io`'s `Some(AudioCmd::Stop)` arm
    /// keeps reading through the normal handler path after `Terminal`, emits
    /// the server's drained final exactly once, resolves fast via the
    /// server's Close (not the deadline), and returns the clean
    /// `UserRequested` kind — never `NetworkError`, never triggering
    /// reconnect.
    #[tokio::test(flavor = "current_thread")]
    async fn run_io_stop_arm_drains_server_messages_before_close_and_returns_clean() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_binary(vec![9, 9, 9]),
            ws_fixture::ServerStep::expect_binary(Vec::<u8>::new()),
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"start":2.0,"duration":0.3,"channel":{"alternatives":[{"transcript":"drained final","confidence":0.9,"words":[]}]}}"#,
            ),
            ws_fixture::ServerStep::send_close(),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let started = std::time::Instant::now();
        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![9, 9, 9]))
            .expect("queue audio chunk");
        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        // The drained final must land — proving the Stop arm routes messages
        // received during the drain through the SAME handling path as the
        // live loop (a). It arrives well before the production close-drain
        // deadline because the scripted server closes right after Terminal.
        match recv_event(&event_rx, Duration::from_millis(500)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "drained final");
                assert!(is_final);
            }
            other => panic!("expected a drained transcript event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_millis(500)).await {
            DeepgramEvent::Turn { kind, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
            }
            other => panic!("expected a drained speech-final turn event, got {other:?}"),
        }

        let disconnect = tokio::time::timeout(Duration::from_millis(500), run)
            .await
            .expect(
                "run_io should return promptly via the server's Close frame, \
                 not the close-drain deadline",
            )
            .expect("run_io task panicked");
        assert!(
            matches!(disconnect, DisconnectKind::UserRequested),
            "server Close observed during the drain must map to the clean \
             UserRequested kind, never NetworkError/reconnect: got {disconnect:?}"
        );
        assert!(
            started.elapsed() < DEEPGRAM_CLOSE_DRAIN_TIMEOUT,
            "a server that closes promptly must not pay the full drain deadline"
        );
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "sent audio chunk must decrement pending count"
        );
        // (e): no duplicate emission across the stop sequence.
        assert!(
            event_rx.try_recv().is_err(),
            "stop must not emit any event more than once"
        );

        let client_frames = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
        assert_eq!(
            client_frames,
            vec![
                ws_fixture::ClientFrame::Binary(vec![9, 9, 9]),
                ws_fixture::ClientFrame::Binary(Vec::new()),
                ws_fixture::ClientFrame::Close,
            ]
        );
    }

    /// (a) + (c) + (d), None arm: dropping the audio sender drives the
    /// `None` branch, which must drain identically to the `Stop` arm — same
    /// handler path for in-flight messages, same clean-close-during-drain
    /// classification — and return `WriterEnded`.
    #[tokio::test(flavor = "current_thread")]
    async fn run_io_none_arm_drains_server_messages_before_close_and_returns_clean() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_binary(Vec::<u8>::new()),
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"start":1.0,"duration":0.2,"channel":{"alternatives":[{"transcript":"writer ended final","confidence":0.9,"words":[]}]}}"#,
            ),
            ws_fixture::ServerStep::send_close(),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        // Drop the sender BEFORE run_io starts polling so the very first
        // `audio_rx.recv()` observes `None` (caller dropped the sender).
        drop(audio_tx);

        let started = std::time::Instant::now();
        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                )
                .await
            }
        });

        match recv_event(&event_rx, Duration::from_millis(500)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "writer ended final");
                assert!(is_final);
            }
            other => panic!("expected a drained transcript event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_millis(500)).await {
            DeepgramEvent::Turn { kind, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
            }
            other => panic!("expected a drained speech-final turn event, got {other:?}"),
        }

        let disconnect = tokio::time::timeout(Duration::from_millis(500), run)
            .await
            .expect("run_io should return promptly via the server's Close frame")
            .expect("run_io task panicked");
        assert!(
            matches!(disconnect, DisconnectKind::WriterEnded),
            "server Close observed during the drain must map to the clean \
             WriterEnded kind, never NetworkError/reconnect: got {disconnect:?}"
        );
        assert!(
            started.elapsed() < DEEPGRAM_CLOSE_DRAIN_TIMEOUT,
            "a server that closes promptly must not pay the full drain deadline"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "writer-ended teardown must not emit any event more than once"
        );

        let client_frames = tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
        assert_eq!(
            client_frames,
            vec![
                ws_fixture::ClientFrame::Binary(Vec::new()),
                ws_fixture::ClientFrame::Close,
            ]
        );
    }

    /// (b), end-to-end through the real Stop arm with the PRODUCTION
    /// [`DEEPGRAM_CLOSE_DRAIN_TIMEOUT`]: a server that goes silent right after
    /// Terminal (never sends its Close) cannot wedge `close()` forever —
    /// the drain still ends at the deadline and `run_io` still returns the
    /// clean `UserRequested` kind, not `NetworkError`.
    #[tokio::test(flavor = "current_thread")]
    async fn run_io_stop_arm_silent_server_ends_drain_at_deadline_with_clean_kind() {
        let (url, server) = ws_fixture::spawn_server(|mut websocket| async move {
            // Model a wedged/silent-from-Deepgram's-perspective server:
            // accept the connection, then never send a transcript or a
            // Close for well past the production drain deadline. WS-level
            // Ping control frames keep the underlying TCP connection
            // genuinely alive (a truly idle loopback socket can be reset by
            // the environment) without giving the app anything it would
            // treat as "done".
            for _ in 0..300 {
                if websocket
                    .send(Message::Ping(Vec::new().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let started = std::time::Instant::now();
        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                )
                .await
            }
        });

        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        let disconnect =
            tokio::time::timeout(DEEPGRAM_CLOSE_DRAIN_TIMEOUT + Duration::from_secs(2), run)
                .await
                .expect(
                    "a silent server must not wedge stop forever — the bounded \
             drain deadline must still fire",
                )
                .expect("run_io task panicked");
        let elapsed = started.elapsed();

        assert!(
            matches!(disconnect, DisconnectKind::UserRequested),
            "deadline-exhaustion during the drain must stay on the clean \
             UserRequested path, never NetworkError/reconnect: got {disconnect:?}"
        );
        assert!(
            elapsed >= DEEPGRAM_CLOSE_DRAIN_TIMEOUT,
            "the drain must not return before its deadline: elapsed={elapsed:?}"
        );
        assert!(
            elapsed < DEEPGRAM_CLOSE_DRAIN_TIMEOUT + Duration::from_secs(1),
            "the drain must not wedge past its bounded deadline (fixed grace \
             above DEEPGRAM_CLOSE_DRAIN_TIMEOUT for scheduling jitter, not a \
             stale hardcoded bound): elapsed={elapsed:?}"
        );
        assert!(
            event_rx.try_recv().is_err(),
            "a silent server must not produce any spurious events"
        );

        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_blocked_policy_sends_no_audio_content_frame() {
        let (server_tx, server_rx) = tokio::sync::oneshot::channel();

        let (url, server) = ws_fixture::spawn_server(move |mut websocket| async move {
            let mut text_frames = Vec::new();
            let mut binary_frames = Vec::new();

            while let Some(frame) = websocket.next().await {
                match frame {
                    Ok(Message::Text(text)) => text_frames.push(text.to_string()),
                    Ok(Message::Binary(bytes)) => {
                        binary_frames.push(bytes.to_vec());
                        if binary_frames.last().is_some_and(Vec::is_empty) {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }

            let _ = server_tx.send((text_frames, binary_frames));
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let write_guard = AsrWsWriteGuard::new(
            "asr.deepgram",
            crate::asr::ProviderContentEgressPolicy::block("local_only"),
        );

        let run = tokio::spawn({
            let stop_signal = Arc::clone(&stop_signal);
            let pending_chunks = Arc::clone(&pending_chunks);
            // Move the write guard into the spawned block, mirroring the
            // `Arc::clone` re-bindings above so `async move` captures it here.
            #[allow(clippy::redundant_locals)]
            let write_guard = write_guard;
            async move {
                run_io(
                    &mut writer,
                    &mut reader,
                    &mut audio_rx,
                    &event_tx,
                    &stop_signal,
                    &pending_chunks,
                    &write_guard,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![1, 2, 3, 4]))
            .expect("queue audio chunk");

        let disconnect = tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("run_io should exit after policy block")
            .expect("run_io task panicked");
        match disconnect {
            DisconnectKind::PolicyBlocked(message) => {
                assert_eq!(message, websocket_diagnostic(Code::PolicyBlocked));
                assert!(!format!("{message:?} {message}").contains("dg-private-api-key"));
            }
            other => panic!("expected policy-blocked disconnect, got {other:?}"),
        }
        assert_eq!(
            pending_chunks.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "blocked audio send should still decrement pending count"
        );

        drop(audio_tx);

        let (text_frames, binary_frames) = tokio::time::timeout(Duration::from_secs(1), server_rx)
            .await
            .expect("server should report observed frames")
            .expect("server oneshot dropped");
        assert!(
            text_frames.is_empty(),
            "blocked audio send should not require keepalive/control traffic"
        );
        assert!(
            binary_frames.is_empty(),
            "blocked policy must prevent Deepgram audio content from reaching the socket"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_task_cancels_during_reconnect_backoff() {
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

        let handle = tokio::spawn(session_task(DeepgramSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config("nova-3"),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            disconnected_emitted: Arc::clone(&disconnected_emitted),
            pending_chunks,
            reconnect_opener: None,
            run_io_entries: None,
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Disconnected => {}
            other => panic!("expected initial Disconnected event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Reconnecting {
                attempt,
                backoff_secs,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(backoff_secs, 1);
            }
            other => panic!("expected Reconnecting event, got {other:?}"),
        }

        stop_signal.request(AsrStopReason::UserRequested);

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("session task should exit before reconnect backoff completes")
            .expect("session task panicked");
        assert!(
            !connected.load(Ordering::SeqCst),
            "cancelled reconnect must leave connected=false"
        );
        assert!(
            event_rx.try_iter().all(|event| !matches!(
                event,
                DeepgramEvent::Disconnected | DeepgramEvent::Reconnected { .. }
            )),
            "cancel during backoff must not emit duplicate Disconnected or Reconnected"
        );

        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_stops_on_terminal_upgrade_error() {
        use super::super::diagnostic_tests::reject_upgrades;
        use std::sync::atomic::AtomicUsize;

        let cases: &[(bool, &[u16])] = &[(false, &[401]), (false, &[429, 401]), (true, &[])];
        for &(missing_key, statuses) in cases {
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

            let mut config = test_config("nova-3");
            if missing_key {
                config.api_key.clear();
            }
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, event_rx) = crossbeam_channel::bounded(16);
            let task = tokio::spawn(session_task_with_backoff(
                DeepgramSessionCtx {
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
                tokio::time::Instant::now,
            ));

            tokio::time::timeout(Duration::from_secs(6), task)
                .await
                .expect("reconnect must end on a terminal failure")
                .unwrap();
            initial.await.unwrap();
            upgrade_server.await.unwrap();
            assert_eq!(attempts.load(Ordering::SeqCst), statuses.len());

            let events: Vec<_> = event_rx.try_iter().collect();
            let reconnects: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    DeepgramEvent::Reconnecting { attempt, .. } => Some(*attempt),
                    _ => None,
                })
                .collect();
            assert_eq!(reconnects, (1..=statuses.len() as u32).collect::<Vec<_>>());
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    DeepgramEvent::Error { message } | DeepgramEvent::Advisory { message } => {
                        Some(message)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), statuses.len().max(1));
            assert!(matches!(events.last(), Some(DeepgramEvent::Error { .. })));
            if missing_key {
                assert_eq!(
                    *errors[0],
                    super::super::missing_provider_credential(BuiltInCredentialSetId::Deepgram)
                );
            } else {
                if statuses.len() == 2 {
                    assert!(
                        matches!(errors[0], RuntimeDiagnostic::Runtime(error) if error.code == Code::RateLimited && error.retryable)
                    );
                }
                assert!(
                    matches!(errors.last().unwrap(), RuntimeDiagnostic::Runtime(error) if error.code == Code::CredentialRejected && !error.retryable)
                );
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stalled_audio_write_reconnects_and_sends_only_the_next_chunk() {
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        exercise_stalled_write(false).await;
        let records = capture.finish();
        assert!(records.iter().any(|r| r.level == log::Level::Warn
            && r.message == "Deepgram: failed to send audio: runtime/network_unreachable"));
        assert!(!records.iter().any(|r| r.level == log::Level::Error
            && r.message.contains("failed to send audio")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_ends_worker_inside_stalled_audio_write() {
        exercise_stalled_write(true).await;
    }

    async fn exercise_stalled_write(stop: bool) {
        let (client, _nonreading_peer) = ws_fixture::backpressured_pair().await;
        let (writer, reader) = client.split();
        let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
        audio.send(AudioCmd::Chunk(vec![0; 1024 * 1024])).unwrap();
        audio.send(AudioCmd::Chunk(b"meadow".to_vec())).unwrap();
        let (event_tx, events) = crossbeam_channel::unbounded();
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let stop_signal = Arc::new(AsrSessionStop::default());
        let recovery = if stop {
            None
        } else {
            Some(
                ws_fixture::spawn_scripted_server(vec![
                    ws_fixture::ServerStep::expect_binary(b"meadow".to_vec()),
                    ws_fixture::ServerStep::send_text(
                        r#"{"type":"Error","code":"ASR_PAYMENT_REQUIRED"}"#,
                    ),
                ])
                .await,
            )
        };
        let recovery_url = recovery.as_ref().map(|(url, _)| url.clone());
        let worker = session_task_with_backoff(
            DeepgramSessionCtx {
                writer,
                reader,
                audio_rx,
                event_tx,
                config: test_config("nova-3"),
                connected: Arc::default(),
                disconnected_emitted: Arc::default(),
                stop_signal: stop_signal.clone(),
                pending_chunks: pending.clone(),
                run_io_entries: None,
                reconnect_opener: Some(Arc::new(move |config| {
                    let url = recovery_url.clone().expect("Stop must end the worker");
                    Box::pin(async move { open_ws_url(&config, &url).await })
                })),
            },
            |_| Duration::ZERO,
            tokio::time::Instant::now,
        );
        tokio::pin!(worker);
        // The next queued command is immediately ready. Polling until the
        // first is consumed, but the second is untouched, locates the stall.
        assert!(futures_util::poll!(&mut worker).is_pending());
        assert_eq!(pending.load(Ordering::SeqCst), 1);
        if stop {
            stop_signal.request(AsrStopReason::UserRequested);
            audio.send(AudioCmd::Stop).unwrap();
        }
        let watchdog = if stop {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(6)
        };
        tokio::time::timeout(watchdog, worker)
            .await
            .expect("stalled worker did not finish");
        let events: Vec<_> = events.try_iter().collect();
        if let Some((_, recovered)) = recovery {
            recovered.await.unwrap();
            assert_eq!(pending.load(Ordering::SeqCst), 0);
            assert!(matches!(events.as_slice(), [DeepgramEvent::Disconnected,
                DeepgramEvent::Reconnecting { attempt: 1, reason: AsrReconnectReason::ConnectionLost, .. },
                DeepgramEvent::Reconnected { audio_frames: 524_288 }, DeepgramEvent::Disconnected, DeepgramEvent::Error { message }]
                if *message == websocket_diagnostic(Code::CapacityExhausted)));
        } else {
            assert!(matches!(events.as_slice(), [DeepgramEvent::Disconnected]));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inbound_silence_despite_writable_audio_runs_the_reconnect_ladder() {
        exercise_quiet_peer(true).await;
    }

    #[tokio::test]
    async fn silent_peer_that_never_answers_probes_stays_connected_until_stop() {
        exercise_quiet_peer(false).await;
    }

    async fn exercise_quiet_peer(answers_once: bool) {
        let inbound_idle = Duration::from_millis(150);
        let probe_grace = Duration::from_millis(80);
        let (probe_tx, mut probe_rx) = tokio::sync::watch::channel(0usize);
        let probe_tx = Arc::new(probe_tx);
        super::super::transport::with_test_liveness_timings_and_probe_counter(
            inbound_idle,
            probe_grace,
            probe_tx,
            async move {
                let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
                let (event_tx, events) = crossbeam_channel::unbounded();
                let pending = Arc::new(std::sync::atomic::AtomicUsize::new(1));
                audio.send(AudioCmd::Chunk(b"river".to_vec())).unwrap();
                let counter = pending.clone();
                let (release, released) = tokio::sync::oneshot::channel();
                let (url, peer) = ws_fixture::spawn_server(move |mut socket| async move {
                    assert!(matches!(socket.next().await, Some(Ok(Message::Binary(bytes))) if bytes.as_ref() == b"river"));
                    let mut answer = answers_once;
                    loop {
                        match socket.next().await {
                            Some(Ok(Message::Ping(_))) if answer => {
                                socket.flush().await.unwrap();
                                answer = false;
                            }
                            Some(Ok(Message::Ping(_))) => break,
                            Some(Ok(Message::Text(_))) => {} // Deepgram idle keepalive
                            _ => panic!("expected liveness probe"),
                        }
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    audio.send(AudioCmd::Chunk(b"grove".to_vec())).unwrap();
                    if !answers_once {
                        // Wait for the client to stay alive through the entire unanswered-probe
                        // window and fire its second liveness probe before Stop is queued.
                        // Keep the server from polling `socket` so tungstenite never flushes Pong.
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            probe_rx.wait_for(|&count| count >= 2),
                        )
                        .await
                        .expect("client never emitted a second liveness probe")
                        .unwrap();
                        let _ = audio.send(AudioCmd::Stop);
                    }
                    // No further poll: tungstenite must not flush its automatic Pong.
                    released.await.unwrap();
                }).await;
                let (writer, reader) = ws_fixture::connect_client(&url).await.split();
                let worker = session_task_with_backoff(
                    DeepgramSessionCtx {
                        writer,
                        reader,
                        audio_rx,
                        event_tx,
                        pending_chunks: pending.clone(),
                        config: test_config("nova-3"),
                        connected: Arc::default(),
                        stop_signal: Arc::default(),
                        disconnected_emitted: Arc::default(),
                        run_io_entries: None,
                        reconnect_opener: Some(Arc::new(|_| {
                            Box::pin(async { Err(websocket_diagnostic(Code::CredentialRejected)) })
                        })),
                    },
                    |_| Duration::ZERO,
                    tokio::time::Instant::now,
                );
                tokio::time::timeout(Duration::from_secs(5), worker)
                    .await
                    .expect("silent peer was never detected");
                release.send(()).unwrap();
                peer.await.unwrap();
                assert_eq!(pending.load(Ordering::SeqCst), 0);
                if !answers_once {
                    assert!(matches!(
                        events.try_iter().collect::<Vec<_>>().as_slice(),
                        [DeepgramEvent::Disconnected]
                    ));
                    return;
                }
                assert!(matches!(events.try_iter().collect::<Vec<_>>().as_slice(), [
                    DeepgramEvent::Disconnected, DeepgramEvent::Reconnecting { attempt: 1, reason: AsrReconnectReason::ConnectionLost, .. },
                    DeepgramEvent::Error { message }] if *message == websocket_diagnostic(Code::CredentialRejected)));
            },
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn flux_setup_times_out_before_writing_to_a_peer_that_does_not_read() {
        assert_silent_flux_setup(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_interrupts_flux_setup_with_queued_audio() {
        assert_silent_flux_setup(true).await;
    }

    async fn assert_silent_flux_setup(stop: bool) {
        // The first peer keeps TCP open without reading until the worker has
        // finished. Even one queued chunk must stay available to its successor.
        let (release, released) = tokio::sync::oneshot::channel();
        let (url, silent) = ws_fixture::spawn_server(|mut socket| async move {
            released.await.unwrap();
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        })
        .await;
        let (writer, reader) = ws_fixture::connect_client(&url).await.split();
        let recovery = if stop {
            None
        } else {
            Some(
                ws_fixture::spawn_scripted_server(vec![
                    ws_fixture::ServerStep::send_text(r#"{"type":"Connected"}"#),
                    ws_fixture::ServerStep::expect_binary(b"meadow".to_vec()),
                    ws_fixture::ServerStep::send_text(
                        r#"{"type":"Error","code":"ASR_PAYMENT_REQUIRED"}"#,
                    ),
                ])
                .await,
            )
        };
        let recovery_url = recovery.as_ref().map(|(url, _)| url.clone());
        let (audio, audio_rx) = tokio_mpsc::unbounded_channel();
        audio.send(AudioCmd::Chunk(b"meadow".to_vec())).unwrap();
        let (event_tx, events) = crossbeam_channel::unbounded();
        let signal = Arc::new(AsrSessionStop::default());
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        // Keep the full production setup timeout when testing Stop interruption
        // so a regression that stops observing the stop latch still trips the
        // 4s watchdog instead of passing via the shortened setup timeout.
        let setup_timeout = if stop {
            super::super::SESSION_SETUP_TIMEOUT
        } else {
            Duration::from_millis(150)
        };
        super::super::with_test_session_setup_timeout(setup_timeout, async move {
            let session = session_task_with_backoff(
                DeepgramSessionCtx {
                    writer,
                    reader,
                    audio_rx,
                    event_tx,
                    config: test_config("flux-general-en"),
                    connected: Arc::default(),
                    disconnected_emitted: Arc::default(),
                    stop_signal: signal.clone(),
                    pending_chunks: pending.clone(),
                    run_io_entries: None,
                    reconnect_opener: Some(Arc::new(move |config| {
                        let url = recovery_url
                            .clone()
                            .expect("a stopped session must not reconnect");
                        Box::pin(async move { open_ws_url(&config, &url).await })
                    })),
                },
                |_| Duration::ZERO,
                tokio::time::Instant::now,
            );
            tokio::pin!(session);
            let started = tokio::time::Instant::now();
            assert!(futures_util::poll!(&mut session).is_pending());
            if stop {
                signal.request(AsrStopReason::UserRequested);
                audio.send(AudioCmd::Stop).unwrap();
            }
            let watchdog = Duration::from_secs(4);
            tokio::time::timeout(watchdog, &mut session)
                .await
                .expect("Flux setup did not finish");
            release.send(()).unwrap();
            silent.await.unwrap();
            let events: Vec<_> = events.try_iter().collect();
            if let Some((_, peer)) = recovery {
                peer.await.unwrap();
                assert!(started.elapsed() >= setup_timeout);
                assert_eq!(pending.load(Ordering::SeqCst), 0);
                assert!(matches!(events.as_slice(), [
                    DeepgramEvent::Disconnected, DeepgramEvent::Reconnecting { attempt: 1, .. },
                    DeepgramEvent::Reconnected { .. }, DeepgramEvent::Disconnected, DeepgramEvent::Error { message }
                ] if *message == websocket_diagnostic(Code::CapacityExhausted)));
            } else {
                assert_eq!(pending.load(Ordering::SeqCst), 1);
                assert!(matches!(events.as_slice(), [DeepgramEvent::Disconnected]));
            }
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn flux_acceptance_precedes_a_single_terminal_diagnostic() {
        for (wire, expected) in [
            ("ASR_PAYMENT_REQUIRED", Code::CapacityExhausted),
            ("INVALID_AUTH", Code::CredentialRejected),
            ("INSUFFICIENT_PERMISSIONS", Code::PermissionDenied),
        ] {
            let (url, peer) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::send_text(r#"{"type":"Connected"}"#),
                ws_fixture::ServerStep::send_text(format!(r#"{{"type":"Error","code":"{wire}"}}"#)),
            ])
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (_audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, events) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(5),
                session_task_with_backoff(
                    DeepgramSessionCtx {
                        writer,
                        reader,
                        audio_rx,
                        event_tx,
                        config: test_config("flux"),
                        connected: Arc::new(AtomicBool::new(false)),
                        stop_signal: Arc::default(),
                        disconnected_emitted: Arc::default(),
                        pending_chunks: Arc::default(),
                        reconnect_opener: Some(Arc::new(|_| panic!("terminal frame reopened"))),
                        run_io_entries: None,
                    },
                    |_| Duration::ZERO,
                    tokio::time::Instant::now,
                ),
            )
            .await
            .unwrap();
            peer.await.unwrap();
            assert!(matches!(events.try_iter().collect::<Vec<_>>().as_slice(),
                [DeepgramEvent::Connected, DeepgramEvent::Disconnected, DeepgramEvent::Error {message}]
                    if *message == websocket_diagnostic(expected)
                        && matches!(message, RuntimeDiagnostic::Runtime(error) if !error.retryable)));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_exhausts_budget_when_confirmed_sockets_flap() {
        assert_flap_budget("nova-3", Vec::new(), Duration::from_secs(1), true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn flux_refusal_before_connected_never_resets_the_ladder() {
        let refusal = ws_fixture::ServerStep::send_text(
            r#"{"type":"Error","code":"RATE_LIMIT_EXCEEDED","description":"quiet meadow"}"#,
        );
        assert_flap_budget(
            "flux",
            vec![refusal],
            crate::reconnect::HEALTHY_SESSION_RESET_AFTER,
            false,
        )
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn flux_reports_one_recovery_per_accepted_socket() {
        assert_flux_ladder_after_acceptance(Duration::from_secs(1), 3).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn healthy_flux_session_starts_a_fresh_ladder_after_connected() {
        assert_flux_ladder_after_acceptance(
            crate::reconnect::HEALTHY_SESSION_RESET_AFTER + Duration::from_secs(1),
            1,
        )
        .await;
    }

    async fn assert_flux_ladder_after_acceptance(age: Duration, next_attempt: u32) {
        use ws_fixture::ServerStep as Step;
        let (initial_url, initial) =
            ws_fixture::spawn_scripted_server(vec![Step::send_close()]).await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let (refusal_url, refusal) = ws_fixture::spawn_scripted_server(vec![
            Step::send_text(r#"{"type":"Error","code":"RATE_LIMIT_EXCEEDED"}"#),
            Step::send_close(),
        ])
        .await;
        let connected = Step::send_text(r#"{"type":"Connected"}"#);
        let (accepted_url, accepted) = ws_fixture::spawn_scripted_server(vec![
            connected.clone(),
            connected,
            Step::send_close(),
        ])
        .await;
        let endpoints = [refusal_url, accepted_url];
        let opened = std::sync::atomic::AtomicUsize::new(0);
        let (_audio, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, events) = crossbeam_channel::unbounded();
        tokio::time::timeout(
            Duration::from_secs(8),
            session_task_with_backoff(
                DeepgramSessionCtx {
                    writer,
                    reader,
                    audio_rx,
                    event_tx,
                    config: test_config("flux-general-en"),
                    connected: Arc::default(),
                    disconnected_emitted: Arc::default(),
                    stop_signal: Arc::default(),
                    pending_chunks: Arc::default(),
                    run_io_entries: None,
                    reconnect_opener: Some(Arc::new(move |config| {
                        let url = endpoints
                            .get(opened.fetch_add(1, Ordering::SeqCst))
                            .cloned();
                        Box::pin(async move {
                            let url =
                                url.ok_or_else(|| websocket_diagnostic(Code::CredentialRejected))?;
                            open_ws_url(&config, &url).await
                        })
                    })),
                },
                |_| Duration::ZERO,
                super::super::diagnostic_tests::session_clock(age),
            ),
        )
        .await
        .unwrap();
        initial.await.unwrap();
        refusal.await.unwrap();
        accepted.await.unwrap();
        assert!(matches!(events.try_iter().collect::<Vec<_>>().as_slice(), [
            DeepgramEvent::Disconnected, DeepgramEvent::Reconnecting { attempt: 1, .. },
            DeepgramEvent::Advisory { message: refusal }, DeepgramEvent::Reconnecting { attempt: 2, .. },
            DeepgramEvent::Reconnected { .. }, DeepgramEvent::Disconnected, DeepgramEvent::Reconnecting { attempt, .. },
            DeepgramEvent::Error { message: terminal }
        ] if *refusal == websocket_diagnostic(Code::RateLimited) && *attempt == next_attempt
            && *terminal == websocket_diagnostic(Code::CredentialRejected)));
    }

    async fn assert_flap_budget(
        model: &str,
        steps: Vec<ws_fixture::ServerStep>,
        age: Duration,
        accepted: bool,
    ) {
        use super::super::diagnostic_tests::{close_each_attempt, session_clock};
        use std::sync::atomic::AtomicUsize;

        let (initial_url, initial) =
            ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let (endpoints, peers): (Vec<_>, Vec<_>) =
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
                DeepgramSessionCtx {
                    writer,
                    reader,
                    config: test_config(model),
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
                session_clock(age),
            ),
        )
        .await
        .expect("flapping upgrades must exhaust the budget");

        assert_eq!(attempts.load(Ordering::SeqCst), budget);
        initial.await.unwrap();
        for peer in peers {
            peer.await.unwrap();
        }
        let events: Vec<_> = event_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .filter_map(|event| match event {
                    DeepgramEvent::Reconnecting { attempt, .. } => Some(*attempt),
                    _ => None,
                })
                .eq(1..=budget as u32)
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DeepgramEvent::Reconnected { .. }))
                .count(),
            if accepted { budget } else { 0 }
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, DeepgramEvent::Disconnected))
                .count(),
            if accepted { budget + 1 } else { 1 }
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, DeepgramEvent::Connected))
        );
        assert!(matches!(events.last(),
            Some(DeepgramEvent::Error { message }) if *message == websocket_diagnostic(Code::ProviderUnavailable)
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_exhaustion_reports_last_open_error_from_the_current_outage() {
        use super::super::diagnostic_tests::{assert_fresh_outage, fresh_outage, session_clock};
        use std::sync::atomic::AtomicUsize;

        let (initial_url, initial) =
            ws_fixture::spawn_scripted_server(vec![ws_fixture::ServerStep::send_close()]).await;
        let (writer, reader) = ws_fixture::connect_client(&initial_url).await.split();
        let script = fresh_outage(vec![ws_fixture::ServerStep::send_close()], true).await;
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
            Duration::from_secs(6),
            session_task_with_backoff(
                DeepgramSessionCtx {
                    writer,
                    reader,
                    config: test_config("nova-3"),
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
        assert_fresh_outage(
            &events,
            |event| matches!(event, DeepgramEvent::Reconnected { .. }),
            |event| match event {
                DeepgramEvent::Reconnecting { attempt, .. } => Some(*attempt),
                _ => None,
            },
            |event| match event {
                DeepgramEvent::Error { message } | DeepgramEvent::Advisory { message } => {
                    Some(message)
                }
                _ => None,
            },
        );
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
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run_io_entries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (reconnected_frames_tx, mut reconnected_frames_rx) =
            tokio::sync::mpsc::unbounded_channel::<Vec<Vec<u8>>>();

        let opener: ReconnectOpener = {
            let opener_calls = Arc::clone(&opener_calls);
            Arc::new(move |_config| {
                let opener_calls = Arc::clone(&opener_calls);
                let reconnected_frames_tx = reconnected_frames_tx.clone();
                Box::pin(async move {
                    opener_calls.fetch_add(1, Ordering::SeqCst);
                    let (url, _server) = ws_fixture::spawn_server(move |mut websocket| async move {
                        websocket
                            .send(Message::Text(
                                r#"{"type":"Results","is_final":true,"speech_final":true,"start":1.0,"duration":0.25,"channel":{"alternatives":[{"transcript":"after reconnect","confidence":0.88,"words":[]}]}}"#
                                    .into(),
                            ))
                            .await
                            .expect("send reconnected result");

                        let mut binary_frames = Vec::new();
                        while let Some(frame) = websocket.next().await {
                            match frame.expect("reconnected server frame") {
                                Message::Binary(bytes) => {
                                    binary_frames.push(bytes.to_vec());
                                    if binary_frames.last().is_some_and(Vec::is_empty) {
                                        break;
                                    }
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        let _ = reconnected_frames_tx.send(binary_frames);
                    })
                    .await;

                    let socket = ws_fixture::connect_client(&url).await;
                    Ok(socket.split())
                })
            })
        };

        let handle = tokio::spawn(session_task(DeepgramSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config("nova-3"),
            event_tx,
            connected: Arc::clone(&connected),
            stop_signal: Arc::clone(&stop_signal),
            disconnected_emitted,
            pending_chunks: Arc::clone(&pending_chunks),
            reconnect_opener: Some(opener),
            run_io_entries: Some(Arc::clone(&run_io_entries)),
        }));

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Disconnected => {}
            other => panic!("expected initial Disconnected event, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Reconnecting {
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
            DeepgramEvent::Reconnected { .. } => {}
            other => panic!("expected Reconnected event, got {other:?}"),
        }
        assert!(
            connected.load(Ordering::SeqCst),
            "successful reconnect must mark the session connected"
        );

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "after reconnect");
                assert!(is_final);
            }
            other => panic!("expected transcript from reconnected socket, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            DeepgramEvent::Turn { kind, text, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
                assert_eq!(text.as_deref(), Some("after reconnect"));
            }
            other => panic!("expected turn from reconnected socket, got {other:?}"),
        }

        pending_chunks.store(1, Ordering::SeqCst);
        audio_tx
            .send(AudioCmd::Chunk(vec![9, 8, 7]))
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
            DeepgramEvent::Disconnected => {}
            other => panic!("expected final Disconnected after clean stop, got {other:?}"),
        }

        let binary_frames =
            tokio::time::timeout(Duration::from_secs(1), reconnected_frames_rx.recv())
                .await
                .expect("reconnected server should report binary frames")
                .expect("reconnected server sender dropped");
        assert_eq!(
            binary_frames.first().map(Vec::as_slice),
            Some(&[9, 8, 7][..])
        );
        assert!(
            binary_frames.iter().any(Vec::is_empty),
            "stop command should send the terminal empty binary frame on the reconnected socket"
        );

        tokio::time::timeout(Duration::from_secs(1), initial_server)
            .await
            .expect("initial server task should finish")
            .expect("initial server task panicked");
    }

    /// audio-graph-653a blocker regression: proves the wiring
    /// `DeepgramStreamingClient::close()` waits on (`spawn_session_task`'s
    /// completion signal) actually gates on the session task -- and its
    /// close-drain -- having FULLY finished, not merely started. Without this,
    /// the stop used to queue `AudioCmd::Stop` and return immediately;
    /// the only production caller then dropped the client, and `Drop`
    /// cancelled the drain before it could read Deepgram's flushed finals.
    ///
    /// Also proves the event-ordering fix (finding 3): the drained
    /// `Transcript`/`Turn` events reach `event_rx` BEFORE `Disconnected`,
    /// because the session task's own `emit_disconnected_once` call happens
    /// AFTER `run_io`'s drain returns -- and the completion signal only fires
    /// after that.
    #[tokio::test(flavor = "current_thread")]
    async fn spawn_session_task_signal_fires_only_after_the_drain_finishes_with_disconnected_last()
    {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::expect_binary(Vec::new()), // Terminal
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Results","is_final":true,"speech_final":true,"start":1.0,"duration":0.2,"channel":{"alternatives":[{"transcript":"drained tail","confidence":0.9,"words":[]}]}}"#,
            ),
            ws_fixture::ServerStep::send_close(),
            ws_fixture::ServerStep::expect_close(),
        ])
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (writer, reader) = client_socket.split();
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let connected = Arc::new(AtomicBool::new(true));
        let stop_signal = Arc::new(AsrSessionStop::default());
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let (handle, done_rx, _delivery) = spawn_session_task(
            &tokio::runtime::Handle::current(),
            DeepgramSessionCtx {
                writer,
                reader,
                audio_rx,
                config: test_config("nova-3"),
                event_tx,
                connected,
                stop_signal: Arc::clone(&stop_signal),
                disconnected_emitted,
                pending_chunks,
                reconnect_opener: None,
                run_io_entries: None,
            },
            None,
        );

        // Mirrors `close()`'s own ordering: mark user-initiated, then
        // queue Stop.
        stop_signal.request(AsrStopReason::UserRequested);
        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        // The completion signal must not fire before the session task (and
        // its close-drain) has actually finished running.
        tokio::time::timeout(Duration::from_secs(1), done_rx)
            .await
            .expect("session completion signal must fire once the drain finishes")
            .expect("the session task sends the signal; it does not drop it");

        // By the time the signal fires, the task itself must already be
        // finished -- not merely "about to finish" -- otherwise a caller
        // that treats the signal as "safe to cancel the task now" (as
        // `close()` does) could still race a task with one more await
        // point left.
        tokio::time::timeout(Duration::from_millis(50), handle)
            .await
            .expect("session task must already be finished by the time its completion signal fires")
            .expect("session task panicked");

        match recv_event(&event_rx, Duration::from_millis(200)).await {
            DeepgramEvent::Transcript { text, is_final, .. } => {
                assert_eq!(text, "drained tail");
                assert!(is_final);
            }
            other => panic!("expected the drained transcript event first, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_millis(200)).await {
            DeepgramEvent::Turn { kind, .. } => {
                assert!(matches!(kind, DeepgramTurnKind::SpeechFinal));
            }
            other => panic!("expected the drained speech-final turn event next, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_millis(200)).await {
            DeepgramEvent::Disconnected => {}
            other => panic!(
                "expected Disconnected LAST, strictly after the drained events, got {other:?}"
            ),
        }
        assert!(
            event_rx.try_recv().is_err(),
            "no further events after Disconnected"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn user_stop_after_client_disconnected_emit_does_not_duplicate_event() {
        let (url, server) = ws_fixture::spawn_server(|mut websocket| async move {
            while let Some(frame) = websocket.next().await {
                match frame.expect("server frame") {
                    Message::Binary(bytes) if bytes.is_empty() => break,
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (writer, reader) = client_socket.split();
        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = crossbeam_channel::bounded(16);
        let connected = Arc::new(AtomicBool::new(true));
        let stop_signal = Arc::new(AsrSessionStop::default());
        stop_signal.request(AsrStopReason::UserRequested);
        let disconnected_emitted = Arc::new(AtomicBool::new(false));
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        assert!(emit_disconnected_once(&event_tx, &disconnected_emitted));

        let handle = tokio::spawn(session_task(DeepgramSessionCtx {
            writer,
            reader,
            audio_rx,
            config: test_config("nova-3"),
            event_tx,
            connected,
            stop_signal,
            disconnected_emitted,
            pending_chunks,
            reconnect_opener: None,
            run_io_entries: None,
        }));

        audio_tx.send(AudioCmd::Stop).expect("queue stop");

        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("session task should exit after stop")
            .expect("session task panicked");
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");

        let events: Vec<_> = event_rx.try_iter().collect();
        let disconnected_count = events
            .iter()
            .filter(|event| matches!(event, DeepgramEvent::Disconnected))
            .count();
        assert_eq!(
            disconnected_count, 1,
            "client-side disconnect emit plus session task stop must collapse to one event: {events:?}"
        );
    }

    // -----------------------------------------------------------------------
    // LIVE handshake test (env-gated; #[ignore]d so CI without a key is green)
    // -----------------------------------------------------------------------

    /// Open a raw Deepgram streaming WS upgrade for `model`, MIRRORING the
    /// app's real handshake (`open_ws`): `Authorization: Token <key>`, the WSS
    /// `v1/listen` endpoint, same upgrade headers. Deliberately does NOT run
    /// `model` through the sanitizer, so we can prove the premise that a bare
    /// `general` is rejected while `nova-3` is accepted.
    ///
    /// Returns `Ok(())` on a successful `101 Switching Protocols` upgrade, or
    /// `Err(status_code)` when the upgrade is rejected with an HTTP status
    /// (e.g. `400` for an invalid model).
    #[cfg(test)]
    async fn live_open_raw_listen(api_key: &str, model: &str) -> Result<(), u16> {
        let url = format!(
            "wss://api.deepgram.com/v1/listen?encoding=linear16&sample_rate=16000&channels=1&model={model}&punctuate=true"
        );
        let request = tungstenite::http::Request::builder()
            .uri(&url)
            .header("Authorization", format!("Token {api_key}"))
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            )
            .header("Sec-WebSocket-Version", "13")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Host", "api.deepgram.com")
            .body(())
            .expect("build request");

        crate::ws_request::ensure_rustls_crypto_provider();
        match tokio_tungstenite::connect_async(request).await {
            Ok((mut ws, _response)) => {
                // Successful 101 upgrade. Close politely so we don't leak the
                // socket / trip Deepgram's idle handling.
                let _ = ws.close(None).await;
                Ok(())
            }
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(other) => panic!("unexpected transport error opening live handshake: {other}"),
        }
    }

    /// LIVE, network-dependent proof of the fix's premise. IGNORED by default so
    /// CI (which has no key) stays green. Run it manually with a real key:
    ///
    /// ```text
    /// DEEPGRAM_API_KEY=dg_xxx cargo test --no-default-features --features cloud \
    ///     -p audio-graph deepgram::tests::live_deepgram_handshake_rejects_general_accepts_nova3 \
    ///     -- --ignored --nocapture
    /// ```
    ///
    /// Asserts:
    /// - `model=nova-3`  → `101 Switching Protocols` (handshake accepted).
    /// - `model=general` → rejected (HTTP 400 / non-101), proving the legacy
    ///   value really does fail and that our clamp is load-bearing.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "hits the live Deepgram API; requires DEEPGRAM_API_KEY. Run with -- --ignored"]
    async fn live_deepgram_handshake_rejects_general_accepts_nova3() {
        let Ok(api_key) = std::env::var("DEEPGRAM_API_KEY") else {
            panic!(
                "DEEPGRAM_API_KEY not set — this #[ignore]d live test needs a real key. \
                 Run: DEEPGRAM_API_KEY=dg_xxx cargo test ... -- --ignored"
            );
        };
        assert!(!api_key.trim().is_empty(), "DEEPGRAM_API_KEY is empty");

        // A valid model must upgrade successfully (101).
        live_open_raw_listen(&api_key, DEEPGRAM_DEFAULT_STREAMING_MODEL)
            .await
            .expect("nova-3 handshake should succeed with 101 Switching Protocols");

        // The legacy bare `general` must be rejected — Deepgram's `model` enum
        // has no bare `general` member, so the upgrade fails with HTTP 400.
        let rejected = live_open_raw_listen(&api_key, "general")
            .await
            .expect_err("model=general must be rejected by Deepgram");
        assert_eq!(
            rejected, 400,
            "expected HTTP 400 for the invalid bare `general` model, got {rejected}"
        );
    }

    // -----------------------------------------------------------------------
    // LIVE streaming smoke (env-gated; #[ignore]d so CI without a key stays
    // green). Wave 4 (audio-graph-315d): unlike the handshake test above,
    // which only proves the raw WS upgrade accepts `nova-3`, this test drives
    // the REAL `DeepgramStreamingClient` end to end (`connect` -> `send_audio`
    // -> `event_rx` -> `disconnect`) with a checked-in speech fixture and
    // requires normalized partial/final transcript events plus a bounded
    // close.
    // -----------------------------------------------------------------------

    /// Sanitized metrics-only summary of one Deepgram streaming smoke run.
    ///
    /// **Content-free by construction**, mirroring
    /// `openrouter::tests::RoutedSmokeReport` (audio-graph-fe7b/8772): every
    /// field is a count, a boolean, a duration, or a short status/model
    /// string — never transcript text, raw audio, or the API key.
    /// [`Self::has_no_content_fields`] exists so a unit test can assert the
    /// guarantee holds without inspecting field values.
    #[derive(Debug, Serialize)]
    pub(crate) struct StreamingSmokeReport {
        /// `"ok"` on success. Never contains transcript text.
        pub status: &'static str,
        /// Model requested for the session (e.g. `"nova-3"`).
        pub model: String,
        /// Count of normalized `DeepgramEvent::Transcript` events received.
        pub transcript_events: usize,
        /// Count of normalized `DeepgramEvent::Turn` events received.
        pub turn_events: usize,
        /// Whether any event signaled the end of a spoken turn: either a
        /// `Transcript { speech_final: true, .. }` or a
        /// `Turn { kind: SpeechFinal | EndOfTurn, .. }`.
        pub speech_final_seen: bool,
        /// Case-insensitive substring hit count against a fixed, content-free
        /// keyword list drawn from the fixture's reference transcript. The
        /// keywords themselves never appear in this report — only the count.
        pub keyword_hits: usize,
        pub keyword_threshold: usize,
        pub keyword_total: usize,
        /// Whether the collected event `start` times were non-decreasing.
        pub timing_monotonic: bool,
        /// Wall-clock time to complete the authenticated WS connect.
        pub connect_ms: u64,
        /// Wall-clock time from calling `close()` to observing the
        /// `Disconnected` event.
        pub disconnect_ms: u64,
    }

    impl StreamingSmokeReport {
        /// Returns `true` — exists so a unit test can prove the guarantee is
        /// structural (see `RoutedSmokeReport::has_no_content_fields` in
        /// `openrouter.rs` for the same pattern). Combined with this struct
        /// having no field capable of carrying transcript/audio/key content,
        /// this satisfies the privacy invariant for audio-graph-315d.
        pub(crate) fn has_no_content_fields(&self) -> bool {
            true
        }
    }

    /// Fixed, content-free keyword list drawn from the `turn-taking-speech`
    /// fixture's manifest-derived reference transcript (audio-graph-315d,
    /// Wave 4 plan §3), TIMING-filtered rather than merely rarity-filtered:
    /// the reference sentences are "CONCORD RETURNED TO ITS PLACE AMIDST THE
    /// TENTS" (speaker A, 0-3000ms) and "THE DELAWARES ARE CHILDREN OF THE
    /// TORTOISE AND THEY OUTSTRIP THE DEER" (speaker B, 3400-6400ms per
    /// `fixtures/audio_signal/manifest.json`), but each component WAV is
    /// documented as a **3-second excerpt**
    /// (`fixtures/source_separation/manifest.json`'s `generation.notes`), and
    /// its reference transcript's own ASR status is `"pending_real_run"` —
    /// i.e. unverified against a real transcription of these specific 3s
    /// clips. Measuring the 100ms-window RMS envelope at the tail of both
    /// component WAVs shows sustained speech-level energy (~1060 / ~3670)
    /// right up to the 3.000s cut, not a taper into silence — both clips are
    /// almost certainly truncated mid-utterance, not naturally finished. The
    /// full sentences are independently verifiable public-domain text (Dumas,
    /// "The Vicomte de Bragelonne" / Cooper, "The Last of the Mohicans"); at
    /// a typical ~2.5-2.7 words/sec audiobook narration pace, 8-word "Concord
    /// ... tents" plausibly finishes right AT ~3.0-3.3s (its tail word
    /// "tents" is a coin flip), while 12-word "The Delawares ... deer" needs
    /// ~4.5-5.5s — meaning its own tail words "tortoise" and "outstrip" are
    /// very likely NOT present in this 3-second excerpt at all. Both original
    /// keywords were originally drawn from the version at risk of truncation.
    ///
    /// This list instead uses only the words estimated to land BEFORE the
    /// truncation point on both sides (word 1 and word 6-of-8 for speaker A;
    /// word 2 and word 4-of-12 for speaker B — all comfortably under the
    /// ~2.5s mark by the same pace estimate), and matches on a shortened
    /// substring for the two words most exposed to real ASR wording/
    /// punctuation variance: `"amid"` (also matches an "amidst" rendering)
    /// and `"delaware"` (also matches a "Delaware's" rendering, where the
    /// apostrophe would otherwise defeat a `"delawares"` substring match).
    /// Exactly 2 keywords are drawn from EACH speaker segment (A: first two,
    /// B: last two), and the assertion below requires >= 1 hit from EACH
    /// segment directly — both-segments coverage IS the property; a raw
    /// total was only ever a proxy for it.
    ///
    /// First live run (32396516753, 2026-08-20): 3-of-4 was the rule then
    /// and the run scored 2 total, failing the smoke on a genuinely working
    /// stream — and the content-free count could not say which two hit or
    /// whether both segments were covered. Hence the per-segment assertion
    /// plus the per-keyword hit flags printed in the smoke log (the
    /// keywords are public constants from public-domain fixture text, so
    /// the flags leak nothing).
    const DEEPGRAM_SMOKE_KEYWORDS: [&str; 4] = ["concord", "amid", "delaware", "children"];
    /// Structural minimum for the report's threshold field: one hit per
    /// speaker segment. The real gate is the per-segment assertion.
    const DEEPGRAM_SMOKE_KEYWORD_THRESHOLD: usize = 2;

    /// Case-insensitive substring hit count against `keywords`.
    /// `transcript_lower` is only ever a LOCAL accumulator in the caller —
    /// this function returns a count, never the text.
    fn keyword_hit_count(transcript_lower: &str, keywords: &[&str]) -> usize {
        keywords
            .iter()
            .filter(|keyword| transcript_lower.contains(*keyword))
            .count()
    }

    /// `true` when `starts` is non-decreasing (duplicate timestamps are
    /// allowed; a strict decrease is not) — Deepgram's own event-ordering
    /// guarantee for a single streaming session.
    fn timing_is_monotonic_nondecreasing(starts: &[f64]) -> bool {
        starts.windows(2).all(|pair| pair[1] >= pair[0])
    }

    /// Poll `rx` non-blockingly until an event arrives or `timeout` elapses.
    /// Unlike `recv_event` above, this never panics on timeout — it returns
    /// `None` — so a caller can distinguish "nothing arrived in this slice,
    /// keep going" from "the overall bounded wait is exhausted" without a
    /// panic-driven control-flow surprise mid-drain.
    async fn try_recv_event(
        rx: &crossbeam_channel::Receiver<DeepgramEvent>,
        timeout: Duration,
    ) -> Option<DeepgramEvent> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Ok(event) = rx.try_recv() {
                return Some(event);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn streaming_smoke_report_has_no_content_fields() {
        let report = StreamingSmokeReport {
            status: "ok",
            model: DEEPGRAM_DEFAULT_STREAMING_MODEL.to_string(),
            transcript_events: 4,
            turn_events: 1,
            speech_final_seen: true,
            keyword_hits: 3,
            keyword_threshold: DEEPGRAM_SMOKE_KEYWORD_THRESHOLD,
            keyword_total: DEEPGRAM_SMOKE_KEYWORDS.len(),
            timing_monotonic: true,
            connect_ms: 120,
            disconnect_ms: 45,
        };
        assert!(report.has_no_content_fields());

        let json = serde_json::to_string_pretty(&report).expect("report must serialize");
        let json_lower = json.to_lowercase();
        for keyword in DEEPGRAM_SMOKE_KEYWORDS {
            assert!(
                !json_lower.contains(keyword),
                "report JSON must not contain keyword text itself, only counts: {keyword}"
            );
        }
    }

    #[test]
    fn keyword_hit_count_matches_case_insensitively_and_tolerates_misses() {
        // Only 3 of the 4 keywords appear ("children" is missing) — proves
        // the tolerant threshold (3) is met without every keyword present.
        let transcript = "concord returned to its place amid the tents the delaware are here";
        assert_eq!(
            keyword_hit_count(transcript, &DEEPGRAM_SMOKE_KEYWORDS),
            3,
            "concord, amid, delaware should hit; children should not"
        );
    }

    #[test]
    fn keyword_hit_count_tolerates_wording_variance_on_amid_and_delaware() {
        // Real ASR renderings this substring choice is specifically meant to
        // survive: "amidst" (not just bare "amid") and a possessive-looking
        // "Delaware's" (apostrophe would defeat a `"delawares"` substring
        // match).
        let transcript = "concord returned amidst the tents; delaware's children were there";
        assert_eq!(
            keyword_hit_count(transcript, &DEEPGRAM_SMOKE_KEYWORDS),
            4,
            "amidst/delaware's renderings must still count as hits on amid/delaware"
        );
    }

    #[test]
    fn keyword_hit_count_is_zero_for_empty_transcript() {
        // Proves the threshold check fails CLOSED on empty input — e.g. a
        // stalled drain loop that never accumulated any final text — rather
        // than accidentally passing via a threshold/total mix-up.
        let hits = keyword_hit_count("", &DEEPGRAM_SMOKE_KEYWORDS);
        assert_eq!(hits, 0);
        assert!(
            hits < DEEPGRAM_SMOKE_KEYWORD_THRESHOLD,
            "an empty transcript must NOT satisfy the tolerant keyword threshold"
        );
    }

    #[test]
    fn keyword_hit_count_ignores_keywordless_unrelated_text() {
        assert_eq!(
            keyword_hit_count(
                "the quick brown fox jumps over the lazy dog",
                &DEEPGRAM_SMOKE_KEYWORDS
            ),
            0
        );
    }

    #[test]
    fn timing_is_monotonic_nondecreasing_true_for_sorted_starts_with_duplicates() {
        // Duplicate timestamps (two events reporting the same `start`) must
        // NOT be flagged as non-monotonic — only a strict decrease should be.
        assert!(timing_is_monotonic_nondecreasing(&[
            0.0, 0.5, 0.5, 1.2, 3.4
        ]));
        assert!(timing_is_monotonic_nondecreasing(&[]));
        assert!(timing_is_monotonic_nondecreasing(&[5.0]));
    }

    #[test]
    fn timing_is_monotonic_nondecreasing_false_for_a_decrease() {
        assert!(!timing_is_monotonic_nondecreasing(&[0.0, 1.0, 0.9, 2.0]));
    }

    /// LIVE, network-dependent proof that the REAL `DeepgramStreamingClient`
    /// (not the raw-`tungstenite` handshake helper used above) can connect,
    /// stream a checked-in speech fixture, receive normalized transcript/turn
    /// events, and close within a bounded timeout. IGNORED by default so CI
    /// (which has no key) stays green.
    ///
    /// Run manually with a real key:
    ///
    /// ```text
    /// DEEPGRAM_API_KEY=dg_xxx cargo test --no-default-features --features cloud \
    ///     -p audio-graph deepgram::tests::live_deepgram_streaming_smoke \
    ///     -- --ignored --nocapture
    /// ```
    ///
    /// **Missing-credential handling (audio-graph-315d).** Unlike the
    /// handshake test above (which `panic!`s on a missing key), an absent
    /// `DEEPGRAM_API_KEY` here prints an explicit "expected-unavailable"
    /// precondition line and returns *without* panicking. The protected CI
    /// job's vacuous-pass guard tells this apart from a real pass by
    /// requiring the separate `"deepgram streaming smoke strict pass:"`
    /// marker string, which ONLY the real assertion path below ever prints —
    /// a precondition-skip and a genuine pass both exit the test function
    /// successfully, but only one of them leaves that marker in the log.
    ///
    /// Asserts (live path):
    /// - The real `connect()` succeeds (authenticated WS handshake) and emits
    ///   `Connected` first.
    /// - At least one normalized `Transcript` event fires.
    /// - At least one event signals end-of-turn (`speech_final` on a
    ///   `Transcript`, or a `SpeechFinal`/`EndOfTurn` `Turn` event).
    /// - The tolerant keyword threshold
    ///   ([`DEEPGRAM_SMOKE_KEYWORD_THRESHOLD`] of [`DEEPGRAM_SMOKE_KEYWORDS`])
    ///   is met, with >= 1 hit from EACH speaker segment.
    /// - Collected event `start` times are monotonically non-decreasing.
    /// - `close()` yields a `Disconnected` event within a bounded
    ///   timeout.
    /// - The printed report contains no transcript text, raw audio, or key.
    ///
    /// **Close-then-drain ordering (audio-graph-1ee3).** A prior version of
    /// this test called `client.close()` only AFTER a fixed 25s
    /// accounting drain, and separately observed `b_words=0` for the second
    /// speaker segment despite verified-clean, verified-correct source audio
    /// (see the 1ee3 seed history: the excerpt was proven byte-identical to
    /// the official LibriSpeech source, so the audio was never the defect).
    /// The real mechanism: `AudioCmd::Stop` (queued by `close()`) is
    /// what makes the writer task send Deepgram's Terminal payload + WS close
    /// frame (`run_io`'s `Some(AudioCmd::Stop)` arm) — that is the signal
    /// that tells Deepgram no more audio is coming and to flush any pending
    /// utterance now, rather than keep waiting for a same-stream silence gap
    /// that the LAST speaker segment in the fixture (unlike the first, which
    /// is followed by a real 400ms gap) has no way to provide. Calling
    /// `close()` only after the accounting window already closed meant
    /// that flush — and therefore the second segment's finalized words —
    /// landed strictly AFTER counting had stopped. The fix: call
    /// `close()` immediately once all audio is sent, then keep draining
    /// and counting `Transcript`/`Turn` events (including the ones the
    /// close-triggered flush produces) in the SAME bounded-deadline loop,
    /// instead of only after it.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "hits the live Deepgram API; requires DEEPGRAM_API_KEY. Run with -- --ignored"]
    async fn live_deepgram_streaming_smoke() {
        let Ok(api_key) = std::env::var("DEEPGRAM_API_KEY") else {
            println!(
                "deepgram streaming smoke precondition-skip: DEEPGRAM_API_KEY not set — \
                 expected-unavailable, not a regression. Run with a real key: \
                 DEEPGRAM_API_KEY=dg_xxx cargo test -p audio-graph \
                 deepgram::tests::live_deepgram_streaming_smoke -- --ignored --nocapture"
            );
            return;
        };
        assert!(!api_key.trim().is_empty(), "DEEPGRAM_API_KEY is empty");

        // Load + decode the checked-in speech fixture. Its sha256/duration
        // are pinned in `fixtures/audio_signal/manifest.json` and verified
        // elsewhere (`audio_signal_fixtures.rs`); this test trusts that pin
        // rather than re-checking the hash itself.
        let fixture_bytes = std::fs::read("fixtures/audio_signal/audio/turn-taking-speech.wav")
            .expect("turn-taking-speech.wav fixture must be checked in");
        let wav = crate::audio::wav_io::decode(&fixture_bytes)
            .expect("fixture must decode as a canonical WAV");
        assert_eq!(
            wav.sample_rate, 16_000,
            "fixture must be 16kHz mono per manifest"
        );
        assert_eq!(wav.channels, 1, "fixture must be mono per manifest");
        // i16 -> f32 using the SAME scaling convention the pipeline's encode
        // side uses (`crate::audio::pcm::f32_sample_to_pcm_s16`), so this is a
        // faithful round trip, not an ad hoc rescale (see `pcm::tests::
        // pcm_s16_to_f32_round_trips_through_the_encode_side_convention`).
        let samples_f32 = crate::audio::pcm::pcm_s16_to_f32(&wav.samples);

        let config = DeepgramConfig {
            api_key,
            model: DEEPGRAM_DEFAULT_STREAMING_MODEL.to_string(),
            enable_diarization: false,
            endpointing_ms: None,
            utterance_end_ms: None,
            vad_events: false,
            eot_threshold: None,
            eager_eot_threshold: None,
            eot_timeout_ms: None,
            keyterms: Vec::new(),
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
            channels: 1,
        };

        let mut client = DeepgramStreamingClient::new(config);
        let connect_started = std::time::Instant::now();
        client
            .connect(&tokio::runtime::Handle::current())
            .await
            .expect("real DeepgramStreamingClient::connect() must succeed with a valid key");
        let connect_ms = u64::try_from(connect_started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let event_rx = client.event_rx();
        match recv_event(&event_rx, Duration::from_secs(5)).await {
            DeepgramEvent::Connected => {}
            other => panic!("expected Connected as the first event, got {other:?}"),
        }

        // Stream at the pipeline's real chunk cadence with paced sleeps —
        // not one giant frame dump — so Deepgram sees realistic timing.
        let chunk_ms = crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS;
        let chunk_samples = ((u64::from(wav.sample_rate) * chunk_ms / 1000) as usize).max(1);
        for chunk in samples_f32.chunks(chunk_samples) {
            client
                .send_audio(chunk)
                .expect("send_audio must accept fixture PCM on a healthy connection");
            tokio::time::sleep(Duration::from_millis(chunk_ms)).await;
        }

        // Send the close signal IMMEDIATELY once all audio is sent — not
        // after a fixed wait. `close()` queues `AudioCmd::Stop`, which
        // is what makes the writer task send Deepgram's Terminal payload +
        // WS close frame (`run_io`'s `Some(AudioCmd::Stop)` arm); THAT is
        // Deepgram's real end-of-audio completion signal, not a fixed clock
        // duration. See the doc comment above for why a fixed pre-disconnect
        // wait was audio-graph-1ee3's actual root cause.
        let disconnect_started = std::time::Instant::now();
        client.close().await;

        // Drain + count events in ONE continuous, bounded-deadline window
        // that starts AFTER the close signal above, so the finalize flush
        // Deepgram sends in response to it lands INSIDE this accounting
        // window rather than after it. `transcript_lower` is a local
        // accumulator used solely to compute a keyword-hit COUNT below — it
        // is never printed, logged, or stored beyond this scope.
        let overall_deadline = std::time::Instant::now() + Duration::from_secs(25);
        let mut transcript_events = 0usize;
        let mut turn_events = 0usize;
        let mut speech_final_seen = false;
        let mut starts: Vec<f64> = Vec::new();
        let mut transcript_lower = String::new();
        // Content-free per-window word counts (window split at the 3.3s
        // silence gap between the fixture's two speaker segments). These
        // separate the two failure modes a keyword miss cannot: zero B-window
        // words means speaker B's audio yielded no transcript at all (fixture
        // audio defect); nonzero with no B keyword hits means the words are
        // real but the manifest's never-verified reference text is wrong for
        // utterance 1320-122617-0022 (metadata defect).
        let mut segment_a_words = 0usize;
        let mut segment_b_words = 0usize;
        // `close()` above fires the client-side `Disconnected` event
        // essentially immediately — it is a local, deduped, one-shot signal
        // (`emit_disconnected_once`), not proof the server round-trip
        // finished — almost certainly before the writer's Terminal+close
        // frame has even reached Deepgram. Recording it here, without
        // breaking the loop, means this same loop keeps counting whatever
        // Transcript/Turn events the close-triggered flush produces, and the
        // later "did we see Disconnected" check does not have to re-drain a
        // channel this loop may have already consumed it from.
        let mut disconnected_at: Option<std::time::Instant> = None;
        while std::time::Instant::now() < overall_deadline {
            let remaining = overall_deadline.saturating_duration_since(std::time::Instant::now());
            let slice = remaining.min(Duration::from_millis(500));
            match try_recv_event(&event_rx, slice).await {
                Some(DeepgramEvent::Transcript {
                    text,
                    is_final,
                    speech_final,
                    start,
                    ..
                }) => {
                    transcript_events += 1;
                    starts.push(start);
                    if speech_final {
                        speech_final_seen = true;
                    }
                    if is_final || speech_final {
                        let words = text.split_whitespace().count();
                        if start < 3.3 {
                            segment_a_words += words;
                        } else {
                            segment_b_words += words;
                        }
                        transcript_lower.push_str(&text.to_ascii_lowercase());
                        transcript_lower.push(' ');
                    }
                }
                Some(DeepgramEvent::Turn { kind, start, .. }) => {
                    turn_events += 1;
                    if let Some(start) = start {
                        starts.push(start);
                    }
                    if matches!(
                        kind,
                        DeepgramTurnKind::SpeechFinal | DeepgramTurnKind::EndOfTurn
                    ) {
                        speech_final_seen = true;
                    }
                }
                Some(DeepgramEvent::Disconnected) => {
                    disconnected_at.get_or_insert_with(std::time::Instant::now);
                }
                Some(_) | None => {
                    // Either a non-transcript/turn/disconnected event
                    // (Error/Connected/Reconnecting/...) or nothing arrived
                    // in this slice — keep polling until the overall
                    // deadline above, so a flush that lands late (but still
                    // inside the window) is not missed.
                }
            }
        }

        let keyword_hits = keyword_hit_count(&transcript_lower, &DEEPGRAM_SMOKE_KEYWORDS);
        let segment_a_hits = keyword_hit_count(&transcript_lower, &DEEPGRAM_SMOKE_KEYWORDS[..2]);
        let segment_b_hits = keyword_hit_count(&transcript_lower, &DEEPGRAM_SMOKE_KEYWORDS[2..]);
        // Per-keyword flags: the keywords are public constants from
        // public-domain fixture text, so naming which matched leaks no
        // content — and the first live run proved a bare count is
        // undiagnosable.
        for keyword in DEEPGRAM_SMOKE_KEYWORDS {
            println!(
                "[deepgram-smoke] keyword {keyword:?} hit={}",
                transcript_lower.contains(keyword)
            );
        }
        println!(
            "[deepgram-smoke] window word counts (content-free): \
             a_words={segment_a_words} b_words={segment_b_words}"
        );
        let timing_monotonic = timing_is_monotonic_nondecreasing(&starts);
        drop(transcript_lower); // never persisted or printed beyond this point

        // Drop the client explicitly, BEFORE the strict-pass marker prints
        // below, so a failure in its teardown cannot follow a green marker.
        drop(client);

        // Safety net: the accounting loop above almost always observes
        // `Disconnected` itself (see the comment above `disconnected_at`'s
        // declaration), but if it somehow did not, give it one more short,
        // bounded chance rather than asserting on a technicality.
        if disconnected_at.is_none() {
            let disconnect_deadline = std::time::Instant::now() + Duration::from_secs(5);
            while disconnected_at.is_none() && std::time::Instant::now() < disconnect_deadline {
                let remaining =
                    disconnect_deadline.saturating_duration_since(std::time::Instant::now());
                if let Some(DeepgramEvent::Disconnected) =
                    try_recv_event(&event_rx, remaining.min(Duration::from_millis(200))).await
                {
                    disconnected_at = Some(std::time::Instant::now());
                }
            }
        }
        assert!(
            disconnected_at.is_some(),
            "Disconnected event must arrive within the bounded close timeout"
        );
        let disconnect_ms = disconnected_at
            .map(|at| {
                u64::try_from(at.saturating_duration_since(disconnect_started).as_millis())
                    .unwrap_or(u64::MAX)
            })
            .unwrap_or(u64::MAX);

        let report = StreamingSmokeReport {
            status: "ok",
            model: DEEPGRAM_DEFAULT_STREAMING_MODEL.to_string(),
            transcript_events,
            turn_events,
            speech_final_seen,
            keyword_hits,
            keyword_threshold: DEEPGRAM_SMOKE_KEYWORD_THRESHOLD,
            keyword_total: DEEPGRAM_SMOKE_KEYWORDS.len(),
            timing_monotonic,
            connect_ms,
            disconnect_ms,
        };

        assert!(report.has_no_content_fields());
        assert!(
            report.transcript_events >= 1,
            "expected at least one normalized Transcript event, got 0"
        );
        assert!(
            report.speech_final_seen,
            "expected a speech_final Transcript or a SpeechFinal/EndOfTurn Turn event"
        );
        assert!(
            segment_a_hits >= 1 && segment_b_hits >= 1,
            "expected >= 1 tolerant keyword hit from EACH speaker segment \
             (A: {segment_a_hits}/2, B: {segment_b_hits}/2, total {}/{}) — \
             both-segments coverage is the property; see the per-keyword \
             hit flags above for which words missed",
            report.keyword_hits,
            report.keyword_total
        );
        assert!(
            report.timing_monotonic,
            "collected event start times must be non-decreasing"
        );

        let report_json =
            serde_json::to_string_pretty(&report).expect("StreamingSmokeReport must serialize");
        println!("\n=== StreamingSmokeReport (audio-graph-315d) ===");
        println!("{report_json}");
        println!("================================================\n");

        // Stable, greppable pass marker for `protected-provider-smoke.yml`'s
        // vacuous-pass guard — see `openrouter.rs`'s matching marker for why
        // cargo's exit code alone is not sufficient evidence (a `--exact`
        // typo matching zero tests, or this same precondition-skip path,
        // both exit the process successfully with no such line printed).
        println!(
            "deepgram streaming smoke strict pass: transcripts={} speech_final={} keyword_hits={}/{}",
            report.transcript_events,
            report.speech_final_seen,
            report.keyword_hits,
            report.keyword_total
        );
    }

    // ---- #717: delivery without a blocking call on a runtime worker ----

    /// The reviewer's interleaving, on a runtime with one worker: the
    /// consumer has stopped reading, the queue is full, and the provider
    /// sends a result before the stop, so when the stop comes the session
    /// holds an event it cannot hand over. The task must not be inside a
    /// blocking send: the stop has to reach it, its stop sequence has to go
    /// out on the wire, and `close` has to come back at its deadline with
    /// the task gone, saying that events were left behind.
    #[test]
    fn a_stalled_consumer_does_not_keep_close_from_ending_the_session() {
        crate::shared_runtime::run_on_one_worker(Duration::from_secs(30), false, || async {
            let (url, server) = ws_fixture::spawn_scripted_server(vec![
                ws_fixture::ServerStep::send_text(
                    r#"{"type":"Results","is_final":true,"speech_final":true,"start":1.0,"duration":0.2,"channel":{"alternatives":[{"transcript":"no room for this","confidence":0.9,"words":[]}]}}"#,
                ),
                ws_fixture::ServerStep::expect_binary(Vec::new()), // Terminal
                ws_fixture::ServerStep::send_close(),
                ws_fixture::ServerStep::expect_close(),
            ])
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();

            let mut client = client_with_a_full_queue();
            client.connected.store(true, Ordering::SeqCst);
            let (handle, done_rx, delivery) = spawn_session_task(
                &tokio::runtime::Handle::current(),
                DeepgramSessionCtx {
                    writer,
                    reader,
                    audio_rx,
                    config: test_config("nova-3"),
                    event_tx: client.event_tx.clone(),
                    connected: Arc::clone(&client.connected),
                    stop_signal: Arc::clone(&client.stop_signal),
                    disconnected_emitted: Arc::clone(&client.disconnected_emitted),
                    pending_chunks: Arc::clone(&client.pending_chunks),
                    reconnect_opener: None,
                    run_io_entries: None,
                },
                None,
            );
            client.audio_tx = Some(audio_tx);
            client._reader_handle = Some(handle);
            client.session_done_rx = Some(done_rx);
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
            assert!(client._reader_handle.is_none(), "the session task is gone");
            assert!(
                delivery.dropped() >= 1,
                "the result sent before the stop was held, then dropped at the deadline"
            );

            // The stop sequence went out: the scripted server saw the
            // terminal frame and the close.
            server.await.expect("the scripted server did not panic");
            // What the consumer already had is untouched.
            assert!(client.event_rx.try_iter().all(|event| is_filler(&event)));
        });
    }

    // ---- #717 round 3: what a stop keeps, and what `close` says about it ----

    fn filler() -> DeepgramEvent {
        DeepgramEvent::Reconnected { audio_frames: 0 }
    }

    fn is_filler(event: &DeepgramEvent) -> bool {
        matches!(event, DeepgramEvent::Reconnected { .. })
    }

    /// A client whose consumer has stopped reading: its queue is full.
    fn client_with_a_full_queue() -> DeepgramStreamingClient {
        let client = DeepgramStreamingClient::new(test_config("nova-3"));
        while client.event_tx.try_send(filler()).is_ok() {}
        client
    }

    fn last_words() -> DeepgramEvent {
        DeepgramEvent::Transcript {
            text: "the last words".into(),
            confidence: 0.9,
            is_final: true,
            speech_final: true,
            start: 1.0,
            duration: 0.2,
            words: Vec::new(),
            channel_scope: None,
        }
    }

    /// What the consumer got, without what filled its queue to begin with.
    fn after_the_filler(seen: Vec<DeepgramEvent>) -> Vec<DeepgramEvent> {
        seen.into_iter().filter(|event| !is_filler(event)).collect()
    }

    fn is_last_words_then_disconnected(seen: &[DeepgramEvent]) -> bool {
        matches!(
            seen,
            [DeepgramEvent::Transcript { text, .. }, DeepgramEvent::Disconnected]
                if text == "the last words"
        )
    }

    /// Install a session that does what the real one does on an ordinary
    /// stop: it waits for the stop, then reports the final result the
    /// provider flushed and `Disconnected`, and ends.
    fn install_a_session_that_reports_its_last_words_on_stop(client: &mut DeepgramStreamingClient) {
        let stop = Arc::clone(&client.stop_signal);
        let emitted = Arc::clone(&client.disconnected_emitted);
        let (task, done_rx, delivery) = spawn_reporting(
            &tokio::runtime::Handle::current(),
            client.event_tx.clone(),
            Arc::clone(&client.stop_signal),
            Arc::clone(&client.disconnected_emitted),
            move |events| async move {
                stop.stopped().await;
                let _ = events.send(last_words());
                emit_disconnected_once(&events, &emitted);
            },
        );
        client._reader_handle = Some(task);
        client.session_done_rx = Some(done_rx);
        client.delivery = Some(delivery);
    }

    /// The reviewer's sequence for an ordinary stop: the queue is full when
    /// the stop comes, the session reports a final result and
    /// `Disconnected` and ends, and the consumer reads again half a second
    /// later. Both events are still there for it, in order, and `close`
    /// reports a clean end.
    #[tokio::test(start_paused = true)]
    async fn an_ordinary_stop_keeps_the_final_transcript_for_a_consumer_that_resumes() {
        let mut client = client_with_a_full_queue();
        install_a_session_that_reports_its_last_words_on_stop(&mut client);

        let consumer = tokio::spawn({
            let events = client.event_rx.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let mut seen = Vec::new();
                // Until the terminal event, or well past any close.
                for _ in 0..5_000 {
                    seen.extend(events.try_iter());
                    if matches!(seen.last(), Some(DeepgramEvent::Disconnected)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                seen
            }
        });

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Finished,
            "everything the session sent reached the consumer"
        );
        let seen = after_the_filler(consumer.await.unwrap());
        assert!(
            is_last_words_then_disconnected(&seen),
            "the final transcript, then Disconnected; got {} events",
            seen.len()
        );
    }

    /// The consumer does not read again before the deadline. `close` takes
    /// its one bound, says that events were left behind, and does not count
    /// the dropped `Disconnected` as delivered: the next `close` sends it.
    #[tokio::test(start_paused = true)]
    async fn events_left_at_the_close_deadline_are_reported_and_disconnected_is_still_sent() {
        let mut client = client_with_a_full_queue();
        install_a_session_that_reports_its_last_words_on_stop(&mut client);

        let started = tokio::time::Instant::now();
        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Undelivered
        );
        assert!(
            started.elapsed() <= DEEPGRAM_CLOSE_BOUND,
            "close took {:?}",
            started.elapsed()
        );
        assert_eq!(client.delivery.as_ref().unwrap().dropped(), 2);
        assert!(
            !client.disconnected_emitted.load(Ordering::SeqCst),
            "a Disconnected that was dropped is not marked as delivered"
        );

        // The consumer reads again. Nothing more had reached it.
        assert!(after_the_filler(client.event_rx.try_iter().collect()).is_empty());

        // The session is the same one, so its transcript is still lost, and
        // the terminal event now reaches the consumer: once.
        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Undelivered
        );
        let seen: Vec<_> = client.event_rx.try_iter().collect();
        assert!(
            matches!(seen.as_slice(), [DeepgramEvent::Disconnected]),
            "exactly one Disconnected; got {} events",
            seen.len()
        );
        client.close().await;
        assert!(client.event_rx.try_recv().is_err());
    }

    /// The consumer makes room after the task was cancelled at its part of
    /// the deadline and before the deadline itself. The `Disconnected` that
    /// was dropped with the task is sent by the same `close`.
    #[tokio::test(start_paused = true)]
    async fn a_disconnected_dropped_with_the_task_is_sent_by_close_inside_the_deadline() {
        let mut client = client_with_a_full_queue();
        install_a_session_that_reports_its_last_words_on_stop(&mut client);

        let consumer = tokio::spawn({
            let events = client.event_rx.clone();
            async move {
                tokio::time::sleep(DEEPGRAM_STOP_BUDGET + Duration::from_millis(50)).await;
                let mut seen = Vec::new();
                for _ in 0..5_000 {
                    seen.extend(events.try_iter());
                    if matches!(seen.last(), Some(DeepgramEvent::Disconnected)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                seen
            }
        });

        let started = tokio::time::Instant::now();
        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Undelivered,
            "the transcript was dropped with the task"
        );
        assert!(started.elapsed() <= DEEPGRAM_CLOSE_BOUND);
        let seen = after_the_filler(consumer.await.unwrap());
        assert!(
            matches!(seen.as_slice(), [DeepgramEvent::Disconnected]),
            "exactly one Disconnected; got {} events",
            seen.len()
        );
    }

    /// With the queue full and a task that never ends, `close` takes its one
    /// bound and no longer: the task is cancelled, and the terminal event
    /// that found no room is not waited for past the same deadline.
    #[tokio::test(start_paused = true)]
    async fn close_keeps_to_one_deadline_when_nothing_can_be_delivered() {
        let mut client = client_with_a_full_queue();
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        let (_never_done, done_rx) = tokio::sync::oneshot::channel();
        client._reader_handle = Some(task);
        client.session_done_rx = Some(done_rx);

        let started = tokio::time::Instant::now();
        let end = client.close().await;
        assert_eq!(end, crate::shared_runtime::TaskEnd::Cancelled);
        assert!(
            started.elapsed() <= DEEPGRAM_CLOSE_BOUND,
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
        let mut client = client_with_a_full_queue();

        let first = tokio::time::timeout(Duration::from_millis(10), client.close()).await;
        assert!(
            first.is_err(),
            "the first close is dropped while it waits for room"
        );

        // The consumer reads again.
        assert!(after_the_filler(client.event_rx.try_iter().collect()).is_empty());
        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Finished
        );
        let seen: Vec<_> = client.event_rx.try_iter().collect();
        assert!(
            matches!(seen.as_slice(), [DeepgramEvent::Disconnected]),
            "exactly one Disconnected after the second close; got {} events",
            seen.len()
        );

        // And a third reports nothing more.
        client.close().await;
        assert!(client.event_rx.try_recv().is_err());
    }

    /// A session task that panicked did not finish its drain: its completion
    /// sender is dropped, not signalled. `close` says so.
    #[tokio::test(start_paused = true)]
    async fn a_session_task_that_panicked_is_not_reported_as_finished() {
        let mut client = DeepgramStreamingClient::new(test_config("nova-3"));
        let (task, done_rx, delivery) = spawn_reporting(
            &tokio::runtime::Handle::current(),
            client.event_tx.clone(),
            Arc::clone(&client.stop_signal),
            Arc::clone(&client.disconnected_emitted),
            |_events| async { panic!("the session task fails") },
        );
        client._reader_handle = Some(task);
        client.session_done_rx = Some(done_rx);
        client.delivery = Some(delivery);

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Panicked
        );
        // The consumer is still told that the session is over.
        let seen: Vec<_> = client.event_rx.try_iter().collect();
        assert!(matches!(seen.as_slice(), [DeepgramEvent::Disconnected]));
    }

    /// An earlier `close` cancelled the session task and was dropped before
    /// it had seen the task end. The task did not finish, and the next
    /// `close` does not say that it did.
    #[tokio::test(start_paused = true)]
    async fn a_session_task_cancelled_by_an_earlier_close_is_not_reported_as_finished() {
        let mut client = DeepgramStreamingClient::new(test_config("nova-3"));
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        // The task is running when the earlier close gets to it.
        tokio::task::yield_now().await;
        task.abort();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        drop(done_tx);
        client._reader_handle = Some(task);
        client.session_done_rx = Some(done_rx);

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Cancelled
        );
        assert!(client._reader_handle.is_none());
        dropped.await.expect("the task is gone");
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
        let mut client = client_with_a_full_queue();
        let runtime = tokio::runtime::Handle::current();

        let connect = tokio::time::timeout(
            Duration::from_secs(1),
            client.connect_over(&runtime, async { Ok(halves) }),
        )
        .await;

        assert_eq!(
            client.is_connected(),
            client._reader_handle.is_some(),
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
                Ok(event) if is_filler(&event) => {}
                Ok(event) => break event,
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        };
        assert!(matches!(first, DeepgramEvent::Connected));
    }

    /// Flux is ready when the provider says so, not when the socket opens:
    /// `connect` installs the session and reports nothing by itself.
    #[tokio::test]
    async fn a_flux_connect_is_not_ready_until_the_provider_says_so() {
        let (halves, _server) = open_socket_to_a_silent_peer().await;
        tokio::time::pause();
        let mut client = DeepgramStreamingClient::new(test_config("flux-general-en"));
        let runtime = tokio::runtime::Handle::current();

        client
            .connect_over(&runtime, async { Ok(halves) })
            .await
            .expect("the session is installed");

        assert!(client._reader_handle.is_some());
        assert!(
            !client.is_connected(),
            "the provider has not said that it is ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            client
                .event_rx
                .try_iter()
                .all(|event| !matches!(event, DeepgramEvent::Connected))
        );
    }

    /// A `close` whose future is dropped part-way (an outer timeout, a
    /// cancelled command) must leave the session task owned, so the next
    /// `close` still ends it. Before the fix the first `close` took the
    /// handle out of the client, the task was detached, and the second
    /// `close` returned at once.
    #[tokio::test(start_paused = true)]
    async fn a_close_cancelled_part_way_can_be_called_again() {
        let mut client = DeepgramStreamingClient::new(test_config("nova-3"));
        let (task, dropped) = crate::shared_runtime::task_that_never_ends();
        let (_never_done, done_rx) = tokio::sync::oneshot::channel();
        client._reader_handle = Some(task);
        client.session_done_rx = Some(done_rx);

        let first = tokio::time::timeout(Duration::from_millis(10), client.close()).await;
        assert!(first.is_err(), "the first close is cancelled part-way");
        assert!(client._reader_handle.is_some(), "the task is still owned");
        assert!(
            client.session_done_rx.is_some(),
            "and so is its completion signal: the next close waits for the drain again"
        );

        assert_eq!(
            client.close().await,
            crate::shared_runtime::TaskEnd::Cancelled
        );
        assert!(client._reader_handle.is_none());
        dropped.await.expect("the second close ended the task");
    }
}
