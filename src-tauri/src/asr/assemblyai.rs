//! AssemblyAI real-time streaming ASR client.
//!
//! Connects to the AssemblyAI real-time transcription WebSocket endpoint
//! and streams audio for live speech-to-text.
//!
//! # Protocol overview
//!
//! 1. Open WSS connection to `wss://streaming.assemblyai.com/v3/ws` with
//!    `Authorization: {api_key}` on the WebSocket upgrade request and v3 query
//!    configuration (`speech_model`, `sample_rate`, `encoding`, etc.).
//! 2. Stream audio as binary PCM s16le frames.
//! 3. Receive v3 JSON events (`Begin`, `SpeechStarted`, `Turn`,
//!    `SpeakerRevision`, `Termination`, `Error`).
//! 4. Close session by sending `{ "type": "Terminate" }`, then the close frame.
//!
//! # Threading model
//!
//! `connect` and `close` are `async`, and the session task that drives the
//! WebSocket runs on the runtime whose handle `connect` is given (#717; the
//! client builds none). `send_audio` and `event_rx` are synchronous and never
//! block: audio is forwarded via `tokio::sync::mpsc` and events are
//! delivered back through `crossbeam_channel`.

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
use super::transport::{AsrTransportPayloadKind, AsrWsWriteGuard};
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
use tokio_tungstenite::tungstenite::{self, Message};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

const ASSEMBLYAI_PROVIDER: &str = "assemblyai";
/// Streaming `speech_model` sent on the v3 upgrade query.
///
/// PINNED, not configurable (review m5) — this is deliberate, not an oversight.
/// Unlike Deepgram (`model` threaded from settings across many tiers) and Soniox
/// (`config.model`), AssemblyAI's v3 Universal-Streaming endpoint exposes a
/// SINGLE realtime tier, so there is no alternate value for a user to pick; a
/// `model` field on `AssemblyAIConfig` + a settings/UI control would be a no-op
/// picker. If AssemblyAI later ships a second streaming tier, thread a `model`
/// through exactly like Soniox: add `model` to `AsrProvider::AssemblyAI`
/// (settings/mod.rs) with a `default_assemblyai_model` serde default, carry it
/// into `AssemblyAIConfig` at speech/mod.rs, use it here instead of this const,
/// and add en+pt picker strings.
pub const DEFAULT_MODEL: &str = "universal-3-5-pro";
const ASSEMBLYAI_V3_WS_ENDPOINT: &str = "wss://streaming.assemblyai.com/v3/ws";
/// Idle keepalive cadence (M2 / audio-graph-63be). AssemblyAI's v3 streaming
/// protocol documents no application-level idle no-op frame, so we send a
/// WebSocket `Ping` control frame during quiet periods. The mixer normally
/// feeds a continuous silence-padded stream (audio keeps `last_outbound`
/// warm), so this only fires when the audio cadence actually stalls. 8s is a
/// conservative margin under typical ~30-60s server idle windows.
const KEEPALIVE_INTERVAL_SECS: u64 = 8;

/// Events emitted by the AssemblyAI streaming client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssemblyAIEvent {
    /// V3 server JSON message for source-aware parsing. Serialization and Debug
    /// expose only bounded metadata; the raw frame is retained only inside the
    /// process so the speech receiver can parse it with the current source id.
    #[serde(rename = "server_message")]
    ServerMessage {
        frame: AssemblyAiServerMessageFrame,
        received_at_ms: u64,
    },
    /// The session has been terminated. Emitted by the session task on
    /// user-initiated teardown, reconnect-budget exhaustion, or a policy
    /// block — see `session_task`. (A v3 `Termination` server message is
    /// surfaced as a `ServerMessage` and handled by the event consumer, which
    /// stops its loop directly rather than round-tripping this variant.)
    #[serde(rename = "session_terminated")]
    SessionTerminated,
    /// The session ended with a terminal diagnostic.
    #[serde(rename = "error")]
    Error { message: RuntimeDiagnostic },
    /// A diagnostic that leaves streaming or reconnecting active.
    #[serde(rename = "advisory")]
    Advisory { message: RuntimeDiagnostic },
    /// The client detected a disconnect and is attempting to reconnect.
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
    Reconnected,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AssemblyAiServerMessageFrame {
    #[serde(skip_serializing, skip_deserializing, default)]
    raw_text: String,
    pub message_type: AssemblyAiServerMessageType,
}

