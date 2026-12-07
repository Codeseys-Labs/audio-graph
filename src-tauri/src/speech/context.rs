//! Context struct types for the speech processor workers.
//!
//! The per-provider worker functions (local Whisper, cloud batch,
//! Deepgram/AssemblyAI/AWS streaming, sherpa-onnx) all share the same large
//! set of dependencies — channels, shared state, and static config. Bundling
//! those into three cohesive structs keeps the worker signatures to 3-5 args
//! and lets us drop the module-level `#![allow(clippy::too_many_arguments)]`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use crossbeam_channel::Receiver;
use tauri::AppHandle;

use crate::audio::pipeline::ProcessedAudioChunk;
use crate::events::AgentProposalPayload;
use crate::graph::entities::GraphSnapshot;
use crate::graph::extraction::RuleBasedExtractor;
use crate::graph::temporal::TemporalKnowledgeGraph;
use crate::llm::{ApiClient, LlmExecutor, LlmSlot, MistralRsEngine};
use crate::settings::LlmProvider;
use crate::state::{ProjectionJobRegistry, ProjectionRuntimeHandle, TranscriptSegment};
use crate::status::StatusAuthority;

/// Input/output channels and the cooperative-shutdown flag.
///
/// Owned by whichever worker drives audio in — dropping the receiver ends the
/// upstream pipeline, and toggling `is_transcribing` signals workers to exit.
pub(crate) struct SpeechChannels {
    pub processed_rx: Receiver<ProcessedAudioChunk>,
    pub is_transcribing: Arc<AtomicBool>,
}

/// Shared, cheaply-cloneable state that every worker needs access to.
///
/// All fields are `Arc`-wrapped so cloning this struct is a handful of
/// refcount bumps regardless of how deep the worker needs to pass it.
#[derive(Clone)]
pub(crate) struct SpeechShared {
    pub workers: Arc<crate::worker_group::SessionWorkerGroup>,
    /// Backend-owned active session id. Background work captures its expected
    /// value when submitted and revalidates it before committing any result,
    /// so a task queued for session A cannot mutate session B after rotation.
    pub active_session_id: Arc<RwLock<String>>,
    pub transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>>,
    pub transcript_producer: Arc<crate::persistence::TranscriptProducer>,
    pub transcript_writer: Arc<Mutex<Option<crate::persistence::TranscriptWriter>>>,
    /// See `AppState::display_transcript_write_misses`.
    pub display_transcript_write_misses: Arc<AtomicU64>,
    /// Same `Arc` as `AppState::retired_session_workers`. A receiver thread
    /// (e.g. the Deepgram event receiver spawned by
    /// `run_deepgram_speech_processor`) that outlives its own bounded drain
    /// wait is pushed here — via `join_worker_with_bounded_wait` — instead of
    /// being detached, so `ensure_session_workers_quiesced` (commands.rs)
    /// fences a subsequent Start/New Session on it exactly like a timed-out
    /// sp/asr worker (audio-graph-64e3). Detaching instead of spilling here
    /// used to let a still-draining receiver's stale-session writes race a
    /// rotation that had already been allowed to proceed.
    pub retired_session_workers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    pub transcript_event_writer: Arc<Mutex<Option<crate::persistence::TranscriptEventWriter>>>,
    pub transcript_ledger: Arc<Mutex<crate::projections::TranscriptLedger>>,
    pub speaker_timeline: Arc<Mutex<crate::projections::SpeakerTimeline>>,
    pub projection_schedulers: Arc<Mutex<crate::projection_scheduler::ProjectionSchedulers>>,
    pub projection_runtime: ProjectionRuntimeHandle,
    /// Live projection job thread registry (audio-graph-9cc1 / ADR-0045
    /// decision 4). See `AppState::projection_job_workers` for the full
    /// rationale; this is the same `Arc`, cloned down to the worker.
    pub projection_job_workers: ProjectionJobRegistry,
    /// Set at Stop before the registry above is drained. See
    /// `AppState::projection_lane_stopping`.
    pub projection_lane_stopping: Arc<AtomicBool>,
    pub pipeline_status: StatusAuthority,
    pub app_handle: AppHandle,
    pub knowledge_graph: Arc<Mutex<TemporalKnowledgeGraph>>,
    pub graph_snapshot: Arc<RwLock<GraphSnapshot>>,
    pub graph_extractor: Arc<RuleBasedExtractor>,
    pub llm_engine: Arc<Mutex<LlmSlot>>,
    pub local_resource_scheduler: audio_graph_local_compute::LocalResourceScheduler,
    pub api_client: Arc<Mutex<Option<ApiClient>>>,
    pub mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>>,
    pub llm_executor: LlmExecutor,
    pub pending_agent_proposals: Arc<Mutex<HashMap<String, AgentProposalPayload>>>,
    /// The session's end of the processed-audio bus's diarization consumer and
    /// the spans its per-source lanes publish (#702).
    pub local_diarization: super::LocalDiarizationShared,
    /// What the session's capture sources are. Read for a source's provenance
    /// (#703); never held across a transcript.
    pub capture_manager: Arc<Mutex<crate::audio::capture::AudioCaptureManager>>,
    /// `DiarizationMode::SourceOnly` attribution (#703). Inactive until
    /// `run_speech_processor` reads the session's diarization mode.
    pub source_attribution: super::SourceAttribution,
}

impl SpeechShared {
    pub(crate) fn for_capture(
        app: &crate::state::AppState,
        app_handle: AppHandle,
        capture: crate::events::CaptureId,
    ) -> Self {
        let workers = app.speech_workers.current();
        let transcript_producer = app.transcript_producers.register(capture);
        workers.track_publisher(transcript_producer.clone());
        SpeechShared {
            workers,
            active_session_id: app.session_id.clone(),
            transcript_buffer: app.transcript_buffer.clone(),
            transcript_producer,
            transcript_writer: app.transcript_writer.clone(),
            display_transcript_write_misses: app.display_transcript_write_misses.clone(),
            retired_session_workers: app.retired_session_workers.clone(),
            transcript_event_writer: app.transcript_event_writer.clone(),
            transcript_ledger: app.transcript_ledger.clone(),
            speaker_timeline: app.speaker_timeline.clone(),
            projection_schedulers: app.projection_schedulers.clone(),
            projection_runtime: app.projection_runtime_handle(),
            projection_job_workers: app.projection_job_workers.clone(),
            projection_lane_stopping: app.projection_lane_stopping.clone(),
            pipeline_status: app.status.clone(),
            app_handle,
            knowledge_graph: app.knowledge_graph.clone(),
            graph_snapshot: app.graph_snapshot.clone(),
            graph_extractor: app.graph_extractor.clone(),
            llm_engine: app.llm_engine.clone(),
            local_resource_scheduler: app.local_resource_scheduler.clone(),
            api_client: app.api_client.clone(),
            mistralrs_engine: app.mistralrs_engine.clone(),
            llm_executor: app.llm_executor.clone(),
            pending_agent_proposals: app.pending_agent_proposals.clone(),
            local_diarization: super::LocalDiarizationShared::for_app(app),
            capture_manager: app.capture_manager.clone(),
            source_attribution: super::SourceAttribution::default(),
        }
    }
}