impl std::fmt::Debug for AssemblyAiServerMessageFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyAiServerMessageFrame")
            .field("message_type", &self.message_type)
            .field("raw_text", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssemblyAiServerMessageType {
    Begin,
    SpeechStarted,
    Turn,
    SpeakerRevision,
    Termination,
}

impl AssemblyAiServerMessageType {
    fn from_wire(message_type: Option<&str>) -> Option<Self> {
        match message_type {
            Some("Begin") => Some(Self::Begin),
            Some("SpeechStarted") => Some(Self::SpeechStarted),
            Some("Turn") => Some(Self::Turn),
            Some("SpeakerRevision") => Some(Self::SpeakerRevision),
            Some("Termination") => Some(Self::Termination),
            _ => None,
        }
    }
}

impl AssemblyAiServerMessageFrame {
    fn new(raw_text: impl Into<String>, message_type: AssemblyAiServerMessageType) -> Self {
        Self {
            raw_text: raw_text.into(),
            message_type,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.raw_text
    }
}

/// Configuration for an AssemblyAI streaming session.
#[derive(Clone)]
pub struct AssemblyAIConfig {
    /// AssemblyAI API key.
    pub api_key: String,
    /// Whether to enable speaker diarization.
    pub enable_diarization: bool,
    /// Runtime privacy guard for session audio egress.
    pub content_egress_policy: crate::asr::ProviderContentEgressPolicy,
}

#[derive(Clone, Default)]
pub struct AssemblyAiV3ParsedMessage {
    pub session_id: Option<String>,
    pub revisions: Vec<AssemblyAiV3ParsedRevision>,
    pub speaker_revisions: Vec<AssemblyAiV3SpeakerRevision>,
    pub terminated: bool,
    pub error: Option<AssemblyAiV3ProviderError>,
}

impl std::fmt::Debug for AssemblyAiV3ParsedMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyAiV3ParsedMessage")
            .field("session_id_present", &self.session_id.is_some())
            .field("terminated", &self.terminated)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct AssemblyAiV3ParsedRevision {
    pub payload: crate::events::AsrSpanRevisionPayload,
    pub turn_is_formatted: bool,
    pub end_of_turn_confidence: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssemblyAiV3SpeakerRevision {
    pub turn_order: u64,
    /// The source the turn was emitted under: the one its span is named for.
    /// Carried as it was resolved, because it cannot be read back out of
    /// `span_id`: a reconnected session's item id has a `:` of its own.
    pub source_id: String,
    pub span_id: String,
    pub provider_item_id: String,
    pub speaker_id: Option<String>,
    pub speaker_label: Option<String>,
    pub words: Vec<AssemblyAiV3SpeakerRevisionWord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssemblyAiV3SpeakerRevisionWord {
    pub text: String,
    pub speaker_id: Option<String>,
    pub start_time: Option<f64>,
    pub end_time: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssemblyAiV3ProviderError {
    pub message: RuntimeDiagnostic,
}

pub use super::AsrParseError as AssemblyAiV3ParseError;

/// The capture source of each stretch of the audio one stream was sent, on
/// the stream's own audio clock: milliseconds of audio sent before it. That
/// is the clock a `Turn`'s word offsets are on.
///
/// The audio one stream carries can change source mid-session: a single
/// capture source is sent as itself until a second one appears, and the mix
/// of both from then on. The sender records each change here as it sends;
/// the receiver reads it to tell which source a turn's audio was.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamSourceTimeline {
    /// `(first millisecond of the stretch, its source)`, oldest first.
    starts: Vec<(u64, Arc<str>)>,
}

impl StreamSourceTimeline {
    /// The audio sent from `start_ms` on is `source_id`'s. A no-op when the
    /// stream already carries that source.
    pub fn record(&mut self, source_id: &Arc<str>, start_ms: u64) {
        if self.latest() != Some(source_id) {
            self.starts.push((start_ms, Arc::clone(source_id)));
        }
    }

    /// The source of the audio being sent now.
    pub fn latest(&self) -> Option<&Arc<str>> {
        self.starts.last().map(|(_, source_id)| source_id)
    }

    /// The source of the audio at `offset_ms` of the stream.
    fn source_at(&self, offset_ms: u64) -> Option<&Arc<str>> {
        self.starts
            .iter()
            .rev()
            .find(|(start_ms, _)| *start_ms <= offset_ms)
            .or(self.starts.first())
            .map(|(_, source_id)| source_id)
    }
}

#[derive(Debug)]
pub struct AssemblyAiV3Parser {
    /// The source a turn is attributed to when the stream's sources are not
    /// known: the one given at construction.
    source_id: Arc<str>,
    /// The source of each stretch of the stream's audio, as last told.
    sources: StreamSourceTimeline,
    /// Provider sessions begun on this stream. A reconnect begins a new one,
    /// whose word offsets count from its own first audio and no longer line
    /// up with `sources`, and whose turns are numbered from 0 again.
    sessions_begun: u64,
    response_sequence: u64,
    /// The turns of the provider session in progress, by `turn_order`.
    turns: HashMap<u64, AssemblyAiV3Turn>,
}

/// What the parser keeps of a turn it has emitted.
#[derive(Debug)]
struct AssemblyAiV3Turn {
    revision_number: u64,
    /// The source the turn was first emitted under. It names the turn's span
    /// for the turn's whole life, so later revisions and speaker revisions of
    /// the turn stay on that span whatever the stream carries by then.
    source_id: Arc<str>,
}

#[derive(Debug, Deserialize, Serialize)]
struct AssemblyAiV3Response {
    #[serde(rename = "type")]
    message_type: String,
    #[serde(default, skip_serializing)]
    error_code: Option<Value>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    turn_order: Option<u64>,
    #[serde(default)]
    end_of_turn: Option<bool>,
    #[serde(default)]
    turn_is_formatted: Option<bool>,
    #[serde(default)]
    end_of_turn_confidence: Option<f32>,
    #[serde(default)]
    transcript: Option<String>,
    #[serde(default)]
    words: Vec<AssemblyAiV3Word>,
    #[serde(default)]
    speaker_label: Option<String>,
    #[serde(default)]
    revisions: Vec<AssemblyAiV3SpeakerRevisionResponse>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct AssemblyAiV3Word {
    text: String,
    #[serde(default)]
    start: Option<u64>,
    #[serde(default)]
    end: Option<u64>,
    #[serde(default)]
    confidence: Option<f32>,
    #[serde(default)]
    speaker: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct AssemblyAiV3SpeakerRevisionResponse {
    turn_order: u64,
    #[serde(default)]
    speaker_label: Option<String>,
    #[serde(default)]
    words: Vec<AssemblyAiV3Word>,
}

impl AssemblyAiV3Parser {
    pub fn new(source_id: impl Into<String>) -> Self {
        Self {
            source_id: Arc::from(source_id.into()),
            sources: StreamSourceTimeline::default(),
            sessions_begun: 0,
            response_sequence: 0,
            turns: HashMap::new(),
        }
    }

    /// Tell the parser which source each stretch of the stream's audio was.
    ///
    /// A turn first seen from now on is attributed to the source of the audio
    /// it starts in, by its first word's offset in the stream. The sender has
    /// usually moved on by the time a turn is parsed: a turn spoken into one
    /// source can arrive after the stream switched to the mix, and it is
    /// still that source's. Turns already emitted keep the source — and so
    /// the span id — they were emitted under, including a turn still in
    /// progress.
    ///
    /// A turn with no word offsets, or one of a provider session begun by a
    /// reconnect (its offsets restart), cannot be placed: it takes the source
    /// the stream carries now.
    pub fn set_source_timeline(&mut self, sources: &StreamSourceTimeline) {
        if self.sources != *sources {
            self.sources = sources.clone();
        }
    }

    /// Which provider session of this stream is in progress: 0 for the first,
    /// one more for each reconnect. A `turn_order` names a turn only within
    /// one of them, so every id made from it carries this too.
    fn session_epoch(&self) -> u64 {
        self.sessions_begun.saturating_sub(1)
    }

    /// The source a turn first seen now, starting at `start_ms` of the
    /// stream's audio, is attributed to.
    fn source_for_new_turn(&self, start_ms: Option<u64>) -> Arc<str> {
        let placed = match start_ms {
            Some(start_ms) if self.sessions_begun <= 1 => self.sources.source_at(start_ms),
            _ => self.sources.latest(),
        };
        Arc::clone(placed.unwrap_or(&self.source_id))
    }

    pub fn parse_message(
        &mut self,
        text: &str,
        received_at_ms: u64,
    ) -> Result<AssemblyAiV3ParsedMessage, AssemblyAiV3ParseError> {
        let response: AssemblyAiV3Response =
            serde_json::from_str(text).map_err(|_| AssemblyAiV3ParseError::InvalidJson)?;
        if response.message_type == "Heartbeat" {
            return Ok(AssemblyAiV3ParsedMessage::default());
        }
        self.response_sequence += 1;

        match response.message_type.as_str() {
            "Begin" => {
                self.sessions_begun += 1;
                if self.sessions_begun > 1 {
                    // A reconnect. The new session numbers its turns from 0
                    // again: its turn 0 is not a revision of the turn 0
                    // before it, and does not take that turn's source.
                    self.turns.clear();
                }
                Ok(AssemblyAiV3ParsedMessage {
                    session_id: response.id,
                    revisions: Vec::new(),
                    speaker_revisions: Vec::new(),
                    terminated: false,
                    error: None,
                })
            }
            "SpeechStarted" => Ok(AssemblyAiV3ParsedMessage {
                session_id: None,
                revisions: Vec::new(),
                speaker_revisions: Vec::new(),
                terminated: false,
                error: None,
            }),
            "Turn" => Ok(AssemblyAiV3ParsedMessage {
                session_id: None,
                revisions: self
                    .emit_turn_revision(&response, received_at_ms)
                    .into_iter()
                    .collect(),
                speaker_revisions: Vec::new(),
                terminated: false,
                error: None,
            }),
            "SpeakerRevision" => Ok(AssemblyAiV3ParsedMessage {
                session_id: None,
                revisions: Vec::new(),
                speaker_revisions: self.parse_speaker_revisions(response.revisions),
                terminated: false,
                error: None,
            }),
            "Termination" => Ok(AssemblyAiV3ParsedMessage {
                session_id: None,
                revisions: Vec::new(),
                speaker_revisions: Vec::new(),
                terminated: true,
                error: None,
            }),
            "Error" => Ok(AssemblyAiV3ParsedMessage {
                session_id: None,
                revisions: Vec::new(),
                speaker_revisions: Vec::new(),
                terminated: false,
                error: Some(AssemblyAiV3ProviderError {
                    message: assemblyai_error_diagnostic(
                        response.error_code.as_ref().and_then(Value::as_u64),
                    ),
                }),
            }),
            _ => Err(AssemblyAiV3ParseError::UnsupportedMessageType),
        }
    }

    fn emit_turn_revision(
        &mut self,
        response: &AssemblyAiV3Response,
        received_at_ms: u64,
    ) -> Option<AssemblyAiV3ParsedRevision> {
        let text = response.transcript.as_deref().unwrap_or("").trim();
        if text.is_empty() {
            return None;
        }

        let turn_order = response.turn_order.unwrap_or(self.response_sequence - 1);
        let provider_item_id = assemblyai_v3_provider_item_id(self.session_epoch(), turn_order);
        let new_turn_source = (!self.turns.contains_key(&turn_order))
            .then(|| self.source_for_new_turn(min_start_ms(&response.words)));
        let turn = self
            .turns
            .entry(turn_order)
            .or_insert_with(|| AssemblyAiV3Turn {
                revision_number: 0,
                source_id: new_turn_source.unwrap_or_else(|| Arc::clone(&self.source_id)),
            });
        turn.revision_number += 1;
        let revision_number = turn.revision_number;
        let source_id = Arc::clone(&turn.source_id);
        let span_id = assemblyai_v3_span_id(&source_id, &provider_item_id);
        let supersedes = (revision_number > 1).then(|| revision_ref(&span_id, revision_number - 1));
        let is_final = response.end_of_turn.unwrap_or(false);
        let speaker_id = response.speaker_label.clone();

        Some(AssemblyAiV3ParsedRevision {
            payload: crate::events::AsrSpanRevisionPayload {
                span_id,
                provider: ASSEMBLYAI_PROVIDER.to_string(),
                source_id: source_id.to_string(),
                provider_item_id: Some(provider_item_id.clone()),
                transcript_segment_id: is_final.then(|| format!("{provider_item_id}@final")),
                speaker_id: speaker_id.clone(),
                speaker_label: speaker_id
                    .as_ref()
                    .map(|speaker| format!("Speaker {speaker}")),
                channel: None,
                text: text.to_string(),
                start_time: min_start_ms(&response.words).map_or(0.0, millis_to_secs),
                end_time: max_end_ms(&response.words).map_or(0.0, millis_to_secs),
                confidence: average_confidence(&response.words)
                    .or(response.end_of_turn_confidence)
                    .unwrap_or(0.0),
                is_final,
                stability: if is_final {
                    crate::events::AsrSpanStability::Final
                } else {
                    crate::events::AsrSpanStability::Partial
                },
                revision_number,
                supersedes,
                turn_id: Some(provider_item_id),
                end_of_turn: is_final,
                raw_event_ref: Some(format!("assemblyai.v3.turn.{}", self.response_sequence)),
                capture_latency_ms: None,
                asr_latency_ms: None,
                received_at_ms,
            },
            turn_is_formatted: response.turn_is_formatted.unwrap_or(false),
            end_of_turn_confidence: response.end_of_turn_confidence,
        })
    }

    /// The source `turn_order`'s span is named for: the one the turn of the
    /// session in progress was emitted under, or the current one for a turn
    /// not emitted yet.
    fn turn_source_id(&self, turn_order: u64) -> &str {
        self.turns.get(&turn_order).map_or_else(
            || self.sources.latest().unwrap_or(&self.source_id),
            |turn| &turn.source_id,
        )
    }

    fn parse_speaker_revisions(
        &self,
        revisions: Vec<AssemblyAiV3SpeakerRevisionResponse>,
    ) -> Vec<AssemblyAiV3SpeakerRevision> {
        revisions
            .into_iter()
            .map(|revision| {
                let provider_item_id =
                    assemblyai_v3_provider_item_id(self.session_epoch(), revision.turn_order);
                let speaker_id = revision.speaker_label.clone();
                let source_id = self.turn_source_id(revision.turn_order);
                AssemblyAiV3SpeakerRevision {
                    turn_order: revision.turn_order,
                    source_id: source_id.to_string(),
                    span_id: assemblyai_v3_span_id(source_id, &provider_item_id),
                    provider_item_id,
                    speaker_id: speaker_id.clone(),
                    speaker_label: speaker_id
                        .as_ref()
                        .map(|speaker| format!("Speaker {speaker}")),
                    words: revision
                        .words
                        .into_iter()
                        .map(|word| AssemblyAiV3SpeakerRevisionWord {
                            text: word.text,
                            speaker_id: word.speaker,
                            start_time: word.start.map(millis_to_secs),
                            end_time: word.end.map(millis_to_secs),
                        })
                        .collect(),
                }
            })
            .collect()
    }
}

/// The provider's name for a turn of provider session `session_epoch` of a
/// stream. The first session keeps the plain id; a session begun by a
/// reconnect adds its number, so its turn 0 is not the first session's.
fn assemblyai_v3_provider_item_id(session_epoch: u64, turn_order: u64) -> String {
    if session_epoch == 0 {
        format!("turn-{turn_order}")
    } else {
        format!("session-{session_epoch}:turn-{turn_order}")
    }
}

fn assemblyai_v3_span_id(source_id: &str, provider_item_id: &str) -> String {
    format!("{ASSEMBLYAI_PROVIDER}:{source_id}:{provider_item_id}")
}

fn revision_ref(span_id: &str, revision_number: u64) -> String {
    format!("{span_id}@rev{revision_number}")
}

fn min_start_ms(words: &[AssemblyAiV3Word]) -> Option<u64> {
    words.iter().filter_map(|word| word.start).min()
}

fn max_end_ms(words: &[AssemblyAiV3Word]) -> Option<u64> {
    words.iter().filter_map(|word| word.end).max()
}

fn average_confidence(words: &[AssemblyAiV3Word]) -> Option<f32> {
    let mut total = 0.0;
    let mut count = 0usize;
    for confidence in words.iter().filter_map(|word| word.confidence) {
        total += confidence;
        count += 1;
    }
    (count > 0).then(|| total / count as f32)
}

fn millis_to_secs(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

impl std::fmt::Debug for AssemblyAIConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssemblyAIConfig")
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            .field("enable_diarization", &self.enable_diarization)
            .field("content_egress_policy", &self.content_egress_policy)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Internal message passed from sync send_audio() -> async writer task
// ---------------------------------------------------------------------------

/// Steady-state cap on the audio-chunk backlog (see `pending_chunks` on
/// `AssemblyAIClient`). ~6.4s worth of 32ms chunks. Overflow is **fail-fast**
/// (latch a backlog timeout, end the session) — the shared ASR overflow policy
/// documented on `asr::deepgram::AUDIO_BUFFER_MAX_CHUNKS` (deliberately the
/// opposite of Gemini's lossy-drop; review m2). While a reconnect is climbing
/// the ladder `send_audio` uses the wider `RECONNECT_AUDIO_BUFFER_MAX_CHUNKS`
/// (Codex P2).
const AUDIO_BUFFER_MAX_CHUNKS: usize = 200;

/// Reconnect-scoped audio-backlog cap, derived from the reconnect ladder budget
/// so a long capture survives a multi-minute partition instead of fail-fasting
/// ~6s in. See `asr::deepgram::RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` for the full
/// rationale (Codex P2 / review m1).
const RECONNECT_AUDIO_BUFFER_MAX_CHUNKS: usize = crate::reconnect::reconnect_backlog_cap_chunks(
    crate::audio::pipeline::PROCESSED_AUDIO_CHUNK_DURATION_MS,
);

enum AudioCmd {
    /// PCM s16le bytes ready to send as a binary frame.
    Chunk(Vec<u8>),
    /// Signal end of audio stream and close.
    Stop,
}

/// The shortest binary audio frame this client sends: 20 ms at 16 kHz.
const MIN_AUDIO_FRAME_SAMPLES: usize = 320;
/// The longest binary audio frame this client sends: 1000 ms at 16 kHz.
const MAX_AUDIO_FRAME_SAMPLES: usize = 16_000;
/// Bytes of one PCM s16le mono sample.
const PCM16_SAMPLE_BYTES: usize = 2;

/// Cuts the PCM a session is handed into binary frames of an allowed length.
///
/// AssemblyAI closes a session (error `3007`) on a binary frame that holds
/// too little or too much audio. The chunks handed in are not all of one
/// length: the mixer ends a chunk at a source discontinuity, so 7 ms of audio
/// can arrive as a chunk of its own. Sent as it is, that chunk ends the
/// session.
///
/// The framer changes where the frames are cut and nothing else. Every sample
/// leaves the framer once, in the order it was handed in, so a sample's offset
/// in the stream — the clock a `Turn`'s word offsets and the sender's
/// `StreamSourceTimeline` are on — is the number of samples handed in before
/// it, as it was without the framer (unless a frame's socket write fails: a
/// failed write removes that frame from the queue and does not resend it). A
/// chunk's own timestamp and boundaries are not sent to the provider and are
/// not touched.
#[derive(Debug, Default)]
struct AudioFramer {
    /// PCM s16le bytes handed in and not sent yet. Less than one minimum
    /// frame between calls.
    pending: Vec<u8>,
}

impl AudioFramer {
    /// Take `audio` and return the frames now ready to send, oldest first.
    ///
    /// Audio is held until [`MIN_AUDIO_FRAME_SAMPLES`] of it are pending and
    /// leaves in frames of at most [`MAX_AUDIO_FRAME_SAMPLES`]. What is left
    /// over, short of a minimum frame, waits for the next call: at most
    /// 319 samples, just under 20 ms.
    fn push(&mut self, audio: &[f32]) -> Vec<Vec<u8>> {
        let bytes = f32_to_i16_le_bytes(audio);
        if self.pending.is_empty() {
            self.pending = bytes;
        } else {
            self.pending.extend_from_slice(&bytes);
        }
        let mut frames = Vec::new();
        while self.pending.len() >= MIN_AUDIO_FRAME_SAMPLES * PCM16_SAMPLE_BYTES {
            let len = self
                .pending
                .len()
                .min(MAX_AUDIO_FRAME_SAMPLES * PCM16_SAMPLE_BYTES);
            let rest = self.pending.split_off(len);
            frames.push(std::mem::replace(&mut self.pending, rest));
        }
        frames
    }

    /// The last frame of a stream that is ending: the audio still pending,
    /// followed by silence up to [`MIN_AUDIO_FRAME_SAMPLES`]. `None` when
    /// nothing is pending, so a stream that ended on a frame boundary, or
    /// was never sent audio, gets no frame of silence.
    ///
    /// The silence comes after the last sample handed in, so no offset of
    /// that audio moves.
    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let mut frame = std::mem::take(&mut self.pending);
        frame.resize(MIN_AUDIO_FRAME_SAMPLES * PCM16_SAMPLE_BYTES, 0);
        Some(frame)
    }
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

/// An AssemblyAI real-time streaming ASR client.
///
/// `connect` and `close` are `async`; `connect` takes the handle of the
/// runtime the session task runs on (#717). `send_audio` and `event_rx` are
/// synchronous and never block, so the speech processor's `std::thread`
/// workers call them directly.
pub struct AssemblyAIClient {
    config: AssemblyAIConfig,
    /// crossbeam event channel — writer side (background reader task pushes here).
    event_tx: crossbeam_channel::Sender<AssemblyAIEvent>,
    /// crossbeam event channel — reader side (command layer clones this).
    event_rx: crossbeam_channel::Receiver<AssemblyAIEvent>,
    /// Whether the WebSocket is connected.
    connected: Arc<AtomicBool>,
    /// Set to `true` when the user has explicitly called `close()`.
    /// Suppresses auto-reconnect on teardown.
    stop_signal: Arc<AsrSessionStop>,
    /// Sender for audio commands -> async writer task.
    audio_tx: Option<tokio_mpsc::UnboundedSender<AudioCmd>>,
    /// Cuts the audio handed to `send_audio` into frames of an allowed
    /// length, holding back what is too short to send yet.
    framer: std::sync::Mutex<AudioFramer>,
    /// Approximate backlog of unsent audio chunks. Bounded by the active cap
    /// (`AUDIO_BUFFER_MAX_CHUNKS` steady-state, widened to
    /// `RECONNECT_AUDIO_BUFFER_MAX_CHUNKS` while reconnecting) — see the Deepgram
    /// client for the full reconnect-memory rationale.
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    /// Latch tracking whether `send_audio` should enforce the reconnect-scoped
    /// backlog cap; see `reconnect::active_audio_backlog_cap` (Codex P2).
    reconnect_backlog_active: std::sync::atomic::AtomicBool,
    /// Handle to the session task (owns both halves and reconnect logic).
    session_handle: Option<tokio::task::JoinHandle<()>>,
    /// The session's outbox as this client sees it: what is still waiting
    /// for the consumer, and what was dropped.
    delivery: Option<crate::session_events::OutboxState<AssemblyAIEvent>>,
}

impl AssemblyAIClient {
    /// Create a new (disconnected) AssemblyAI streaming client.
    pub fn new(config: AssemblyAIConfig) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::bounded(128);
        Self {
            config,
            event_tx,
            event_rx,
            connected: Arc::new(AtomicBool::new(false)),
            stop_signal: Arc::new(AsrSessionStop::default()),
            audio_tx: None,
            framer: std::sync::Mutex::default(),
            pending_chunks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reconnect_backlog_active: std::sync::atomic::AtomicBool::new(false),
            session_handle: None,
            delivery: None,
        }
    }

    // ------------------------------------------------------------------
    // Connect
    // ------------------------------------------------------------------

    /// Connect to the AssemblyAI real-time transcription API.
    ///
    /// Resolves once the WebSocket is open, having spawned the session task
    /// on `runtime`. The session task handles audio writing, server message
    /// reading, and automatic reconnection with exponential backoff if the
    /// WebSocket drops mid-session.
    pub async fn connect(&mut self, runtime: &tokio::runtime::Handle) -> Result<(), AppError> {
        required_api_key(&self.config.api_key, BuiltInCredentialSetId::Assemblyai)?;

        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let connected = Arc::clone(&self.connected);
        let stop_signal = Arc::clone(&self.stop_signal);
        // Reset on (re)connect so a prior teardown flag does not poison a
        // fresh session.
        stop_signal.reset();
        self.pending_chunks
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // Audio held back from an earlier session is not this session's.
        *self.framer() = AudioFramer::default();
        // Disarm the reconnect-scoped backlog latch for the fresh session.
        self.reconnect_backlog_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pending_chunks = Arc::clone(&self.pending_chunks);

        // The initial connect is awaited here so the caller sees auth /
        // network errors immediately instead of through the reconnect loop.
        let (writer, reader) = open_ws(&config).await?;

        log::info!("AssemblyAI: WebSocket connected");
        connected.store(true, Ordering::SeqCst);

        let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel::<AudioCmd>();

        let (session_handle, delivery) = super::spawn_session(
            runtime,
            event_tx,
            Arc::clone(&stop_signal),
            "AssemblyAIClient",
            |_| {},
            move |event_tx| {
                session_task(AssemblyAISessionCtx {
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

    // ------------------------------------------------------------------
    // Send audio
    // ------------------------------------------------------------------

    /// Send PCM audio data to AssemblyAI for transcription.
    ///
    /// The audio should be **f32 mono 16 kHz** (matching the pipeline output).
    /// The method converts to 16-bit LE PCM and queues it for async sending
    /// in binary frames. Returns immediately (non-blocking).
    ///
    /// # Frame length
    ///
    /// A binary frame holds between [`MIN_AUDIO_FRAME_SAMPLES`] and
    /// [`MAX_AUDIO_FRAME_SAMPLES`] of audio, whatever the length of `audio`
    /// (see [`AudioFramer`]). A call with less than a minimum frame queues
    /// nothing: the audio is held and leaves at the head of the frame the
    /// next call completes. A call with more than a maximum frame queues
    /// several. What is still held when the client disconnects is sent then,
    /// padded with trailing silence to a minimum frame.
    ///
    /// Every sample is framed once and in order, so the stream's audio clock is
    /// the count of samples passed to this method, as the caller counts it,
    /// unless a frame's socket write fails (failed writes drop that frame
    /// without resending).
    ///
    /// # Behaviour during auto-reconnect
    ///
    /// The stop signal is checked independently of the transient `connected`
    /// flag — so the caller can keep streaming audio during a reconnect
    /// cycle. Queued chunks flush as soon as the new socket is open.
    pub fn send_audio(&self, audio: &[f32]) -> Result<(), String> {
        match self.stop_signal.reason() {
            Some(AsrStopReason::UserRequested) => {
                return Err("AssemblyAI client has been disconnected".to_string());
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
            .check_audio("asr.assemblyai")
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

        let frames = self.framer().push(audio);
        for frame in frames {
            self.queue_frame(tx, frame)?;
        }
        Ok(())
    }

    fn framer(&self) -> std::sync::MutexGuard<'_, AudioFramer> {
        self.framer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue one binary frame for the writer task, counted in the backlog.
    fn queue_frame(
        &self,
        tx: &tokio_mpsc::UnboundedSender<AudioCmd>,
        frame: Vec<u8>,
    ) -> Result<(), String> {
        self.pending_chunks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx.send(AudioCmd::Chunk(frame)).map_err(|_| {
            self.pending_chunks
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            "Audio channel closed".to_string()
        })
    }

    /// Queue the audio still held back, as one last frame, then the stop.
    ///
    /// The last frame is the held audio padded with silence to a minimum
    /// frame ([`AudioFramer::finish`]); there is none when nothing is held.
    fn queue_stop(&self) {
        let Some(tx) = &self.audio_tx else {
            return;
        };
        if let Some(tail) = self.framer().finish() {
            let _ = self.queue_frame(tx, tail);
        }
        let _ = tx.send(AudioCmd::Stop);
    }

    // ------------------------------------------------------------------
    // Event receiver
    // ------------------------------------------------------------------

    /// Get a clone of the event receiver channel.
    pub fn event_rx(&self) -> crossbeam_channel::Receiver<AssemblyAIEvent> {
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

    /// Disconnect from the AssemblyAI API and clean up resources.
    ///
    /// Sends `Terminate`, closes the WebSocket, and waits for the session
    /// task to end.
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
        log::info!("AssemblyAIClient: disconnecting");
        let deadline =
            crate::shared_runtime::close_deadline(crate::shared_runtime::SESSION_CLOSE_TIMEOUT);
        self.request_stop();
        super::close_session(
            &mut self.session_handle,
            self.delivery.as_ref(),
            deadline,
            "AssemblyAIClient",
        )
        .await
    }

    /// Ask the session task to stop, without waiting for it. Setting
    /// `stop_signal` prevents the session task from attempting to
    /// auto-reconnect.
    fn request_stop(&self) {
        // Mark this teardown as user-initiated so the session task does not
        // try to reconnect after the close frame is observed.
        self.stop_signal.request(AsrStopReason::UserRequested);

        // Signal not connected first (stops send_audio calls).
        self.connected.store(false, Ordering::SeqCst);

        // Tell the writer task to send what is left of the audio, then the v3
        // Terminate message + close.
        self.queue_stop();
    }
}

impl Drop for AssemblyAIClient {
    fn drop(&mut self) {
        // Mark teardown as user-initiated so the session task exits cleanly.
        self.stop_signal.request(AsrStopReason::UserRequested);
        self.connected.store(false, Ordering::SeqCst);

        // Signal writer to stop.
        self.queue_stop();
        self.audio_tx = None;

        // Cancel what is left of the session task. Never blocks, so the
        // client can be dropped on a runtime thread.
        if let Some(session) = self.session_handle.take() {
            session.abort();
            crate::worker_group::retiring_providers().retain_task(session);
        }

        log::info!("AssemblyAIClient: dropped");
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
    UserRequested,
    WriterEnded,
}

/// Open a fresh AssemblyAI WebSocket using the live [`AssemblyAIConfig`].
///
/// Used for the initial connect and for each reconnect attempt. AssemblyAI's
/// v3 endpoint has no separate setup frame — the `Authorization`
/// header and query params on the upgrade request are the full handshake —
/// so a reconnect is just re-running this function.
async fn open_ws(config: &AssemblyAIConfig) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    let url = assemblyai_v3_websocket_url(config)?;
    open_ws_url(config, url.as_str()).await
}

/// Connect the AssemblyAI upgrade request against an explicit URL.
///
/// Split out from [`open_ws`] so tests can exercise the *production* request
/// shape against a local `ws_fixture` server (the fast tests connect via
/// `ws_fixture::connect_client`, which auto-injects the upgrade headers and so
/// never covered the hand-built request that omitted them — see
/// audio-graph-7086 / review B1).
async fn open_ws_url(
    config: &AssemblyAIConfig,
    url_str: &str,
) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    let api_key = required_api_key(&config.api_key, BuiltInCredentialSetId::Assemblyai)?;
    // Build via the shared helper so the five mandatory WS upgrade headers are
    // injected (the old hand-built `http::Request` set only `Authorization` and
    // never handshook). The key stays in the header, never the URL query string.
    let auth = tungstenite::http::HeaderValue::from_str(api_key)
        .map_err(|_| websocket_diagnostic(Code::RequestRejected))?;
    let request = crate::ws_request::build_ws_upgrade_request(
        url_str,
        [(tungstenite::http::header::AUTHORIZATION, auth)],
    )
    .map_err(|_| websocket_diagnostic(Code::RequestRejected))?;

    // Bounded connect so a stalled TLS/HTTP-upgrade handshake surfaces as an
    // ordinary connect error instead of hanging the reconnect ladder forever.
    let (ws_stream, _response) = crate::ws_request::connect_async_bounded(request)
        .await
        .map_err(|error| websocket_upgrade_error(&error, true))?;

    Ok(ws_stream.split())
}

fn assemblyai_v3_websocket_url(config: &AssemblyAIConfig) -> Result<url::Url, RuntimeDiagnostic> {
    let mut url = url::Url::parse(ASSEMBLYAI_V3_WS_ENDPOINT)
        .map_err(|_| websocket_diagnostic(Code::Internal))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("speech_model", DEFAULT_MODEL);
        query.append_pair("sample_rate", "16000");
        query.append_pair("encoding", "pcm_s16le");
        query.append_pair("session_heartbeat", "true");
        if config.enable_diarization {
            query.append_pair("speaker_labels", "true");
        }
    }
    Ok(url)
}

#[cfg(test)]
type ReconnectOpenFuture =
    Pin<Box<dyn Future<Output = Result<(WsWriter, WsReader), RuntimeDiagnostic>> + Send>>;

#[cfg(test)]
type ReconnectOpener = Arc<dyn Fn(AssemblyAIConfig) -> ReconnectOpenFuture + Send + Sync>;

#[cfg(test)]
async fn open_reconnect_ws(
    config: &AssemblyAIConfig,
    opener: Option<&ReconnectOpener>,
) -> Result<(WsWriter, WsReader), RuntimeDiagnostic> {
    if let Some(opener) = opener {
        opener(config.clone()).await
    } else {
        open_ws(config).await
    }
}

/// Bundles everything `session_task` owns for a single AssemblyAI session:
/// the split WebSocket halves, the audio command receiver, live config,
/// the outbound event channel, and the three shared atomics. Collapses an
/// 8-arg function signature to one — see `speech/context.rs` for the same
/// pattern applied to the speech workers.
struct AssemblyAISessionCtx {
    writer: WsWriter,
    reader: WsReader,
    audio_rx: tokio_mpsc::UnboundedReceiver<AudioCmd>,
    config: AssemblyAIConfig,
    event_tx: crossbeam_channel::Sender<AssemblyAIEvent>,
    connected: Arc<AtomicBool>,
    stop_signal: Arc<AsrSessionStop>,
    pending_chunks: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    reconnect_opener: Option<ReconnectOpener>,
    #[cfg(test)]
    run_io_entries: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// Emit a single terminal [`AssemblyAIEvent::SessionTerminated`], guarded by a
/// one-shot atomic so a teardown that reaches this from more than one arm
/// (e.g. a user-cancel racing the session task's own drop path) never
/// double-emits (review n4 — mirrors `deepgram::emit_disconnected_once` /
/// `openai_realtime::emit_disconnected_once`). Returns `true` if this call was
/// the one that emitted. Re-armed (`store(false)`) on a successful reconnect so
/// a later teardown on the fresh session still fires exactly once.
fn emit_session_terminated_once(
    event_tx: &crossbeam_channel::Sender<AssemblyAIEvent>,
    terminated_emitted: &Arc<AtomicBool>,
) -> bool {
    if terminated_emitted.swap(true, Ordering::SeqCst) {
        return false;
    }
    let _ = event_tx.send(AssemblyAIEvent::SessionTerminated);
    true
}

/// Background task owning a single AssemblyAI WebSocket session, including
/// reconnect logic. Mirrors the Deepgram `session_task` structure — see
/// comments there for full design rationale.
async fn session_task(ctx: AssemblyAISessionCtx) {
    session_task_with_backoff(ctx, Duration::from_secs, tokio::time::Instant::now).await;
}

async fn session_task_with_backoff(
    ctx: AssemblyAISessionCtx,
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
    // successful reconnect below). See `emit_session_terminated_once`.
    let terminated_emitted = Arc::new(AtomicBool::new(false));
    let mut reconnect_attempts: u32 = 0;
    let mut last_open_error = None;
    let write_guard = AsrWsWriteGuard::new("asr.assemblyai", config.content_egress_policy);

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
            &write_guard,
            Some(|| {
                ready_at = Some(now());
                if reconnect_attempts > 0 {
                    connected.store(true, Ordering::SeqCst);
                    terminated_emitted.store(false, Ordering::SeqCst);
                    let _ = event_tx.send(AssemblyAIEvent::Reconnected);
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
                DisconnectKind::PolicyBlocked(_) | DisconnectKind::TerminalError(_)
            ) {
            DisconnectKind::TerminalError(websocket_diagnostic(Code::Timeout))
        } else {
            disconnect
        };
        match disconnect {
            DisconnectKind::UserRequested | DisconnectKind::WriterEnded => {
                log::info!("AssemblyAI session: ending ({disconnect:?})");
                emit_session_terminated_once(&event_tx, &terminated_emitted);
                break;
            }
            DisconnectKind::PolicyBlocked(message) => {
                log::warn!("AssemblyAI session: content egress blocked: {message}");
                let _ = event_tx.send(AssemblyAIEvent::Error { message });
                emit_session_terminated_once(&event_tx, &terminated_emitted);
                break;
            }
            DisconnectKind::TerminalError(message) => {
                let _ = event_tx.send(AssemblyAIEvent::Error { message });
                emit_session_terminated_once(&event_tx, &terminated_emitted);
                break;
            }
            _ => {
                if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                    emit_session_terminated_once(&event_tx, &terminated_emitted);
                    break;
                }

                log::warn!("AssemblyAI session: disconnected — {disconnect:?}");

                if let Err(message) =
                    required_api_key(&config.api_key, BuiltInCredentialSetId::Assemblyai)
                {
                    let _ = event_tx.send(AssemblyAIEvent::Error { message });
                    emit_session_terminated_once(&event_tx, &terminated_emitted);
                    break;
                }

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
                        Some(AsrStopReason::UserRequested) => {
                            emit_session_terminated_once(&event_tx, &terminated_emitted);
                            break false;
                        }
                        Some(AsrStopReason::BacklogTimeout) => {
                            let _ = event_tx.send(AssemblyAIEvent::Error {
                                message: websocket_diagnostic(Code::Timeout),
                            });
                            emit_session_terminated_once(&event_tx, &terminated_emitted);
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
                                "AssemblyAI session: reconnect budget exhausted after {attempted} attempts"
                            );
                            let message = last_open_error
                                .take()
                                .unwrap_or_else(|| websocket_diagnostic(Code::ProviderUnavailable));
                            let _ = event_tx.send(AssemblyAIEvent::Error { message });
                            emit_session_terminated_once(&event_tx, &terminated_emitted);
                            break false;
                        }
                    };

                    log::info!("AssemblyAI session: reconnecting (attempt {attempt})");
                    let _ = event_tx.send(AssemblyAIEvent::Reconnecting {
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
                            last_open_error = None;
                            log::info!(
                                "AssemblyAI session: socket opened on attempt {attempt}; awaiting Begin"
                            );
                            break true;
                        }
                        Err(diag) => {
                            log::warn!("AssemblyAI session: {diag}");
                            if is_terminal_reconnect_error(&diag) {
                                let _ = event_tx.send(AssemblyAIEvent::Error { message: diag });
                                emit_session_terminated_once(&event_tx, &terminated_emitted);
                                break false;
                            }
                            last_open_error = Some(diag.clone());
                            let _ = event_tx.send(AssemblyAIEvent::Advisory { message: diag });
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
    log::info!("AssemblyAI: session task exited");
}

/// Pumps audio out and transcripts back for a single WebSocket instance.
///
/// Returns the classified [`DisconnectKind`] when the socket breaks or the
/// caller asks to stop. The session task turns that into either a reconnect
/// or a clean exit.
#[allow(clippy::too_many_arguments)]
async fn run_io(
    writer: &mut WsWriter,
    reader: &mut WsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<AssemblyAIEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &AsrWsWriteGuard<'_>,
    on_begin: Option<impl FnOnce()>,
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
        on_begin,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_io_with_keepalive_interval(
    writer: &mut WsWriter,
    reader: &mut WsReader,
    audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>,
    event_tx: &crossbeam_channel::Sender<AssemblyAIEvent>,
    stop_signal: &AsrSessionStop,
    pending_chunks: &Arc<std::sync::atomic::AtomicUsize>,
    write_guard: &AsrWsWriteGuard<'_>,
    keepalive_interval: Duration,
    mut on_begin: Option<impl FnOnce()>,
) -> DisconnectKind {
    let mut keep_alive = tokio::time::interval(keepalive_interval);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let write_guard = write_guard.interruptible(stop_signal);
    let mut peer = super::transport::PeerLiveness::new();
    let mut last_outbound = tokio::time::Instant::now();

    loop {
        tokio::select! {
            // Idle keepalive: a WS Ping control frame during quiet periods keeps
            // the AssemblyAI session socket warm when the audio cadence stalls
            // (M2 / audio-graph-63be). Guarded by `last_outbound` so it never
            // fires while audio is actively flowing.
            _ = keep_alive.tick() => {
                if last_outbound.elapsed() >= keepalive_interval {
                    if let Err(e) = write_guard
                        .send_ping(writer, Vec::new())
                        .await
                    {
                        let message = websocket_write_error(&e);
                        log::error!("AssemblyAI: failed to send keepalive: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                    last_outbound = tokio::time::Instant::now();
                }
            }

            cmd = audio_rx.recv() => {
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
                            log::error!("AssemblyAI: failed to send audio: {message}");
                            return if policy_blocked {
                                DisconnectKind::PolicyBlocked(message)
                            } else {
                                DisconnectKind::NetworkError(message)
                            };
                        }
                        last_outbound = tokio::time::Instant::now();
                    }
                    Some(AudioCmd::Stop) => {
                        // Graceful user-initiated close.
                        let terminate_msg = json!({ "type": "Terminate" });
                        if write_guard
                            .send_text(writer, AsrTransportPayloadKind::Terminal, terminate_msg.to_string())
                            .await.is_err() {
                            return DisconnectKind::UserRequested;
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

            incoming = peer.read_or_probe(reader.next(), true) => {
                let Some(result) = incoming else {
                    if let Err(message) = peer.probe(write_guard.send_ping(writer, Vec::new())).await {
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
                        if let Some(message) = handle_server_message_with_begin(&text, event_tx, &mut on_begin, stop_signal) {
                            return DisconnectKind::TerminalError(message);
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        if stop_signal.reason() == Some(AsrStopReason::UserRequested) {
                            return DisconnectKind::UserRequested;
                        }
                        let diagnostic = websocket_close(frame.as_ref());
                        log::info!("AssemblyAI: server closed connection {diagnostic}");
                        return DisconnectKind::ServerClose(diagnostic);
                    }
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {
                        // Protocol-level frames; nothing to do.
                    }
                    Ok(Message::Binary(_)) => {
                        log::warn!("AssemblyAI: unexpected binary message");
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
                        log::error!("AssemblyAI: WebSocket read error: {message}");
                        return DisconnectKind::NetworkError(message);
                    }
                }
            }
        }
    }
}

/// Parse a single server JSON message and emit appropriate events.
#[cfg(test)]
pub(super) fn handle_server_message(text: &str, tx: &crossbeam_channel::Sender<AssemblyAIEvent>) {
    let _ =
        handle_server_message_with_begin(text, tx, &mut None::<fn()>, &AsrSessionStop::default());
}

/// A Termination frame during backlog timeout returns the diagnostic so the
/// session task can emit it before the termination event.
fn handle_server_message_with_begin(
    text: &str,
    tx: &crossbeam_channel::Sender<AssemblyAIEvent>,
    on_begin: &mut Option<impl FnOnce()>,
    stop_signal: &AsrSessionStop,
) -> Option<RuntimeDiagnostic> {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            emit_invalid_response(tx);
            return None;
        }
    };

    let message_type = parsed.get("type").and_then(Value::as_str);
    // The receive loop already recorded this liveness signal. Its timing
    // and audio counters do not belong in events, logs or setup acceptance.
    if message_type == Some("Heartbeat") {
        return None;
    }
    if let Some(message_type) = AssemblyAiServerMessageType::from_wire(message_type) {
        if message_type == AssemblyAiServerMessageType::Termination
            && stop_signal.reason() == Some(AsrStopReason::BacklogTimeout)
        {
            return Some(websocket_diagnostic(Code::Timeout));
        }
        // The receiver parses this frame again with source context. Forward
        // only that parser's fields, dropping unrecognized wire metadata.
        let payload =
            serde_json::from_value::<AssemblyAiV3Response>(parsed).and_then(|mut response| {
                if message_type != AssemblyAiServerMessageType::Begin {
                    response.id = None;
                }
                serde_json::to_string(&response)
            });
        let Ok(payload) = payload else {
            emit_invalid_response(tx);
            return None;
        };
        // https://www.assemblyai.com/docs/streaming/message-sequence
        if message_type == AssemblyAiServerMessageType::Begin
            && let Some(begin) = on_begin.take()
        {
            begin();
        }
        let _ = tx.send(AssemblyAIEvent::ServerMessage {
            frame: AssemblyAiServerMessageFrame::new(payload, message_type),
            received_at_ms: current_unix_millis(),
        });
    } else if message_type == Some("Error") {
        let message = assemblyai_error_diagnostic(parsed.get("error_code").and_then(Value::as_u64));
        log::error!("AssemblyAI: server error: {message}");
        let _ = tx.send(AssemblyAIEvent::Advisory { message });
    } else {
        log::debug!("AssemblyAI: unsupported server message");
    }
    None
}

fn emit_invalid_response(tx: &crossbeam_channel::Sender<AssemblyAIEvent>) {
    let message = websocket_diagnostic(Code::InvalidResponse);
    log::warn!("AssemblyAI: {message}");
    let _ = tx.send(AssemblyAIEvent::Advisory { message });
}

fn assemblyai_error_diagnostic(code: Option<u64>) -> RuntimeDiagnostic {
    // https://www.assemblyai.com/docs/streaming/common-session-errors-and-closures
    // 1008 shares a code across auth, rate, and billing failures. It cannot
    // establish credential rejection or expiration without provider prose.
    websocket_diagnostic(match code {
        Some(1008 | 3007) => Code::RequestRejected,
        Some(1011) => Code::ProviderUnavailable,
        // Both invalid messages and the configured inactivity timeout use
        // 3006. Without parsing prose we can only retry within the budget.
        Some(3006) => Code::ProtocolError,
        Some(3008) => Code::Timeout,
        _ => Code::Internal,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Convert f32 PCM samples (range -1.0 ... +1.0) to little-endian i16 bytes.
fn f32_to_i16_le_bytes(samples: &[f32]) -> Vec<u8> {
    crate::audio::pcm::f32_mono_to_pcm_s16le_bytes(samples)
}

fn current_unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn backlog_timeout_survives_termination_and_peer_close() {
        for frame in [
            ws_fixture::ServerStep::send_text(r#"{"type":"Termination"}"#),
            ws_fixture::ServerStep::send_close(),
        ] {
            let (url, peer) = ws_fixture::spawn_scripted_server(vec![frame]).await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let mut client = AssemblyAIClient::new(test_config());
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();
            client.audio_tx = Some(audio_tx);
            client
                .pending_chunks
                .store(RECONNECT_AUDIO_BUFFER_MAX_CHUNKS, Ordering::SeqCst);
            assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
            // A later user request cannot replace an earlier backlog timeout.
            client.stop_signal.request(AsrStopReason::UserRequested);
            assert_eq!(client.send_audio(&[0.1]).unwrap_err(), "runtime/timeout");
            let (event_tx, event_rx) = crossbeam_channel::unbounded();
            tokio::time::timeout(
                Duration::from_secs(3),
                session_task(AssemblyAISessionCtx {
                    writer,
                    reader,
                    config: test_config(),
                    audio_rx,
                    event_tx,
                    connected: Arc::new(AtomicBool::new(false)),
                    stop_signal: Arc::clone(&client.stop_signal),
                    pending_chunks: Arc::clone(&client.pending_chunks),
                    reconnect_opener: Some(Arc::new(|_| {
                        panic!("backlog timeout must not reconnect")
                    })),
                    run_io_entries: None,
                }),
            )
            .await
            .expect("backlog timeout must end the session");
            peer.await.unwrap();
            let events: Vec<_> = event_rx.try_iter().collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [AssemblyAIEvent::Error { message }, AssemblyAIEvent::SessionTerminated]
                        if *message == websocket_diagnostic(Code::Timeout)
                ),
                "unexpected events: {events:?}"
            );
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
        let steps = if confirmed {
            vec![ws_fixture::ServerStep::send_text(
                r#"{"type":"Begin","id":"loopback session","expires_at":1800000000}"#,
            )]
        } else {
            vec![ws_fixture::ServerStep::send_text(
                r#"{"type":"Error","error_code":3006,"error":"quiet meadow"}"#,
            )]
        };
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
                AssemblyAISessionCtx {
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
                .filter(|event| matches!(event, AssemblyAIEvent::Reconnected))
                .count(),
            if confirmed { budget } else { 0 },
        );
        let ladder_events: Vec<_> = events
            .iter()
            .filter(|event| {
                if let AssemblyAIEvent::Advisory { message } = event {
                    assert!(!confirmed);
                    assert_eq!(*message, websocket_diagnostic(Code::ProtocolError));
                    return false;
                }
                !matches!(
                    event,
                    AssemblyAIEvent::Reconnected | AssemblyAIEvent::ServerMessage { .. }
                )
            })
            .collect();
        let (retry_events, terminal) = ladder_events.split_at(budget);
        assert!(
            retry_events
                .iter()
                .enumerate()
                .all(|(index, event)| matches!(
                    event,
                    AssemblyAIEvent::Reconnecting { attempt, .. } if *attempt == index as u32 + 1
                )),
            "each unconfirmed upgrade must advance the ladder: {events:?}"
        );
        assert!(
            matches!(
                terminal,
                [AssemblyAIEvent::Error { message }, AssemblyAIEvent::SessionTerminated] if *message == websocket_diagnostic(Code::ProviderUnavailable)
            ),
            "expected exhaustion after the final attempt: {events:?}"
        );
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
                ws_fixture::ServerStep::send_text(
                    r#"{"type":"Begin","id":"sample session","expires_at":1800000000}"#,
                ),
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
                AssemblyAISessionCtx {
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
            |event| matches!(event, AssemblyAIEvent::Reconnected),
            |event| match event {
                AssemblyAIEvent::Reconnecting { attempt, .. } => Some(*attempt),
                _ => None,
            },
            |event| match event {
                AssemblyAIEvent::Error { message } | AssemblyAIEvent::Advisory { message } => {
                    Some(message)
                }
                _ => None,
            },
        );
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
            let task = tokio::spawn(session_task_with_backoff(
                AssemblyAISessionCtx {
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
                matches!(
                    events.as_slice(),
                    [
                        ..,
                        AssemblyAIEvent::Error { .. },
                        AssemblyAIEvent::SessionTerminated
                    ]
                ),
                "unexpected events: {events:?}"
            );
            if statuses == [401] {
                assert!(matches!(
                    events.as_slice(),
                    [
                        AssemblyAIEvent::Reconnecting { attempt: 1, .. },
                        AssemblyAIEvent::Error { .. },
                        AssemblyAIEvent::SessionTerminated,
                    ]
                ));
            }
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| match event {
                        AssemblyAIEvent::Reconnecting { attempt, .. } => Some(*attempt),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                (1..=statuses.len() as u32).collect::<Vec<_>>(),
            );
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    AssemblyAIEvent::Error { message } | AssemblyAIEvent::Advisory { message } => {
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
                            BuiltInCredentialSetId::Assemblyai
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
            (
                1008,
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                None,
            ),
            (1011, Code::ProviderUnavailable, true, Action::Retry, None),
            (4999, Code::Internal, false, Action::None, None),
        ] {
            let diagnostic = assemblyai_error_diagnostic(Some(wire_code));
            assert_outcome(&diagnostic, (code, retryable, action, status_class));
        }
    }
    use crate::asr::ws_fixture;

    #[tokio::test]
    #[ignore = "runs in the isolated ASR log-capture subprocess"]
    async fn loopback_io_diagnostic_log_canary() {
        use crate::asr::diagnostic_tests::{
            REQUEST_ID, SECRET, UNKNOWN, assert_loopback_io, collect_io_errors, wire_prose,
        };
        let error =
            serde_json::json!({"type": "Error", "error_code": UNKNOWN, "error": wire_prose(),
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
                    "asr.assemblyai",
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
                )
                .await;
                let diagnostic = match disconnect {
                    DisconnectKind::ServerClose(diagnostic)
                    | DisconnectKind::ProtocolError(diagnostic)
                    | DisconnectKind::NetworkError(diagnostic) => diagnostic,
                    _ => panic!("expected a peer close or IO failure"),
                };
                let events = collect_io_errors(event_rx, |event| {
                    let AssemblyAIEvent::Advisory { message } = event else {
                        panic!("expected only provider error events");
                    };
                    message
                });
                (diagnostic, events)
            },
        )
        .await;
    }

    fn turn_at(order: u64, text: &str, end_of_turn: bool, start_ms: Option<u64>) -> String {
        let word = match start_ms {
            Some(start) => {
                json!({"text": text, "start": start, "end": start + 500, "confidence": 0.9})
            }
            None => json!({"text": text, "confidence": 0.9}),
        };
        json!({
            "type": "Turn",
            "turn_order": order,
            "transcript": text,
            "end_of_turn": end_of_turn,
            "words": [word],
        })
        .to_string()
    }

    fn turn_revision(
        parser: &mut AssemblyAiV3Parser,
        frame: String,
    ) -> crate::events::AsrSpanRevisionPayload {
        let mut parsed = parser.parse_message(&frame, 1).unwrap();
        assert_eq!(parsed.revisions.len(), 1);
        parsed.revisions.remove(0).payload
    }

    /// `mic` from the start of the stream, the mix from `switch_ms` on.
    fn mic_then_mixed(switch_ms: Option<u64>) -> StreamSourceTimeline {
        let mut sources = StreamSourceTimeline::default();
        sources.record(&Arc::from("mic"), 0);
        if let Some(switch_ms) = switch_ms {
            sources.record(&Arc::from("mixed"), switch_ms);
        }
        sources
    }

    /// The single-session guard sends one capture source as itself until a
    /// second one appears, then the mix of both (#702).
    #[test]
    fn turns_after_a_switch_to_mixed_audio_are_attributed_to_the_mix() {
        fn speaker_revision(order: u64) -> String {
            json!({
                "type": "SpeakerRevision",
                "revisions": [{"turn_order": order, "speaker_label": "B", "words": []}],
            })
            .to_string()
        }

        let mut parser = AssemblyAiV3Parser::new("mic");
        // Before any turn the source is whatever the stream carries now.
        parser.set_source_timeline(&mic_then_mixed(None));
        let finished = turn_revision(&mut parser, turn_at(0, "hello", true, Some(0)));
        let open = turn_revision(&mut parser, turn_at(1, "how are", false, Some(4_000)));
        assert_eq!(finished.source_id, "mic");
        assert_eq!(open.source_id, "mic");

        // A second source appears 6 s in: the guard now sends the mix.
        parser.set_source_timeline(&mic_then_mixed(Some(6_000)));

        // The turn in progress keeps its source and its span. This revision
        // carries no word offsets: a turn first seen now without them would
        // be the mix's, so the source is the one stored, not one worked out
        // again.
        let continued = turn_revision(&mut parser, turn_at(1, "how are you", true, None));
        assert_eq!(continued.source_id, "mic");
        assert_eq!(continued.span_id, open.span_id);
        assert_eq!(continued.revision_number, 2);
        assert_eq!(
            continued.supersedes.as_deref(),
            Some(format!("{}@rev1", open.span_id).as_str())
        );

        // A turn of the audio sent after the switch is the mix's.
        let mixed = turn_revision(&mut parser, turn_at(2, "fine thanks", true, Some(6_200)));
        assert_eq!(mixed.source_id, "mixed");
        assert_eq!(mixed.revision_number, 1);
        assert_ne!(mixed.span_id, assemblyai_v3_span_id("mic", "turn-2"));
        assert_eq!(mixed.span_id, assemblyai_v3_span_id("mixed", "turn-2"));

        // Speaker revisions land on each turn's own span.
        let spans = |parser: &mut AssemblyAiV3Parser, order| {
            parser
                .parse_message(&speaker_revision(order), 2)
                .unwrap()
                .speaker_revisions
                .remove(0)
                .span_id
        };
        assert_eq!(spans(&mut parser, 0), finished.span_id);
        assert_eq!(spans(&mut parser, 1), open.span_id);
        assert_eq!(spans(&mut parser, 2), mixed.span_id);
    }

    /// CodeRabbit speech/mod.rs:9221. A mic-only turn is already on its way
    /// when the sender switches to the mix; the receiver parses it after the
    /// switch is recorded, before any mixed audio has even been sent.
    #[test]
    fn a_turn_of_audio_sent_before_the_switch_is_not_attributed_to_the_mix() {
        let mut parser = AssemblyAiV3Parser::new("mic");
        parser.set_source_timeline(&mic_then_mixed(None));
        parser
            .parse_message(r#"{"type":"Begin","id":"session"}"#, 1)
            .unwrap();
        // 30 s of mic audio were sent; the next chunk sent is the mix.
        parser.set_source_timeline(&mic_then_mixed(Some(30_000)));

        // A turn spoken at 28 s, first reported now.
        let late = turn_revision(
            &mut parser,
            turn_at(0, "one more thing", false, Some(28_000)),
        );
        assert_eq!(late.source_id, "mic", "its audio was the mic's alone");
        assert_eq!(late.span_id, assemblyai_v3_span_id("mic", "turn-0"));

        // Its later revisions stay on that source, whatever the stream sends.
        // This one has no word offsets, which would place a new turn in the
        // mix: the turn's stored source is what counts.
        let revised = turn_revision(&mut parser, turn_at(0, "one more thing to add", true, None));
        assert_eq!(revised.source_id, "mic");
        assert_eq!(revised.span_id, late.span_id);
        assert_eq!(revised.revision_number, 2);

        // The first turn of mixed audio is the mix's.
        let mixed = turn_revision(&mut parser, turn_at(1, "hello both", true, Some(30_000)));
        assert_eq!(mixed.source_id, "mixed");

        // A turn that says nothing of where it starts cannot be placed: it
        // takes what the stream carries now.
        let unplaced = turn_revision(&mut parser, turn_at(2, "no offsets", true, None));
        assert_eq!(unplaced.source_id, "mixed");
    }

    #[test]
    fn turns_of_a_reconnected_session_are_not_placed_by_the_old_offsets() {
        let mut parser = AssemblyAiV3Parser::new("mic");
        parser.set_source_timeline(&mic_then_mixed(Some(30_000)));
        let begin = r#"{"type":"Begin","id":"session"}"#;
        parser.parse_message(begin, 1).unwrap();
        // The socket reconnects: the new session's offsets start over, so
        // 2 s is not 2 s of the stream the timeline describes.
        parser.parse_message(begin, 2).unwrap();
        let turn = turn_revision(
            &mut parser,
            turn_at(0, "after reconnect", true, Some(2_000)),
        );
        assert_eq!(turn.source_id, "mixed");
    }

    /// CodeRabbit assemblyai.rs:466. The stream switches from the mic to the
    /// mix and the socket then reconnects. The new provider session numbers
    /// its turns from 0 again; its turn 0 is a new turn of mixed audio, not a
    /// revision of the mic turn 0 of the session before.
    #[test]
    fn a_reconnected_session_does_not_reuse_the_turns_of_the_one_before() {
        fn speaker_revision(
            parser: &mut AssemblyAiV3Parser,
            order: u64,
        ) -> AssemblyAiV3SpeakerRevision {
            let frame = json!({
                "type": "SpeakerRevision",
                "revisions": [{"turn_order": order, "speaker_label": "B", "words": []}],
            })
            .to_string();
            let mut parsed = parser.parse_message(&frame, 3).unwrap();
            parsed.speaker_revisions.remove(0)
        }
        fn speaker_span(parser: &mut AssemblyAiV3Parser, order: u64) -> String {
            speaker_revision(parser, order).span_id
        }

        let begin = r#"{"type":"Begin","id":"session"}"#;
        let mut parser = AssemblyAiV3Parser::new("mic");
        parser.set_source_timeline(&mic_then_mixed(None));
        parser.parse_message(begin, 1).unwrap();
        let before = turn_revision(&mut parser, turn_at(0, "hello", true, Some(0)));
        assert_eq!(before.source_id, "mic");
        assert_eq!(before.span_id, assemblyai_v3_span_id("mic", "turn-0"));
        assert_eq!(speaker_span(&mut parser, 0), before.span_id);

        // A second source appears, then the socket reconnects.
        parser.set_source_timeline(&mic_then_mixed(Some(6_000)));
        parser.parse_message(begin, 2).unwrap();

        let after = turn_revision(&mut parser, turn_at(0, "hello again", false, Some(0)));
        assert_eq!(after.source_id, "mixed", "not the source of the old turn 0");
        assert_eq!(after.revision_number, 1, "a new turn, not a revision");
        assert_eq!(after.supersedes, None);
        assert_eq!(
            after.span_id,
            assemblyai_v3_span_id("mixed", "session-1:turn-0")
        );
        assert_ne!(after.span_id, before.span_id);
        // Nor does it share the old turn's name with a mic span of its own.
        assert_ne!(after.span_id, assemblyai_v3_span_id("mixed", "turn-0"));
        assert_ne!(after.provider_item_id, before.provider_item_id);
        assert_ne!(after.turn_id, before.turn_id);

        // The new turn is revised on its own span, and its final transcript
        // row is not the old turn's.
        let finished = turn_revision(&mut parser, turn_at(0, "hello again all", true, None));
        assert_eq!(finished.span_id, after.span_id);
        assert_eq!(finished.revision_number, 2);
        assert_eq!(
            finished.supersedes.as_deref(),
            Some(format!("{}@rev1", after.span_id).as_str())
        );
        assert_ne!(finished.transcript_segment_id, before.transcript_segment_id);
        // Its speaker correction names that span, and carries the turn's
        // source as it is: the span id's `session-1:` is not part of it.
        let correction = speaker_revision(&mut parser, 0);
        assert_eq!(correction.span_id, after.span_id);
        assert_eq!(correction.source_id, "mixed");
        assert_eq!(correction.provider_item_id, "session-1:turn-0");

        // A second reconnect is told apart from the first.
        parser.parse_message(begin, 4).unwrap();
        let again = turn_revision(&mut parser, turn_at(0, "and again", true, None));
        assert_eq!(
            again.span_id,
            assemblyai_v3_span_id("mixed", "session-2:turn-0")
        );
        assert_eq!(again.revision_number, 1);
    }

    #[test]
    fn a_stream_source_timeline_records_changes_only() {
        let mic: Arc<str> = Arc::from("mic");
        let mixed: Arc<str> = Arc::from("mixed");
        let mut sources = StreamSourceTimeline::default();
        assert_eq!(sources.latest(), None);
        assert_eq!(sources.source_at(5), None);

        sources.record(&mic, 0);
        sources.record(&mic, 640);
        sources.record(&mixed, 30_000);
        sources.record(&mixed, 30_032);
        assert_eq!(sources.starts.len(), 2);
        assert_eq!(sources.latest(), Some(&mixed));
        assert_eq!(sources.source_at(0), Some(&mic));
        assert_eq!(sources.source_at(29_999), Some(&mic));
        assert_eq!(sources.source_at(30_000), Some(&mixed));
        assert_eq!(sources.source_at(90_000), Some(&mixed));
    }

    #[test]
    fn smoke_parser_ignores_heartbeat_before_termination() {
        let mut parser = AssemblyAiV3Parser::new("mixed");
        let pulse = parser
            .parse_message(r#"{"type":"Heartbeat","total_duration_ms":5}"#, 1)
            .unwrap();
        assert!(
            pulse.session_id.is_none()
                && pulse.revisions.is_empty()
                && pulse.speaker_revisions.is_empty()
                && !pulse.terminated
                && pulse.error.is_none()
        );
        assert_eq!(parser.response_sequence, 0);
        assert!(
            parser
                .parse_message(r#"{"type":"Termination"}"#, 2)
                .unwrap()
                .terminated
        );
    }

    #[test]
    fn emit_session_terminated_once_dedupes_and_re_arms() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let guard = Arc::new(AtomicBool::new(false));

        // First call emits; subsequent calls on the same (un-re-armed) guard do
        // not — so a teardown reaching this from multiple arms emits once.
        assert!(emit_session_terminated_once(&tx, &guard));
        assert!(!emit_session_terminated_once(&tx, &guard));
        assert!(!emit_session_terminated_once(&tx, &guard));
        assert!(matches!(
            rx.try_recv(),
            Ok(AssemblyAIEvent::SessionTerminated)
        ));
        assert!(
            rx.try_recv().is_err(),
            "only one SessionTerminated must be sent"
        );

        // Re-arming (as the reconnect path does) lets the next session emit once.
        guard.store(false, Ordering::SeqCst);
        assert!(emit_session_terminated_once(&tx, &guard));
        assert!(matches!(
            rx.try_recv(),
            Ok(AssemblyAIEvent::SessionTerminated)
        ));
        assert!(rx.try_recv().is_err());
    }

    fn test_config() -> AssemblyAIConfig {
        AssemblyAIConfig {
            api_key: "assemblyai-test-key".into(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        }
    }

    fn with_blocked_content_egress(mut config: AssemblyAIConfig) -> AssemblyAIConfig {
        config.api_key = "aai-private-api-key".into();
        config.content_egress_policy = crate::asr::ProviderContentEgressPolicy::block("local_only");
        config
    }

    #[derive(Debug)]
    struct CapturedClientFrames {
        binary_frames: Vec<Vec<u8>>,
        text_frames: Vec<Value>,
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
        rx: &crossbeam_channel::Receiver<AssemblyAIEvent>,
        timeout: Duration,
    ) -> AssemblyAIEvent {
        tokio::time::timeout(timeout, async {
            loop {
                if let Ok(event) = rx.try_recv() {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for AssemblyAI event")
    }

    #[test]
    fn assemblyai_config_debug_redacts_api_key() {
        let config = AssemblyAIConfig {
            api_key: "aai-debug-secret".into(),
            enable_diarization: true,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        };

        let debug = format!("{config:?}");

        assert!(!debug.contains("aai-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("enable_diarization"));
    }

    #[test]
    fn heartbeat_does_not_confirm_a_session_or_forward_provider_counters() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let result = handle_server_message_with_begin(
            r#"{"type":"Heartbeat","total_audio_received_ms":100,"total_duration_ms":200}"#,
            &tx,
            &mut Some(|| panic!("Heartbeat cannot replace Begin")),
            &AsrSessionStop::default(),
        );
        assert!(result.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn v3_websocket_url_uses_universal_35_binary_params() {
        let mut config = test_config();
        config.enable_diarization = true;

        let url = assemblyai_v3_websocket_url(&config).expect("v3 websocket url");
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();

        assert_eq!(
            url.as_str().split('?').next(),
            Some(ASSEMBLYAI_V3_WS_ENDPOINT)
        );
        assert_eq!(
            query.get("speech_model").map(String::as_str),
            Some(DEFAULT_MODEL)
        );
        assert_eq!(
            query.get("session_heartbeat").map(String::as_str),
            Some("true")
        );
        assert_eq!(query.get("sample_rate").map(String::as_str), Some("16000"));
        assert_eq!(query.get("encoding").map(String::as_str), Some("pcm_s16le"));
        assert_eq!(
            query.get("speaker_labels").map(String::as_str),
            Some("true")
        );
        assert!(!url.as_str().contains(&config.api_key));
    }

    #[test]
    fn v3_server_error_message_redacts_provider_credentials() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let api_key = "aai-v3-server-secret";
        let raw_transcript = "patient said private diagnosis";
        handle_server_message(
            &format!(
                r#"{{"type":"Error","error":"bad key {api_key} token bearer-aai-secret","transcript":"{raw_transcript}","api_key":"{api_key}"}}"#
            ),
            &tx,
        );

        match rx.recv().expect("error event") {
            AssemblyAIEvent::Advisory { message } => {
                for leaked in [
                    api_key,
                    "bearer-aai-secret",
                    "bad key",
                    "token",
                    raw_transcript,
                    "transcript",
                    "api_key",
                ] {
                    assert!(
                        !format!("{message:?} {message}").contains(leaked),
                        "AssemblyAI v3 server error diagnostic leaked {leaked}: {message}"
                    );
                }
                assert_eq!(message, websocket_diagnostic(Code::Internal));
            }
            other => panic!("expected error event, got {other:?}"),
        }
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
    fn f32_to_i16_clamps() {
        let samples = [2.0f32, -3.0];
        let bytes = f32_to_i16_le_bytes(&samples);
        assert_eq!(&bytes[0..2], &i16::MAX.to_le_bytes());
        assert_eq!(&bytes[2..4], &i16::MIN.to_le_bytes());
    }

    #[test]
    fn client_new_is_disconnected() {
        let client = AssemblyAIClient::new(AssemblyAIConfig {
            api_key: "key".into(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        });
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn connect_fails_without_api_key() {
        let mut client = AssemblyAIClient::new(AssemblyAIConfig {
            api_key: String::new(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        });
        let result = client.connect(&tokio::runtime::Handle::current()).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            AppError::RuntimeDiagnostic(RuntimeDiagnostic::Credential(error))
                if error.code == super::super::CredentialErrorCode::Missing
                    && !error.retryable
                    && error.recovery_action == super::super::CredentialSafeRecoveryAction::ReenterCredential
                    && error.set_id == Some(super::super::CredentialSetId::BuiltIn(BuiltInCredentialSetId::Assemblyai))
        ));
    }

    #[test]
    fn send_audio_fails_when_disconnected() {
        let client = AssemblyAIClient::new(AssemblyAIConfig {
            api_key: "key".into(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        });
        let result = client.send_audio(&[0.5, -0.3]);
        assert!(result.is_err());
    }

    /// Every binary frame a client queued, up to its stop.
    fn queued_audio_frames(audio_rx: &mut tokio_mpsc::UnboundedReceiver<AudioCmd>) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while let Ok(AudioCmd::Chunk(frame)) = audio_rx.try_recv() {
            frames.push(frame);
        }
        frames
    }

    /// CodeRabbit mixer.rs:629. The mixer ends a chunk at a source
    /// discontinuity, so 112 samples (7 ms) can arrive as a chunk of their
    /// own. One binary frame per chunk sent AssemblyAI a 7 ms frame, which
    /// closes the session with error 3007.
    #[test]
    fn every_binary_audio_frame_holds_between_20_and_1000_ms() {
        const MIN_BYTES: usize = 640;
        const MAX_BYTES: usize = 32_000;
        assert_eq!(MIN_AUDIO_FRAME_SAMPLES * PCM16_SAMPLE_BYTES, MIN_BYTES);
        assert_eq!(MAX_AUDIO_FRAME_SAMPLES * PCM16_SAMPLE_BYTES, MAX_BYTES);

        let mut client = AssemblyAIClient::new(test_config());
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        client.audio_tx = Some(audio_tx);

        // 7 ms cut off at a discontinuity, a normal 32 ms chunk, more than a
        // second in one piece, and a short tail before the stop.
        let chunks: [Vec<f32>; 4] = [
            vec![0.25; 112],
            vec![0.5; 512],
            vec![-0.25; 16_100],
            vec![-0.5; 100],
        ];
        client.send_audio(&chunks[0]).unwrap();
        assert!(
            audio_rx.try_recv().is_err(),
            "7 ms is held, not sent as a frame of its own"
        );
        assert_eq!(client.pending_chunks.load(Ordering::Relaxed), 0);
        for chunk in &chunks[1..] {
            client.send_audio(chunk).unwrap();
        }
        let sent_before_stop = queued_audio_frames(&mut audio_rx);
        assert_eq!(
            sent_before_stop
                .iter()
                .map(|frame| frame.len() / PCM16_SAMPLE_BYTES)
                .collect::<Vec<_>>(),
            vec![112 + 512, 16_000],
            "the 7 ms leave at the head of the next frame; 200 samples are held"
        );
        assert_eq!(client.pending_chunks.load(Ordering::Relaxed), 2);

        client.request_stop();
        let mut frames = sent_before_stop;
        frames.extend(queued_audio_frames(&mut audio_rx));
        assert_eq!(frames.len(), 3, "the tail leaves with the stop");
        for frame in &frames {
            assert!(
                (MIN_BYTES..=MAX_BYTES).contains(&frame.len()),
                "a frame of {} bytes",
                frame.len()
            );
            assert_eq!(frame.len() % PCM16_SAMPLE_BYTES, 0, "whole samples only");
        }

        // Every sample is sent once, in order, at the offset it was handed
        // in at; the only audio added is silence after the last of them.
        let handed_in: Vec<u8> = chunks
            .iter()
            .flat_map(|chunk| f32_to_i16_le_bytes(chunk))
            .collect();
        let sent = frames.concat();
        assert_eq!(&sent[..handed_in.len()], handed_in.as_slice());
        let padding = &sent[handed_in.len()..];
        assert_eq!(
            padding.len(),
            (MIN_AUDIO_FRAME_SAMPLES - 200) * PCM16_SAMPLE_BYTES,
            "the 200-sample tail is padded to one minimum frame"
        );
        assert!(padding.iter().all(|byte| *byte == 0), "with silence");
    }

    #[test]
    fn a_stop_with_no_audio_held_back_sends_no_padding_frame() {
        let mut client = AssemblyAIClient::new(test_config());
        let (audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        client.audio_tx = Some(audio_tx);

        // Never sent audio, then a stream that ended on a frame boundary.
        client.queue_stop();
        assert!(matches!(audio_rx.try_recv(), Ok(AudioCmd::Stop)));
        client.send_audio(&[0.5; 512]).unwrap();
        client.queue_stop();
        assert_eq!(queued_audio_frames(&mut audio_rx).len(), 1);
        assert!(
            audio_rx.try_recv().is_err(),
            "the stop, and nothing after it"
        );
    }

    #[test]
    fn blocked_policy_rejects_non_empty_audio_before_channel_initialization() {
        let client = AssemblyAIClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        assert_eq!(error, "runtime/policy_blocked");
    }

    #[test]
    fn blocked_policy_allows_empty_audio_without_channel_initialization() {
        let client = AssemblyAIClient::new(with_blocked_content_egress(test_config()));

        assert!(client.send_audio(&[]).is_ok());
    }

    #[test]
    fn blocked_policy_error_redacts_secret_audio_and_transcript_like_values() {
        let client = AssemblyAIClient::new(with_blocked_content_egress(test_config()));

        let error = client.send_audio(&[0.5, -0.3]).unwrap_err();

        for forbidden in [
            "aai-private-api-key",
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
    fn v3_error_message_missing_type_is_dropped_without_event() {
        // The v3 endpoint keys every message on `type`. A frame with neither a
        // `type` nor the legacy v2 `message_type` field is not a v3 message and
        // must be dropped (logged), never surfaced as a transcript/error event.
        let (tx, rx) = crossbeam_channel::bounded(16);

        let msg = r#"{ "error": "some untyped payload", "detail": "no type field" }"#;
        handle_server_message(msg, &tx);

        assert!(
            rx.try_recv().is_err(),
            "an untyped (non-v3) frame must not emit any event"
        );
    }

    #[test]
    fn event_serialization_roundtrip() {
        let events = vec![
            AssemblyAIEvent::ServerMessage {
                frame: AssemblyAiServerMessageFrame::new(
                    r#"{"type":"Begin","id":"session"}"#,
                    AssemblyAiServerMessageType::Begin,
                ),
                received_at_ms: 1700000000000,
            },
            AssemblyAIEvent::SessionTerminated,
            AssemblyAIEvent::Error {
                message: websocket_diagnostic(Code::Internal),
            },
            AssemblyAIEvent::Reconnecting {
                attempt: 3,
                backoff_secs: 5,
                reason: AsrReconnectReason::ConnectionLost,
            },
            AssemblyAIEvent::Reconnected,
        ];

        for event in &events {
            let json = serde_json::to_string(event).unwrap();
            let _parsed: Value = serde_json::from_str(&json).unwrap();
        }
    }

    #[test]
    fn server_message_serialization_and_debug_redact_raw_provider_frame() {
        let raw = r#"{"type":"Turn","transcript":"patient said private diagnosis","words":[{"text":"patient"}]}"#;
        let event = AssemblyAIEvent::ServerMessage {
            frame: AssemblyAiServerMessageFrame::new(raw, AssemblyAiServerMessageType::Turn),
            received_at_ms: 1700000000000,
        };

        let serialized = serde_json::to_string(&event).unwrap();
        let debug = format!("{event:?}");

        for surface in [serialized.as_str(), debug.as_str()] {
            assert!(!surface.contains("patient said private diagnosis"));
            assert!(!surface.contains("\"words\""));
            assert!(surface.contains("Turn"));
        }
    }

    /// Regression guard for the v2-branch removal: after dropping the dead
    /// `message_type`-keyed handling, the live v3 `type`-keyed messages must
    /// still surface as raw `ServerMessage` frames for the source-aware parser.
    #[test]
    fn v3_type_keyed_messages_surface_as_server_message_frames() {
        let (tx, rx) = crossbeam_channel::bounded(16);

        handle_server_message(
            r#"{"type":"Turn","turn_order":0,"end_of_turn":true,"transcript":"hello world"}"#,
            &tx,
        );
        handle_server_message(
            r#"{"type":"Termination","audio_duration_seconds":4.7}"#,
            &tx,
        );

        match rx.try_recv().expect("v3 Turn should emit a ServerMessage") {
            AssemblyAIEvent::ServerMessage { frame, .. } => {
                assert_eq!(frame.message_type, AssemblyAiServerMessageType::Turn);
                let parsed: Value =
                    serde_json::from_str(frame.as_str()).expect("frame retains raw v3 JSON");
                assert_eq!(
                    parsed.get("transcript").and_then(Value::as_str),
                    Some("hello world")
                );
            }
            other => panic!("expected ServerMessage for v3 Turn, got {other:?}"),
        }

        match rx
            .try_recv()
            .expect("v3 Termination should emit a ServerMessage")
        {
            AssemblyAIEvent::ServerMessage { frame, .. } => {
                assert_eq!(frame.message_type, AssemblyAiServerMessageType::Termination);
            }
            other => panic!("expected ServerMessage for v3 Termination, got {other:?}"),
        }

        assert!(
            rx.try_recv().is_err(),
            "no further events expected after the two v3 frames"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn run_io_fake_server_writes_audio_reads_final_and_stops() {
        let (url, server) = ws_fixture::spawn_scripted_server(vec![
            ws_fixture::ServerStep::send_text(
                r#"{"type":"Turn","turn_order":0,"end_of_turn":true,"turn_is_formatted":true,"end_of_turn_confidence":0.91,"transcript":"fake assembly result","words":[{"text":"fake","start":0,"end":300,"confidence":0.91}]}"#,
            ),
            ws_fixture::ServerStep::expect_binary(vec![0x61, 0x62, 0x63]),
            ws_fixture::ServerStep::expect_any_text(),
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
            "asr.assemblyai",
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
                    &write_guard,
                    None::<fn()>,
                )
                .await
            }
        });

        audio_tx
            .send(AudioCmd::Chunk(vec![0x61, 0x62, 0x63]))
            .expect("queue binary audio");

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            AssemblyAIEvent::ServerMessage {
                frame,
                received_at_ms,
            } => {
                assert_eq!(frame.message_type, AssemblyAiServerMessageType::Turn);
                let turn: Value = serde_json::from_str(frame.as_str()).expect("parse fake Turn");
                assert_eq!(
                    turn.get("transcript").and_then(Value::as_str),
                    Some("fake assembly result")
                );
                assert_eq!(turn.get("end_of_turn").and_then(Value::as_bool), Some(true));
                assert_eq!(
                    turn.get("turn_is_formatted").and_then(Value::as_bool),
                    Some(true)
                );
                assert_eq!(
                    turn.get("end_of_turn_confidence").and_then(Value::as_f64),
                    Some(0.91)
                );
                assert!(received_at_ms > 0);
            }
            other => panic!("expected v3 server message from fake server, got {other:?}"),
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
            Some(&ws_fixture::ClientFrame::Binary(vec![0x61, 0x62, 0x63]))
        );
        let Some(ws_fixture::ClientFrame::Text(terminate_frame)) = client_frames.get(1) else {
            panic!("stop command should send v3 Terminate text frame, got {client_frames:?}");
        };
        let terminate: Value =
            serde_json::from_str(terminate_frame).expect("client terminate frame json");
        assert_eq!(
            terminate.get("type").and_then(Value::as_str),
            Some("Terminate"),
            "stop command should send v3 Terminate"
        );
        assert_eq!(client_frames.get(2), Some(&ws_fixture::ClientFrame::Close));
    }

    /// M2 / audio-graph-63be: after a quiet period (no audio) the AssemblyAI
    /// `run_io` loop must emit a WS `Ping` keepalive so the server socket does
    /// not idle-close. Uses a short injected interval so the test does not wait
    /// the production 8s.
    #[tokio::test(flavor = "current_thread")]
    async fn run_io_sends_ping_keepalive_after_quiet_period() {
        let (ping_tx, ping_rx) = tokio::sync::oneshot::channel();
        let (url, server) = ws_fixture::spawn_server(move |mut websocket| async move {
            // The client sends no audio, so the first frame the server sees must
            // be the keepalive Ping.
            let saw_ping = loop {
                match tokio::time::timeout(Duration::from_secs(2), websocket.next()).await {
                    Ok(Some(Ok(Message::Ping(_)))) => break true,
                    Ok(Some(Ok(_))) => continue,
                    Ok(Some(Err(_))) | Ok(None) | Err(_) => break false,
                }
            };
            let _ = ping_tx.send(saw_ping);
            let _ = websocket.close(None).await;
        })
        .await;

        let client_socket = ws_fixture::connect_client(&url).await;
        let (mut writer, mut reader) = client_socket.split();
        let (_audio_tx, mut audio_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, _event_rx) = crossbeam_channel::bounded(16);
        let stop_signal = Arc::new(AsrSessionStop::default());
        let pending_chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_guard = AsrWsWriteGuard::new(
            "asr.assemblyai",
            crate::asr::ProviderContentEgressPolicy::allow(),
        );

        let run = tokio::spawn(async move {
            run_io_with_keepalive_interval(
                &mut writer,
                &mut reader,
                &mut audio_rx,
                &event_tx,
                &stop_signal,
                &pending_chunks,
                &write_guard,
                Duration::from_millis(50),
                None::<fn()>,
            )
            .await
        });

        let saw_ping = tokio::time::timeout(Duration::from_secs(3), ping_rx)
            .await
            .expect("server should observe a frame before timeout")
            .expect("ping channel should not drop");
        assert!(
            saw_ping,
            "quiet AssemblyAI run_io must send a Ping keepalive frame"
        );

        run.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    }

    /// Regression for audio-graph-7086 / review B1: drive the PRODUCTION
    /// `open_ws_url` request-builder path (NOT `ws_fixture::connect_client`,
    /// which auto-injects the upgrade headers) against a fixture listener with
    /// an obviously-fake key. Before the fix, the hand-built `http::Request`
    /// carried only `Authorization`, so `generate_request` failed with
    /// `Protocol(InvalidHeader("sec-websocket-key"))` before any TCP and
    /// AssemblyAI could never connect. The handshake succeeding here proves the
    /// five mandatory WS headers now reach the wire in production, and the
    /// captured request confirms the auth header is present and the key never
    /// appears in the URL.
    #[tokio::test(flavor = "current_thread")]
    async fn open_ws_production_path_handshakes_with_mandatory_headers() {
        // If the client request were missing mandatory upgrade headers this
        // handshake would never complete — the test would fail at connect.
        let (addr, server) =
            crate::ws_request::test_support::spawn_header_capturing_ws_server().await;

        let config = AssemblyAIConfig {
            api_key: "test-key-not-real".into(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        };
        let url = format!("ws://{addr}/v3/ws?speech_model=universal-3-5-pro");

        let (mut writer, _reader) = open_ws_url(&config, &url)
            .await
            .expect("production open_ws_url must handshake against the fixture");
        // Cleanly close so the server task finishes.
        writer.close().await.expect("close client socket");

        let (captured_uri, captured_headers) = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server task finishes")
            .expect("server task panicked");

        for mandatory in [
            "host",
            "connection",
            "upgrade",
            "sec-websocket-version",
            "sec-websocket-key",
        ] {
            assert!(
                captured_headers.iter().any(|(name, _)| name == mandatory),
                "production handshake missing mandatory `{mandatory}` header: {captured_headers:?}"
            );
        }
        assert!(
            captured_headers
                .iter()
                .any(|(name, value)| name == "authorization" && value == "test-key-not-real"),
            "production handshake must carry the Authorization header: {captured_headers:?}"
        );
        assert!(
            !captured_uri.contains("test-key-not-real"),
            "the API key must never appear in the request URI: {captured_uri}"
        );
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
        let config = with_blocked_content_egress(test_config());
        let write_guard = AsrWsWriteGuard::new("asr.assemblyai", config.content_egress_policy);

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
                for forbidden in ["aai-private-api-key", "1, 2, 3, 4"] {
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
            "blocked audio must not write a binary content frame"
        );

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should finish")
            .expect("server task panicked");
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires ASSEMBLYAI_API_KEY and live AssemblyAI v3 network access"]
    async fn live_smoke_assemblyai_v3_websocket_accepts_binary_audio_and_terminates() {
        let api_key = std::env::var("ASSEMBLYAI_API_KEY")
            .expect("set ASSEMBLYAI_API_KEY to run the ignored AssemblyAI live smoke");
        let api_key = api_key.trim().to_string();
        assert!(
            !api_key.is_empty(),
            "ASSEMBLYAI_API_KEY must not be empty for live smoke"
        );

        let config = AssemblyAIConfig {
            api_key: api_key.clone(),
            enable_diarization: false,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        };
        let (mut writer, mut reader) = open_ws(&config)
            .await
            .unwrap_or_else(|error| panic!("AssemblyAI live smoke connect failed: {}", error));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let mut parser = AssemblyAiV3Parser::new("live-smoke");
        let mut saw_begin = false;
        let mut saw_requested_model = false;
        let mut saw_termination = false;

        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Some(message) = tokio::time::timeout(remaining, reader.next())
                .await
                .expect("timed out waiting for AssemblyAI live smoke response")
            else {
                break;
            };

            match message.unwrap_or_else(|error| {
                panic!(
                    "AssemblyAI live smoke read failed: {}",
                    websocket_error(&error)
                )
            }) {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap_or_else(|_| {
                        panic!(
                            "AssemblyAI live smoke invalid JSON response: {}",
                            websocket_diagnostic(Code::InvalidResponse)
                        )
                    });
                    if value.get("type").and_then(Value::as_str) == Some("Error") {
                        panic!(
                            "AssemblyAI live smoke provider error: {}",
                            assemblyai_error_diagnostic(
                                value.get("error_code").and_then(Value::as_u64)
                            )
                        );
                    }

                    let parsed = parser
                        .parse_message(&text, current_unix_millis())
                        .unwrap_or_else(|error| {
                            panic!("AssemblyAI live smoke parser rejected response: {}", error)
                        });

                    if parsed.session_id.is_some() {
                        saw_begin = true;
                        saw_requested_model = value
                            .get("configuration")
                            .and_then(|configuration| configuration.get("model"))
                            .and_then(Value::as_str)
                            .is_some_and(|model| model == DEFAULT_MODEL);

                        let one_frame_silence_pcm16 = vec![0_u8; 800 * 2];
                        writer
                            .send(Message::Binary(one_frame_silence_pcm16.into()))
                            .await
                            .unwrap_or_else(|error| {
                                panic!(
                                    "AssemblyAI live smoke audio send failed: {}",
                                    websocket_error(&error)
                                )
                            });
                        writer
                            .send(Message::Text(
                                json!({ "type": "Terminate" }).to_string().into(),
                            ))
                            .await
                            .unwrap_or_else(|error| {
                                panic!(
                                    "AssemblyAI live smoke terminate send failed: {}",
                                    websocket_error(&error)
                                )
                            });
                    }

                    if parsed.terminated {
                        saw_termination = true;
                        break;
                    }
                }
                Message::Close(frame) => {
                    if !saw_termination {
                        panic!(
                            "AssemblyAI live smoke closed before Termination: {}",
                            websocket_close(frame.as_ref())
                        );
                    }
                    break;
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
            }
        }

        let _ = writer.close().await;
        assert!(saw_begin, "AssemblyAI live smoke returned no Begin message");
        assert!(
            saw_requested_model,
            "AssemblyAI live smoke Begin response did not echo requested {DEFAULT_MODEL} model"
        );
        assert!(
            saw_termination,
            "AssemblyAI live smoke returned no Termination message"
        );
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

        let handle = tokio::spawn(session_task(AssemblyAISessionCtx {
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
            AssemblyAIEvent::Reconnecting {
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
            AssemblyAIEvent::Advisory { message } => {
                assert_eq!(message, websocket_diagnostic(Code::NetworkUnreachable));
            }
            other => panic!("expected reconnect failure error, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            AssemblyAIEvent::Reconnecting {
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
        match recv_event(&event_rx, Duration::from_secs(2)).await {
            AssemblyAIEvent::SessionTerminated => {}
            other => panic!("expected cancellation termination, got {other:?}"),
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
                .all(|event| !matches!(event, AssemblyAIEvent::Reconnected)),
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
        let (reconnected_messages_tx, mut reconnected_messages_rx) =
            tokio::sync::mpsc::unbounded_channel::<CapturedClientFrames>();

        let opener: ReconnectOpener = {
            let opener_calls = Arc::clone(&opener_calls);
            Arc::new(move |_config| {
                let opener_calls = Arc::clone(&opener_calls);
                let reconnected_messages_tx = reconnected_messages_tx.clone();
                Box::pin(async move {
                    opener_calls.fetch_add(1, Ordering::SeqCst);
                    let (url, _server) = ws_fixture::spawn_server(move |mut websocket| async move {
                        websocket
                            .send(Message::Text(r#"{"type":"Begin","id":"sample session","expires_at":1800000000}"#.into()))
                            .await
                            .expect("send Begin");
                        websocket
                            .send(Message::Text(
                                r#"{"type":"Turn","turn_order":1,"end_of_turn":true,"turn_is_formatted":true,"end_of_turn_confidence":0.87,"transcript":"assembly after reconnect","words":[{"text":"assembly","start":0,"end":300,"confidence":0.87}]}"#
                                    .into(),
                            ))
                            .await
                            .expect("send fake final transcript");

                        let mut client_frames = CapturedClientFrames {
                            binary_frames: Vec::new(),
                            text_frames: Vec::new(),
                        };
                        while let Some(frame) = websocket.next().await {
                            match frame.expect("reconnected AssemblyAI server frame") {
                                Message::Text(text) => {
                                    let parsed: Value = serde_json::from_str(&text)
                                        .expect("client text frame json");
                                    let is_terminate = parsed
                                        .get("type")
                                        .and_then(Value::as_str)
                                        .is_some_and(|value| value == "Terminate");
                                    client_frames.text_frames.push(parsed);
                                    if is_terminate {
                                        break;
                                    }
                                }
                                Message::Binary(bytes) => {
                                    client_frames.binary_frames.push(bytes.to_vec());
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        let _ = reconnected_messages_tx.send(client_frames);
                    })
                    .await;

                    let socket = ws_fixture::connect_client(&url).await;
                    Ok(socket.split())
                })
            })
        };

        let handle = tokio::spawn(session_task(AssemblyAISessionCtx {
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
            AssemblyAIEvent::Reconnecting {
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
            AssemblyAIEvent::Reconnected => {}
            other => panic!("expected Reconnected event, got {other:?}"),
        }
        assert!(
            connected.load(Ordering::SeqCst),
            "successful reconnect must mark the session connected"
        );

        match recv_event(&event_rx, Duration::from_secs(1)).await {
            AssemblyAIEvent::ServerMessage { frame, .. } => {
                assert_eq!(frame.message_type, AssemblyAiServerMessageType::Begin);
            }
            other => panic!("expected Begin after Reconnected, got {other:?}"),
        }
        match recv_event(&event_rx, Duration::from_secs(1)).await {
            AssemblyAIEvent::ServerMessage { frame, .. } => {
                assert_eq!(frame.message_type, AssemblyAiServerMessageType::Turn);
                assert!(frame.as_str().contains("assembly after reconnect"));
            }
            other => panic!("expected v3 server message after reconnect, got {other:?}"),
        }

        pending_chunks.store(1, Ordering::SeqCst);
        audio_tx
            .send(AudioCmd::Chunk(vec![0x61, 0x62, 0x63]))
            .expect("queue binary audio after reconnect");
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
            AssemblyAIEvent::SessionTerminated => {}
            other => panic!("expected SessionTerminated after clean stop, got {other:?}"),
        }

        let client_frames =
            tokio::time::timeout(Duration::from_secs(1), reconnected_messages_rx.recv())
                .await
                .expect("reconnected server should report client messages")
                .expect("reconnected server sender dropped");
        assert_eq!(
            client_frames.binary_frames.first().map(Vec::as_slice),
            Some(&[0x61, 0x62, 0x63][..])
        );
        assert!(
            client_frames.text_frames.iter().any(|value| value
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|value| value == "Terminate")),
            "stop command should send v3 Terminate on the reconnected socket"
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
                        r#"{"type":"Turn","turn_order":1,"transcript":"no room","end_of_turn":true,"words":[{"text":"room","start":0,"end":500,"confidence":0.9}]}"#.into(),
                    ))
                    .await
                    .unwrap();
                // Answer the client's Terminate as the provider does, so the
                // session ends by its own stop sequence.
                let mut closed = false;
                while let Some(Ok(message)) = socket.next().await {
                    match message {
                        Message::Text(text) if text.contains("Terminate") => {
                            socket
                                .send(Message::Text(r#"{"type":"Termination"}"#.into()))
                                .await
                                .unwrap();
                        }
                        Message::Close(_) => {
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                }
                closed
            })
            .await;
            let (writer, reader) = ws_fixture::connect_client(&url).await.split();
            let (audio_tx, audio_rx) = tokio_mpsc::unbounded_channel();

            let mut client = AssemblyAIClient::new(test_config());
            client.connected.store(true, Ordering::SeqCst);
            // The consumer has stalled: its queue is full and nobody reads.
            while client
                .event_tx
                .try_send(AssemblyAIEvent::Reconnected)
                .is_ok()
            {}
            let dropped = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (handle, delivery) = crate::asr::spawn_session(
                &tokio::runtime::Handle::current(),
                client.event_tx.clone(),
                Arc::clone(&client.stop_signal),
                "AssemblyAIClient",
                {
                    let dropped = Arc::clone(&dropped);
                    move |event: &AssemblyAIEvent| {
                        dropped
                            .lock()
                            .unwrap()
                            .push(matches!(event, AssemblyAIEvent::ServerMessage { .. }));
                    }
                },
                {
                    let connected = Arc::clone(&client.connected);
                    let stop_signal = Arc::clone(&client.stop_signal);
                    let pending_chunks = Arc::clone(&client.pending_chunks);
                    move |event_tx| {
                        session_task(AssemblyAISessionCtx {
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
            // The session has read the provider's turn and has nowhere to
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
                "the turn sent before the stop was held, then dropped at the deadline"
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
        let mut client = AssemblyAIClient::new(test_config());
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
}