/// Immutable, process-local configuration applied to the whole speech session.
///
/// Provider-specific config (cloud endpoints, Deepgram keys, etc.) is passed
/// separately as the per-worker last argument since each worker is selected
/// based on which of these configs the caller supplies.
#[derive(Clone)]
pub(crate) struct SpeechConfig {
    pub local_compute: crate::settings::LocalComputeSettings,
    pub models_dir: PathBuf,
    pub vad_min_silence_ms: u32,
    pub vad_max_utterance_secs: u32,
    pub llm_provider: LlmProvider,
    /// Whether the session's privacy mode allows session content to leave the
    /// device (`PrivacyMode::ByokCloud`).
    ///
    /// Since ADR-0038 this field authorizes NOTHING. It used to select the
    /// executor's fallback chain; automatic cross-provider fallback is gone, and a
    /// cloud route under a non-`ByokCloud` mode is now refused by the client's own
    /// content-egress policy instead of silently downgraded to a local model. What
    /// remains is a privacy-REPORT input: it is persisted in per-session
    /// data-movement events (`ProjectionMovementFacts::cloud_transfer_allowed`) and
    /// gates whether the remote summary/prefix movement is emitted at all (seed
    /// audio-graph-72d5). Removing it would be an ADR-0027 migration for no safety
    /// gain, so the name is kept and its reach is narrowed.
    pub llm_allow_cloud_fallbacks: bool,
    pub provider_content_egress_policy: crate::asr::ProviderContentEgressPolicy,
    /// The user's global diarization policy (`AppSettings.diarization.mode`).
    /// Consulted by `make_diarization_config` (audio-graph-586b) so local
    /// backend selection can honor an explicit `Off` and so a degradation
    /// (neural backend requested but unavailable) is reported only when the
    /// user actually asked for diarization.
    pub diarization_mode: crate::settings::DiarizationMode,
    /// How the capture sources reach a single-socket streaming provider
    /// (`AppSettings.diarization.audio_routing`, #703).
    pub audio_routing: crate::settings::AudioRoutingPolicy,
}

/// Borrowed dependencies for entity extraction + graph update + event emit.
///
/// Used by `process_extraction_and_emit` and `spawn_extraction_task` — the
/// pre-refactor form of both of these took 12 scalar args. Grouping them here
/// eliminates the function-level `#[allow(clippy::too_many_arguments)]` on
/// those helpers.
pub(crate) struct ExtractionDeps<'a> {
    /// Published active-session ownership used by the generation fence.
    pub active_session_id: &'a Arc<RwLock<String>>,
    /// The ledger changes session ownership before rotation clears graph state.
    /// Holding this lock across the commit closes the check-then-mutate race.
    pub transcript_ledger: &'a Arc<Mutex<crate::projections::TranscriptLedger>>,
    /// AssemblyAI turn attribution, refreshed at graph commit after asynchronous extraction.
    pub turn_speaker_timeline: Option<&'a Arc<Mutex<crate::projections::SpeakerTimeline>>>,
    /// Session generation captured when this extraction task was submitted.
    pub expected_session_id: &'a str,
    pub llm_engine: &'a Arc<Mutex<LlmSlot>>,
    pub api_client: &'a Arc<Mutex<Option<ApiClient>>>,
    pub mistralrs_engine: &'a Arc<Mutex<Option<MistralRsEngine>>>,
    pub llm_executor: &'a LlmExecutor,
    pub llm_provider: &'a LlmProvider,
    /// Whether the session's privacy mode allows session content to leave the
    /// device (`PrivacyMode::ByokCloud`).
    ///
    /// Since ADR-0038 this field authorizes NOTHING. It used to select the
    /// executor's fallback chain; automatic cross-provider fallback is gone, and a
    /// cloud route under a non-`ByokCloud` mode is now refused by the client's own
    /// content-egress policy instead of silently downgraded to a local model. What
    /// remains is a privacy-REPORT input: it is persisted in per-session
    /// data-movement events (`ProjectionMovementFacts::cloud_transfer_allowed`) and
    /// gates whether the remote summary/prefix movement is emitted at all (seed
    /// audio-graph-72d5). Removing it would be an ADR-0027 migration for no safety
    /// gain, so the name is kept and its reach is narrowed.
    pub llm_allow_cloud_fallbacks: bool,
    pub graph_extractor: &'a Arc<RuleBasedExtractor>,
    pub knowledge_graph: &'a Arc<Mutex<TemporalKnowledgeGraph>>,
    pub graph_snapshot: &'a Arc<RwLock<GraphSnapshot>>,
    pub pipeline_status: &'a StatusAuthority,
    pub app_handle: &'a AppHandle,
}
