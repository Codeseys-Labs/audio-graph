//! Priority executor for LLM-backed work.
//!
//! Entity extraction is background work; chat/agent requests are interactive
//! work. Running both through this single executor prevents background
//! extraction jobs from monopolizing the shared LLM/API handles.

use std::collections::{BTreeSet, HashMap, VecDeque};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode as Code, RuntimeOperation,
};

use crate::crash_handler::{RedactedPanicOp, catch_redacted_panic};
use crate::error::AppError;
use crate::graph::entities::ExtractionResult;
#[cfg(test)]
use crate::llm::LlmEngine;
use crate::llm::admission::SendRefused;
use crate::llm::engine::{ChatMessage, ChatOutcome, engine_not_loaded};
use crate::llm::provider::{
    AdmittedClient, BedrockLlm, HttpTarget, LocalLlamaLlm, OpenAiCompatLlm, OpenRouterLlm,
    RetiredMistralRsLlm, RoutedLlm, TRANSCRIPT_DATA_CLASSES, block_on, metered, record_receipt,
    unminted_receipt, usage_from_wire, wire_evidence,
};
use crate::llm::{ApiClient, LlmSlot, MistralRsEngine, OpenRouterClient};
use crate::projection_llm::{
    NOTES_PROJECTION_PATCH_PROMPT_ID, NOTES_PROJECTION_PATCH_REPAIR_PROMPT_ID,
    NoteSpeakerDiagnostics, PROJECTION_PATCH_PROMPT_ID, PROJECTION_PATCH_REPAIR_PROMPT_ID,
    ProjectionContext, ProjectionPatchBuildContext, ProjectionPatchDraftError, ProjectionSnapshots,
    SpeakerFaultPolicy, TrustedProjectionPatch, projection_patch_draft_json_schema,
    projection_patch_prompt_messages, projection_patch_repair_prompt_messages,
    projection_patch_strict_json_schema, trusted_projection_patch_from_model_json,
};
use crate::projections::{ProjectionJob, ProjectionKind, ProjectionPatch, TranscriptLedger};
use crate::settings::LlmProvider;
use audio_graph_provider_contract::llm::{
    LlmReceiptTemplate, LlmSamplingParams, LlmTerminalStatus, dispatch_completion,
};
use audio_graph_provider_contract::{CancellationToken, DataMovementReceipt, UsageReport};

use super::http_diag::{HttpFailure, INFERENCE, SchemaRejection, diagnostic};
use super::projection_job_log::{
    ProjectionCallPhase, ProjectionGenerationCause as Cause, ProjectionGenerationError,
    ProjectionJobUsage,
};
use super::route::{
    AttemptedRouteIdentity, AuthorizedRoute, BlockingBackend, ConstrainedDecodingGrade,
    ModelIdentitySource, ReportedTokenUsage, RequestOutputForm, RouteRecord, TerminalStatus,
    WireOutcome, authorize_route_dispatch, owned_model_id_for_place,
    retry_class_for_terminal_status, route_for_api_endpoint, route_for_openrouter_policy,
};
use audio_graph_ipc_contract::model_id::ModelPlacement;

/// Models where the structured-outputs (`response_format: json_schema`) request
/// is worth skipping for the rest of this process run because NO provider for
/// the model supports schema-constrained output. We send the schema request with
/// `provider.require_parameters=true` (see openrouter.rs), so a "no providers"
/// (404-class) response is genuine model-level evidence: no endpoint behind the
/// model slug can honor the schema. Caching that avoids paying the doomed
/// request + fallback on every projection tick (seed audio-graph-a324).
///
/// We do NOT cache a 400/422 here: with `require_parameters` set, a routed-to
/// provider that DOES advertise schema support can still 400/422 on a specific
/// schema (validation quirk), which is not evidence that the whole MODEL lacks
/// support — caching it would wrongly demote a schema-capable model to JSON mode
/// for the session. Session-scoped and best-effort — a stale entry only costs
/// one JSON-mode call, never correctness.
static OPENROUTER_SCHEMA_UNSUPPORTED: LazyLock<Mutex<BTreeSet<String>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

/// Whether `model` has been recorded as having no schema-capable provider this run.
fn openrouter_schema_unsupported(model: &str) -> bool {
    OPENROUTER_SCHEMA_UNSUPPORTED
        .lock()
        .map(|set| set.contains(model))
        .unwrap_or(false)
}

/// Remember that `model` has no schema-capable provider this run.
fn note_openrouter_schema_unsupported(model: &str) {
    if let Ok(mut set) = OPENROUTER_SCHEMA_UNSUPPORTED.lock() {
        set.insert(model.to_string());
    }
}

// ---------------------------------------------------------------------------
// Extraction rate-limit backoff
// ---------------------------------------------------------------------------
//
// Background extraction fires once per transcript segment (~every 2s). On a
// rate-limited endpoint (e.g. an OpenRouter `:free` model capped at 16/min)
// this both burns the quota the interactive chat needs and floods the logs
// with 429s. When we see a 429 we pause ALL background extraction for a
// cooldown window so the user's quota is preserved for chat.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static EXTRACTION_COOLDOWN_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
const EXTRACTION_COOLDOWN_MS: u64 = 60_000;

// ---------------------------------------------------------------------------
// Background queue bound
// ---------------------------------------------------------------------------
//
// Background extraction is submitted once per transcript segment and blocks on
// the single executor worker. If extraction is slower than ingest (slow/remote
// LLM, long prompts), the background queue can grow without bound and OOM a
// long session. We cap it and drop the OLDEST pending background job when full
// — its caller's `recv()` then returns `Err` and falls back to rule-based
// extraction, exactly like the lossy `try_send` audio path. Interactive (chat)
// work is user-paced and stays unbounded.
const MAX_BACKGROUND_QUEUE: usize = 32;

/// Count of background jobs dropped due to a full queue (for log throttling).
static DROPPED_BACKGROUND_JOBS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// True while background extraction is paused after a recent rate-limit.
pub fn extraction_in_cooldown() -> bool {
    now_ms() < EXTRACTION_COOLDOWN_UNTIL_MS.load(Ordering::Relaxed)
}

/// Back off background work only on typed provider rate-limit evidence.
fn note_extraction_error(diagnostic: &RuntimeDiagnostic) {
    if matches!(diagnostic, RuntimeDiagnostic::Runtime(error) if error.code == Code::RateLimited) {
        EXTRACTION_COOLDOWN_UNTIL_MS.store(now_ms() + EXTRACTION_COOLDOWN_MS, Ordering::Relaxed);
        log::warn!(
            "Extraction rate-limited — pausing background extraction for {}s to preserve \
             quota for chat. Consider a non-`:free` OpenRouter model or adding credits.",
            EXTRACTION_COOLDOWN_MS / 1000
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmPriority {
    Interactive,
    Background,
}

#[derive(Clone)]
pub struct LlmExecutor {
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    _lifetime: Arc<ExecutorLifetime>,
    run: JobRunner,
    backends: Arc<SharedBackends>,
}

/// Runs one job to its reply. Shared, so a replacement worker runs the same one.
type JobRunner = Arc<dyn Fn(LlmJob) + Send + Sync>;

type ExecutorQueue = (Mutex<QueueState>, Condvar);

struct ExecutorLifetime(std::sync::Weak<ExecutorQueue>);

impl ExecutorLifetime {
    fn close(queue: &ExecutorQueue) {
        let mut state = queue.0.lock().unwrap_or_else(|p| p.into_inner());
        state.worker = Worker::Closed;
        queue.1.notify_all();
    }
}

impl Drop for ExecutorLifetime {
    fn drop(&mut self) {
        if let Some(queue) = self.0.upgrade() {
            Self::close(&queue);
        }
    }
}

struct QueueState {
    interactive: VecDeque<LlmJob>,
    background: VecDeque<LlmJob>,
    worker: Worker,
}

/// Who is taking jobs off the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Worker {
    Closed,
    /// A thread is taking jobs.
    Running,
    /// No thread is taking jobs: none has started yet, or the last one ended
    /// on a job's panic. The next job starts one.
    Retired,
    /// A thread could not be started. Nothing would take a job, so none is
    /// queued.
    Unavailable,
}

/// A queued unit of LLM work.
///
/// `provider` is the session's configured provider; the worker resolves it to
/// exactly ONE authorized route (`llm/route.rs`). There is no per-job
/// fallback-policy flag: ADR-0038 removed automatic cross-provider fallback, so
/// there is nothing for a flag to select.
///
/// `backends` is what the job runs with, taken when it entered the executor
/// (see [`SharedBackends::admit`]). The worker sends from no other client.
// `ProjectionPatch` now carries an `Option<MaterializedNotes>` (seed
// audio-graph-253c part 2), widening the size gap against `Extract`/`Chat`;
// boxing it would ripple through every construction/match site for
// negligible benefit (same tradeoff `LlmJobResult` already accepted below).
#[allow(clippy::large_enum_variant)]
enum LlmJob {
    Extract {
        text: String,
        speaker: String,
        context: String,
        provider: LlmProvider,
        backends: BackendHandles,
        response_tx: async_channel::Sender<LlmJobResult>,
    },
    Chat {
        messages: Vec<ChatMessage>,
        graph_context: String,
        provider: LlmProvider,
        backends: BackendHandles,
        response_tx: async_channel::Sender<LlmJobResult>,
    },
    ProjectionPatch {
        job: ProjectionJob,
        ledger: TranscriptLedger,
        /// Notes and speaker attribution captured for this session before enqueue.
        snapshots: ProjectionSnapshots,
        sequence: u64,
        created_at_ms: u64,
        provider: LlmProvider,
        backends: BackendHandles,
        /// The route the job dialled, written before the dial. The caller
        /// reads it when the worker ends without a reply.
        attempted_route: Arc<Mutex<Option<AttemptedRouteIdentity>>>,
        /// The job's calls and token counts, written as each call ends. The
        /// caller reads it when the worker ends without a reply.
        usage: Arc<Mutex<ProjectionJobUsage>>,
        response_tx: async_channel::Sender<LlmJobResult>,
    },
}

impl LlmJob {
    fn native_sender_slot(&self) -> Option<Arc<Mutex<LlmSlot>>> {
        match self {
            Self::Chat { backends, .. }
            | Self::ProjectionPatch { backends, .. }
            | Self::Extract { backends, .. } => backends.native_sender_slot(),
        }
    }

    fn response_tx(&self) -> &async_channel::Sender<LlmJobResult> {
        match self {
            Self::Extract { response_tx, .. }
            | Self::Chat { response_tx, .. }
            | Self::ProjectionPatch { response_tx, .. } => response_tx,
        }
    }
}

// Channel result enum: boxing the large `ProjectionPatch` variant would
// ripple through every construction and match site for negligible benefit.
#[allow(clippy::large_enum_variant)]
enum LlmJobResult {
    Extraction(Option<ExtractionResult>),
    Chat(Result<ChatOutcome, RuntimeDiagnostic>),
    ProjectionPatch(ProjectionPatchAttempt),
    /// The worker ended on a job's panic before this job was answered.
    WorkerEnded,
}

#[derive(Debug, Clone)]
pub struct ProjectionPatchOutcome {
    pub patch: ProjectionPatch,
    pub tokens_used: u32,
    /// Count of `upsert_note` operations the ingest no-op filter dropped from
    /// `patch.operations` at admission (audio-graph-a6b5 W2 / design-b
    /// §1.5b) — see `projection_llm::TrustedProjectionPatch`. 0 for a
    /// Graph-kind patch, or when the caller had no live notes state to
    /// compare against.
    pub no_op_filtered_count: u32,
    pub speaker_diagnostics: NoteSpeakerDiagnostics,
}

/// One projection-patch dispatch attempt, paired with the identity of the
/// route it actually reached — if resolution got that far before failing.
///
/// On success `outcome`'s patch provenance already carries this identity
/// (ADR-0038's route table stamps it into `ProjectionProvenance::provider`);
/// `attempted_route` exists so a FAILURE can ledger under that SAME identity
/// instead of falling back to the session-start `LlmProvider` snapshot, which
/// is exactly what seeds audio-graph-862c / audio-graph-7da4 ask for. `None`
/// only when the attempt failed before a live route was resolved — the client
/// was never configured, or `AuthorizedRoute::refine_within_authorization`
/// refused a cross-provider repoint — and in both of those cases nothing was
/// actually dialled, so the caller's snapshot-derived local fallback is
/// correct, not stale.
#[derive(Debug, Clone)]
pub struct ProjectionPatchAttempt {
    /// Typed pre-prompt refusal; keep the existing string outcome contract.
    pub prompt_staleness: Option<crate::projections::ProjectionBasisStaleness>,
    /// On failure, the closed cause beside the error text the path returned.
    pub outcome: Result<ProjectionPatchOutcome, ProjectionGenerationError>,
    pub attempted_route: Option<AttemptedRouteIdentity>,
    /// The model calls this attempt made and the token counts reported for
    /// them, for the job's token line (#613). Log only; never persisted.
    pub usage: ProjectionJobUsage,
}

/// The app's backend slots, behind one route resolver.
///
/// A settings save replaces the two HTTP clients in the slots. A job is
/// handed ONE route-resolved provider when it enters the executor (see
/// [`SharedBackends::admit`]); afterwards the slot is read only to learn that
/// the job's client was replaced (see [`crate::llm::admission`]).
struct SharedBackends {
    slots: LlmBackendSlots,
}

/// The four app slots a route can be served from.
struct LlmBackendSlots {
    llm_engine: Arc<Mutex<LlmSlot>>,
    api_client: Arc<Mutex<Option<ApiClient>>>,
    openrouter_client: Arc<Mutex<Option<OpenRouterClient>>>,
    mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>>,
}

impl SharedBackends {
    /// The one provider a job runs with: the route its provider settings
    /// resolve to, served from that route's slot. This is the only place a
    /// job's route is turned into a provider; every dispatch after it calls
    /// the trait object, and there is no second provider to try.
    ///
    /// The HTTP client the route sends through is copied now, and the job
    /// sends from no other. Its endpoint, key, model, routing policy and
    /// content policy are the ones in force when it entered the executor, for
    /// a projection's draft and its repair alike. A settings save after this
    /// can stop the job (see [`AdmittedClient::get`]) but cannot change what
    /// it is sent under. The two engines are local and stay shared.
    fn admit(&self, provider: &LlmProvider) -> BackendHandles {
        let route = crate::llm::route::resolve_route(provider);
        match route.blocking_backend {
            Some(BlockingBackend::NativeLlama) => {
                Arc::new(LocalLlamaLlm::new(self.slots.llm_engine.clone()))
            }
            Some(BlockingBackend::OpenAiCompatible) => Arc::new(OpenAiCompatLlm::admitted(
                AdmittedClient::copy_of(&self.slots.api_client),
            )),
            Some(BlockingBackend::OpenRouter) => Arc::new(OpenRouterLlm::admitted(
                AdmittedClient::copy_of(&self.slots.openrouter_client),
            )),
            Some(BlockingBackend::MistralRs) => Arc::new(RetiredMistralRsLlm {
                engine: Some(self.slots.mistralrs_engine.clone()),
            }),
            None => Arc::new(streaming_only_provider(provider)),
        }
    }
}

/// The provider of a route with no blocking client (`route.aws_bedrock`). A
/// job holds it only to be refused honestly; the executor has no content
/// policy for it, so it could not send even if asked.
fn streaming_only_provider(provider: &LlmProvider) -> BedrockLlm {
    let (region, model_id, credential_source) = match provider {
        LlmProvider::AwsBedrock {
            region,
            model_id,
            credential_source,
        } => (region.clone(), model_id.clone(), credential_source.clone()),
        _ => Default::default(),
    };
    BedrockLlm::new(
        region,
        model_id,
        credential_source,
        crate::asr::ProviderContentEgressPolicy::block("explicit_policy_required"),
    )
}

/// What one job runs with: its route's provider. See [`SharedBackends::admit`].
type BackendHandles = Arc<dyn ExecutorLlm>;

/// What the executor needs of a route's provider beyond the contract: the
/// blocking job surfaces that carry route policy the contract does not
/// (projection schema downgrades, route stamps, send accounting).
trait ExecutorLlm: RoutedLlm {
    /// The completion budget a dispatch on this provider will request, from
    /// the client it will send from. `None` for a local engine (no route row
    /// documents a per-endpoint maximum for it) and for a missing client.
    fn requested_completion_budget(&self) -> Option<u32> {
        None
    }

    /// Whether the job's client is the one the caller's own gate approved.
    fn is_approved(&self, _admitted: &AdmittedClients) -> Result<(), SendRefused> {
        Ok(())
    }

    /// The native engine slot a panicking job must release.
    fn native_sender_slot(&self) -> Option<Arc<Mutex<LlmSlot>>> {
        None
    }

    /// Requests the job's HTTP client has handed to the transport so far.
    /// `0` for a provider that sends from no job client.
    fn requests_sent(&self) -> u64 {
        0
    }

    /// The receipt template of a wire call minted as `auth` on this provider.
    /// `None` for a provider that sends nothing over a wire.
    fn wire_template(
        &self,
        _auth: &audio_graph_provider_contract::AuthorizedDispatch,
    ) -> Option<LlmReceiptTemplate> {
        None
    }

    /// The retired mistral.rs engine slot, for tests that hold its guard.
    #[cfg(test)]
    fn mistralrs_slot(&self) -> Option<Arc<Mutex<Option<MistralRsEngine>>>> {
        None
    }

    /// What a chat checks before its request is minted: the job's client,
    /// and that its live route stays inside the authorization.
    fn prepare_chat(&self, route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic>;

    fn extract(
        &self,
        route: &AuthorizedRoute,
        text: &str,
        speaker: &str,
        context: &str,
    ) -> Option<ExtractionResult>;

    fn projection(
        &self,
        route: &AuthorizedRoute,
        messages: &[ChatMessage],
        cache: &ProjectionCacheContext,
        attempted_route: &mut Option<AttemptedRouteIdentity>,
        dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError>;
}

pub use crate::llm::provider::AdmittedClients;

impl LlmExecutor {
    pub fn new(
        llm_engine: Arc<Mutex<LlmSlot>>,
        api_client: Arc<Mutex<Option<ApiClient>>>,
        openrouter_client: Arc<Mutex<Option<OpenRouterClient>>>,
        mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>>,
    ) -> Self {
        Self::with_runner(
            SharedBackends {
                slots: LlmBackendSlots {
                    llm_engine,
                    api_client,
                    openrouter_client,
                    mistralrs_engine,
                },
            },
            production_runner(),
        )
    }

    fn with_runner(backends: SharedBackends, run: JobRunner) -> Self {
        let queue = Arc::new((
            Mutex::new(QueueState {
                interactive: VecDeque::new(),
                background: VecDeque::new(),
                worker: Worker::Retired,
            }),
            Condvar::new(),
        ));
        let executor = Self {
            _lifetime: Arc::new(ExecutorLifetime(Arc::downgrade(&queue))),
            queue,
            run,
            backends: Arc::new(backends),
        };
        executor.start_worker(&mut executor.queue.0.lock().unwrap_or_else(|e| e.into_inner()));
        executor
    }

    /// Start a worker thread. The caller holds the queue lock, so the queue
    /// and the record of who serves it change together.
    fn start_worker(&self, state: &mut QueueState) {
        let queue = self.queue.clone();
        let run = self.run.clone();
        // The spawn error is OS prose; the failure itself is the whole signal.
        let owner = Arc::downgrade(&queue);
        let spawned = crate::worker_group::finalization_workers().spawn_service(
            "llm-executor",
            move || worker_loop(queue, run),
            move || {
                if let Some(queue) = owner.upgrade() {
                    ExecutorLifetime::close(&queue);
                }
            },
        );
        state.worker = if spawned.is_ok() {
            Worker::Running
        } else {
            log::error!("Failed to spawn LLM executor thread");
            Worker::Unavailable
        };
    }

    /// Extract entities from one transcript segment.
    ///
    /// The job's client is taken here, before the job is queued. Entering the
    /// executor is this work's admission: it is sent under the configuration
    /// in force at this call, whatever is saved while it waits.
    pub fn extract_entities(
        &self,
        text: String,
        speaker: String,
        context: String,
        provider: LlmProvider,
        priority: LlmPriority,
    ) -> Option<ExtractionResult> {
        Self::extraction_reply(
            self.submit_extraction(text, speaker, context, provider, priority)
                .recv_blocking(),
        )
    }

    pub(crate) async fn extract_entities_async(
        &self,
        text: String,
        speaker: String,
        context: String,
        provider: LlmProvider,
        priority: LlmPriority,
    ) -> Option<ExtractionResult> {
        let executor = self.clone();
        let reply = tokio::task::spawn_blocking(move || {
            executor.submit_extraction(text, speaker, context, provider, priority)
        })
        .await
        .expect("extraction backend admission");
        Self::extraction_reply(reply.recv().await)
    }

    fn submit_extraction(
        &self,
        text: String,
        speaker: String,
        context: String,
        provider: LlmProvider,
        priority: LlmPriority,
    ) -> async_channel::Receiver<LlmJobResult> {
        let (response_tx, response_rx) = async_channel::bounded(1);
        let backends = self.backends.admit(&provider);
        self.enqueue(
            priority,
            LlmJob::Extract {
                text,
                speaker,
                context,
                provider,
                backends,
                response_tx,
            },
        );

        response_rx
    }

    fn extraction_reply(
        reply: Result<LlmJobResult, async_channel::RecvError>,
    ) -> Option<ExtractionResult> {
        match reply {
            Ok(LlmJobResult::Extraction(result)) => result,
            Ok(LlmJobResult::Chat(_)) => {
                log::warn!("LLM executor returned chat result for extraction request");
                None
            }
            Ok(LlmJobResult::ProjectionPatch(_)) => {
                log::warn!("LLM executor returned projection result for extraction request");
                None
            }
            Ok(LlmJobResult::WorkerEnded) => {
                log::warn!(
                    "LLM extraction falling back: the executor worker ended on a job's panic"
                );
                None
            }
            Err(e) => {
                log::warn!("LLM executor extraction response failed: {}", e);
                None
            }
        }
    }

    /// Run an interactive chat through the executor and return the generated
    /// text plus the token usage the backend reported. Backends that surface a
    /// real count (the native `LlmEngine`) populate `tokens_used`; the others
    /// report 0 (see the `chat_*` attempt fns) — never fabricated.
    ///
    /// `admitted` is what the caller's own gate approved. The job's client is
    /// taken here, later than that gate, and a settings save in between can
    /// have replaced it with one for another destination, model or policy.
    /// Unless the client taken is the one approved, the chat is refused with
    /// `policy_blocked` and nothing is queued.
    pub fn chat_with_history(
        &self,
        messages: Vec<ChatMessage>,
        graph_context: String,
        provider: LlmProvider,
        admitted: AdmittedClients,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        let reply = self.submit_chat(messages, graph_context, provider, admitted)?;
        Self::chat_reply(reply.recv_blocking())
    }

    /// Client admission may take backend locks. Once enqueued, the executor
    /// owns the job and its network request can use the runtime's blocking
    /// pool for DNS while this caller waits asynchronously.
    pub(crate) async fn chat_with_history_async(
        &self,
        messages: Vec<ChatMessage>,
        graph_context: String,
        provider: LlmProvider,
        admitted: AdmittedClients,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        let executor = self.clone();
        let reply = tokio::task::spawn_blocking(move || {
            executor.submit_chat(messages, graph_context, provider, admitted)
        })
        .await
        .map_err(|_| executor_failure(Code::Internal))??;
        Self::chat_reply(reply.recv().await)
    }

    fn submit_chat(
        &self,
        messages: Vec<ChatMessage>,
        graph_context: String,
        provider: LlmProvider,
        admitted: AdmittedClients,
    ) -> Result<async_channel::Receiver<LlmJobResult>, RuntimeDiagnostic> {
        let backends = self.backends.admit(&provider);
        if let Err(refused) = backends.is_approved(&admitted) {
            // Refused before the job was queued, so before `chat_on_route`
            // could record it: on record here as a receipt that moved nothing.
            let diagnostic = match refused {
                SendRefused::Poisoned => executor_failure(Code::Internal),
                SendRefused::Cancelled => executor_failure(Code::Cancelled),
                SendRefused::Replaced => {
                    log::warn!(
                        "LLM chat refused: its client is not the one its request was admitted with"
                    );
                    executor_failure(Code::PolicyBlocked)
                }
            };
            record_receipt(&unminted_receipt(
                &backends.capabilities(),
                diagnostic.clone(),
            ));
            return Err(diagnostic);
        }
        let (response_tx, response_rx) = async_channel::bounded(1);
        self.enqueue(
            LlmPriority::Interactive,
            LlmJob::Chat {
                messages,
                graph_context,
                provider,
                backends,
                response_tx,
            },
        );

        Ok(response_rx)
    }

    fn chat_reply(
        reply: Result<LlmJobResult, async_channel::RecvError>,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        match reply {
            Ok(LlmJobResult::Chat(result)) => result,
            // The worker answered a chat job with another job's result.
            Ok(LlmJobResult::Extraction(_) | LlmJobResult::ProjectionPatch(_)) => {
                Err(executor_failure(Code::Internal))
            }
            Ok(LlmJobResult::WorkerEnded) | Err(_) => Err(no_worker_reply()),
        }
    }

    /// Generate a structured notes/graph projection patch from a basis-bound
    /// projection job.
    ///
    /// Runtime projection dispatch calls this from live ASR observation after
    /// the scheduler starts a basis-bound job. Callers must still validate and
    /// apply the returned patch through `AppState::apply_runtime_projection_patch`.
    ///
    /// `notes` is the live Notes-kind snapshot (seed audio-graph-253c part 2),
    /// cloned by the caller BEFORE this call — this executor never reaches
    /// back into `AppState` for it. `Some(&materialized)` renders the "Current
    /// notes state" prompt block via `projection_patch_prompt_messages`;
    /// `None` omits it rather than asserting a fabricated "no notes yet".
    ///
    /// The job's client is taken here, before the job is queued. Entering the
    /// executor is this work's admission, and the draft and its repair both
    /// send from that one client.
    pub fn generate_projection_patch(
        &self,
        job: ProjectionJob,
        ledger: TranscriptLedger,
        snapshots: impl Into<ProjectionSnapshots>,
        provider: LlmProvider,
        sequence: u64,
        created_at_ms: u64,
    ) -> ProjectionPatchAttempt {
        let (response_tx, response_rx) = async_channel::bounded(1);
        let attempted_route = Arc::new(Mutex::new(None));
        let usage = Arc::new(Mutex::new(ProjectionJobUsage::default()));
        let backends = self.backends.admit(&provider);
        self.enqueue(
            LlmPriority::Background,
            LlmJob::ProjectionPatch {
                job,
                ledger,
                snapshots: snapshots.into(),
                sequence,
                created_at_ms,
                provider,
                backends,
                attempted_route: attempted_route.clone(),
                usage: usage.clone(),
                response_tx,
            },
        );

        match response_rx.recv_blocking() {
            Ok(LlmJobResult::ProjectionPatch(attempt)) => attempt,
            // The two mismatch arms never reached a route.
            Ok(LlmJobResult::Extraction(_)) => ProjectionPatchAttempt {
                prompt_staleness: None,
                outcome: Err(ProjectionGenerationError::before_call(
                    Cause::ExecutorMismatch,
                    "LLM executor returned extraction result for projection request",
                )),
                attempted_route: None,
                usage: ProjectionJobUsage::default(),
            },
            Ok(LlmJobResult::Chat(_)) => ProjectionPatchAttempt {
                prompt_staleness: None,
                outcome: Err(ProjectionGenerationError::before_call(
                    Cause::ExecutorMismatch,
                    "LLM executor returned chat result for projection request",
                )),
                attempted_route: None,
                usage: ProjectionJobUsage::default(),
            },
            // The stamp is written before a dial and only then, so a job that
            // was dispatched before its worker ended still names its route,
            // and one that never started names none. A panic under the stamp's
            // lock leaves the stamp whole. The usage tally is written as each
            // call ends, so it holds the calls made before the worker ended.
            Ok(LlmJobResult::WorkerEnded) | Err(_) => ProjectionPatchAttempt {
                prompt_staleness: None,
                outcome: Err(ProjectionGenerationError::before_call(
                    Cause::ExecutorUnavailable,
                    no_worker_reply().to_string(),
                )),
                attempted_route: *attempted_route.lock().unwrap_or_else(|e| e.into_inner()),
                usage: *usage.lock().unwrap_or_else(|e| e.into_inner()),
            },
        }
    }

    fn enqueue(&self, priority: LlmPriority, job: LlmJob) {
        let (lock, cvar) = &*self.queue;
        let unqueued = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.worker == Worker::Retired {
                self.start_worker(&mut state);
            }
            if state.worker == Worker::Running {
                let evicted = push_job(&mut state, priority, job);
                cvar.notify_one();
                evicted
            } else {
                // Nothing would take it from the queue.
                vec![job]
            }
        };
        // Dropped with the queue unlocked: a job holds a client and can hold a
        // whole ledger. Its reply sender goes with it, so that caller's `recv`
        // fails at once instead of waiting on a result nobody will send.
        drop(unqueued);
    }
}

/// Push a job onto the appropriate priority queue, applying the drop-oldest
/// bound to background work. Returns the jobs that bound evicted, for the
/// caller to drop once it has released the queue lock.
///
/// Pure data-structure logic, lifted out of `enqueue` so the bound +
/// drop-oldest ordering can be unit-tested without spawning the worker
/// thread.
fn push_job(state: &mut QueueState, priority: LlmPriority, job: LlmJob) -> Vec<LlmJob> {
    let mut evicted = Vec::new();
    match priority {
        LlmPriority::Interactive => state.interactive.push_back(job),
        LlmPriority::Background => {
            // Bound the background queue (drop-oldest). Dropping the front
            // job drops its `response_tx`, so the blocked caller's `recv()`
            // returns Err → None → rule-based fallback.
            while state.background.len() >= MAX_BACKGROUND_QUEUE {
                evicted.extend(state.background.pop_front());
                let n = DROPPED_BACKGROUND_JOBS.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 10 == 1 {
                    log::warn!(
                        "LLM executor background queue full ({} jobs); dropping oldest \
                         extraction job (total dropped: {}). Extraction is falling behind \
                         ingest — consider a faster LLM provider.",
                        MAX_BACKGROUND_QUEUE,
                        n
                    );
                }
            }
            state.background.push_back(job);
        }
    }
    evicted
}

/// Pop the next job to run: interactive work is drained before background
/// work. Lifted out of `worker_loop`'s pop expression so the
/// interactive-before-background ordering can be unit-tested.
fn pop_next_job(state: &mut QueueState) -> Option<LlmJob> {
    state
        .interactive
        .pop_front()
        .or_else(|| state.background.pop_front())
}

/// Ends a worker's claim on the queue however its thread ends.
struct RetireOnExit<'a>(&'a (Mutex<QueueState>, Condvar));

impl Drop for RetireOnExit<'_> {
    fn drop(&mut self) {
        let queued = {
            let mut state = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.worker != Worker::Closed {
                state.worker = Worker::Retired;
            }
            (
                std::mem::take(&mut state.interactive),
                std::mem::take(&mut state.background),
            )
        };
        // Outside the lock: a job can hold a whole ledger. Each caller is told
        // why no result is coming, then its job is dropped.
        for job in queued.0.into_iter().chain(queued.1) {
            let _ = job.response_tx().try_send(LlmJobResult::WorkerEnded);
        }
    }
}

fn worker_loop(queue: Arc<(Mutex<QueueState>, Condvar)>, run: JobRunner) {
    let _retire = RetireOnExit(&queue);
    loop {
        let job = {
            let (lock, cvar) = &*queue;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.worker != Worker::Closed
                && state.interactive.is_empty()
                && state.background.is_empty()
            {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.worker == Worker::Closed {
                return;
            }
            pop_next_job(&mut state)
        };

        let Some(job) = job else {
            continue;
        };

        // A job that panics would otherwise end this thread with jobs still
        // queued, and every caller behind it would wait forever. The unwind
        // drops the job, so `reply` is kept outside it to tell its caller. The
        // scope keeps the payload out of crash reports and stderr.
        let reply = job.response_tx().clone();
        let native_sender = job.native_sender_slot();
        if catch_redacted_panic(RedactedPanicOp::LlmExecutorJob, || run(job)).is_err() {
            log::error!("LLM executor job panicked; retiring the worker and failing queued jobs");
            if let Some(slot) = native_sender
                && slot.is_poisoned()
                && let Err(poison) = slot.lock()
            {
                // This is only a sender. The executor never borrows the model or
                // context: both belong to the llama actor on a separate thread.
                let _guard = poison.into_inner();
                slot.clear_poison();
                log::warn!("llm.native_engine_slot_recovered");
            }
            // A caller submitting its next job after this reply gets a new worker.
            drop(_retire);
            let _ = reply.try_send(LlmJobResult::WorkerEnded);
            return;
        }
    }
}

fn production_runner() -> JobRunner {
    // The runner outlives a worker retirement and provider changes. Only
    // sessions with a nonzero repair streak need an entry.
    let speaker_repairs = Mutex::new(HashMap::new());
    Arc::new(move |job| run_job(job, &speaker_repairs))
}

fn run_job(job: LlmJob, speaker_repairs: &Mutex<HashMap<String, SpeakerRepairBudget>>) {
    match job {
        LlmJob::Extract {
            text,
            speaker,
            context,
            provider,
            backends,
            response_tx,
        } => {
            let result = run_extraction(&backends, &provider, &text, &speaker, &context);
            let _ = response_tx.try_send(LlmJobResult::Extraction(result));
        }
        LlmJob::Chat {
            messages,
            graph_context,
            provider,
            backends,
            response_tx,
        } => {
            let result = run_chat(&backends, &provider, &messages, &graph_context);
            let _ = response_tx.try_send(LlmJobResult::Chat(result));
        }
        LlmJob::ProjectionPatch {
            job,
            ledger,
            snapshots,
            sequence,
            created_at_ms,
            provider,
            backends,
            attempted_route,
            usage,
            response_tx,
        } => {
            let mut budgets = speaker_repairs.lock().unwrap_or_else(|e| e.into_inner());
            let budget = budgets.entry(job.session_id.clone()).or_default();
            let result = run_projection_patch(
                &backends,
                &provider,
                &job,
                &ledger,
                snapshots.view(),
                sequence,
                created_at_ms,
                &attempted_route,
                &usage,
                budget,
            );
            if budget.failed_repairs == 0 {
                budgets.remove(&job.session_id);
            }
            let _ = response_tx.try_send(LlmJobResult::ProjectionPatch(result));
        }
    }
}

// ---------------------------------------------------------------------------
// Dispatch: exactly one authorized route per job (ADR-0038)
// ---------------------------------------------------------------------------
//
// There is no chain walker in this module and no per-provider attempt list.
// `authorize_route_dispatch` resolves the session's provider to ONE named route,
// runs the ADR-0033 start gate, and hands back an `AuthorizedRoute` token that
// every backend function below requires. Because that token has a private field
// and only one constructor, a dispatch that skipped the gate does not compile.

/// Peek the completion budget the dispatch will request, from the client the
/// job will send from.
///
/// `None` for `NativeLlama` / `MistralRs`: neither route row in
/// [`crate::llm::route::LLM_ROUTES`] documents a per-endpoint completion
/// maximum, so [`crate::llm::route::RouteDescriptor::clamp_completion_budget`]
/// would be a no-op for them regardless of what is passed in. `None` also when
/// the job has no usable client; the dispatch fails with its own error
/// immediately after, so there is nothing to clamp.
fn requested_completion_budget(handles: &BackendHandles) -> Option<u32> {
    handles.requested_completion_budget()
}

/// Mint the route, then stamp it with the per-endpoint-clamped completion
/// budget this dispatch will request (ADR-0038's "clamped at mint time"): the
/// one gate every content-bearing dispatch below goes through, so
/// `RouteRecord.completion_budget_clamped` can only ever be `true` when a
/// route's documented maximum actually constrained this request.
fn authorize_and_budget_route_dispatch(
    handles: &BackendHandles,
    provider: &LlmProvider,
) -> Result<AuthorizedRoute, AppError> {
    let route = authorize_route_dispatch(provider)?;
    // A job holds exactly one provider, admitted from this same route. One of
    // another backend kind is refused here, never dialled in the route's place.
    if handles.route().blocking_backend != route.descriptor().blocking_backend {
        return Err(AppError::RuntimeDiagnostic(executor_failure(
            Code::PolicyBlocked,
        )));
    }
    Ok(match requested_completion_budget(handles) {
        Some(requested) => route.with_completion_budget(requested),
        None => route,
    })
}

fn run_extraction(
    handles: &BackendHandles,
    provider: &LlmProvider,
    text: &str,
    speaker: &str,
    context: &str,
) -> Option<ExtractionResult> {
    // Skip background extraction entirely while cooling down from a 429 so we
    // don't keep hammering a rate-limited endpoint.
    if extraction_in_cooldown() {
        return None;
    }
    let route = match authorize_and_budget_route_dispatch(handles, provider) {
        Ok(route) => route,
        Err(error) => {
            // Content-free: registry identity only (ADR-0033). `None` here means
            // the caller falls back to the LOCAL rule-based extractor, which is
            // not a provider substitution.
            log::warn!("LLM extraction route refused: {error}");
            return None;
        }
    };
    handles.extract(&route, text, speaker, context)
}

fn run_chat(
    handles: &BackendHandles,
    provider: &LlmProvider,
    messages: &[ChatMessage],
    graph_context: &str,
) -> Result<ChatOutcome, RuntimeDiagnostic> {
    let route = authorize_and_budget_route_dispatch(handles, provider).map_err(route_refusal)?;
    chat_on_route(handles.as_ref(), &route, messages, graph_context)
}

/// One chat turn on the job's provider, through the provider contract: the
/// request is minted from the job's own client policy and dispatched to that
/// one provider, and its receipt is recorded whatever the outcome.
fn chat_on_route(
    provider: &dyn ExecutorLlm,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    graph_context: &str,
) -> Result<ChatOutcome, RuntimeDiagnostic> {
    // A refusal before any proof is minted (no client, a replaced client, a
    // route with no blocking path) is on record as a receipt that moved
    // nothing, as a refused mint is below.
    provider.prepare_chat(route).inspect_err(|diagnostic| {
        record_receipt(&unminted_receipt(
            &provider.capabilities(),
            diagnostic.clone(),
        ));
    })?;
    let request = provider
        .chat_request(messages, graph_context, LlmSamplingParams::default())
        .inspect_err(|diagnostic| {
            record_receipt(&unminted_receipt(
                &provider.capabilities(),
                diagnostic.clone(),
            ));
        })?;
    // A client that unwinds after it sent leaves no returned receipt: the
    // guard records the send, as `metered_wire` does for a projection's.
    let template = provider.wire_template(&request.auth);
    let requests_sent = || provider.requests_sent();
    let mut unwind = template
        .as_ref()
        .map(|template| ReceiptOnUnwind::new(template, &requests_sent));
    // The executor's worker is a plain thread: blocking client calls run
    // inline under `block_on`, as they did before the contract existed.
    let outcome = block_on(dispatch_completion(
        provider,
        request,
        CancellationToken::new(),
    ));
    // Returned: the outcome carries the call's one receipt.
    if let Some(unwind) = unwind.as_mut() {
        unwind.recorded = true;
    }
    match outcome {
        Ok(completion) => {
            record_receipt(&completion.receipt);
            log_non_completed_chat_status(&completion.receipt.route_id, completion.terminal_status);
            Ok(ChatOutcome {
                text: completion.text,
                // `0` when the backend reported no total (never fabricated).
                tokens_used: completion
                    .usage
                    .total_tokens
                    .and_then(|total| u32::try_from(total).ok())
                    .unwrap_or(0),
            })
        }
        Err(error) => {
            record_receipt(&error.receipt);
            Err(error.diagnostic)
        }
    }
}

/// A closed diagnostic for a failure the executor detects itself, outside any
/// backend call.
fn executor_failure(code: Code) -> RuntimeDiagnostic {
    diagnostic(
        code,
        RuntimeDiagnosticContext::new(RuntimeOperation::LanguageModelInference),
    )
}

/// The closed diagnostic for a chat dispatch the route layer refused before
/// any backend was reached.
fn route_refusal(error: AppError) -> RuntimeDiagnostic {
    match error {
        AppError::RuntimeDiagnostic(diagnostic) => diagnostic,
        // The provider is compiled out of this build.
        AppError::ProviderUnavailable { .. } => executor_failure(Code::Unsupported),
        // The start gate, the privacy mode, or a wire skin not admitted.
        _ => executor_failure(Code::PolicyBlocked),
    }
}

/// The honest terminal error for a route with no blocking implementation.
///
/// `route.aws_bedrock` used to be dispatched at `projection_api` / `chat_api`
/// while `api_config_from_runtime_settings` returns `None` for it, so the user saw
/// "API LLM client is not configured" — a diagnostic about the wrong client.
fn no_blocking_route_error(route: &AuthorizedRoute) -> ProjectionGenerationError {
    ProjectionGenerationError::before_call(
        Cause::RouteRefused,
        format!(
            "{} has no blocking route; this provider serves streaming chat only",
            route.id()
        ),
    )
}

/// Terminal for a model reply that never became a valid patch, on any route.
fn unusable_reply() -> String {
    executor_failure(Code::InvalidResponse).to_string()
}

/// A job's client refused before its call: replaced by a settings save, or
/// its slot poisoned.
fn client_refused(refused: SendRefused) -> ProjectionGenerationError {
    ProjectionGenerationError::before_call(
        Cause::ClientRefused,
        executor_failure(refused.report()).to_string(),
    )
}

/// A job's client points outside the route it was authorized for.
fn route_refused(error: String) -> ProjectionGenerationError {
    ProjectionGenerationError::before_call(Cause::RouteRefused, error)
}

/// The wire outcome of a local engine's completed answer. `usage` is the
/// engine's own count of the whole call, when it gave one; it reports no
/// split between prompt and completion.
fn local_wire(grade: ConstrainedDecodingGrade, total_tokens: Option<u32>) -> WireOutcome {
    WireOutcome {
        usage: total_tokens.map(|total| ReportedTokenUsage {
            total: Some(total),
            ..ReportedTokenUsage::default()
        }),
        ..WireOutcome::plain(TerminalStatus::Completed, grade)
    }
}

/// Terminal for a job no worker answered: the worker thread never started, or
/// it dropped the reply channel.
fn no_worker_reply() -> RuntimeDiagnostic {
    executor_failure(Code::Internal)
}

/// One route's completion and its trusted transport metadata.
pub(crate) struct ProjectionBackendOutput {
    pub(crate) raw_json: String,
    /// The route id stamped by trusted code, refined from the job's client config.
    pub(crate) route_id: &'static str,
    /// The registry provider id the route was authorized against (ADR-0033).
    pub(crate) provider_id: &'static str,
    pub(crate) wire_skin: &'static str,
    /// The SERVED model when the response reported one, else the requested id —
    /// which of those it is, is recorded in `model_source`, never guessed.
    pub(crate) model: String,
    pub(crate) model_source: ModelIdentitySource,
    /// Where the model ran: the endpoint the client dialled decides.
    pub(crate) model_placement: ModelPlacement,
    pub(crate) tokens_used: u32,
    pub(crate) wire: WireOutcome,
    pub(crate) completion_budget_clamped: bool,
}

impl std::fmt::Debug for ProjectionBackendOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectionBackendOutput")
            .field("tokens_used", &self.tokens_used)
            .finish_non_exhaustive()
    }
}

impl ProjectionBackendOutput {
    fn route_record(&self) -> RouteRecord {
        RouteRecord {
            route_id: self.route_id.to_string(),
            provider_id: self.provider_id.to_string(),
            wire_skin: self.wire_skin.to_string(),
            terminal_status: self.wire.terminal_status,
            retry_class: retry_class_for_terminal_status(self.wire.terminal_status),
            constrained_decoding: self.wire.constrained_decoding,
            completion_budget_clamped: self.completion_budget_clamped,
            served_upstream_provider: self.wire.served_upstream_provider.clone(),
        }
    }
}

/// Per-call context for stable-prefix prompt caching (ADR-0025 §2d / seed
/// audio-graph-d77e) plus the projection kind. Only cache-capable providers
/// (OpenRouter → Anthropic passthrough) act on the cache hint, and only the
/// schema-constrained paths read `kind` (to pick the strict schema — seed
/// audio-graph-a324).
#[derive(Clone)]
struct ProjectionCacheContext {
    session_id: String,
    /// Index of the last stable-prefix message the `cache_control` breakpoint
    /// rides on (immutable system + append-only stable-context blocks).
    cache_breakpoint_message_index: usize,
    /// Which projection kind this job is, so the constrained paths can request
    /// the kind-scoped strict output schema.
    kind: ProjectionKind,
    /// The data classes the prompt carries, minted into every call's proof
    /// and recorded on its receipt: a Notes prompt that renders the document
    /// outline carries `Notes` as well as the transcript.
    data_classes: Vec<audio_graph_provider_contract::DataClass>,
}

impl ProjectionCacheContext {
    /// A (session, route)-scoped hint. Keyed on the stamped route id so a summary
    /// or prefix computed for one vendor's tokenizer is never reused for another.
    fn hint_for(&self, route_id: &str) -> crate::llm::openrouter::PromptCacheHint {
        crate::llm::openrouter::PromptCacheHint {
            cache_breakpoint_message_index: self.cache_breakpoint_message_index,
            cache_key: format!("{}::{}", self.session_id, route_id),
        }
    }
}

/// Dispatch one projection-patch job and report the route it actually reached
/// alongside the outcome (seeds audio-graph-862c / audio-graph-7da4: the
/// failure ledger must be able to name that route, not the session-start
/// snapshot). `run_projection_patch_dispatch` does the real work and takes an
/// out-param for the attempted identity so `?` still works inside it.
///
/// That identity is written through `attempted_route`, which the job's caller
/// also holds, so it outlives a worker that ends before this returns.
#[allow(clippy::too_many_arguments)]
fn run_projection_patch(
    handles: &BackendHandles,
    provider: &LlmProvider,
    job: &ProjectionJob,
    ledger: &TranscriptLedger,
    snapshot: ProjectionContext<'_>,
    sequence: u64,
    created_at_ms: u64,
    attempted_route: &Mutex<Option<AttemptedRouteIdentity>>,
    usage: &Mutex<ProjectionJobUsage>,
    speaker_repair_budget: &mut SpeakerRepairBudget,
) -> ProjectionPatchAttempt {
    // Held for the whole dispatch: the caller reads the stamp and the usage
    // tally only after this job is answered or its worker has ended.
    let mut attempted_route = attempted_route.lock().unwrap_or_else(|e| e.into_inner());
    let mut usage = usage.lock().unwrap_or_else(|e| e.into_inner());
    let mut prompt_staleness = None;
    let outcome = run_projection_patch_dispatch(
        handles,
        provider,
        job,
        ledger,
        snapshot,
        sequence,
        created_at_ms,
        &mut attempted_route,
        speaker_repair_budget,
        &mut prompt_staleness,
        &mut usage,
    );
    ProjectionPatchAttempt {
        prompt_staleness,
        outcome,
        attempted_route: *attempted_route,
        usage: *usage,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_projection_patch_dispatch(
    handles: &BackendHandles,
    provider: &LlmProvider,
    job: &ProjectionJob,
    ledger: &TranscriptLedger,
    snapshot: ProjectionContext<'_>,
    sequence: u64,
    created_at_ms: u64,
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    speaker_repair_budget: &mut SpeakerRepairBudget,
    prompt_staleness: &mut Option<crate::projections::ProjectionBasisStaleness>,
    usage: &mut ProjectionJobUsage,
) -> Result<ProjectionPatchOutcome, ProjectionGenerationError> {
    let route = authorize_and_budget_route_dispatch(handles, provider).map_err(|error| {
        ProjectionGenerationError::before_call(Cause::RouteRefused, error.to_string())
    })?;
    // Live-notes snapshot wiring (seed audio-graph-253c part 2): `notes` is
    // whatever the caller cloned under `AppState`'s
    // `materialized_projection_state` lock at job-spawn time
    // (`ProjectionRuntimeHandle::materialized_notes_snapshot_for_session`),
    // threaded all the way down through `LlmJob::ProjectionPatch` ->
    // `generate_projection_patch` -> here. `None` means either a Graph-kind
    // job (which never renders the notes block) or a Notes-kind caller that
    // could not confirm the snapshot belonged to this job's own session — in
    // both cases the Notes-kind prompt OMITS the "Document outline" block
    // entirely instead of asserting a false "(no sections yet)": an empty
    // snapshot is indistinguishable from a real empty session and would
    // license the model to mint ids as if none existed, which is the same
    // overwrite-storm failure mode this seed exists to fix.
    let messages = projection_patch_prompt_messages(job, ledger, snapshot).map_err(|e| {
        let cause = match &e {
            ProjectionPatchDraftError::StaleBasis { staleness } => {
                *prompt_staleness = Some(staleness.clone());
                Cause::StaleBasis
            }
            // Listed, not wildcarded: a new variant must be classified here.
            ProjectionPatchDraftError::SpeakerReference { .. }
            | ProjectionPatchDraftError::InvalidJson { .. }
            | ProjectionPatchDraftError::MissingBasisSpan { .. }
            | ProjectionPatchDraftError::MissingBasisSummarizedPrefix { .. }
            | ProjectionPatchDraftError::InvalidConfidence { .. }
            | ProjectionPatchDraftError::WrongOperationKind { .. }
            | ProjectionPatchDraftError::EmptyOperationField { .. }
            | ProjectionPatchDraftError::DuplicateOperationId { .. }
            | ProjectionPatchDraftError::InvalidGraphEdgeWeight { .. }
            | ProjectionPatchDraftError::InvalidGraphEdgeWeightDelta { .. }
            | ProjectionPatchDraftError::InvalidGraphSplitReplacementCount { .. }
            | ProjectionPatchDraftError::DuplicateGraphSplitReplacementId { .. }
            | ProjectionPatchDraftError::ClaimEvidenceRefused { .. }
            | ProjectionPatchDraftError::DerivedOnlyOperation { .. } => Cause::PromptBuildFailed,
        };
        ProjectionGenerationError::before_call(cause, e.to_string())
    })?;
    let cache_context = ProjectionCacheContext {
        session_id: job.session_id.clone(),
        cache_breakpoint_message_index:
            crate::projection_llm::PROJECTION_STABLE_PREFIX_MESSAGE_COUNT.saturating_sub(1),
        kind: job.kind.clone(),
        // The same condition under which the prompt renders the outline.
        data_classes: crate::llm::provider::projection_data_classes(
            job.kind == ProjectionKind::Notes && snapshot.notes.is_some(),
        ),
    };

    run_projection_patch_on_route(
        |messages, dispatch| {
            projection_on_route(
                handles,
                &route,
                messages,
                &cache_context,
                attempted_route,
                dispatch,
            )
        },
        &messages,
        job,
        ledger,
        snapshot,
        sequence,
        created_at_ms,
        speaker_repair_budget,
        usage,
    )
}

/// Dispatch a projection prompt on one authorized route.
///
/// `attempted_route` is stamped by whichever backend function below resolves
/// the route the job's client reaches, before that function's fallible
/// network/engine call — so a subsequent `Err` still leaves the caller able to
/// name the route that was actually reached. Left `None` when this returns
/// before that route resolves (client not configured, or a client pointed
/// outside the authorized provider and refused by
/// `AuthorizedRoute::refine_within_authorization`); in both cases nothing was
/// dialled, so the caller's snapshot-derived fallback is correct there.
///
/// This function runs twice per patch attempt (draft, then same-route repair
/// — see `run_projection_patch_on_route` below), each time against the SAME
/// `attempted_route` out-param and the same `handles`. Both dials send from
/// the job's one client, so they resolve and stamp the same identity.
fn projection_on_route(
    handles: &BackendHandles,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    cache: &ProjectionCacheContext,
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    dispatch: &CallDispatch,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    handles.projection(route, messages, cache, attempted_route, dispatch)
}

/// Whether one model call's request was sent: written by the dial where the
/// request leaves (the HTTP transport's report of a send, or the local
/// engine's invocation), read by the call's tally. A call refused or timed
/// out before any send leaves it unset.
#[derive(Default)]
pub(crate) struct CallDispatch(std::cell::Cell<bool>);

impl CallDispatch {
    pub(crate) fn mark_sent(&self) {
        self.0.set(true);
    }

    fn was_sent(&self) -> bool {
        self.0.get()
    }
}

/// Marks a dial's call sent when the dial ends, by returning or by
/// unwinding, if its client handed a request to the transport since the
/// dial began. The client is the job's own copy, so its count moves only
/// with this job's sends.
struct MarkSentOnDrop<'a> {
    dispatch: &'a CallDispatch,
    sent_before: u64,
    requests_sent: &'a dyn Fn() -> u64,
}

impl<'a> MarkSentOnDrop<'a> {
    fn new(dispatch: &'a CallDispatch, requests_sent: &'a dyn Fn() -> u64) -> Self {
        Self {
            dispatch,
            sent_before: requests_sent(),
            requests_sent,
        }
    }
}

impl Drop for MarkSentOnDrop<'_> {
    fn drop(&mut self) {
        if (self.requests_sent)() > self.sent_before {
            self.dispatch.mark_sent();
        }
    }
}

/// Counts one call in the job's tally when the call ends, by returning or by
/// unwinding, if its request was sent.
struct CallTally<'a> {
    usage: &'a mut ProjectionJobUsage,
    phase: ProjectionCallPhase,
    dispatch: CallDispatch,
}

impl Drop for CallTally<'_> {
    fn drop(&mut self) {
        if self.dispatch.was_sent() {
            self.usage.record_call(self.phase);
        }
    }
}

/// Per-session state, independent of route and wire format.
#[derive(Default)]
pub(crate) struct SpeakerRepairBudget {
    failed_repairs: u8,
}

impl SpeakerRepairBudget {
    const LIMIT: u8 = 3;

    fn suspended(&self) -> bool {
        self.failed_repairs >= Self::LIMIT
    }

    fn record(&mut self, stored_faults: u32) {
        if self.suspended() {
            return;
        }
        if stored_faults == 0 {
            self.failed_repairs = 0;
        } else {
            self.failed_repairs += 1;
            if self.suspended() {
                log::debug!("speaker_ref_repair_suspended");
            }
        }
    }
}

/// Draft → terminal-status check → validate → **same-route** repair → validate.
///
/// `run` is invoked with the draft prompt and, if the draft fails validation, with
/// the repair prompt. It closes over ONE authorized route, so the repair
/// structurally cannot reach a second provider — that is the removal ADR-0038
/// requires, expressed as the absence of a second candidate rather than as a rule.
///
/// Every call `run` makes is counted in `usage` as it ends, returning or
/// unwinding, if `run` marked its request sent in the [`CallDispatch`] it is
/// given (an answer is proof of a send) (#613). The token counts of every
/// reply that carried them are added, a reply that failed validation
/// included, and every failure carries its closed cause and the step it came
/// from (#614).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_projection_patch_on_route(
    mut run: impl FnMut(
        &[ChatMessage],
        &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError>,
    messages: &[ChatMessage],
    job: &ProjectionJob,
    ledger: &TranscriptLedger,
    snapshot: ProjectionContext<'_>,
    sequence: u64,
    created_at_ms: u64,
    speaker_repair_budget: &mut SpeakerRepairBudget,
    usage: &mut ProjectionJobUsage,
) -> Result<ProjectionPatchOutcome, ProjectionGenerationError> {
    let mut call = |phase: ProjectionCallPhase, messages: &[ChatMessage]| {
        let tally = CallTally {
            usage: &mut *usage,
            phase,
            dispatch: CallDispatch::default(),
        };
        match run(messages, &tally.dispatch) {
            Ok(output) => {
                tally.dispatch.mark_sent();
                tally.usage.record_report(output.wire.usage);
                Ok(output)
            }
            Err(error) => {
                tally.usage.record_report(error.reported_usage());
                Err(error.in_phase(phase))
            }
        }
    };
    let output = call(ProjectionCallPhase::Draft, messages)?;
    ensure_usable_completion(&output)
        .map_err(|error| error.in_phase(ProjectionCallPhase::Draft))?;

    let notes = job.kind == ProjectionKind::Notes;
    let first_policy = if notes && speaker_repair_budget.suspended() {
        SpeakerFaultPolicy::Clamp
    } else {
        SpeakerFaultPolicy::Repair
    };
    let build = |output: &ProjectionBackendOutput, policy, repair| {
        build_projection_from_output(
            output,
            job,
            ledger,
            snapshot,
            sequence,
            created_at_ms,
            policy,
            repair,
        )
    };
    let first_error = match build(&output, first_policy, false) {
        Ok(mut first) => {
            if notes && first.speaker_fault_count == 0 {
                speaker_repair_budget.record(0);
            }
            first.speaker_diagnostics.first_draft_kept = u32::from(first.speaker_fault_count > 0);
            return Ok(projection_outcome(first, output.tokens_used));
        }
        Err(error) => error,
    };
    let speaker_fault = matches!(
        first_error,
        ProjectionPatchDraftError::SpeakerReference { .. }
    );
    let mut tokens_used = output.tokens_used;
    let mut repair_called = false;
    let repair = (|| {
        let repair_messages = projection_patch_repair_prompt_messages(
            job,
            ledger,
            snapshot,
            &output.raw_json,
            &first_error,
        )
        .map_err(|e| {
            ProjectionGenerationError::before_call(Cause::RepairPromptFailed, e.to_string())
                .in_phase(ProjectionCallPhase::Repair)
        })?;
        repair_called = true;
        let repair_output = call(ProjectionCallPhase::Repair, &repair_messages)?;
        tokens_used = tokens_used.saturating_add(repair_output.tokens_used);
        ensure_usable_completion(&repair_output)
            .map_err(|error| error.in_phase(ProjectionCallPhase::Repair))?;
        // Draft diagnostics are for prompting only. They may contain a
        // model-selected id or parser text and must stop at this boundary.
        build(&repair_output, SpeakerFaultPolicy::Clamp, true).map_err(|_| {
            ProjectionGenerationError::before_call(Cause::RepairExhausted, unusable_reply())
                .in_phase(ProjectionCallPhase::Repair)
        })
    })();

    if !speaker_fault {
        return repair.map(|patch| projection_outcome(patch, tokens_used));
    }
    let mut first = build(&output, SpeakerFaultPolicy::Clamp, false).map_err(|_| {
        ProjectionGenerationError::before_call(Cause::DraftUnusable, unusable_reply())
            .in_phase(ProjectionCallPhase::Draft)
    })?;
    first.speaker_diagnostics.first_draft_kept = 1;
    let mut selected = match repair {
        Ok(repair)
            if repair.speaker_fault_count < first.speaker_fault_count
                && repair.preserves_operations_of(&first) =>
        {
            repair
        }
        _ => first,
    };
    if repair_called {
        speaker_repair_budget.record(selected.speaker_fault_count);
        selected.speaker_diagnostics.speaker_repairs = 1;
    }
    Ok(projection_outcome(selected, tokens_used))
}

/// Reject a non-`Completed` terminal status **before** the JSON parse.
///
/// This is what stops ADR-0038 defect 1 from re-manifesting: a `Truncated`
/// response used to fail as invalid JSON and enter the repair path, which embeds
/// the truncated draft in a new prompt. Per ADR-0038 sub-decision 4 a truncation
/// must not auto-spend a larger-budget attempt either — a larger declared
/// `max_completion_tokens` also raises the Cerebras pre-generation rate-limit
/// charge (ADR-0038:219-225), so the "safe" retry makes a 429 more likely.
///
/// Where a truncated INCREMENTAL patch finally rests is genuinely unresolved:
/// ADR-0035's `Finalization Blocked` is per-Session post-stop and does not exist
/// in this runtime, and the stalled-lane behaviour is `audio-graph-3b48`'s. This
/// function ships the classification and the no-larger-budget guarantee; it does
/// not invent a resting state.
fn ensure_usable_completion(
    output: &ProjectionBackendOutput,
) -> Result<(), ProjectionGenerationError> {
    let Some(cause) = Cause::for_terminal_status(output.wire.terminal_status) else {
        log::debug!(
            "Projection patch route output: route={}, provider={}, model_source={:?}, \
             constrained_decoding={:?}",
            output.route_id,
            output.provider_id,
            output.model_source,
            output.wire.constrained_decoding
        );
        return Ok(());
    };
    let record = output.route_record();
    Err(ProjectionGenerationError::before_call(
        cause,
        format!(
            "projection route attempt is not a usable completion: route={} terminal_status={} \
             retry_class={}",
            record.route_id,
            output.wire.terminal_status.as_str(),
            record
                .retry_class
                .map(|class| format!("{class:?}"))
                .unwrap_or_else(|| "none".to_string())
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_projection_from_output(
    output: &ProjectionBackendOutput,
    job: &ProjectionJob,
    ledger: &TranscriptLedger,
    snapshot: ProjectionContext<'_>,
    sequence: u64,
    created_at_ms: u64,
    policy: SpeakerFaultPolicy,
    repair: bool,
) -> Result<TrustedProjectionPatch, ProjectionPatchDraftError> {
    let prompt_id = match (&job.kind, repair) {
        (ProjectionKind::Notes, false) => NOTES_PROJECTION_PATCH_PROMPT_ID,
        (ProjectionKind::Notes, true) => NOTES_PROJECTION_PATCH_REPAIR_PROMPT_ID,
        (ProjectionKind::Graph, false) => PROJECTION_PATCH_PROMPT_ID,
        (ProjectionKind::Graph, true) => PROJECTION_PATCH_REPAIR_PROMPT_ID,
    };
    let route_key = output.route_id.replace('.', "_");
    let llm_request_id = if repair {
        format!("{}:{}:{}:repair", job.id, route_key, sequence)
    } else {
        format!("{}:{}:{}", job.id, route_key, sequence)
    };
    trusted_projection_patch_from_model_json(
        &output.raw_json,
        job,
        ledger,
        snapshot,
        ProjectionPatchBuildContext {
            sequence,
            llm_request_id,
            provider: output.provider_id.to_string(),
            model: output.model.clone(),
            model_source: output.model_source,
            model_placement: Some(output.model_placement),
            route_id: Some(output.route_id.to_string()),
            route: Some(output.route_record()),
            prompt_id: prompt_id.to_string(),
            created_at_ms,
        },
        policy,
    )
}

fn projection_outcome(trusted: TrustedProjectionPatch, tokens_used: u32) -> ProjectionPatchOutcome {
    ProjectionPatchOutcome {
        patch: trusted.patch,
        tokens_used,
        no_op_filtered_count: trusted.no_op_filtered_count,
        speaker_diagnostics: trusted.speaker_diagnostics,
    }
}

// ---------------------------------------------------------------------------
// Per-backend route attempts
// ---------------------------------------------------------------------------

/// Re-resolve and stamp the route from the job's `ApiClient` config.
///
/// `AuthorizedRoute` was minted from the job's `LlmProvider` **snapshot**, but
/// the client is a copy of the shared one that
/// `sync_llm_api_client_from_settings_cache` rebuilds on every settings save,
/// taken when the job entered the executor. Resolving again here is what makes
/// the stamp true and the gate current.
fn api_route_for_client(
    route: &AuthorizedRoute,
    client: &ApiClient,
) -> Result<&'static crate::llm::route::RouteDescriptor, String> {
    route.refine_within_authorization(route_for_api_endpoint(&client.config().endpoint))
}

/// Re-resolve and stamp the route from the job's `OpenRouterClient` config. This
/// is where `route.openrouter` sharpens into `route.cerebras_via_openrouter`: the
/// routing policy reaches this layer only through `OpenRouterConfig`, and both
/// routes gate on `llm.openrouter`, so the refinement cannot widen egress.
///
/// `pub(crate)` (not private) so `openrouter::tests::live_openrouter_routed_smoke`
/// can dispatch through the EXACT function production traffic uses
/// (audio-graph-8772, Wave 4) instead of re-deriving an equivalent call from
/// `route_for_openrouter_policy` alone — the live smoke exercises the same
/// `AuthorizedRoute` + refinement gate `executor.rs` itself runs, not a
/// parallel approximation of it.
pub(crate) fn openrouter_route_for_client(
    route: &AuthorizedRoute,
    client: &OpenRouterClient,
) -> Result<&'static crate::llm::route::RouteDescriptor, String> {
    let config = client.config();
    route.refine_within_authorization(route_for_openrouter_policy(
        config.routing_policy.as_ref(),
        config.provider_order.as_deref(),
    ))
}

/// Stamp a resolved attempt into the shared out-param, folding it with
/// whatever the first dial already stamped rather than overwriting it.
///
/// `run_projection_patch_on_route` invokes the backend function below twice
/// on the SAME `attempted_route` — once for the draft, once for the
/// same-route repair. Both dials send from the job's one client, so they
/// resolve the same identity and the fold changes nothing. It stays a fold so
/// a stamp can only widen: `AttemptedRouteIdentity::fold` keeps the max-egress
/// identity.
fn stamp_attempted_route(
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    identity: AttemptedRouteIdentity,
) {
    *attempted_route = Some(match attempted_route.take() {
        Some(previous) => previous.fold(identity),
        None => identity,
    });
}

/// The admitted client an executor job's HTTP provider sends from. A
/// provider built from a streaming request's snapshot has no job client.
fn job_client<T: crate::llm::provider::JobClient>(
    target: &HttpTarget<T>,
) -> Result<Option<&T>, SendRefused> {
    match target {
        HttpTarget::Admitted(client) => client.get(),
        HttpTarget::Request { .. } => Ok(None),
    }
}

fn job_client_copy<T: crate::llm::provider::JobClient>(target: &HttpTarget<T>) -> Option<&T> {
    match target {
        HttpTarget::Admitted(client) => client.copy(),
        HttpTarget::Request { .. } => None,
    }
}

fn job_client_approved<T: crate::llm::provider::JobClient>(
    target: &HttpTarget<T>,
    approved: &crate::llm::provider::ApprovedClient<T>,
) -> Result<(), SendRefused> {
    match target {
        HttpTarget::Admitted(client) => client.is_approved(approved),
        HttpTarget::Request { .. } => Err(SendRefused::Replaced),
    }
}

/// The receipt template for one transcript-bearing HTTP call, from a proof
/// minted with the job client's own content policy. A blocked policy fails
/// here, before any request is built, with the same closed value the client's
/// own gate reports; its refusal is recorded as a receipt that moved nothing.
fn transcript_call_template(
    provider: &dyn RoutedLlm,
    data_classes: &[audio_graph_provider_contract::DataClass],
    template: impl FnOnce(&audio_graph_provider_contract::AuthorizedDispatch) -> LlmReceiptTemplate,
) -> Result<LlmReceiptTemplate, HttpFailure> {
    match provider.mint(data_classes) {
        Ok(auth) => Ok(template(&auth)),
        Err(diagnostic) => {
            record_receipt(&unminted_receipt(&provider.capabilities(), diagnostic));
            Err(HttpFailure::new(Code::PolicyBlocked, INFERENCE))
        }
    }
}

/// Run one wire call and record its receipt.
///
/// Exactly one receipt for each wire attempt however the call ends: a call
/// that unwinds after its client handed a request to the transport is
/// recorded by [`ReceiptOnUnwind`], each earlier attempt with its own receipt
/// and the attempt that unwound as sent, with a closed `internal` diagnostic
/// and unknown usage, when it reached the transport.
fn metered_wire<T>(
    template: &LlmReceiptTemplate,
    requests_sent: &dyn Fn() -> u64,
    call: impl FnOnce() -> Result<T, HttpFailure>,
    evidence: impl Fn(&T) -> (Option<String>, UsageReport),
) -> Result<T, HttpFailure> {
    let mut guard = ReceiptOnUnwind::new(template, requests_sent);
    let (result, receipt) = metered(template, requests_sent, call, evidence);
    guard.recorded = true;
    record_receipt(&receipt);
    result
}

/// Records the receipts of a wire call that unwound before its own receipt
/// was recorded: the earlier attempts the call reported through
/// [`crate::llm::http_diag::wire_attempts`], then the attempt that unwound,
/// as sent if it reached the transport. A call that reported nothing falls
/// back to the client's own send counter.
struct ReceiptOnUnwind<'a> {
    template: &'a LlmReceiptTemplate,
    requests_sent: &'a dyn Fn() -> u64,
    sent_before: u64,
    recorded: bool,
}

impl<'a> ReceiptOnUnwind<'a> {
    fn new(template: &'a LlmReceiptTemplate, requests_sent: &'a dyn Fn() -> u64) -> Self {
        // An unwind an earlier call left behind is not this call's.
        let _ = crate::llm::http_diag::wire_attempts::take_unwound();
        Self {
            template,
            requests_sent,
            sent_before: requests_sent(),
            recorded: false,
        }
    }
}

impl Drop for ReceiptOnUnwind<'_> {
    fn drop(&mut self) {
        let unwound = crate::llm::http_diag::wire_attempts::take_unwound();
        if self.recorded {
            return;
        }
        let internal = || Some(executor_failure(Code::Internal));
        let counted = (self.requests_sent)() > self.sent_before;
        match unwound {
            // The observed call unwound: each earlier attempt it reported (a
            // followed redirect, a retried failure) was sent and gets its own
            // receipt; the attempt that unwound is classified by its own
            // send, as `metered` classifies a returned one.
            Some(observed) => {
                let single_attempt = observed.earlier.is_empty();
                for (diagnostic, usage) in observed.earlier {
                    record_receipt(&self.template.sent(
                        None,
                        crate::llm::provider::usage_from_wire(usage),
                        diagnostic,
                    ));
                }
                if observed.final_sent || (single_attempt && counted) {
                    record_receipt(&self.template.sent(None, UsageReport::default(), internal()));
                } else if !single_attempt {
                    record_receipt(&self.template.not_sent(executor_failure(Code::Internal)));
                }
            }
            None if counted => {
                record_receipt(&self.template.sent(None, UsageReport::default(), internal()));
            }
            None => {}
        }
    }
}

/// The receipt template for an in-process engine call. Minting cannot fail
/// for an in-process route: nothing leaves the process.
fn local_call_template(
    provider: &dyn RoutedLlm,
    data_classes: &[audio_graph_provider_contract::DataClass],
    model: &str,
) -> Option<LlmReceiptTemplate> {
    provider.mint(data_classes).ok().map(|auth| {
        LlmReceiptTemplate::from_dispatch(
            &auth,
            "in_process",
            Some(model.to_string()),
            Some(ModelPlacement::Local),
        )
    })
}

/// Record an in-process engine call's receipt once the engine was invoked.
fn record_local_call(
    template: Option<&LlmReceiptTemplate>,
    total_tokens: Option<u32>,
    failure: Option<RuntimeDiagnostic>,
) {
    if let Some(template) = template {
        let usage = UsageReport {
            total_tokens: total_tokens.map(u64::from),
            ..UsageReport::default()
        };
        let receipt: DataMovementReceipt = template.sent(None, usage, failure);
        record_receipt(&receipt);
    }
}

fn projection_api(
    provider: &OpenAiCompatLlm,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    cache: &ProjectionCacheContext,
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    dispatch: &CallDispatch,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    let client = job_client(&provider.target)
        .map_err(|refused| {
            record_client_refusal(provider, refused);
            client_refused(refused)
        })?
        .ok_or_else(|| {
            ProjectionGenerationError::before_call(
                Cause::ClientUnavailable,
                "API LLM client is not configured",
            )
        })?;
    let live = api_route_for_client(route, client).map_err(route_refused)?;
    let template = transcript_call_template(provider, &cache.data_classes, |auth| {
        provider.template(auth)
    })?;
    // Stamped from the job's client endpoint once a transport attempt passed
    // admission, and whatever the attempt's outcome, so a failure still names
    // the route actually dialled rather than the (possibly stale)
    // session-start snapshot `route` was minted from (seeds audio-graph-862c /
    // audio-graph-7da4). An attempt that admission refused dialled nothing,
    // and stamps nothing.
    let _stamp = StampOnAdmission {
        attempted_route,
        identity: AttemptedRouteIdentity::for_route(live, Some(&client.config().endpoint)),
        admitted: &|| client.attempt_was_admitted(),
    };
    let requests_sent = || client.requests_sent();
    let _sent = MarkSentOnDrop::new(dispatch, &requests_sent);
    projection_api_dial(route, live, client, messages, cache, &template)
}

/// Writes a dial's route stamp when the dial ends, by returning or by
/// unwinding, if a transport attempt from the job's client passed admission
/// by then: content may have left the machine even if the dial never returns.
struct StampOnAdmission<'a> {
    attempted_route: &'a mut Option<AttemptedRouteIdentity>,
    identity: AttemptedRouteIdentity,
    admitted: &'a dyn Fn() -> bool,
}

impl Drop for StampOnAdmission<'_> {
    fn drop(&mut self) {
        if (self.admitted)() {
            stamp_attempted_route(self.attempted_route, self.identity);
        }
    }
}

fn projection_api_dial(
    route: &AuthorizedRoute,
    live: &'static crate::llm::route::RouteDescriptor,
    client: &ApiClient,
    messages: &[ChatMessage],
    cache: &ProjectionCacheContext,
    template: &LlmReceiptTemplate,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    let requested_model = client.config().model.clone();
    let requests_sent = || client.requests_sent();
    let send = |form: RequestOutputForm| {
        metered_wire(
            template,
            &requests_sent,
            // On the executor's own thread: it waits for the request on the
            // shared runtime, and sees the attempts it reports.
            || {
                crate::shared_runtime::block_on(
                    client.chat_completion_with_wire_outcome(prompt_tuples(messages), form),
                )
            },
            wire_evidence,
        )
    };

    // Route-driven, not host-substring-driven: an endpoint whose row declares
    // `GuaranteedConstrained` (direct Cerebras) requests its documented strict
    // schema. `prefers_vllm_structured_outputs()` stays the ONE endpoint
    // heuristic, and it selects only the vLLM-specific body field.
    let constrained_form = match live.capability.constrained_decoding {
        ConstrainedDecodingGrade::GuaranteedConstrained => {
            Some(RequestOutputForm::StrictJsonSchema {
                name: "projection_patch".to_string(),
                schema: projection_patch_strict_json_schema(&cache.kind),
            })
        }
        _ if client.prefers_vllm_structured_outputs() => {
            Some(RequestOutputForm::VllmStructuredOutputs {
                schema: projection_patch_draft_json_schema().map_err(|error| {
                    ProjectionGenerationError::before_call(Cause::RequestBuildFailed, error)
                })?,
            })
        }
        _ => None,
    };

    let (raw_json, tokens_used, wire) = match constrained_form {
        Some(form) => match send(form) {
            Ok(result) => result,
            // A missing model (404) is not a refused schema; only OpenRouter
            // reads a 404 as "no provider for this model takes the schema".
            // Any 400 or 422 still resends once, for the reason given at the
            // extraction downgrade in `api_client.rs`.
            Err(error) if error.schema_rejection == Some(SchemaRejection::Request) => {
                // A MODE downgrade on the SAME route, recorded rather than only
                // logged: the returned `WireOutcome` carries `Unconstrained`.
                log::warn!(
                    "constrained projection output rejected on {} (falling back to JSON mode on \
                     the same route): {error}",
                    live.id
                );
                send(RequestOutputForm::JsonObject)?
            }
            Err(error) => return Err(error.into()),
        },
        None => send(RequestOutputForm::JsonObject)?,
    };

    Ok(projection_output_from_wire(
        route,
        live,
        raw_json,
        requested_model,
        tokens_used,
        wire,
        &client.config().endpoint,
    ))
}

fn projection_openrouter(
    provider: &OpenRouterLlm,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    cache: &ProjectionCacheContext,
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    dispatch: &CallDispatch,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    let client = job_client(&provider.target)
        .map_err(|refused| {
            record_client_refusal(provider, refused);
            client_refused(refused)
        })?
        .ok_or_else(|| {
            ProjectionGenerationError::before_call(
                Cause::ClientUnavailable,
                "OpenRouter client is not configured",
            )
        })?;
    let live = openrouter_route_for_client(route, client).map_err(route_refused)?;
    let template = transcript_call_template(provider, &cache.data_classes, |auth| {
        provider.template(auth)
    })?;
    // OpenRouter has no loopback deployment, so unlike the API route above no
    // endpoint string is needed to know this is remote. Stamped as there:
    // once a transport attempt passed admission, on return or unwind.
    let _stamp = StampOnAdmission {
        attempted_route,
        identity: AttemptedRouteIdentity::for_route(live, None),
        admitted: &|| client.attempt_was_admitted(),
    };
    let requests_sent = || client.requests_sent();
    let _sent = MarkSentOnDrop::new(dispatch, &requests_sent);
    projection_openrouter_dial(route, live, client, messages, cache, &template)
}

fn projection_openrouter_dial(
    route: &AuthorizedRoute,
    live: &'static crate::llm::route::RouteDescriptor,
    client: &OpenRouterClient,
    messages: &[ChatMessage],
    cache: &ProjectionCacheContext,
    template: &LlmReceiptTemplate,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    let requested_model = client.config().model.clone();
    // Stable-prefix prompt caching (ADR-0025 §2d / seed audio-graph-d77e): mark
    // the cache breakpoint on the stable prefix and route this session's turns to
    // the same cache-warm machine via a (session, route) key. The request output
    // form is orthogonal to the cache hint, so both paths below route identically.
    let hint = cache.hint_for(live.id);
    let requests_sent = || client.requests_sent();
    let send = |form: &RequestOutputForm| {
        metered_wire(
            template,
            &requests_sent,
            || {
                crate::shared_runtime::block_on(client.chat_completion_diagnostic(
                    prompt_tuples(messages),
                    form,
                    Some(hint.clone()),
                ))
            },
            wire_evidence,
        )
    };

    // Prefer OpenRouter structured outputs (with provider.require_parameters=true
    // so routing only picks a schema-capable provider) so the model is constrained
    // to the projection-patch schema at generation time (seed audio-graph-a324).
    //
    // On a schema rejection (400/404/422-class) we downgrade to JSON mode for THIS
    // call, on the SAME route. We only cache the model as schema-unsupported on a
    // model-level signal (404 = require_parameters found no provider for the model
    // that supports the schema); a 400/422 came from a routed-to provider that DID
    // advertise support and is schema-specific, so caching it would wrongly demote
    // a schema-capable model to JSON mode for the whole session (Codex P2).
    if !openrouter_schema_unsupported(&requested_model) {
        let form = RequestOutputForm::StrictJsonSchema {
            name: "projection_patch".to_string(),
            schema: projection_patch_strict_json_schema(&cache.kind),
        };
        match send(&form) {
            Ok((raw_json, tokens_used, wire)) => {
                return Ok(projection_output_from_wire(
                    route,
                    live,
                    raw_json,
                    requested_model,
                    tokens_used,
                    wire,
                    &client.config().base_url,
                ));
            }
            Err(e) if e.schema_rejection.is_some() => {
                if e.schema_rejection == Some(SchemaRejection::Model) {
                    log::warn!(
                        "OpenRouter structured projection output: no schema-capable provider for \
                         model (caching + falling back to JSON mode for the session): {e}"
                    );
                    note_openrouter_schema_unsupported(&requested_model);
                } else {
                    log::warn!(
                        "OpenRouter structured projection output rejected for this call (falling \
                         back to JSON mode; not caching — a schema-capable provider may serve the \
                         next call): {e}"
                    );
                }
                // fall through to JSON mode below, on the SAME route
            }
            Err(e) => return Err(e.into()),
        }
    }

    let (raw_json, tokens_used, wire) = send(&RequestOutputForm::JsonObject)?;
    Ok(projection_output_from_wire(
        route,
        live,
        raw_json,
        requested_model,
        tokens_used,
        wire,
        &client.config().base_url,
    ))
}

/// Assemble the route-stamped output. The route id and provider id come from
/// trusted code; `model` is the SERVED id when the response reported one, and
/// `model_source` records which it is so no reader can mistake a config echo for
/// served identity (ADR-0038 defect 3).
///
/// This is the one place a model id enters provenance, so it is where the rule
/// in `ipc_contract::model_id` is applied, by the endpoint the client dialled:
/// a model at an endpoint that cannot be on the user's own machine or network
/// keeps its hosted identifier, and any other shows a display name. A served
/// id was already handled where it was read. The requested id is the user's
/// own configuration, which for a local server is often the path of the model
/// file.
fn projection_output_from_wire(
    route: &AuthorizedRoute,
    live: &'static crate::llm::route::RouteDescriptor,
    raw_json: String,
    requested_model: String,
    tokens_used: u32,
    wire: WireOutcome,
    endpoint: &str,
) -> ProjectionBackendOutput {
    let (model, model_source) = match wire.served_model.clone() {
        Some(served) => (served, ModelIdentitySource::Served),
        None => (requested_model, ModelIdentitySource::Requested),
    };
    let model_placement = ModelPlacement::at(endpoint);
    let model = owned_model_id_for_place(model, model_placement.ran_remotely());
    ProjectionBackendOutput {
        raw_json,
        route_id: live.id,
        provider_id: live.provider_id,
        wire_skin: route.skin().as_str(),
        model,
        model_source,
        model_placement,
        tokens_used,
        wire,
        completion_budget_clamped: route.completion_budget_clamped(),
    }
}

fn projection_native(
    provider: &LocalLlamaLlm,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    data_classes: &[audio_graph_provider_contract::DataClass],
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    dispatch: &CallDispatch,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    // No live client to diverge from a snapshot here — the route is the
    // identity, known before any fallible call. Folded, not overwritten (see
    // `stamp_attempted_route`) — always a no-op fold since this route is
    // fixed for the whole job, but kept consistent with the other three
    // backend functions rather than a special-cased overwrite.
    stamp_attempted_route(
        attempted_route,
        AttemptedRouteIdentity::for_route(route.descriptor(), None),
    );
    let slot = provider.engine.as_ref().ok_or_else(|| {
        ProjectionGenerationError::before_call(Cause::ClientUnavailable, "Native LLM is not loaded")
    })?;
    let guard = slot
        .lock()
        .map_err(|e| ProjectionGenerationError::before_call(Cause::ClientRefused, e.to_string()))?;
    let engine = guard.resident.as_ref().ok_or_else(|| {
        ProjectionGenerationError::before_call(Cause::ClientUnavailable, "Native LLM is not loaded")
    })?;
    let template = local_call_template(
        provider,
        data_classes,
        crate::llm::provider::LOCAL_LLAMA_MODEL,
    );
    // The engine is invoked: the call is sent, whatever it returns.
    dispatch.mark_sent();
    let outcome = engine.chat(messages, "").map_err(|e| {
        record_local_call(template.as_ref(), None, Some(e.clone()));
        ProjectionGenerationError::local_engine(e.to_string())
    })?;
    record_local_call(template.as_ref(), Some(outcome.tokens_used), None);
    Ok(ProjectionBackendOutput {
        raw_json: outcome.text,
        route_id: route.id(),
        provider_id: route.provider_id(),
        wire_skin: route.skin().as_str(),
        // The in-process engine has no wire, so there is nothing to echo: the
        // loaded model IS the requested one, recorded as such.
        model: crate::llm::provider::LOCAL_LLAMA_MODEL.to_string(),
        model_source: ModelIdentitySource::Requested,
        model_placement: ModelPlacement::Local,
        tokens_used: outcome.tokens_used,
        wire: local_wire(
            ConstrainedDecodingGrade::Unconstrained,
            Some(outcome.tokens_used),
        ),
        completion_budget_clamped: route.completion_budget_clamped(),
    })
}

fn projection_mistralrs(
    provider: &RetiredMistralRsLlm,
    route: &AuthorizedRoute,
    messages: &[ChatMessage],
    data_classes: &[audio_graph_provider_contract::DataClass],
    attempted_route: &mut Option<AttemptedRouteIdentity>,
    dispatch: &CallDispatch,
) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
    // Folded, not overwritten (see `stamp_attempted_route`) — always a no-op
    // fold since this route is fixed for the whole job, but kept consistent
    // with the other three backend functions rather than a special-cased
    // overwrite.
    stamp_attempted_route(
        attempted_route,
        AttemptedRouteIdentity::for_route(route.descriptor(), None),
    );
    let not_loaded = || {
        ProjectionGenerationError::before_call(
            Cause::ClientUnavailable,
            "mistral.rs LLM is not loaded",
        )
    };
    let slot = provider.engine.as_ref().ok_or_else(not_loaded)?;
    let guard = MistralRsEngine::lock_for_inference(slot);
    let engine = guard.as_ref().ok_or_else(not_loaded)?;
    let template = local_call_template(
        provider,
        data_classes,
        crate::llm::provider::MISTRALRS_MODEL,
    );
    // The engine is invoked: the call is sent, whatever it returns. The
    // JSON-mode fallback below is the same call.
    dispatch.mark_sent();
    // The schema-constrained path returns a legacy 0 for `tokens_used`: it
    // has no usage report, so its call reports none (`unknown`, not zero).
    let (raw_json, tokens_used, reported_total, grade) = match engine
        .projection_patch_draft_with_usage(messages)
    {
        Ok((raw_json, tokens_used)) => (
            raw_json,
            tokens_used,
            None,
            ConstrainedDecodingGrade::AdvertisedHint,
        ),
        Err(e) => {
            // A MODE downgrade inside one local engine, recorded in the route
            // record rather than only logged.
            log::warn!(
                "mistral.rs structured projection output failed, falling back to chat JSON mode: {e}"
            );
            let (raw_json, tokens_used) =
                engine.chat_with_history_usage(messages, "").map_err(|e| {
                    record_local_call(template.as_ref(), None, Some(e.clone()));
                    ProjectionGenerationError::local_engine(e.to_string())
                })?;
            (
                raw_json,
                tokens_used,
                Some(tokens_used),
                ConstrainedDecodingGrade::Unconstrained,
            )
        }
    };
    record_local_call(template.as_ref(), reported_total, None);
    Ok(ProjectionBackendOutput {
        raw_json,
        route_id: route.id(),
        provider_id: route.provider_id(),
        wire_skin: route.skin().as_str(),
        model: crate::llm::provider::MISTRALRS_MODEL.to_string(),
        model_source: ModelIdentitySource::Requested,
        model_placement: ModelPlacement::Local,
        tokens_used,
        wire: local_wire(grade, reported_total),
        completion_budget_clamped: route.completion_budget_clamped(),
    })
}

fn prompt_tuples(messages: &[ChatMessage]) -> Vec<(String, String)> {
    messages
        .iter()
        .map(|message| (message.role.clone(), message.content.clone()))
        .collect()
}

/// Lock an engine slot for extraction, refusing a poisoned one.
///
/// A panic that unwound through this lock left the backend in a state nobody
/// inspected. Chat and projection refuse such a slot. Extraction falls back to
/// the rule-based extractor rather than call a model in that state.
fn extraction_slot<T>(slot: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match slot.lock() {
        Ok(guard) => Some(guard),
        Err(_) => {
            log::warn!("LLM extraction falling back: the backend slot is poisoned");
            None
        }
    }
}

/// The job's client for extraction. A poisoned slot is refused for the reason
/// [`extraction_slot`] gives, and a replaced client for the reason
/// [`AdmittedClient::get`] gives.
fn extraction_client<'a, T: crate::llm::provider::JobClient>(
    provider: &dyn RoutedLlm,
    target: &'a HttpTarget<T>,
) -> Option<&'a T> {
    match job_client(target) {
        Ok(client) => client,
        Err(refused) => {
            record_client_refusal(provider, refused);
            extraction_client_refused(refused)
        }
    }
}

/// Refused before any proof was minted: the job's admitted client may no
/// longer send. On record as a receipt that moved nothing, as a chat's
/// refusal at the same boundary is.
fn record_client_refusal(provider: &dyn RoutedLlm, refused: SendRefused) {
    record_receipt(&unminted_receipt(
        &provider.capabilities(),
        executor_failure(refused.report()),
    ));
}

fn extraction_client_refused<T>(refused: SendRefused) -> Option<T> {
    match refused {
        SendRefused::Poisoned => {
            log::warn!("LLM extraction falling back: the backend slot is poisoned");
            None
        }
        refused @ (SendRefused::Replaced | SendRefused::Cancelled) => {
            // The same closed code a refusal at the send reports, and no
            // detail of either client.
            log::warn!(
                "LLM extraction falling back: {}",
                executor_failure(refused.report())
            );
            None
        }
    }
}

fn extract_native(provider: &LocalLlamaLlm, text: &str, speaker: &str) -> Option<ExtractionResult> {
    let guard = extraction_slot(provider.engine.as_ref()?)?;
    let engine = guard.resident.as_ref()?;
    let template = local_call_template(
        provider,
        &TRANSCRIPT_DATA_CLASSES,
        crate::llm::provider::LOCAL_LLAMA_MODEL,
    );
    match engine.extract_entities(text, speaker) {
        Ok(result) => {
            record_local_call(template.as_ref(), None, None);
            Some(result)
        }
        Err(e) => {
            record_local_call(template.as_ref(), None, Some(e.clone()));
            log::warn!("Native LLM extraction failed: {}", e);
            None
        }
    }
}

/// What an extraction's receipt keeps from the attempt that answered it: the
/// served model and the usage the provider reported, cache reads included.
fn extraction_evidence(
    (_, wire): &(ExtractionResult, WireOutcome),
) -> (Option<String>, UsageReport) {
    (wire.served_model.clone(), usage_from_wire(wire.usage))
}

/// The extraction-failure tail both HTTP routes share.
fn extraction_failed(label: &str, failure: HttpFailure) -> Option<ExtractionResult> {
    log::warn!("{label} extraction failed: {}", failure);
    note_extraction_error(&failure.diagnostic);
    None
}

fn extract_api(
    provider: &OpenAiCompatLlm,
    route: &AuthorizedRoute,
    text: &str,
    speaker: &str,
    context: &str,
) -> Option<ExtractionResult> {
    let client = extraction_client(provider, &provider.target)?;
    if let Err(error) = api_route_for_client(route, client) {
        log::warn!("LLM extraction route refused: {error}");
        return None;
    }
    let template = match transcript_call_template(provider, &TRANSCRIPT_DATA_CLASSES, |auth| {
        provider.template(auth)
    }) {
        Ok(template) => template,
        Err(failure) => return extraction_failed("API", failure),
    };
    match metered_wire(
        &template,
        &|| client.requests_sent(),
        || {
            crate::shared_runtime::block_on(
                client.extract_entities_diagnostic(text, speaker, context),
            )
        },
        extraction_evidence,
    ) {
        Ok((result, _)) => Some(result),
        Err(failure) => extraction_failed("API", failure),
    }
}

fn extract_openrouter(
    provider: &OpenRouterLlm,
    route: &AuthorizedRoute,
    text: &str,
    speaker: &str,
    context: &str,
) -> Option<ExtractionResult> {
    let client = extraction_client(provider, &provider.target)?;
    if let Err(error) = openrouter_route_for_client(route, client) {
        log::warn!("LLM extraction route refused: {error}");
        return None;
    }
    let template = match transcript_call_template(provider, &TRANSCRIPT_DATA_CLASSES, |auth| {
        provider.template(auth)
    }) {
        Ok(template) => template,
        Err(failure) => return extraction_failed("OpenRouter", failure),
    };
    match metered_wire(
        &template,
        &|| client.requests_sent(),
        || {
            crate::shared_runtime::block_on(
                client.extract_entities_diagnostic(text, speaker, context),
            )
        },
        extraction_evidence,
    ) {
        Ok((result, _)) => Some(result),
        Err(failure) => extraction_failed("OpenRouter", failure),
    }
}

fn extract_mistralrs(
    provider: &RetiredMistralRsLlm,
    text: &str,
    speaker: &str,
) -> Option<ExtractionResult> {
    let guard = MistralRsEngine::lock_for_inference(provider.engine.as_ref()?);
    let engine = guard.as_ref()?;
    match engine.extract_entities(text, speaker) {
        Ok(result) => Some(result),
        Err(e) => {
            log::warn!("mistral.rs extraction failed: {}", e);
            None
        }
    }
}

/// Record a non-`Completed` terminal status on the interactive chat path.
///
/// Scope statement, because the code cannot show it: interactive chat REPORTS the
/// normalized terminal status and still returns the partial reply. Acting on a
/// truncated chat reply changes the frontend terminal-frame contract, which is not
/// this contract's surface — the projection path is where an unread stop signal
/// caused the cross-provider escalation ADR-0038 removes.
fn log_non_completed_chat_status(route_id: &str, status: LlmTerminalStatus) {
    let status = match status {
        LlmTerminalStatus::Completed => return,
        LlmTerminalStatus::Truncated => TerminalStatus::Truncated,
        LlmTerminalStatus::Refused => TerminalStatus::Refused,
        LlmTerminalStatus::Failed => TerminalStatus::Failed,
        LlmTerminalStatus::TransportLost => TerminalStatus::TransportLost,
    };
    log::warn!(
        "chat reply on {route_id} ended with terminal_status={} — the reply may be incomplete",
        status.as_str()
    );
}

// ---------------------------------------------------------------------------
// The executor surface of each route's provider
// ---------------------------------------------------------------------------

impl ExecutorLlm for LocalLlamaLlm {
    fn native_sender_slot(&self) -> Option<Arc<Mutex<LlmSlot>>> {
        self.engine.clone()
    }

    fn prepare_chat(&self, _route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic> {
        let slot = self
            .engine
            .as_ref()
            .ok_or_else(|| executor_failure(Code::Internal))?;
        let guard = slot.lock().map_err(|_| executor_failure(Code::Internal))?;
        guard
            .has_load_target()
            .then_some(())
            .ok_or_else(engine_not_loaded)
    }

    fn extract(
        &self,
        _route: &AuthorizedRoute,
        text: &str,
        speaker: &str,
        _context: &str,
    ) -> Option<ExtractionResult> {
        extract_native(self, text, speaker)
    }

    fn projection(
        &self,
        route: &AuthorizedRoute,
        messages: &[ChatMessage],
        cache: &ProjectionCacheContext,
        attempted_route: &mut Option<AttemptedRouteIdentity>,
        dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
        projection_native(
            self,
            route,
            messages,
            &cache.data_classes,
            attempted_route,
            dispatch,
        )
    }
}

impl ExecutorLlm for OpenAiCompatLlm {
    fn requested_completion_budget(&self) -> Option<u32> {
        job_client_copy(&self.target).map(|client| client.config().max_tokens)
    }

    fn is_approved(&self, admitted: &AdmittedClients) -> Result<(), SendRefused> {
        job_client_approved(&self.target, &admitted.api)
    }

    fn requests_sent(&self) -> u64 {
        job_client_copy(&self.target).map_or(0, ApiClient::requests_sent)
    }

    fn wire_template(
        &self,
        auth: &audio_graph_provider_contract::AuthorizedDispatch,
    ) -> Option<LlmReceiptTemplate> {
        Some(self.template(auth))
    }

    fn prepare_chat(&self, route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic> {
        let client = job_client(&self.target)
            .map_err(|refused| executor_failure(refused.report()))?
            .ok_or_else(|| executor_failure(Code::InvalidConfiguration))?;
        // A client pointed outside the authorized provider is refused.
        api_route_for_client(route, client)
            .map(|_| ())
            .map_err(|_| executor_failure(Code::PolicyBlocked))
    }

    fn extract(
        &self,
        route: &AuthorizedRoute,
        text: &str,
        speaker: &str,
        context: &str,
    ) -> Option<ExtractionResult> {
        extract_api(self, route, text, speaker, context)
    }

    fn projection(
        &self,
        route: &AuthorizedRoute,
        messages: &[ChatMessage],
        cache: &ProjectionCacheContext,
        attempted_route: &mut Option<AttemptedRouteIdentity>,
        dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
        projection_api(self, route, messages, cache, attempted_route, dispatch)
    }
}

impl ExecutorLlm for OpenRouterLlm {
    fn requested_completion_budget(&self) -> Option<u32> {
        job_client_copy(&self.target).map(|client| client.config().max_tokens)
    }

    fn is_approved(&self, admitted: &AdmittedClients) -> Result<(), SendRefused> {
        job_client_approved(&self.target, &admitted.openrouter)
    }

    fn requests_sent(&self) -> u64 {
        job_client_copy(&self.target).map_or(0, OpenRouterClient::requests_sent)
    }

    fn wire_template(
        &self,
        auth: &audio_graph_provider_contract::AuthorizedDispatch,
    ) -> Option<LlmReceiptTemplate> {
        Some(self.template(auth))
    }

    fn prepare_chat(&self, route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic> {
        let client = job_client(&self.target)
            .map_err(|refused| executor_failure(refused.report()))?
            .ok_or_else(|| executor_failure(Code::InvalidConfiguration))?;
        openrouter_route_for_client(route, client)
            .map(|_| ())
            .map_err(|_| executor_failure(Code::PolicyBlocked))
    }

    fn extract(
        &self,
        route: &AuthorizedRoute,
        text: &str,
        speaker: &str,
        context: &str,
    ) -> Option<ExtractionResult> {
        extract_openrouter(self, route, text, speaker, context)
    }

    fn projection(
        &self,
        route: &AuthorizedRoute,
        messages: &[ChatMessage],
        cache: &ProjectionCacheContext,
        attempted_route: &mut Option<AttemptedRouteIdentity>,
        dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
        projection_openrouter(self, route, messages, cache, attempted_route, dispatch)
    }
}

impl ExecutorLlm for RetiredMistralRsLlm {
    #[cfg(test)]
    fn mistralrs_slot(&self) -> Option<Arc<Mutex<Option<MistralRsEngine>>>> {
        self.engine.clone()
    }

    fn prepare_chat(&self, _route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic> {
        Ok(())
    }

    fn extract(
        &self,
        _route: &AuthorizedRoute,
        text: &str,
        speaker: &str,
        _context: &str,
    ) -> Option<ExtractionResult> {
        extract_mistralrs(self, text, speaker)
    }

    fn projection(
        &self,
        route: &AuthorizedRoute,
        messages: &[ChatMessage],
        cache: &ProjectionCacheContext,
        attempted_route: &mut Option<AttemptedRouteIdentity>,
        dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
        projection_mistralrs(
            self,
            route,
            messages,
            &cache.data_classes,
            attempted_route,
            dispatch,
        )
    }
}

/// `route.aws_bedrock` serves streaming chat only, so every blocking job on it
/// ends with its honest terminal, never a missing-client error.
impl ExecutorLlm for BedrockLlm {
    fn prepare_chat(&self, _route: &AuthorizedRoute) -> Result<(), RuntimeDiagnostic> {
        Err(executor_failure(Code::Unsupported))
    }

    fn extract(
        &self,
        route: &AuthorizedRoute,
        _text: &str,
        _speaker: &str,
        _context: &str,
    ) -> Option<ExtractionResult> {
        log::warn!(
            "{} has no blocking route; extraction falls back to the local rule-based extractor",
            route.id()
        );
        None
    }

    fn projection(
        &self,
        route: &AuthorizedRoute,
        _messages: &[ChatMessage],
        _cache: &ProjectionCacheContext,
        _attempted_route: &mut Option<AttemptedRouteIdentity>,
        _dispatch: &CallDispatch,
    ) -> Result<ProjectionBackendOutput, ProjectionGenerationError> {
        Err(no_blocking_route_error(route))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::http_diag::canary::assert_absent;
    use crate::llm::projection_job_log::ProjectionGenerationFailure;
    use crate::llm::provider::{AdmittedClients, JobClient};
    use crate::projections::{
        ProjectionKind, ProjectionOperation, ProjectionPriority, TranscriptEvent,
        TranscriptEventStability,
    };
    use crate::test_log_capture::{ThreadLogCapture, render};
    use std::sync::Mutex as StdMutex;

    /// Serialize the cooldown tests: they read/mutate the process-wide
    /// `EXTRACTION_COOLDOWN_UNTIL_MS` atomic, so two running concurrently
    /// would race. A plain `Mutex` guard around the body keeps them ordered.
    static COOLDOWN_TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn empty_slots() -> LlmBackendSlots {
        LlmBackendSlots {
            llm_engine: Arc::default(),
            api_client: Arc::new(Mutex::new(None)),
            openrouter_client: Arc::new(Mutex::new(None)),
            mistralrs_engine: Arc::new(Mutex::new(None)),
        }
    }

    fn empty_shared() -> SharedBackends {
        SharedBackends {
            slots: empty_slots(),
        }
    }

    fn shared_with(slots: LlmBackendSlots) -> SharedBackends {
        SharedBackends { slots }
    }

    /// The provider a job on `provider`'s route holds when every slot is
    /// empty.
    fn empty_handles_for(provider: &LlmProvider) -> BackendHandles {
        empty_shared().admit(provider)
    }

    fn empty_local_handles() -> BackendHandles {
        empty_handles_for(&LlmProvider::LocalLlama)
    }

    fn empty_api_handles() -> BackendHandles {
        Arc::new(OpenAiCompatLlm::admitted(AdmittedClient::Absent))
    }

    fn empty_openrouter_handles() -> BackendHandles {
        Arc::new(OpenRouterLlm::admitted(AdmittedClient::Absent))
    }

    fn bedrock_settings() -> LlmProvider {
        LlmProvider::AwsBedrock {
            region: "us-east-1".into(),
            model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
            credential_source: Default::default(),
        }
    }

    // ----- cooldown set / observe ------------------------------------------

    #[test]
    fn note_extraction_error_sets_cooldown_for_rate_limit() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Reset to a clean state (no cooldown).
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        assert!(!extraction_in_cooldown());

        note_extraction_error(&super::super::http_diag::diagnostic(
            Code::RateLimited,
            super::super::http_diag::INFERENCE,
        ));
        assert!(
            extraction_in_cooldown(),
            "a 429 error must start the cooldown window"
        );

        // Restore so other tests / the real app aren't affected.
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn note_extraction_error_ignores_plain_errors() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);

        note_extraction_error(&super::super::http_diag::diagnostic(
            Code::NetworkUnreachable,
            super::super::http_diag::INFERENCE,
        ));
        assert!(
            !extraction_in_cooldown(),
            "a non-rate-limit error must NOT start the cooldown"
        );

        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
    }

    // ----- test fixtures ----------------------------------------------------

    fn projection_test_event(span_id: &str, text: &str) -> TranscriptEvent {
        TranscriptEvent {
            span_id: span_id.to_string(),
            provider: "test".to_string(),
            source_id: "source-1".to_string(),
            provider_item_id: Some(span_id.to_string()),
            transcript_segment_id: None,
            speaker_id: Some("speaker-1".to_string()),
            speaker_label: Some("Speaker 1".to_string()),
            channel: None,
            text: text.to_string(),
            start_time: 1.0,
            end_time: 2.0,
            confidence: 0.9,
            is_final: true,
            stability: TranscriptEventStability::Final,
            revision_number: 1,
            supersedes: None,
            turn_id: None,
            end_of_turn: true,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000,
        }
    }

    fn projection_test_job(kind: ProjectionKind) -> (ProjectionJob, TranscriptLedger) {
        let mut ledger = TranscriptLedger::new("session-1");
        ledger
            .apply_event(projection_test_event("span-1", "Alice met Bob."))
            .expect("seed transcript ledger");
        let job = ProjectionJob {
            id: "projection:session-1:notes:1".to_string(),
            session_id: "session-1".to_string(),
            kind,
            basis: ledger.current_basis(),
            priority: ProjectionPriority::Realtime,
            queued_at_ms: 10,
        };
        (job, ledger)
    }

    #[test]
    fn executor_preserves_typed_stale_refusal_before_prompt_without_dialing() {
        let (job, mut ledger) = projection_test_job(ProjectionKind::Notes);
        let mut tail = projection_test_event("tail", "synthetic");
        tail.start_time = 0.0;
        tail.end_time = 0.5;
        ledger.apply_event(tail).unwrap();
        let executor = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        // No configured client: if the pre-prompt gate isn't reached before
        // a dial, this would fail for backend unavailability instead.
        let attempt = executor.generate_projection_patch(
            job,
            ledger,
            None,
            LlmProvider::Api {
                endpoint: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                model: "test".into(),
            },
            1,
            20,
        );
        let staleness = attempt.prompt_staleness.expect("typed prompt refusal");
        assert_eq!(staleness.code(), "non_tail_span_inserted");
        assert!(attempt.attempted_route.is_none());
        let error = attempt.outcome.unwrap_err();
        assert_eq!(
            error,
            "projection job basis is stale: non_tail_span_inserted"
        );
        assert_eq!(
            error.failure,
            ProjectionGenerationFailure::new(Cause::StaleBasis)
        );
        assert_eq!(attempt.usage.calls, 0);
    }

    /// A completed route output stamped with a fixed test route id. The recorder
    /// tests below assert on `route_id`, which is how "the repair never left the
    /// authorized route" is observable at all.
    fn projection_output(raw_json: String, tokens_used: u32) -> ProjectionBackendOutput {
        route_projection_output("route.openrouter", raw_json, tokens_used)
    }

    fn route_projection_output(
        route_id: &'static str,
        raw_json: String,
        tokens_used: u32,
    ) -> ProjectionBackendOutput {
        ProjectionBackendOutput {
            raw_json,
            route_id,
            provider_id: "llm.openrouter",
            wire_skin: "chat_completions",
            model: "test-model".to_string(),
            model_source: ModelIdentitySource::Served,
            model_placement: ModelPlacement::Remote,
            tokens_used,
            wire: WireOutcome::plain(
                TerminalStatus::Completed,
                ConstrainedDecodingGrade::AdvertisedHint,
            ),
            completion_budget_clamped: false,
        }
    }

    fn graded_projection_output(
        raw_json: String,
        tokens_used: u32,
        grade: ConstrainedDecodingGrade,
    ) -> ProjectionBackendOutput {
        let mut output = projection_output(raw_json, tokens_used);
        output.wire.constrained_decoding = grade;
        output
    }

    // ----- token usage flows through the single-route dispatch --------------

    #[test]
    fn route_dispatch_preserves_chat_token_count() {
        // The real seam the blocking chat path uses: `run_chat` resolves one
        // route, dispatches through its provider's contract, and returns the
        // backend's total as the `ChatOutcome`'s count. Drives the REAL wire
        // path against a mock endpoint reporting `usage.total_tokens`, so a
        // regression that loses the usage report (a `tokens_used: 0`) would
        // fail this test — a self-asserting `ChatOutcome` literal could not.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{
                "message": { "content": "hi there" },
                "finish_reason": "stop"
            }],
            "usage": { "total_tokens": 77 }
        })
        .to_string();
        let (base, request_count) = rt.block_on(spawn_counting_mock(vec![body]));

        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let outcome =
            std::thread::spawn(move || run_chat(&handles, &provider, &[], "graph context"))
                .join()
                .expect("worker thread panic")
                .expect("a completed chat reply");

        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one request reaches the wire"
        );
        assert_eq!(outcome.text, "hi there");
        assert_eq!(
            outcome.tokens_used, 77,
            "the backend-reported usage.total_tokens must reach the caller unchanged"
        );

        let route =
            authorize_route_dispatch(&LlmProvider::LocalLlama).expect("local_llama is selectable");
        assert_eq!(route.id(), "route.local_llama");

        // #698: a reply whose optional telemetry cannot be read (a cache
        // count of `1e400`) still reports its typed `total_tokens` to the
        // caller. The receipt keeps only what the best-effort read found.
        // Raw text: a `serde_json::Value` cannot hold `1e400`.
        let body = r#"{"choices":[{"message":{"content":"hi again"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15,"prompt_tokens_details":1e400}}"#
            .to_string();
        let (base, _) = rt.block_on(spawn_counting_mock(vec![body]));
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let (outcome, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let outcome = run_chat(&handles, &provider, &[], "graph context");
            (outcome, capture.finish())
        })
        .join()
        .expect("worker thread panic");
        let outcome = outcome.expect("a completed chat reply");
        assert_eq!(outcome.text, "hi again");
        assert_eq!(
            outcome.tokens_used, 15,
            "the typed total survives a telemetry read that failed"
        );
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            receipts[0].usage.total_tokens, None,
            "the receipt never invents what the best-effort read lost"
        );
    }

    // ----- repair: same route, one route only -------------------------------

    #[test]
    fn projection_patch_retries_once_with_repair_prompt() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let call_count = Arc::new(Mutex::new(0usize));
        let seen_messages = Arc::new(Mutex::new(Vec::<Vec<ChatMessage>>::new()));
        let invalid_first = serde_json::json!({
            "operations": [{
                "type": "upsert_graph_node",
                "id": "person:alice",
                "name": "Alice",
                "entity_type": "person",
                "description": null
            }]
        })
        .to_string();
        let repaired = serde_json::json!({
            "operations": [{
                "type": "upsert_note",
                "id": "note:alice-bob",
                "title": "Alice and Bob",
                "body": "Alice met Bob.",
                "tags": ["people"],
                "evidence": {"claim_class": "grounded_inference", "span_id": "span-1"}
            }],
            "confidence": 0.8
        })
        .to_string();

        let outcome = run_projection_patch_on_route(
            {
                let call_count = call_count.clone();
                let seen_messages = seen_messages.clone();
                move |messages, _dispatch| {
                    let mut count = call_count.lock().unwrap_or_else(|e| e.into_inner());
                    *count += 1;
                    seen_messages
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(messages.to_vec());
                    if *count == 1 {
                        Ok(projection_output(invalid_first.clone(), 11))
                    } else {
                        Ok(projection_output(repaired.clone(), 13))
                    }
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect("repaired projection patch");

        assert_eq!(*call_count.lock().unwrap_or_else(|e| e.into_inner()), 2);
        assert_eq!(outcome.tokens_used, 24);
        assert_eq!(
            outcome.patch.provenance.prompt_id,
            NOTES_PROJECTION_PATCH_REPAIR_PROMPT_ID
        );
        // The request id is keyed on the stamped ROUTE id, not on a fourth ad-hoc
        // provider naming scheme.
        assert_eq!(
            outcome.patch.llm_request_id,
            "projection:session-1:notes:1:route_openrouter:4:repair"
        );
        assert_eq!(
            outcome.patch.provenance.route_id.as_deref(),
            Some("route.openrouter")
        );
        assert_eq!(outcome.patch.provenance.provider, "llm.openrouter");
        assert!(matches!(
            outcome.patch.operations.first(),
            Some(ProjectionOperation::UpsertNote { id, .. }) if id == "note:alice-bob"
        ));

        let seen = seen_messages.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(seen.len(), 2);
        let repair_instruction = seen[1].last().expect("repair instruction");
        assert!(repair_instruction.content.contains("validation_error:"));
        assert!(repair_instruction.content.contains("upsert_graph_node"));
    }

    // ----- #695: ProjectionPatchDraft parity on the consolidated llama.cpp route

    /// The exact output shape `projection_native` builds for the in-process
    /// llama.cpp engine: no wire, requested model identity, local placement,
    /// and UNCONSTRAINED decoding, so correctness rests entirely on the shared
    /// generate-then-validate path (the retired mistral.rs route was the only
    /// local backend with a schema-constrained mode).
    fn local_llama_route() -> &'static crate::llm::route::RouteDescriptor {
        crate::llm::route::LLM_ROUTES
            .iter()
            .find(|route| route.id == "route.local_llama")
            .expect("LLM_ROUTES keeps the llama.cpp row")
    }

    fn local_llama_projection_output(
        raw_json: String,
        tokens_used: u32,
    ) -> ProjectionBackendOutput {
        let route = local_llama_route();
        ProjectionBackendOutput {
            raw_json,
            route_id: route.id,
            provider_id: route.provider_id,
            wire_skin: route.skin.as_str(),
            model: "loaded_local_llama".to_string(),
            model_source: ModelIdentitySource::Requested,
            model_placement: ModelPlacement::Local,
            tokens_used,
            wire: local_wire(ConstrainedDecodingGrade::Unconstrained, Some(tokens_used)),
            completion_budget_clamped: false,
        }
    }

    fn valid_notes_draft_json() -> String {
        serde_json::json!({
            "operations": [{
                "type": "upsert_note",
                "id": "note:alice-bob",
                "title": "Alice and Bob",
                "body": "Alice met Bob.",
                "tags": ["people"],
                "evidence": {"claim_class": "grounded_inference", "span_id": "span-1"}
            }],
            "confidence": 0.8
        })
        .to_string()
    }

    #[test]
    fn local_llama_route_is_unconstrained_native_and_relies_on_validation() {
        let route = local_llama_route();
        assert_eq!(route.provider_id, "llm.local_llama");
        assert_eq!(
            route.blocking_backend,
            Some(crate::llm::route::BlockingBackend::NativeLlama)
        );
        assert_eq!(
            route.capability.constrained_decoding,
            ConstrainedDecodingGrade::Unconstrained
        );
    }

    #[test]
    fn local_llama_projection_draft_validates_identically_to_a_remote_route() {
        // The same model JSON must yield the same trusted operations whichever
        // route produced it: validation is backend-neutral, so consolidating on
        // llama.cpp loses no draft-parsing behaviour.
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let draft = valid_notes_draft_json();
        let build = |output: ProjectionBackendOutput| {
            build_projection_from_output(
                &output,
                &job,
                &ledger,
                None.into(),
                4,
                123,
                SpeakerFaultPolicy::Repair,
                false,
            )
            .expect("a valid draft is trusted on every route")
        };
        let local = build(local_llama_projection_output(draft.clone(), 9));
        let remote = build(projection_output(draft, 9));

        assert!(
            local.patch.operations == remote.patch.operations,
            "the llama.cpp route must trust exactly the operations a remote route trusts"
        );
        assert_eq!(local.patch.confidence, remote.patch.confidence);
        assert_eq!(
            local
                .patch
                .route
                .as_ref()
                .map(|record| record.constrained_decoding),
            Some(ConstrainedDecodingGrade::Unconstrained)
        );
        assert_eq!(
            local.patch.provenance.route_id.as_deref(),
            Some("route.local_llama")
        );
        assert_eq!(local.patch.provenance.provider, "llm.local_llama");
        assert_eq!(
            local.patch.provenance.model_placement,
            Some(ModelPlacement::Local)
        );
        assert_eq!(
            local.patch.llm_request_id,
            "projection:session-1:notes:1:route_local_llama:4"
        );
    }

    #[test]
    fn local_llama_projection_repairs_unconstrained_prose_once() {
        // Unconstrained local generation commonly wraps the JSON in prose; the
        // strict parser rejects it and the single same-route repair recovers.
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let call_count = Arc::new(Mutex::new(0usize));
        let prose_wrapped = format!(
            "Here is the projection patch:
```json
{}
```",
            valid_notes_draft_json()
        );
        let repaired = valid_notes_draft_json();

        let outcome = run_projection_patch_on_route(
            {
                let call_count = call_count.clone();
                move |_messages, dispatch| {
                    dispatch.mark_sent();
                    let mut count = call_count.lock().unwrap_or_else(|e| e.into_inner());
                    *count += 1;
                    if *count == 1 {
                        Ok(local_llama_projection_output(prose_wrapped.clone(), 21))
                    } else {
                        Ok(local_llama_projection_output(repaired.clone(), 17))
                    }
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect("the repaired local llama.cpp draft is trusted");

        assert_eq!(*call_count.lock().unwrap_or_else(|e| e.into_inner()), 2);
        assert_eq!(outcome.tokens_used, 38);
        assert_eq!(
            outcome.patch.provenance.prompt_id,
            NOTES_PROJECTION_PATCH_REPAIR_PROMPT_ID
        );
        assert_eq!(
            outcome.patch.provenance.route_id.as_deref(),
            Some("route.local_llama")
        );
        assert_eq!(
            outcome.patch.llm_request_id,
            "projection:session-1:notes:1:route_local_llama:4:repair"
        );
        assert!(matches!(
            outcome.patch.operations.first(),
            Some(ProjectionOperation::UpsertNote { id, .. }) if id == "note:alice-bob"
        ));
    }

    #[test]
    fn projection_patch_fails_after_one_repair_attempt() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let call_count = Arc::new(Mutex::new(0usize));
        // Each reply fails to parse, and the parser's error quotes the value.
        let reply = |value: &str| {
            serde_json::json!({
                "operations": [{ "type": value, "id": "validation-id-canary" }]
            })
            .to_string()
        };
        let draft = reply("validation-value-canary");
        let repair = reply("repair-value-canary");
        let private_detail = build_projection_from_output(
            &projection_output(draft.clone(), 3),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            SpeakerFaultPolicy::Repair,
            false,
        )
        .expect_err("the draft is invalid")
        .to_string();
        assert!(
            private_detail.contains("validation-value-canary"),
            "the validator error must carry the value for this to be a canary: {private_detail}"
        );

        let capture = ThreadLogCapture::start();
        let err = run_projection_patch_on_route(
            {
                let call_count = call_count.clone();
                move |_messages, _dispatch| {
                    let mut count = call_count.lock().unwrap_or_else(|e| e.into_inner());
                    *count += 1;
                    let raw = if *count == 1 { &draft } else { &repair };
                    Ok(projection_output(raw.clone(), 3))
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect_err("repair remains invalid");
        let logs = render(&capture.finish());

        assert_eq!(*call_count.lock().unwrap_or_else(|e| e.into_inner()), 2);
        assert_eq!(err, "runtime/invalid_response");
        // The draft and the repair were each logged, by route identity only.
        assert_eq!(
            logs.matches("Projection patch route output").count(),
            2,
            "{logs}"
        );
        assert_absent(
            &format!("{err}\n{logs}"),
            &[
                "validation-value-canary",
                "repair-value-canary",
                "validation-id-canary",
            ],
        );
    }

    #[test]
    fn schema_constrained_projection_output_still_uses_repair_fallback() {
        let (job, ledger) = projection_test_job(ProjectionKind::Graph);
        let call_count = Arc::new(Mutex::new(0usize));
        let invalid_first = serde_json::json!({
            "operations": [{
                "type": "upsert_note",
                "id": "note:wrong-kind",
                "title": "Wrong kind",
                "body": "Schema-valid JSON can still be semantically wrong."
            }]
        })
        .to_string();
        let repaired = serde_json::json!({
            "operations": [{
                "type": "upsert_graph_node",
                "id": "person:alice",
                "name": "Alice",
                "entity_type": "person",
                "description": "Met Bob.",
                "evidence": {"claim_class": "grounded_inference", "span_id": "span-1"}
            }],
            "confidence": 0.9
        })
        .to_string();

        let outcome = run_projection_patch_on_route(
            {
                let call_count = call_count.clone();
                move |_messages, _dispatch| {
                    let mut count = call_count.lock().unwrap_or_else(|e| e.into_inner());
                    *count += 1;
                    if *count == 1 {
                        Ok(graded_projection_output(
                            invalid_first.clone(),
                            7,
                            ConstrainedDecodingGrade::GuaranteedConstrained,
                        ))
                    } else {
                        Ok(graded_projection_output(
                            repaired.clone(),
                            8,
                            ConstrainedDecodingGrade::GuaranteedConstrained,
                        ))
                    }
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            9,
            456,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect("repaired schema-constrained output");

        assert_eq!(*call_count.lock().unwrap_or_else(|e| e.into_inner()), 2);
        assert_eq!(outcome.tokens_used, 15);
        assert_eq!(
            outcome.patch.provenance.prompt_id, PROJECTION_PATCH_REPAIR_PROMPT_ID,
            "schema-constrained JSON still goes through semantic validation and repair"
        );
        // ADR-0038 sub-decision 5: the grade is RECORDED, and it never gated
        // dispatch — a `GuaranteedConstrained` route still had to be validated.
        let record = outcome.patch.route.as_ref().expect("route record");
        assert_eq!(
            record.constrained_decoding,
            ConstrainedDecodingGrade::GuaranteedConstrained
        );
        assert_eq!(record.terminal_status, TerminalStatus::Completed);
        assert_eq!(record.retry_class, None);
        assert!(matches!(
            outcome.patch.operations.first(),
            Some(ProjectionOperation::UpsertGraphNode { id, .. }) if id == "person:alice"
        ));
    }

    // ----- ADR-0038 defect (d): no dispatch without an authorized route -----

    #[test]
    fn dispatch_requires_an_authorized_route_token() {
        use crate::llm::route::{BlockingBackend, authorize_route_dispatch};
        let authorized = authorize_route_dispatch(&LlmProvider::LocalLlama)
            .expect("llm.local_llama is MVP-selectable");
        assert_eq!(authorized.descriptor().id, "route.local_llama");
        assert!(matches!(
            authorized.descriptor().blocking_backend,
            Some(BlockingBackend::NativeLlama)
        ));
    }

    // ----- ADR-0038 defect (a): Truncated never enters the repair path -------

    #[test]
    fn truncated_draft_never_reaches_repair_and_never_raises_the_budget() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let calls = Arc::new(Mutex::new(0usize));
        let err = run_projection_patch_on_route(
            {
                let calls = calls.clone();
                move |_messages, _dispatch| {
                    *calls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                    let mut output = projection_output("{\"operations\":[".to_string(), 40_960);
                    output.wire.terminal_status = TerminalStatus::Truncated;
                    Ok(output)
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect_err("a truncated draft is not a usable completion");

        assert_eq!(
            *calls.lock().unwrap_or_else(|e| e.into_inner()),
            1,
            "Truncated short-circuits before the parse: no repair, no second call"
        );
        assert!(
            err.contains("Truncated"),
            "the error must name the normalized terminal status, got: {err}"
        );
        assert!(
            err.contains("UnusableCompletion"),
            "and its retry class, got: {err}"
        );
    }

    #[test]
    fn refused_draft_never_reaches_repair() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let calls = Arc::new(Mutex::new(0usize));
        let err = run_projection_patch_on_route(
            {
                let calls = calls.clone();
                move |_messages, _dispatch| {
                    *calls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                    let mut output = projection_output("{}".to_string(), 3);
                    output.wire.terminal_status = TerminalStatus::Refused;
                    Ok(output)
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect_err("a refusal is not a usable completion");
        assert_eq!(*calls.lock().unwrap_or_else(|e| e.into_inner()), 1);
        assert!(err.contains("Refused"), "got: {err}");
    }

    // ----- ADR-0038: exactly one route, no cross-provider hop ---------------

    #[test]
    fn projection_dispatch_invokes_exactly_one_route_and_surfaces_its_error() {
        // ADR-0038: automatic cross-provider fallback is removed. A projection
        // dispatch invokes exactly ONE authorized route; when that route fails,
        // its own error surfaces verbatim and no second provider is touched.
        //
        // This is the inversion of the deleted `run_projection_attempts` walker
        // (whose job was to pick which of four backends' errors to surface) and
        // the promotion of its "No projection LLM backend configured" default:
        // with one route there is no chain, so the route's real error is the only
        // error there is.
        let calls = Arc::new(Mutex::new(0usize));
        let err = run_projection_patch_on_route(
            {
                let calls = calls.clone();
                move |_messages, _dispatch| {
                    *calls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                    Err(ProjectionGenerationError::before_call(
                        Cause::ClientUnavailable,
                        "OpenRouter client is not configured",
                    ))
                }
            },
            &[],
            &projection_test_job(ProjectionKind::Notes).0,
            &projection_test_job(ProjectionKind::Notes).1,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect_err("the single authorized route fails");

        assert_eq!(
            *calls.lock().unwrap_or_else(|e| e.into_inner()),
            1,
            "exactly one route must be invoked — no fallback hop"
        );
        assert_eq!(
            err, "OpenRouter client is not configured",
            "the authorized route's own error must surface verbatim"
        );
        assert!(
            !err.contains("mistral.rs LLM is not loaded")
                && !err.contains("No projection LLM backend configured"),
            "no downstream boilerplate and no generic chain default, got: {err}"
        );
    }

    #[test]
    fn repair_never_leaves_the_authorized_route() {
        // ADR-0038 / seed audio-graph-3624: the repair prompt embeds the invalid
        // draft plus transcript-derived context. It must re-run on the SAME
        // authorized route; escalating it to the next provider is unauthorized
        // egress caused purely by a validator rejection.
        //
        // This is the direct inversion of the deleted
        // `repair_escalates_to_next_backend_when_available`, whose
        // `vec!["backend-a", "backend-b"]` fixture asserted exactly what ADR-0038
        // forbids.
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let route_ids = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let invalid_first = serde_json::json!({
            "operations": [{
                "type": "upsert_graph_node",
                "id": "person:alice",
                "name": "Alice",
                "entity_type": "person",
                "description": null
            }]
        })
        .to_string();
        let repaired = serde_json::json!({
            "operations": [{
                "type": "upsert_note",
                "id": "note:alice-bob",
                "title": "Alice and Bob",
                "body": "Alice met Bob.",
                "tags": ["people"],
                "evidence": {"claim_class": "grounded_inference", "span_id": "span-1"}
            }],
            "confidence": 0.8
        })
        .to_string();

        let outcome = run_projection_patch_on_route(
            {
                let route_ids = route_ids.clone();
                let mut seen = 0usize;
                move |_messages, _dispatch| {
                    seen += 1;
                    let output = if seen == 1 {
                        route_projection_output("route.openrouter", invalid_first.clone(), 5)
                    } else {
                        route_projection_output("route.openrouter", repaired.clone(), 7)
                    };
                    route_ids
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(output.route_id);
                    Ok(output)
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect("same-route repair succeeds");

        assert_eq!(
            *route_ids.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["route.openrouter", "route.openrouter"],
            "the repair must stay on the route that produced the draft"
        );
        assert_eq!(
            outcome.patch.provenance.prompt_id,
            NOTES_PROJECTION_PATCH_REPAIR_PROMPT_ID
        );
        assert_eq!(
            outcome.patch.provenance.route_id.as_deref(),
            Some("route.openrouter")
        );
    }

    #[test]
    fn same_route_repair_error_surfaces_and_no_second_route_appears() {
        // The a324 finding is real: a same-route repair can reproduce the failure
        // (6/6 same-model repair double-failures in user data). When it does, the
        // route's own repair error surfaces and the patch fails — it does NOT hop.
        // This replaces
        // `repair_escalation_surfaces_producing_backend_error_not_next_backend_boilerplate`,
        // whose masking concern cannot arise once there is only one candidate.
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let invalid_first = serde_json::json!({
            "operations": [{
                "type": "upsert_graph_node",
                "id": "person:alice",
                "name": "Alice",
                "entity_type": "person",
                "description": null
            }]
        })
        .to_string();
        let mut seen = 0usize;

        let err = run_projection_patch_on_route(
            move |_messages, _dispatch| {
                seen += 1;
                if seen == 1 {
                    Ok(projection_output(invalid_first.clone(), 5))
                } else {
                    Err(ProjectionGenerationError::before_call(
                        Cause::ProviderCallFailed,
                        "OpenRouter HTTP error: status=502 (repair failed)",
                    ))
                }
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            4,
            123,
            &mut SpeakerRepairBudget::default(),
            &mut ProjectionJobUsage::default(),
        )
        .expect_err("the repair fails on the same route");

        assert!(
            err.contains("status=502 (repair failed)"),
            "the authorized route's own repair error must surface, got: {err}"
        );
        assert!(
            !err.contains("mistral.rs LLM is not loaded"),
            "there is no next backend whose boilerplate could mask it, got: {err}"
        );
    }

    // ----- a324: OpenRouter structured-output rejection classification ------

    #[test]
    fn only_schema_related_statuses_authorize_a_downgrade() {
        use super::super::http_diag::{HttpFailure, INFERENCE};

        for (status, expected) in [
            (400, Some(SchemaRejection::Request)),
            (404, Some(SchemaRejection::Model)),
            (422, Some(SchemaRejection::Request)),
            (401, None),
            (403, None),
            (429, None),
            (502, None),
        ] {
            let failure = HttpFailure::status(
                reqwest::StatusCode::from_u16(status).unwrap(),
                INFERENCE,
                true,
            );
            assert_eq!(failure.schema_rejection, expected, "status {status}");
        }
    }

    #[test]
    fn openrouter_schema_unsupported_cache_round_trips() {
        let model = "test/schema-cache-probe-model";
        assert!(
            !openrouter_schema_unsupported(model),
            "a fresh model is assumed schema-capable"
        );
        note_openrouter_schema_unsupported(model);
        assert!(
            openrouter_schema_unsupported(model),
            "once recorded, the model is skipped for structured outputs this session"
        );
    }

    // ----- push_job + pop_next_job queue semantics -------------------------

    fn new_state() -> QueueState {
        QueueState {
            interactive: VecDeque::new(),
            background: VecDeque::new(),
            worker: Worker::Running,
        }
    }

    /// Build a `Chat` job tagged with `graph_context` so we can identify which
    /// job survived the queue, plus the receiver to assert drop semantics.
    fn chat_job(tag: &str) -> (LlmJob, async_channel::Receiver<LlmJobResult>) {
        let (tx, rx) = async_channel::bounded(1);
        let job = LlmJob::Chat {
            messages: Vec::new(),
            graph_context: tag.to_string(),
            provider: LlmProvider::LocalLlama,
            backends: empty_local_handles(),
            response_tx: tx,
        };
        (job, rx)
    }

    fn job_tag(job: &LlmJob) -> String {
        match job {
            LlmJob::Chat { graph_context, .. } => graph_context.clone(),
            LlmJob::Extract { context, .. } => context.clone(),
            LlmJob::ProjectionPatch { job, .. } => job.id.clone(),
        }
    }

    #[test]
    fn push_job_drops_oldest_background_when_full() {
        let mut state = new_state();
        // Push MAX_BACKGROUND_QUEUE + 1 background jobs; keep the first
        // receiver so we can assert its sender was dropped.
        let (first_job, first_rx) = chat_job("bg-0");
        push_job(&mut state, LlmPriority::Background, first_job);
        for i in 1..MAX_BACKGROUND_QUEUE {
            let (job, _rx) = chat_job(&format!("bg-{i}"));
            // Leak the receiver so it stays alive (sender not dropped) and the
            // queue stays bounded purely by the drop-oldest logic.
            std::mem::forget(_rx);
            push_job(&mut state, LlmPriority::Background, job);
        }
        assert_eq!(state.background.len(), MAX_BACKGROUND_QUEUE);

        // One more overflows → oldest (bg-0) is dropped.
        let (overflow_job, overflow_rx) = chat_job("bg-overflow");
        std::mem::forget(overflow_rx);
        push_job(&mut state, LlmPriority::Background, overflow_job);

        assert_eq!(
            state.background.len(),
            MAX_BACKGROUND_QUEUE,
            "queue stays bounded at MAX_BACKGROUND_QUEUE"
        );
        // The dropped front job's response_tx is gone → the caller's recv()
        // returns Err (the key correctness property → rule-based fallback).
        assert!(
            first_rx.recv_blocking().is_err(),
            "dropping the oldest background job must drop its response_tx so the \
             caller's recv() returns Err"
        );
        // The oldest tag should no longer be present.
        assert!(
            !state.background.iter().any(|j| job_tag(j) == "bg-0"),
            "oldest background job (bg-0) must have been dropped"
        );
        // The newest tag should be present.
        assert!(
            state.background.iter().any(|j| job_tag(j) == "bg-overflow"),
            "newest background job must be retained"
        );
    }

    #[test]
    fn pop_next_job_drains_interactive_before_background() {
        let mut state = new_state();
        let (bg_job, _bg_rx) = chat_job("background");
        let (int_job, _int_rx) = chat_job("interactive");
        // Background enqueued first, interactive second.
        push_job(&mut state, LlmPriority::Background, bg_job);
        push_job(&mut state, LlmPriority::Interactive, int_job);

        // Despite arriving second, interactive must pop first.
        let first = pop_next_job(&mut state).expect("a job is available");
        assert_eq!(job_tag(&first), "interactive");
        let second = pop_next_job(&mut state).expect("background remains");
        assert_eq!(job_tag(&second), "background");
        assert!(pop_next_job(&mut state).is_none(), "queue is now empty");
    }

    #[test]
    fn interactive_queue_is_unbounded() {
        let mut state = new_state();
        for i in 0..(MAX_BACKGROUND_QUEUE * 2) {
            let (job, _rx) = chat_job(&format!("int-{i}"));
            std::mem::forget(_rx);
            push_job(&mut state, LlmPriority::Interactive, job);
        }
        assert_eq!(
            state.interactive.len(),
            MAX_BACKGROUND_QUEUE * 2,
            "interactive work is user-paced and never drops"
        );
    }

    // ----- one route, no backends: the route's own error, nothing else -------

    #[test]
    fn run_chat_on_a_route_with_no_backend_reports_only_that_route_error() {
        let handles = empty_local_handles();
        // LocalLlama resolves to `route.local_llama` and nothing else, so the only
        // error that can surface is the native engine's.
        let err =
            run_chat(&handles, &LlmProvider::LocalLlama, &[], "ctx").expect_err("no backend → Err");
        // Only the native engine's own diagnostic: no other route was tried.
        assert_eq!(err, engine_not_loaded());
    }

    #[test]
    fn run_chat_on_the_openrouter_route_never_falls_back_to_a_local_engine() {
        // This replaces `run_chat_restricted_policy_omits_cloud_attempts`, whose
        // premise was the deleted privacy-boolean local-only chain. A cloud route
        // under a non-ByokCloud privacy mode is now refused by the CLIENT's
        // content-egress policy (`ApiClient::new` / `OpenRouterClient::new` default
        // to `block("explicit_policy_required")`), not silently downgraded to a
        // local model — so what must be proven here is that no local engine is
        // reached at all.
        let handles = empty_openrouter_handles();
        let err = run_chat(
            &handles,
            &LlmProvider::OpenRouter {
                model: "openai/gpt-5.2".into(),
                base_url: crate::llm::openrouter::DEFAULT_BASE_URL.into(),
                provider_order: None,
                include_usage_in_stream: true,
                api_key: String::new(),
            },
            &[],
            "ctx",
        )
        .expect_err("no OpenRouter client → Err");
        // The missing client, not a local engine's "not loaded".
        assert_eq!(err, executor_failure(Code::InvalidConfiguration));
    }

    #[test]
    fn bedrock_route_reports_no_blocking_route_not_a_missing_api_client() {
        // Bedrock used to be dispatched at `chat_api`, so the user saw "API LLM
        // client is not configured" — a diagnostic about the wrong client.
        let handles = empty_handles_for(&bedrock_settings());
        let err = run_chat(
            &handles,
            &LlmProvider::AwsBedrock {
                region: "us-east-1".into(),
                model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
                credential_source: Default::default(),
            },
            &[],
            "ctx",
        )
        .expect_err("bedrock has no blocking route");
        // Not "client is not configured", which named the wrong client.
        assert_eq!(err, executor_failure(Code::Unsupported));
    }

    #[test]
    fn run_extraction_with_no_backends_returns_none() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let handles = empty_openrouter_handles();
        let result = run_extraction(
            &handles,
            &LlmProvider::OpenRouter {
                model: String::new(),
                base_url: String::new(),
                provider_order: None,
                include_usage_in_stream: false,
                api_key: String::new(),
            },
            "Alice met Bob",
            "Alice",
            "",
        );
        assert!(
            result.is_none(),
            "with no backend on the authorized route, extraction yields None → the \
             LOCAL rule-based extractor, which is not a provider substitution"
        );
    }

    // The cloud build's engine stub fails every call, which is enough to reach
    // the log site; a real engine needs a model file.
    #[cfg(not(feature = "llm-llama"))]
    #[test]
    fn native_extraction_failure_logs_only_the_diagnostic() {
        let provider = LocalLlamaLlm::new(Arc::new(Mutex::new(LlmEngine.into())));
        let capture = ThreadLogCapture::start();
        let result = extract_native(&provider, "heron transcript", "osprey");
        let logs = render(&capture.finish());

        assert!(result.is_none());
        assert!(
            logs.contains("Native LLM extraction failed: runtime/unsupported"),
            "{logs}"
        );
        assert_absent(&logs, &["heron", "osprey"]);
    }

    // ----- ADR-0038: the removal, proven against a real wire ----------------

    /// Serve `responses` (one per incoming connection, in order) and report how
    /// many requests actually arrived. The count is the proof: a fallback hop
    /// would have to open a second connection to a second backend, and with only
    /// one backend configured the surfaced error names it and nothing else.
    async fn spawn_counting_mock(
        responses: Vec<String>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_for_task = count.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for body in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                let mut content_len: Option<usize> = None;
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if content_len.is_none()
                        && let Some(hdr_end) = total.find("\r\n\r\n")
                    {
                        content_len = total[..hdr_end]
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok());
                    }
                    match (content_len, total.find("\r\n\r\n")) {
                        (Some(cl), Some(hdr_end)) if total.len() - (hdr_end + 4) >= cl => break,
                        (None, Some(_)) => break,
                        _ => {}
                    }
                }
                count_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), count)
    }

    /// Like [`spawn_counting_mock`], but also captures each request's raw
    /// JSON body (seed audio-graph-253c part 2's live-dispatch-path proof
    /// needs to inspect what a REAL wire call actually carried, not just how
    /// many calls were made). Bodies are captured in arrival order, so
    /// `captured[0]` is the first request's body, `captured[1]` the second's,
    /// etc.
    async fn spawn_capturing_mock(responses: Vec<String>) -> (String, Arc<StdMutex<Vec<String>>>) {
        let ok = responses.into_iter().map(|body| (200, body)).collect();
        spawn_capturing_mock_with(ok, |_| {}).await
    }

    /// [`spawn_capturing_mock`] with a status for each reply, calling
    /// `before_reply` with a request's index once that request is captured and
    /// before it is answered.
    async fn spawn_capturing_mock_with(
        responses: Vec<(u16, String)>,
        before_reply: impl Fn(usize) + Send + 'static,
    ) -> (String, Arc<StdMutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let captured_for_task = captured.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for (index, (status, body)) in responses.into_iter().enumerate() {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if header_end.is_none()
                        && let Some(hdr_end) = total.find("\r\n\r\n")
                    {
                        header_end = Some(hdr_end);
                        content_len = total[..hdr_end]
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok());
                    }
                    match (content_len, header_end) {
                        (Some(cl), Some(hdr_end)) if total.len() - (hdr_end + 4) >= cl => break,
                        (None, Some(_)) => break,
                        _ => {}
                    }
                }
                if let Some(hdr_end) = header_end {
                    let request_body = total[hdr_end + 4..].to_string();
                    captured_for_task
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(request_body);
                }
                before_reply(index);
                let response = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), captured)
    }

    fn probe_api_client(endpoint: &str) -> ApiClient {
        probe_api_client_with_model(endpoint, "probe-model")
    }

    fn probe_api_client_with_model(endpoint: &str, model: &str) -> ApiClient {
        ApiClient::new(crate::llm::ApiConfig {
            endpoint: endpoint.to_string(),
            api_key: Some("sk-route-removal-probe".to_string()),
            model: model.to_string(),
            max_tokens: 64,
            temperature: 0.1,
        })
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
    }

    /// A job's client whose slot still holds it.
    fn present<T: JobClient>(client: T) -> AdmittedClient<T> {
        let slot = Arc::new(Mutex::new(Some(client.clone())));
        AdmittedClient::Present(client.admitted_from(slot))
    }

    fn handles_with_only_api_client(endpoint: &str) -> BackendHandles {
        handles_with_api_model(endpoint, "probe-model")
    }

    /// The job's provider holds the API client and nothing else: there is no
    /// second backend a surviving fallback path could reach.
    fn api_provider_with_model(endpoint: &str, model: &str) -> OpenAiCompatLlm {
        OpenAiCompatLlm::admitted(present(probe_api_client_with_model(endpoint, model)))
    }

    fn handles_with_api_model(endpoint: &str, model: &str) -> BackendHandles {
        Arc::new(api_provider_with_model(endpoint, model))
    }

    #[test]
    fn api_extraction_failure_logs_only_the_diagnostic() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // A 200 whose body is not a chat completion.
        let body = format!("walrus reply {}", "w".repeat(4000));
        let body_length = body.len().to_string();
        let (base, request_count) = rt.block_on(spawn_counting_mock(vec![body]));
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };

        let (result, logs) = std::thread::spawn(move || {
            let capture = ThreadLogCapture::start();
            let result = run_extraction(&handles, &provider, "heron transcript", "osprey", "");
            (result, render(&capture.finish()))
        })
        .join()
        .expect("worker thread panic");

        assert!(result.is_none());
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert!(
            logs.contains("API extraction failed: runtime/invalid_response"),
            "{logs}"
        );
        assert_absent(
            &logs,
            &[
                "walrus",
                "heron",
                "osprey",
                "sk-route-removal-probe",
                "127.0.0.1",
                &body_length,
            ],
        );
    }

    #[test]
    fn a_refused_response_does_not_reach_a_second_provider() {
        // THE removal proof (seed audio-graph-3624). The one configured route
        // returns HTTP 200 with finish_reason "content_filter" — a provider
        // refusal. Before ADR-0038 an unusable draft escalated the repair prompt
        // (which embeds the draft plus transcript-derived context) to the NEXT
        // provider in a hardcoded chain, authorized only by a privacy boolean.
        //
        // Now: exactly ONE request reaches the wire, the error names the
        // normalized terminal status, and no other provider is named or dialled.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let refusal = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[]}" },
                "finish_reason": "content_filter"
            }]
        })
        .to_string();
        // Three responses are QUEUED so a surviving retry or repair would be
        // served rather than merely failing to connect — the assertion is on the
        // observed request count, not on the mock running out.
        let (base, request_count) = rt.block_on(spawn_counting_mock(vec![
            refusal.clone(),
            refusal.clone(),
            refusal,
        ]));

        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let attempt = std::thread::spawn(move || {
            let stamp = Mutex::new(None);
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &stamp,
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic");
        let err = attempt
            .outcome
            .expect_err("a refusal is not a usable completion");

        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a refused request must reach exactly one provider — no repair \
             escalation, no fallback hop"
        );
        assert!(err.contains("Refused"), "got: {err}");
        assert!(err.contains("route.openai_compatible"), "got: {err}");
        assert!(
            !err.contains("mistral.rs")
                && !err.contains("Native LLM")
                && !err.contains("OpenRouter"),
            "no other provider may be named, got: {err}"
        );
        // The request reached the wire (and was refused there), so the
        // attempted route must still be reported for the failure ledger.
        assert_eq!(
            attempt.attempted_route.map(|route| route.provider_id),
            Some("llm.api")
        );
    }

    #[test]
    fn a_validator_rejected_draft_repairs_on_the_same_provider_only() {
        // The rejected-draft half of the same proof: the draft is transport-OK but
        // the WRONG KIND, so the validator rejects it and the repair prompt runs.
        // It must run against the SAME endpoint — two requests to one provider, not
        // one request each to two.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let wrong_kind = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_graph_node\",\
\"id\":\"person:alice\",\"name\":\"Alice\",\"entity_type\":\"person\",\"description\":null}]}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base, request_count) = rt.block_on(spawn_counting_mock(vec![
            wrong_kind.clone(),
            wrong_kind.clone(),
            wrong_kind,
        ]));

        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let err = std::thread::spawn(move || {
            let stamp = Mutex::new(None);
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &stamp,
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic")
        .outcome
        .expect_err("the same-route repair reproduces the wrong kind");

        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one draft + one SAME-route repair, and no third attempt"
        );
        assert_eq!(err, "runtime/invalid_response");
    }

    /// ADR-0037 x ADR-0038: a draft rejected for MISSING CLAIM EVIDENCE
    /// repairs on the SAME route and never appears as a second-provider
    /// dispatch — the evidence-specific instance of the same-route repair
    /// proof above (`a_validator_rejected_draft_repairs_on_the_same_provider_only`
    /// covers `WrongOperationKind`; this covers `ClaimEvidenceRefused`). Before
    /// `audio-graph-3624` removed automatic cross-provider fallback, every
    /// validator rejection escalated to the next provider in the chain — the
    /// exact amplification ADR-0037's sequencing precondition exists to rule
    /// out for evidence rejections specifically.
    #[test]
    fn a_missing_evidence_rejection_repairs_on_the_same_provider_only() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let missing_evidence = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
        \"id\":\"note:decision\",\"title\":\"Decision\",\"body\":\"Alice met Bob.\",\
        \"tags\":[]}],\"confidence\":0.8}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let with_evidence = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
        \"id\":\"note:decision\",\"title\":\"Decision\",\"body\":\"Alice met Bob.\",\
        \"tags\":[],\"evidence\":{\"claim_class\":\"grounded_inference\",\
        \"span_id\":\"span-1\"}}],\"confidence\":0.8}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base, request_count) =
            rt.block_on(spawn_counting_mock(vec![missing_evidence, with_evidence]));

        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let outcome = std::thread::spawn(move || {
            let stamp = Mutex::new(None);
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &stamp,
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic")
        .outcome
        .expect("the same-route repair supplies the missing evidence");

        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one draft + one SAME-route repair, and no third attempt"
        );
        assert_eq!(
            outcome.patch.provenance.route_id.as_deref(),
            Some("route.openai_compatible")
        );
        assert!(matches!(
            outcome.patch.operations.first(),
            Some(ProjectionOperation::UpsertNote { id, .. }) if id == "note:decision"
        ));
    }

    #[test]
    fn served_model_echo_is_recorded_as_served_not_requested() {
        // ADR-0038 defect 3, end to end on the generic blocking path: the request
        // asks for `probe-model`, the response echoes a different served id, and
        // provenance must record the SERVED one with `model_source: Served`.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
        \"id\":\"note:a\",\"title\":\"T\",\"body\":\"B\",\"tags\":[],\
        \"evidence\":{\"claim_class\":\"grounded_inference\",\"span_id\":\"span-1\"}}],\
        \"confidence\":0.7}" },
                "finish_reason": "stop"
            }],
            "model": "probe-model-turbo"
        })
        .to_string();
        let (base, _count) = rt.block_on(spawn_counting_mock(vec![body]));

        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let outcome = std::thread::spawn(move || {
            let stamp = Mutex::new(None);
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &stamp,
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic")
        .outcome
        .expect("a valid notes draft");

        assert_eq!(outcome.patch.provenance.model, "probe-model-turbo");
        assert_eq!(
            outcome.patch.provenance.model_source,
            ModelIdentitySource::Served
        );
        assert_eq!(
            outcome.patch.provenance.route_id.as_deref(),
            Some("route.openai_compatible")
        );
        assert_eq!(outcome.patch.provenance.provider, "llm.api");
        let record = outcome.patch.route.as_ref().expect("route record");
        assert_eq!(record.terminal_status, TerminalStatus::Completed);
        assert_eq!(record.wire_skin, "chat_completions");
        // No prompt, reply, or credential text may ride in the route record.
        let json = serde_json::to_string(record).expect("serialize");
        assert!(!json.contains("sk-route-removal-probe"), "got: {json}");
        assert!(!json.contains("Alice met Bob"), "got: {json}");
        assert!(!json.contains("note:a"), "got: {json}");
    }

    #[test]
    fn a_model_id_enters_provenance_by_the_endpoint_its_client_dialled() {
        use crate::llm::route::model_id_fixtures::{PATH_CANARY, SECRET_CANARY, STORED};
        use crate::llm::route::{LOCAL_MODEL_PLACEHOLDER, WITHHELD_MODEL_PLACEHOLDER};
        use ModelIdentitySource::{Requested, Served};

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let reply = |served: Option<&str>| {
            let mut body = serde_json::json!({
                "choices": [{
                    "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
            \"id\":\"note:a\",\"title\":\"T\",\"body\":\"B\",\"tags\":[],\
            \"evidence\":{\"claim_class\":\"grounded_inference\",\"span_id\":\"span-1\"}}],\
            \"confidence\":0.7}" },
                    "finish_reason": "stop"
                }]
            });
            if let Some(served) = served {
                body["model"] = served.into();
            }
            body.to_string()
        };
        // Both clients dial a loopback server, so both models ran on the
        // user's machine: OpenRouter at a custom base URL is placed by that
        // URL, not by its name.
        let provenance = |openrouter: bool, served: Option<&str>, configured: &str| {
            let (base, _count) = rt.block_on(spawn_counting_mock(vec![reply(served)]));
            let (handles, provider) = if openrouter {
                let client = OpenRouterClient::new(crate::llm::openrouter::OpenRouterConfig {
                    base_url: base.clone(),
                    ..crate::llm::openrouter::OpenRouterConfig::with_defaults(
                        "probe-key".to_string(),
                        configured.to_string(),
                    )
                })
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
                let handles: BackendHandles = Arc::new(OpenRouterLlm::admitted(present(client)));
                let provider = LlmProvider::OpenRouter {
                    model: configured.to_string(),
                    base_url: base,
                    provider_order: None,
                    include_usage_in_stream: true,
                    api_key: "probe-key".to_string(),
                };
                (handles, provider)
            } else {
                let handles = handles_with_api_model(&base, configured);
                let provider = LlmProvider::Api {
                    endpoint: base,
                    api_key: "probe-key".to_string(),
                    model: configured.to_string(),
                };
                (handles, provider)
            };
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);
            std::thread::spawn(move || {
                let stamp = Mutex::new(None);
                run_projection_patch(
                    &handles,
                    &provider,
                    &job,
                    &ledger,
                    None.into(),
                    1,
                    100,
                    &stamp,
                    &Mutex::default(),
                    &mut SpeakerRepairBudget::default(),
                )
            })
            .join()
            .expect("worker thread panic")
            .outcome
            .expect("a valid notes draft")
            .patch
        };

        for (id, local, _) in STORED {
            for openrouter in [false, true] {
                // The server reports `id` as the model it served.
                let (served_model, served_source) =
                    if local == LOCAL_MODEL_PLACEHOLDER || local == WITHHELD_MODEL_PLACEHOLDER {
                        // No name may be kept, so the requested id is recorded.
                        ("probe-model".to_string(), Requested)
                    } else {
                        (
                            crate::llm::route::sanitize_route_metadata(local).expect("a name"),
                            Served,
                        )
                    };
                let patch = provenance(openrouter, Some(id), "probe-model");
                assert_eq!(
                    patch.provenance.model, served_model,
                    "served {id} {openrouter}"
                );
                assert_eq!(patch.provenance.model_source, served_source);
                assert_eq!(
                    patch.provenance.model_placement,
                    Some(ModelPlacement::Local)
                );
                let persisted = serde_json::to_string(&patch).expect("serialize the patch");
                assert!(!persisted.contains(PATH_CANARY), "{persisted}");
                assert!(!persisted.contains(SECRET_CANARY), "{persisted}");

                // The server reports nothing, so the configured id is
                // recorded: for a local server, often its model's path.
                let patch = provenance(openrouter, None, id);
                assert_eq!(
                    patch.provenance.model, local,
                    "configured {id} {openrouter}"
                );
                assert_eq!(patch.provenance.model_source, Requested);
                let persisted = serde_json::to_string(&patch).expect("serialize the patch");
                assert!(!persisted.contains(PATH_CANARY), "{persisted}");
                assert!(!persisted.contains(SECRET_CANARY), "{persisted}");
            }
        }
    }

    #[test]
    fn a_model_at_openrouters_host_keeps_its_namespace_through_a_reload() {
        // The endpoint decides, before anything is sent: no request is made.
        for (base_url, placement, expected) in [
            (
                crate::llm::openrouter::DEFAULT_BASE_URL,
                ModelPlacement::Remote,
                "anthropic/claude-sonnet-4",
            ),
            (
                "http://127.0.0.1:9/api/v1",
                ModelPlacement::Local,
                "claude-sonnet-4",
            ),
        ] {
            let route = authorize_route_dispatch(&LlmProvider::OpenRouter {
                model: "anthropic/claude-sonnet-4".to_string(),
                base_url: base_url.to_string(),
                provider_order: None,
                include_usage_in_stream: true,
                api_key: "probe-key".to_string(),
            })
            .expect("OpenRouter is authorized");
            let mut wire = WireOutcome::plain(
                TerminalStatus::Completed,
                ConstrainedDecodingGrade::Unconstrained,
            );
            wire.served_model = Some("anthropic/claude-sonnet-4".to_string());
            let output = projection_output_from_wire(
                &route,
                route.descriptor(),
                String::new(),
                "anthropic/claude-sonnet-4".to_string(),
                0,
                wire,
                base_url,
            );
            assert_eq!(output.model, expected, "{base_url}");
            assert_eq!(output.model_placement, placement);

            // The provenance written from it reads back the same.
            let provenance = crate::projections::ProjectionProvenance {
                provider: output.provider_id.to_string(),
                model: output.model.clone(),
                prompt_id: "notes-v1".to_string(),
                route_id: Some(output.route_id.to_string()),
                model_source: output.model_source,
                model_placement: Some(output.model_placement),
            };
            let stored = serde_json::to_value(&provenance).expect("serialize provenance");
            assert_eq!(
                stored["model_placement"],
                serde_json::to_value(placement).unwrap()
            );
            let read: crate::projections::ProjectionProvenance =
                serde_json::from_value(stored).expect("read provenance");
            assert_eq!(read, provenance, "{base_url}");
        }
    }

    #[test]
    fn a_mid_session_endpoint_repoint_fails_closed_instead_of_stamping_the_old_route() {
        // Critique finding 1: the job's `LlmProvider` is a session-start SNAPSHOT,
        // while egress goes through the job's copy of the shared client, which
        // `sync_llm_api_client_from_settings_cache` rebuilds on every settings
        // save. A snapshot authorized as Cerebras must not egress to a re-pointed
        // endpoint under the Cerebras route id and capability row.
        let handles = handles_with_only_api_client("https://api.openai.com/v1");
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let stale_snapshot = LlmProvider::Api {
            endpoint: crate::settings::CEREBRAS_BASE_URL.to_string(),
            api_key: "sk-cerebras".to_string(),
            model: "gpt-oss-120b".to_string(),
        };

        let attempt = run_projection_patch(
            &handles,
            &stale_snapshot,
            &job,
            &ledger,
            None.into(),
            1,
            100,
            &Mutex::new(None),
            &Mutex::default(),
            &mut SpeakerRepairBudget::default(),
        );
        let err = attempt
            .outcome
            .expect_err("a re-pointed client must fail closed");
        assert!(err.contains("route.cerebras_direct"), "got: {err}");
        assert!(err.contains("route.openai_compatible"), "got: {err}");
        assert!(err.contains("re-authorization required"), "got: {err}");
        assert!(
            !err.contains("api.openai.com") && !err.contains("sk-cerebras"),
            "the refusal must stay content-free, got: {err}"
        );
        // The refusal fires BEFORE the live route resolves, so nothing was
        // dialled and there is no attempted-route identity to report — the
        // caller correctly falls back to the (here, still-honest) snapshot.
        assert!(
            attempt.attempted_route.is_none(),
            "a refused, never-dialled dispatch must not report an attempted route"
        );
    }

    #[test]
    fn projection_api_repair_dial_does_not_erase_an_earlier_cloud_stamp() {
        // `run_projection_patch_on_route` dials `projection_api` TWICE (draft,
        // then same-route repair) against the SAME `attempted_route`
        // out-param. Both dials now send from the job's one client, so a
        // repair cannot land on a re-pointed one: a mid-job settings save
        // stops it instead. `stamp_attempted_route` still folds rather than
        // overwrites, so a stamp can only widen. This drives a REAL wire call
        // (against a loopback mock server) with a wider cloud stamp
        // pre-seeded, proving the fold holds through `projection_api` itself,
        // not just in the pure `fold` unit tests in `llm::route`.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{
                "message": { "content": "{}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base, _count) = rt.block_on(spawn_counting_mock(vec![body]));

        let handles = handles_with_only_api_client(&base);
        let api = api_provider_with_model(&base, "probe-model");
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let messages = projection_patch_prompt_messages(&job, &ledger, None).expect("prompt");
        let cache = ProjectionCacheContext {
            session_id: job.session_id.clone(),
            cache_breakpoint_message_index: 0,
            kind: job.kind.clone(),
            data_classes: crate::llm::provider::projection_data_classes(false),
        };

        std::thread::spawn(move || {
            let route = authorize_and_budget_route_dispatch(&handles, &provider)
                .expect("the loopback endpoint authorizes");
            // Seed the out-param as if a first (cloud) dial already ran and
            // stamped it — the exact state a repair dial inherits mid-job.
            let mut attempted_route = Some(AttemptedRouteIdentity {
                provider_id: "llm.api",
                requires_cloud_transfer: true,
            });

            let dispatch = CallDispatch::default();
            projection_api(
                &api,
                &route,
                &messages,
                &cache,
                &mut attempted_route,
                &dispatch,
            )
            .expect("the loopback mock responds");
            assert!(dispatch.was_sent(), "the dial's request was sent");

            assert_eq!(
                attempted_route,
                Some(AttemptedRouteIdentity {
                    provider_id: "llm.api",
                    requires_cloud_transfer: true,
                }),
                "a real second dial against a loopback client must not erase \
                 the first dial's cloud stamp"
            );
        })
        .join()
        .expect("worker thread panic");
    }

    // ----- end-to-end through the live worker thread -----------------------

    /// The field-bug kill shot at the REAL executor dispatch path (seed
    /// audio-graph-253c part 2). Drives two Notes-kind projection jobs through
    /// the ACTUAL `LlmExecutor` — `generate_projection_patch` -> `enqueue` ->
    /// the live `worker_loop` thread -> `run_projection_patch` ->
    /// `run_projection_patch_dispatch` -> `projection_patch_prompt_messages`
    /// -> a REAL wire call against a loopback mock — with job 1's outcome
    /// APPLIED to a `MaterializedNotes` in between, exactly what the
    /// scheduler's apply path does in production. Asserts job 2's ACTUAL WIRE
    /// REQUEST BODY (not just the pure prompt builder — part 1's
    /// `overwrite_storm_regression_next_job_prompt_contains_ids_from_previous_applied_patch`
    /// in `projection_llm.rs` already proved that layer) carries job 1's
    /// applied note id.
    ///
    /// Revert proof: hardcoding `run_projection_patch_dispatch`'s `notes`
    /// back to `let notes: Option<&MaterializedNotes> = None;` (the pre-part-2
    /// production behavior) makes this test fail, because job 2's prompt then
    /// omits the "Current notes state" block entirely and the wire request
    /// never carries `note:decision`.
    #[test]
    fn live_executor_dispatch_carries_job_ones_applied_note_id_into_job_twos_wire_request() {
        let rt = tokio::runtime::Runtime::new().expect("rt");

        let mut ledger = TranscriptLedger::new("session-livewire");
        ledger
            .apply_event(projection_test_event(
                "span-1",
                "Alice chose Soniox for the pilot.",
            ))
            .expect("seed ledger");

        // ----- Job 1: no notes exist yet (a real, empty MaterializedNotes for
        // this session — what `materialized_notes_snapshot_for_session`
        // returns on the first tick, NOT `None`).
        let job_one_response = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
        \"id\":\"note:decision\",\"title\":\"Provider decision\",\"body\":\"Alice chose Soniox for the pilot.\",\
        \"tags\":[],\"evidence\":{\"claim_class\":\"grounded_inference\",\"span_id\":\"span-1\"}}],\
        \"confidence\":0.9}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base_one, captured_one) = rt.block_on(spawn_capturing_mock(vec![job_one_response]));

        let make_client = |base: &str| {
            ApiClient::new(crate::llm::ApiConfig {
                endpoint: base.to_string(),
                api_key: Some("sk-livewire-probe".to_string()),
                model: "probe-model".to_string(),
                max_tokens: 64,
                temperature: 0.1,
            })
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
        };
        let provider_for = |base: &str| LlmProvider::Api {
            endpoint: base.to_string(),
            api_key: "sk-livewire-probe".to_string(),
            model: "probe-model".to_string(),
        };

        let executor_one = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(Some(make_client(&base_one)))),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        let job_one = ProjectionJob {
            id: "projection:session-livewire:notes:1".to_string(),
            session_id: "session-livewire".to_string(),
            kind: ProjectionKind::Notes,
            basis: ledger.current_basis(),
            priority: ProjectionPriority::Realtime,
            queued_at_ms: 10,
        };
        let empty_notes = crate::projections::MaterializedNotes::new("session-livewire");

        let attempt_one = executor_one.generate_projection_patch(
            job_one,
            ledger.clone(),
            Some(empty_notes),
            provider_for(&base_one),
            1,
            100,
        );
        let outcome_one = attempt_one.outcome.expect("job 1's draft succeeds");
        assert_eq!(
            captured_one.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "job 1 must reach the wire exactly once"
        );

        // Apply job 1's patch — the SAME effect the scheduler's apply path
        // has on `AppState::materialized_projection_state` in production.
        let mut notes_after_job_one =
            crate::projections::MaterializedNotes::new("session-livewire");
        notes_after_job_one
            .apply_patch(&outcome_one.patch, None)
            .expect("apply job 1's patch");
        assert!(
            notes_after_job_one
                .notes
                .iter()
                .any(|note| note.id == "note:decision"),
            "job 1's patch must have introduced note:decision"
        );

        // ----- Job 2: dispatched with job 1's resulting notes snapshot.
        let job_two_response = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[{\"type\":\"upsert_note\",\
        \"id\":\"note:decision\",\"title\":\"Provider decision\",\"body\":\"Alice chose Soniox for the pilot, confirmed.\",\
        \"tags\":[],\"evidence\":{\"claim_class\":\"grounded_inference\",\"span_id\":\"span-1\"}}],\
        \"confidence\":0.9}" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base_two, captured_two) = rt.block_on(spawn_capturing_mock(vec![job_two_response]));

        let executor_two = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(Some(make_client(&base_two)))),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        let job_two = ProjectionJob {
            id: "projection:session-livewire:notes:2".to_string(),
            session_id: "session-livewire".to_string(),
            kind: ProjectionKind::Notes,
            basis: ledger.current_basis(),
            priority: ProjectionPriority::Realtime,
            queued_at_ms: 20,
        };

        let attempt_two = executor_two.generate_projection_patch(
            job_two,
            ledger,
            Some(notes_after_job_one),
            provider_for(&base_two),
            2,
            200,
        );
        attempt_two.outcome.expect("job 2's draft succeeds");

        let requests_two = captured_two.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            requests_two.len(),
            1,
            "job 2 must reach the wire exactly once"
        );
        assert!(
            requests_two[0].contains("note:decision"),
            "job 2's ACTUAL WIRE REQUEST must carry job 1's applied note id — got: {}",
            requests_two[0]
        );
    }

    #[test]
    fn executor_thread_logs_no_reply_content_when_draft_and_repair_both_fail() {
        use crate::test_log_capture::{assert_process_logs_exclude, install, process_records};

        install();
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // Two completed replies that are not valid patches: each carries an
        // unknown operation type and a model-chosen operation id.
        let reply = |value: &str| {
            let patch = serde_json::json!({
                "operations": [{ "type": value, "id": "quokka-operation-sorrel" }]
            });
            serde_json::json!({
                "choices": [{
                    "message": { "content": patch.to_string() },
                    "finish_reason": "stop"
                }]
            })
            .to_string()
        };
        let (base, requests) = rt.block_on(spawn_capturing_mock(vec![
            reply("numbat-draft-myrtle"),
            reply("bilby-repair-willow"),
        ]));
        let executor = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(Some(probe_api_client(&base)))),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);

        let logged_before = process_records().len();
        let attempt = executor.generate_projection_patch(
            job,
            ledger,
            None::<crate::projections::MaterializedNotes>,
            LlmProvider::Api {
                endpoint: base,
                api_key: "sk-route-removal-probe".to_string(),
                model: "probe-model".to_string(),
            },
            1,
            100,
        );

        assert_eq!(
            requests.lock().unwrap_or_else(|e| e.into_inner()).len(),
            2,
            "the draft and the repair must both reach the wire"
        );
        assert_eq!(
            attempt.outcome.expect_err("the repair is still invalid"),
            "runtime/invalid_response"
        );
        // The worker thread is not this one, so its records are only in the
        // process log. Those logged since the job started must include the
        // path's own line.
        assert!(
            process_records()[logged_before..]
                .iter()
                .any(|record| record.message.contains("Projection patch route output"))
        );
        assert_process_logs_exclude(&[
            "numbat-draft-myrtle",
            "bilby-repair-willow",
            "quokka-operation-sorrel",
        ]);
    }

    #[test]
    fn an_executor_whose_worker_could_not_start_fails_at_once() {
        let executor = LlmExecutor {
            _lifetime: Arc::new(ExecutorLifetime(std::sync::Weak::new())),
            queue: Arc::new((
                Mutex::new(QueueState {
                    worker: Worker::Unavailable,
                    ..new_state()
                }),
                Condvar::new(),
            )),
            run: Arc::new(|_| unreachable!("no worker runs a job")),
            backends: Arc::new(empty_shared()),
        };
        // On its own thread: a regression would block here forever.
        let (done, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let chat = executor.chat_with_history(
                Vec::new(),
                String::new(),
                LlmProvider::LocalLlama,
                AdmittedClients::default(),
            );
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);
            let patch = executor.generate_projection_patch(
                job,
                ledger,
                None::<crate::projections::MaterializedNotes>,
                LlmProvider::LocalLlama,
                1,
                100,
            );
            let _ = done.send((
                chat.map(|_| ()),
                patch.outcome.map(|_| ()).map_err(String::from),
            ));
        });
        let (chat, patch) = outcome
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a job nobody will run must not wait for a reply");
        assert_eq!(chat, Err(executor_failure(Code::Internal)));
        assert_eq!(patch, Err("runtime/internal".to_string()));
    }

    /// What a native binding's panic can say.
    const JOB_PANIC_CANARY: &str = "wombat-private-model-dir";

    /// A stand-in for the backends. A chat whose graph context is `"panic"`
    /// reports that it has started, waits to be released, then panics. Every
    /// other job is answered as served.
    fn panicking_runner(started: mpsc::Sender<()>, release: mpsc::Receiver<()>) -> JobRunner {
        let started = StdMutex::new(started);
        let release = StdMutex::new(release);
        Arc::new(move |job| match job {
            LlmJob::Chat {
                graph_context,
                response_tx,
                ..
            } if graph_context == "panic" => {
                let _ = started.lock().unwrap().send(());
                let _ = release.lock().unwrap().recv();
                // Still owned here when the unwind starts, as in a real job.
                let _response_tx = response_tx;
                panic!("\"/home/{JOB_PANIC_CANARY}/model.gguf\" could not be read");
            }
            LlmJob::Chat { response_tx, .. } => {
                let _ = response_tx.try_send(LlmJobResult::Chat(Ok(ChatOutcome {
                    text: "served".to_string(),
                    tokens_used: 0,
                })));
            }
            LlmJob::Extract { response_tx, .. } => {
                let _ = response_tx.try_send(LlmJobResult::Extraction(Some(ExtractionResult {
                    entities: Vec::new(),
                    relations: Vec::new(),
                })));
            }
            LlmJob::ProjectionPatch { response_tx, .. } => {
                let _ =
                    response_tx.try_send(LlmJobResult::ProjectionPatch(ProjectionPatchAttempt {
                        prompt_staleness: None,
                        outcome: Err(ProjectionGenerationError::before_call(
                            Cause::ProviderCallFailed,
                            "served",
                        )),
                        attempted_route: None,
                        usage: ProjectionJobUsage::default(),
                    }));
            }
        })
    }

    /// Run `call` on its own thread: a regression would block it forever.
    fn spawn_caller<T: Send + 'static>(
        call: impl FnOnce() -> T + Send + 'static,
    ) -> mpsc::Receiver<T> {
        let (done, outcome) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(call());
        });
        outcome
    }

    fn chat_caller(
        executor: &LlmExecutor,
        tag: &str,
    ) -> mpsc::Receiver<Result<String, RuntimeDiagnostic>> {
        let (executor, tag) = (executor.clone(), tag.to_string());
        spawn_caller(move || {
            executor
                .chat_with_history(
                    Vec::new(),
                    tag,
                    LlmProvider::LocalLlama,
                    AdmittedClients::default(),
                )
                .map(|outcome| outcome.text)
        })
    }

    /// Run `work` on its own thread and fail if it has not returned in `limit`.
    fn within<T: Send + 'static>(
        limit: std::time::Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, outcome) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = done.send(work());
        });
        match outcome.recv_timeout(limit) {
            Ok(value) => value,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("no result within {limit:?}"),
            // The work panicked: surface that panic, not a closed channel.
            Err(mpsc::RecvTimeoutError::Disconnected) => match worker.join() {
                Err(panic) => std::panic::resume_unwind(panic),
                Ok(()) => unreachable!("the work returned without a result"),
            },
        }
    }

    /// Each wait inside the scenario is bounded on its own; this bounds it whole.
    const SCENARIO_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

    /// One job panics with a chat, an extraction and a projection queued
    /// behind it, and another chat arrives afterwards.
    fn run_job_panic_scenario() {
        let wait = std::time::Duration::from_secs(10);
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let executor =
            LlmExecutor::with_runner(empty_shared(), panicking_runner(started_tx, release_rx));

        let in_flight = chat_caller(&executor, "panic");
        started
            .recv_timeout(wait)
            .expect("the job that will panic starts");

        let queued_chat = chat_caller(&executor, "queued");
        let queued_extraction = spawn_caller({
            let executor = executor.clone();
            move || {
                executor
                    .extract_entities(
                        "text".to_string(),
                        "speaker".to_string(),
                        String::new(),
                        LlmProvider::LocalLlama,
                        LlmPriority::Background,
                    )
                    .is_some()
            }
        });
        let queued_patch = spawn_caller({
            let executor = executor.clone();
            move || {
                let (job, ledger) = projection_test_job(ProjectionKind::Notes);
                executor
                    .generate_projection_patch(
                        job,
                        ledger,
                        None::<crate::projections::MaterializedNotes>,
                        LlmProvider::LocalLlama,
                        1,
                        100,
                    )
                    .outcome
                    .map(|_| ())
                    .map_err(String::from)
            }
        });
        let deadline = std::time::Instant::now() + wait;
        loop {
            let queued = {
                let state = executor.queue.0.lock().unwrap();
                state.interactive.len() + state.background.len()
            };
            if queued == 3 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the three callers must be queued behind the running job"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        release.send(()).expect("release the job into its panic");

        let internal = Err(executor_failure(Code::Internal));
        assert_eq!(
            in_flight.recv_timeout(wait).expect("the in-flight caller"),
            internal
        );
        assert_eq!(
            queued_chat.recv_timeout(wait).expect("the queued chat"),
            internal
        );
        assert!(
            !queued_extraction
                .recv_timeout(wait)
                .expect("the queued extraction"),
            "a queued extraction must fall back, not be served"
        );
        assert_eq!(
            queued_patch
                .recv_timeout(wait)
                .expect("the queued projection"),
            Err("runtime/internal".to_string())
        );

        // The worker that ran the panicking job is gone. This one is served,
        // so the call started another.
        assert_eq!(
            chat_caller(&executor, "later")
                .recv_timeout(wait)
                .expect("a later caller"),
            Ok("served".to_string())
        );
        assert_eq!(executor.queue.0.lock().unwrap().worker, Worker::Running);
    }

    #[test]
    fn a_job_panic_fails_its_caller_and_the_queue_and_the_next_job_is_served() {
        within(SCENARIO_LIMIT, run_job_panic_scenario);
    }

    const JOB_PANIC_CHILD: &str = "AUDIOGRAPH_TEST_LLM_EXECUTOR_PANIC";

    #[test]
    #[ignore = "invoked in isolation by a_job_panic_payload_reaches_no_log_or_crash_report"]
    fn job_panic_child() {
        use crate::test_log_capture::{assert_process_logs_exclude, install, process_records};

        if std::env::var_os(JOB_PANIC_CHILD).is_none() {
            return;
        }
        crate::crash_handler::install();
        install();
        within(SCENARIO_LIMIT, run_job_panic_scenario);

        // This process ran nothing else, so the whole log is this scenario's.
        let logged: Vec<String> = process_records()
            .into_iter()
            .map(|record| record.message)
            .collect();
        assert!(
            logged.iter().any(|line| line
                == "LLM executor job panicked; retiring the worker and failing queued jobs"),
            "{logged:?}"
        );
        // The queued extraction says why it fell back, in its own words: not
        // the line a job dropped for any other reason logs.
        assert!(
            logged.iter().any(|line| line
                == "LLM extraction falling back: the executor worker ended on a job's panic"),
            "{logged:?}"
        );
        assert!(
            !logged
                .iter()
                .any(|line| line.starts_with("LLM executor extraction response failed")),
            "{logged:?}"
        );
        assert_process_logs_exclude(&[JOB_PANIC_CANARY]);
    }

    /// Run `command` to its end and collect its output, killing it at `limit`.
    fn output_within(
        mut command: std::process::Command,
        limit: std::time::Duration,
    ) -> std::process::Output {
        use std::io::Read;
        use std::process::Stdio;

        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the child test");
        // Drain both pipes while waiting: a full pipe would stall the child.
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stdout = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            bytes
        });
        let stderr = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            bytes
        });
        let deadline = std::time::Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll the child test") {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the child test did not finish within {limit:?}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        std::process::Output {
            status,
            stdout: stdout.join().expect("read the child's stdout"),
            stderr: stderr.join().expect("read the child's stderr"),
        }
    }

    #[test]
    fn a_job_panic_payload_reaches_no_log_or_crash_report() {
        let root = crate::storage_roots::test_root::process_root()
            .join(format!("audiograph-llm-executor-{}", uuid::Uuid::new_v4()));
        let mut child = crate::storage_roots::test_root::child_command(&root);
        child
            .args([
                "--exact",
                "llm::executor::tests::job_panic_child",
                "--ignored",
                "--nocapture",
            ])
            .env(crate::user_data::DATA_DIR_ENV, &root)
            .env(JOB_PANIC_CHILD, "1")
            .env("RUST_BACKTRACE", "0");
        // Twice the scenario's own bound, so a stuck scenario is reported by
        // the child and only a stuck child is killed here.
        let output = output_within(child, SCENARIO_LIMIT * 2);
        assert!(output.status.success(), "child status {}", output.status);
        let reports: Vec<_> = std::fs::read_dir(root.join("crashes"))
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        std::fs::remove_dir_all(root).unwrap();

        // The hook ran once, and recorded the operation and nothing else.
        assert_eq!(
            reports,
            ["AudioGraph crash report\n\nPayload:\n[redacted panic payload: llm.executor_job]\n"]
        );
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !printed.contains(JOB_PANIC_CANARY),
            "panic payload in child output"
        );
    }

    // Use the actual app slots and worker unwind boundary. The model-free
    // runner stands in for inference while holding the same guard as a job.
    fn local_slot_runner(job: LlmJob) {
        if matches!(&job, LlmJob::Chat { graph_context, .. } if graph_context == "production") {
            return run_job(job, &Mutex::default());
        }
        let LlmJob::Chat {
            backends,
            provider,
            graph_context,
            response_tx,
            ..
        } = job
        else {
            unreachable!()
        };
        fn call(available: bool, context: &str) -> Result<ChatOutcome, RuntimeDiagnostic> {
            available.then_some(()).ok_or_else(engine_not_loaded)?;
            if context == "interrupt" {
                panic!("private willow prompt");
            }
            Ok(ChatOutcome {
                text: "served".into(),
                tokens_used: 0,
            })
        }
        let outcome = match provider {
            LlmProvider::LocalLlama => {
                let slot = backends
                    .native_sender_slot()
                    .expect("the local route's slot");
                slot.lock()
                    .map_err(|_| executor_failure(Code::Internal))
                    .and_then(|guard| call(guard.resident.is_some(), &graph_context))
            }
            LlmProvider::MistralRs { .. } => {
                let slot = backends.mistralrs_slot().expect("the mistral route's slot");
                call(
                    MistralRsEngine::lock_for_inference(&slot).is_some(),
                    &graph_context,
                )
            }
            _ => unreachable!(),
        };
        response_tx.try_send(LlmJobResult::Chat(outcome)).unwrap();
    }

    #[test]
    fn a_panicking_job_releases_the_native_sender_for_the_next_job() {
        let shared = empty_shared();
        #[cfg(feature = "llm-llama")]
        let engine =
            LlmEngine::test_with_stream_pieces(vec!["served".into()], std::time::Duration::ZERO, 1);
        #[cfg(not(feature = "llm-llama"))]
        let engine = LlmEngine;
        shared.slots.llm_engine.lock().unwrap().resident = Some(engine);
        let executor = LlmExecutor::with_runner(shared, Arc::new(local_slot_runner));
        let chat = |context: &str| {
            executor.chat_with_history(
                Vec::new(),
                context.into(),
                LlmProvider::LocalLlama,
                AdmittedClients::default(),
            )
        };
        assert_eq!(chat("interrupt").unwrap_err(), no_worker_reply());
        assert_eq!(chat("next").unwrap().text, "served");
        #[cfg(feature = "llm-llama")]
        assert_eq!(chat("production").unwrap().text, "served");
    }

    #[test]
    fn a_panicking_job_rebuilds_mistral_once_then_leaves_it_unloaded() {
        let shared = empty_shared();
        let loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = loads.clone();
        *shared.slots.mistralrs_engine.lock().unwrap() =
            Some(MistralRsEngine::test_with_reload(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(MistralRsEngine::test_with_reload(move || {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Err("unexpected second reload".into())
                }))
            }));
        let executor = LlmExecutor::with_runner(shared, Arc::new(local_slot_runner));
        let chat = |context: &str| {
            executor.chat_with_history(
                Vec::new(),
                context.into(),
                LlmProvider::MistralRs {
                    model_id: "fixture".into(),
                },
                AdmittedClients::default(),
            )
        };
        assert_eq!(chat("interrupt").unwrap_err(), no_worker_reply());
        assert_eq!(loads.load(Ordering::SeqCst), 0);
        // mistral.rs is retired (#695): production dispatch stops at the
        // ADR-0033 provider gate and never reaches the engine slot.
        let refused = chat("production").unwrap_err();
        assert!(
            matches!(&refused, RuntimeDiagnostic::Runtime(d) if d.code == Code::PolicyBlocked),
            "{refused:?}"
        );
        assert_eq!(chat("next").unwrap().text, "served");
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(chat("interrupt").unwrap_err(), no_worker_reply());
        assert_eq!(chat("next").unwrap_err(), engine_not_loaded());
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert!(
            executor
                .backends
                .slots
                .mistralrs_engine
                .lock()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_failed_mistral_reload_leaves_an_empty_usable_slot_and_a_closed_reason() {
        let slot = Arc::new(Mutex::new(Some(MistralRsEngine::test_with_reload(|| {
            Err("private willow model directory".into())
        }))));
        poison(&slot);
        let capture = ThreadLogCapture::start();
        for _ in 0..2 {
            assert!(MistralRsEngine::lock_for_inference(&slot).is_none());
        }
        assert!(!slot.is_poisoned());
        let logs = render(&capture.finish());
        assert_eq!(
            logs.matches("llm.mistral_engine_reload_unavailable")
                .count(),
            1
        );
        assert!(!logs.contains("private willow"));
    }

    /// Poison `slot` the way a backend call that panics under its lock does.
    fn poison<T: Send + 'static>(slot: &Arc<Mutex<T>>) {
        let held = slot.clone();
        let _ = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("poison the slot");
        })
        .join();
        assert!(slot.is_poisoned());
    }

    #[test]
    fn extraction_refuses_a_poisoned_http_slot_and_an_unrecovered_native_slot() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // An endpoint that would answer, so a request would be counted.
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            "{}".to_string(),
            "{}".to_string(),
        ]));
        let allow = crate::asr::ProviderContentEgressPolicy::allow();

        // Without the native engines the slots can hold their stand-ins, whose
        // calls would log a failure line of their own.
        #[cfg(not(feature = "llm-llama"))]
        let llm_engine = LlmSlot::from(LlmEngine);
        #[cfg(feature = "llm-llama")]
        let llm_engine = LlmSlot::default();
        let shared = shared_with(LlmBackendSlots {
            llm_engine: Arc::new(Mutex::new(llm_engine)),
            api_client: Arc::new(Mutex::new(Some(probe_api_client(&base)))),
            openrouter_client: Arc::new(Mutex::new(Some(
                OpenRouterClient::new(crate::llm::openrouter::OpenRouterConfig {
                    base_url: base.clone(),
                    ..crate::llm::openrouter::OpenRouterConfig::with_defaults(
                        "sk-route-removal-probe".to_string(),
                        "probe-model".to_string(),
                    )
                })
                .with_content_egress_policy(allow),
            ))),
            mistralrs_engine: Arc::new(Mutex::new(None)),
        });
        let api_provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let openrouter_provider = LlmProvider::OpenRouter {
            model: "probe-model".to_string(),
            base_url: base,
            provider_order: None,
            include_usage_in_stream: true,
            api_key: "sk-route-removal-probe".to_string(),
        };
        let api_route =
            authorize_route_dispatch(&api_provider).expect("the loopback endpoint is authorized");
        let openrouter_route =
            authorize_route_dispatch(&openrouter_provider).expect("OpenRouter is authorized");

        // One job enters before the slots are poisoned and one after. Each
        // takes the client its route sends through, and both are refused.
        let api_job = OpenAiCompatLlm::admitted(AdmittedClient::copy_of(&shared.slots.api_client));
        poison(&shared.slots.llm_engine);
        poison(&shared.slots.api_client);
        poison(&shared.slots.openrouter_client);
        let openrouter_job =
            OpenRouterLlm::admitted(AdmittedClient::copy_of(&shared.slots.openrouter_client));
        let native_job = LocalLlamaLlm::new(shared.slots.llm_engine.clone());

        let capture = ThreadLogCapture::start();
        assert!(extract_native(&native_job, "text", "speaker").is_none());
        assert!(extract_api(&api_job, &api_route, "text", "speaker", "").is_none());
        assert!(
            extract_openrouter(&openrouter_job, &openrouter_route, "text", "speaker", "").is_none()
        );
        let logs = render(&capture.finish());

        assert_eq!(
            logs.matches("LLM extraction falling back: the backend slot is poisoned")
                .count(),
            3,
            "{logs}"
        );
        // No backend was called: none logged a failure of its own, and nothing
        // reached the endpoint.
        assert!(!logs.contains("extraction failed"), "{logs}");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn executor_chat_with_no_backends_returns_err_not_panic() {
        let exec = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        // Drives enqueue → worker_loop → run_chat → response over the channel.
        let result = exec.chat_with_history(
            Vec::new(),
            String::new(),
            LlmProvider::LocalLlama,
            AdmittedClients::default(),
        );
        assert!(result.is_err(), "chat with no backends resolves to an Err");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "Tao needs the main thread on macOS")]
    fn session_extraction_finishes_with_one_blocking_slot() {
        crate::user_data::in_private_test_process(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            tauri::async_runtime::set(rt.handle().clone());
            let app = crate::state::AppState::new();
            let handle = crate::speech::shared_test_app_handle();
            let session = app.current_session_id();
            let executor = LlmExecutor::with_runner(
                empty_shared(),
                Arc::new(|job| {
                    crate::shared_runtime::block_on(async {
                        tokio::task::spawn_blocking(|| ()).await.unwrap();
                    });
                    job.response_tx()
                        .try_send(LlmJobResult::Extraction(None))
                        .unwrap();
                }),
            );
            let count = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let workers = app.speech_workers.current();
            let deps = crate::speech::ExtractionDeps {
                active_session_id: &app.session_id,
                transcript_ledger: &app.transcript_ledger,
                expected_session_id: &session,
                turn_speaker_timeline: None,
                llm_engine: &app.llm_engine,
                api_client: &app.api_client,
                mistralrs_engine: &app.mistralrs_engine,
                llm_executor: &executor,
                llm_provider: &LlmProvider::LocalLlama,
                llm_allow_cloud_fallbacks: false,
                graph_extractor: &app.graph_extractor,
                knowledge_graph: &app.knowledge_graph,
                graph_snapshot: &app.graph_snapshot,
                pipeline_status: &app.status,
                app_handle: &handle,
            };
            // No runtime worker can start until block_on below. All four
            // running reservations and 32 waiting places are deterministic.
            for index in 0..37 {
                crate::speech::spawn_extraction_task(
                    &workers,
                    "A short utterance".into(),
                    "A".into(),
                    String::new(),
                    format!("segment-{index}"),
                    0.,
                    &deps,
                    &count,
                    &Arc::default(),
                );
            }
            let done = rt.block_on(workers.drain(std::time::Duration::from_secs(5)));
            rt.shutdown_background();
            assert!(
                done,
                "the provider and materializer must share the single blocking slot"
            );
            assert_eq!(
                count.load(Ordering::Relaxed),
                36,
                "all admitted jobs were published"
            );
        });
    }

    #[test]
    fn last_executor_owner_releases_the_idle_worker() {
        let executor = LlmExecutor::new(
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        );
        let queue = Arc::downgrade(&executor.queue);
        drop(executor);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while queue.strong_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(queue.strong_count(), 0, "idle worker still owns the queue");
    }

    #[test]
    fn executor_background_extraction_with_no_backends_returns_none() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let exec = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
        );
        let result = exec.extract_entities(
            "text".to_string(),
            "speaker".to_string(),
            String::new(),
            LlmProvider::LocalLlama,
            LlmPriority::Background,
        );
        assert!(result.is_none());
    }

    // ----- A job is sent under the configuration it entered with ------------

    const ADMISSION_MODEL: &str = "admission-probe-model";

    /// The restrictions a user approves a request under.
    fn strict_routing() -> crate::llm::openrouter::OpenRouterRoutingPolicy {
        crate::llm::openrouter::OpenRouterRoutingPolicy {
            data_collection: Some(crate::llm::openrouter::OpenRouterDataCollectionPolicy::Deny),
            zdr: Some(true),
            ..Default::default()
        }
    }

    fn openrouter_config(base: &str) -> crate::llm::openrouter::OpenRouterConfig {
        crate::llm::openrouter::OpenRouterConfig {
            base_url: base.to_string(),
            ..crate::llm::openrouter::OpenRouterConfig::with_defaults(
                "sk-route-removal-probe".to_string(),
                ADMISSION_MODEL.to_string(),
            )
        }
    }

    fn openrouter_client(
        base: &str,
        routing_policy: Option<crate::llm::openrouter::OpenRouterRoutingPolicy>,
    ) -> OpenRouterClient {
        OpenRouterClient::new(crate::llm::openrouter::OpenRouterConfig {
            routing_policy,
            ..openrouter_config(base)
        })
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
    }

    /// What a caller whose gate approved `client` passes to the executor.
    fn approved(client: &OpenRouterClient) -> AdmittedClients {
        AdmittedClients {
            openrouter: Some((client.config().clone(), client.content_egress_policy())),
            ..AdmittedClients::default()
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Queued {
        Projection,
        Extraction,
        Chat,
    }

    /// Queue one job of `kind` from its own thread and describe how it ended.
    fn queue_job(
        executor: LlmExecutor,
        kind: Queued,
        provider: LlmProvider,
        admitted: AdmittedClients,
    ) -> mpsc::Receiver<String> {
        spawn_caller(move || match kind {
            Queued::Projection => {
                let (job, ledger) = projection_test_job(ProjectionKind::Notes);
                let attempt = executor.generate_projection_patch(
                    job,
                    ledger,
                    None::<crate::projections::MaterializedNotes>,
                    provider,
                    1,
                    100,
                );
                format!(
                    "{:?}, route stamped: {}, calls: {}",
                    attempt.outcome.map(|_| ()).map_err(String::from),
                    attempt.attempted_route.is_some(),
                    attempt.usage.calls
                )
            }
            Queued::Extraction => {
                let extracted = executor.extract_entities(
                    "text".to_string(),
                    "speaker".to_string(),
                    String::new(),
                    provider,
                    LlmPriority::Background,
                );
                format!("extracted: {}", extracted.is_some())
            }
            Queued::Chat => {
                let reply = executor.chat_with_history(
                    Vec::new(),
                    "context".to_string(),
                    provider,
                    admitted,
                );
                format!("{:?}", reply.map(|outcome| outcome.text))
            }
        })
    }

    fn openrouter_provider(base: &str, provider_order: Option<Vec<String>>) -> LlmProvider {
        LlmProvider::OpenRouter {
            model: ADMISSION_MODEL.to_string(),
            base_url: base.to_string(),
            provider_order,
            include_usage_in_stream: true,
            api_key: "sk-route-removal-probe".to_string(),
        }
    }

    type OpenRouterSlot = Arc<Mutex<Option<OpenRouterClient>>>;

    /// The shared slots holding one OpenRouter client, and that client's slot.
    fn shared_with_openrouter(client: OpenRouterClient) -> (SharedBackends, OpenRouterSlot) {
        let slot = Arc::new(Mutex::new(Some(client)));
        let shared = shared_with(LlmBackendSlots {
            openrouter_client: slot.clone(),
            ..empty_slots()
        });
        (shared, slot)
    }

    /// An executor whose worker reports each job it takes, then waits to be
    /// released before running it.
    fn gated_executor(
        shared: SharedBackends,
    ) -> (LlmExecutor, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (taken_tx, taken) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let (taken_tx, release_rx) = (StdMutex::new(taken_tx), StdMutex::new(release_rx));
        let executor = LlmExecutor::with_runner(
            shared,
            Arc::new(move |job| {
                let _ = taken_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
                run_job(job, &Mutex::default());
            }),
        );
        (executor, taken, release)
    }

    /// Every captured request carries the restrictions of [`strict_routing`].
    fn assert_sent_under_strict_routing(requests: &StdMutex<Vec<String>>, expected: usize) {
        let requests = requests.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(requests.len(), expected, "requests on the wire");
        for body in requests.iter() {
            let body: serde_json::Value = serde_json::from_str(body).expect("a JSON request");
            let provider = &body["provider"];
            assert_eq!(provider["data_collection"], "deny", "{provider}");
            assert_eq!(provider["zdr"], true, "{provider}");
        }
    }

    fn completed_reply(content: &str) -> String {
        serde_json::json!({
            "choices": [{ "message": { "content": content }, "finish_reason": "stop" }]
        })
        .to_string()
    }

    /// A completed reply that is not a valid patch, so the job goes on to its
    /// repair.
    fn unusable_patch_reply() -> String {
        completed_reply(
            &serde_json::json!({
                "operations": [{ "type": "numbat-draft", "id": "quokka-operation" }]
            })
            .to_string(),
        )
    }

    const JOB_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    #[test]
    fn a_job_whose_client_was_replaced_while_it_waited_sends_nothing() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // An endpoint that would answer, so a request would be counted.
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![completed_reply("notes"); 12]));
        let strict = Some(strict_routing());
        let allow = crate::asr::ProviderContentEgressPolicy::allow();
        let block = crate::asr::ProviderContentEgressPolicy::block("explicit_policy_required");

        // (the routing the job entered with, what is saved while it waits: a
        // client's routing and content policy, or no client)
        for (entered_with, saved) in [
            // Routing loosened.
            (strict.clone(), Some((None, allow))),
            // Routing tightened.
            (None, Some((strict.clone(), allow))),
            // Cloud content blocked.
            (strict.clone(), Some((strict.clone(), block))),
            // The key removed: the slot is emptied.
            (strict.clone(), None),
        ] {
            for kind in [Queued::Projection, Queued::Extraction, Queued::Chat] {
                let entered = openrouter_client(&base, entered_with.clone());
                let admitted = approved(&entered);
                let (shared, slot) = shared_with_openrouter(entered);
                let (executor, taken, release) = gated_executor(shared);
                let ended = queue_job(executor, kind, openrouter_provider(&base, None), admitted);
                taken
                    .recv_timeout(JOB_WAIT)
                    .expect("the worker takes the job");
                *slot.lock().unwrap() = saved.clone().map(|(routing, content)| {
                    openrouter_client(&base, routing).with_content_egress_policy(content)
                });
                release.send(()).expect("release the job");

                let refused = match kind {
                    Queued::Projection => {
                        "Err(\"runtime/policy_blocked\"), route stamped: false, calls: 0"
                            .to_string()
                    }
                    Queued::Extraction => "extracted: false".to_string(),
                    Queued::Chat => format!(
                        "{:?}",
                        Err::<String, _>(executor_failure(Code::PolicyBlocked))
                    ),
                };
                assert_eq!(
                    ended.recv_timeout(JOB_WAIT).expect("the job is answered"),
                    refused,
                    "{kind:?}"
                );
            }
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_projection_whose_client_is_replaced_after_its_draft_sends_no_repair() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let slot: OpenRouterSlot = Arc::new(Mutex::new(None));
        let replacement: OpenRouterSlot = Arc::new(Mutex::new(None));
        // The save lands after the draft's request arrived and before it is
        // answered.
        let (base, requests) = rt.block_on(spawn_capturing_mock_with(
            vec![(200, unusable_patch_reply()), (200, unusable_patch_reply())],
            {
                let (slot, replacement) = (slot.clone(), replacement.clone());
                move |index| {
                    if index == 0 {
                        // Swapped, not dropped, as when a `reqwest::blocking`
                        // client could not be dropped on the mock's runtime.
                        std::mem::swap(
                            &mut *slot.lock().unwrap(),
                            &mut *replacement.lock().unwrap(),
                        );
                    }
                }
            },
        ));
        *slot.lock().unwrap() = Some(openrouter_client(&base, Some(strict_routing())));
        *replacement.lock().unwrap() = Some(openrouter_client(&base, None));
        let executor = LlmExecutor::new(
            Arc::default(),
            Arc::new(Mutex::new(None)),
            slot.clone(),
            Arc::new(Mutex::new(None)),
        );
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);

        let attempt = executor.generate_projection_patch(
            job,
            ledger,
            None::<crate::projections::MaterializedNotes>,
            openrouter_provider(&base, None),
            1,
            100,
        );

        let error = attempt.outcome.expect_err("the repair is refused");
        assert_eq!(error, "runtime/policy_blocked");
        // #614: refused before the repair was sent, so only the draft counts.
        assert_eq!(error.failure.cause, Cause::ClientRefused);
        assert_eq!(error.failure.phase, Some(ProjectionCallPhase::Repair));
        assert_eq!((attempt.usage.calls, attempt.usage.repair_calls), (1, 0));
        // The draft was dialled, so the attempt still names its route.
        assert!(attempt.attempted_route.is_some());
        // Both clients are taken out here, on this thread, for the reason the
        // swap gives. The slot held the looser one: the save happened.
        let saved = slot.lock().unwrap().take().expect("a client in the slot");
        assert_eq!(saved.config().routing_policy, None);
        assert!(replacement.lock().unwrap().take().is_some());
        assert_sent_under_strict_routing(&requests, 1);
    }

    #[test]
    fn a_save_between_two_transport_attempts_stops_the_second() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        for (status, second_attempt) in [
            // A transient failure, which the client retries after a backoff.
            (503, "the retry"),
            // A refused schema, which the projection resends in JSON mode.
            (400, "the format downgrade"),
        ] {
            let slot: OpenRouterSlot = Arc::new(Mutex::new(None));
            let replacement: OpenRouterSlot = Arc::new(Mutex::new(None));
            // The save lands after the first request arrived and before it is
            // answered. The second reply would be served if it were asked for.
            let (base, requests) = rt.block_on(spawn_capturing_mock_with(
                vec![(status, "{}".to_string()), (200, unusable_patch_reply())],
                {
                    let (slot, replacement) = (slot.clone(), replacement.clone());
                    move |index| {
                        if index == 0 {
                            // Swapped, not dropped, as when a
                            // `reqwest::blocking` client could not be dropped
                            // on the mock's runtime.
                            std::mem::swap(
                                &mut *slot.lock().unwrap(),
                                &mut *replacement.lock().unwrap(),
                            );
                        }
                    }
                },
            ));
            *slot.lock().unwrap() = Some(openrouter_client(&base, Some(strict_routing())));
            // The saved client differs only in blocking cloud content.
            *replacement.lock().unwrap() = Some(
                openrouter_client(&base, Some(strict_routing())).with_content_egress_policy(
                    crate::asr::ProviderContentEgressPolicy::block("explicit_policy_required"),
                ),
            );
            let executor = LlmExecutor::new(
                Arc::default(),
                Arc::new(Mutex::new(None)),
                slot.clone(),
                Arc::new(Mutex::new(None)),
            );
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);

            let attempt = executor.generate_projection_patch(
                job,
                ledger,
                None::<crate::projections::MaterializedNotes>,
                openrouter_provider(&base, None),
                1,
                100,
            );

            let error = attempt.outcome.expect_err(second_attempt);
            assert_eq!(
                error, "runtime/policy_blocked",
                "{second_attempt} must be refused"
            );
            // #614/#613: refused at the transport after the call's first
            // request was sent: the refusal's cause, and that one call.
            assert_eq!(
                error.failure,
                failure(Cause::ClientRefused, ProjectionCallPhase::Draft, None, None),
                "{second_attempt}"
            );
            assert_eq!(
                (attempt.usage.calls, attempt.usage.repair_calls),
                (1, 0),
                "{second_attempt}"
            );
            // Taken out on this thread, for the reason the swap gives.
            assert!(slot.lock().unwrap().take().is_some());
            assert!(replacement.lock().unwrap().take().is_some());
            assert_sent_under_strict_routing(&requests, 1);
        }
    }

    #[test]
    fn a_job_whose_client_was_rebuilt_unchanged_is_sent_under_the_policy_it_entered_with() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // In the order the jobs below send: a projection's draft and repair,
        // an extraction, a chat.
        let (base, requests) = rt.block_on(spawn_capturing_mock(vec![
            unusable_patch_reply(),
            unusable_patch_reply(),
            completed_reply("{}"),
            completed_reply("notes"),
        ]));

        for (kind, sent_as) in [
            (
                Queued::Projection,
                Some("Err(\"runtime/invalid_response\"), route stamped: true, calls: 2"),
            ),
            // What an extraction makes of this reply is not the point.
            (Queued::Extraction, None),
            (Queued::Chat, Some("Ok(\"notes\")")),
        ] {
            let entered = openrouter_client(&base, Some(strict_routing()));
            let admitted = approved(&entered);
            let (shared, slot) = shared_with_openrouter(entered);
            let (executor, taken, release) = gated_executor(shared);
            let ended = queue_job(executor, kind, openrouter_provider(&base, None), admitted);
            taken
                .recv_timeout(JOB_WAIT)
                .expect("the worker takes the job");
            // A save that changes nothing still builds a new client.
            *slot.lock().unwrap() = Some(openrouter_client(&base, Some(strict_routing())));
            release.send(()).expect("release the job");

            let ended = ended.recv_timeout(JOB_WAIT).expect("the job is answered");
            if let Some(sent_as) = sent_as {
                assert_eq!(ended, sent_as, "{kind:?}");
            }
        }
        assert_sent_under_strict_routing(&requests, 4);
    }

    #[test]
    fn a_chat_is_refused_unless_its_client_is_the_one_its_gate_approved() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // An endpoint that would answer, so a request would be counted.
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            completed_reply("notes"),
            completed_reply("notes"),
        ]));
        let (other, other_requests) =
            rt.block_on(spawn_counting_mock(vec![completed_reply("notes")]));
        let sent = |count: &std::sync::atomic::AtomicUsize| {
            count.load(std::sync::atomic::Ordering::SeqCst)
        };
        let allow = crate::asr::ProviderContentEgressPolicy::allow();
        let refused_and_not_queued =
            |shared: SharedBackends, provider: LlmProvider, admitted: AdmittedClients| {
                let executor = LlmExecutor::with_runner(
                    shared,
                    Arc::new(|_| unreachable!("a refused chat is not queued")),
                );
                let capture = ThreadLogCapture::start();
                let receipts = crate::llm::provider::ReceiptCapture::start();
                let reply = executor
                    .chat_with_history(Vec::new(), "context".to_string(), provider, admitted)
                    .map(|outcome| outcome.text);
                let receipts = receipts.finish();
                let logs = render(&capture.finish());
                assert_eq!(reply, Err(executor_failure(Code::PolicyBlocked)));
                // #773 review: the refusal is on record, as one receipt that
                // moved nothing.
                assert_eq!(receipts.len(), 1, "{receipts:?}");
                assert!(receipts[0].data_classes.is_empty(), "nothing moved");
                assert_eq!(
                    receipts[0].terminal_diagnostic,
                    Some(executor_failure(Code::PolicyBlocked))
                );
                assert!(
                    logs.contains(
                        "LLM chat refused: its client is not the one its request was admitted with"
                    ),
                    "{logs}"
                );
            };

        // OpenRouter: the gate approved strict routing, and a save since then
        // loosened it, tightened it the other way round, or removed the key.
        let strict = openrouter_client(&base, Some(strict_routing()));
        let loose = openrouter_client(&base, None);
        for (in_the_slot, admitted) in [
            (Some(loose.clone()), approved(&strict)),
            (Some(strict.clone()), approved(&loose)),
            (None, approved(&strict)),
        ] {
            let shared = shared_with(LlmBackendSlots {
                openrouter_client: Arc::new(Mutex::new(in_the_slot)),
                ..empty_slots()
            });
            refused_and_not_queued(shared, openrouter_provider(&base, None), admitted);
        }

        // The generic endpoint: the gate approved `base`, and a save since
        // then pointed the client at `other`. Both resolve to the same
        // provider id, so nothing but this comparison tells them apart.
        let gated = probe_api_client(&base);
        let shared = shared_with(LlmBackendSlots {
            api_client: Arc::new(Mutex::new(Some(probe_api_client(&other)))),
            ..empty_slots()
        });
        refused_and_not_queued(
            shared,
            LlmProvider::Api {
                endpoint: base.clone(),
                api_key: "sk-route-removal-probe".to_string(),
                model: "probe-model".to_string(),
            },
            AdmittedClients {
                api: Some((gated.config().clone(), allow)),
                ..AdmittedClients::default()
            },
        );
        assert_eq!(sent(&requests), 0);
        assert_eq!(sent(&other_requests), 0);

        // The client the gate approved is sent.
        let shared = shared_with(LlmBackendSlots {
            api_client: Arc::new(Mutex::new(Some(gated.clone()))),
            ..empty_slots()
        });
        let executor = LlmExecutor::with_runner(shared, production_runner());
        let reply = executor
            .chat_with_history(
                Vec::new(),
                "context".to_string(),
                LlmProvider::Api {
                    endpoint: base.clone(),
                    api_key: "sk-route-removal-probe".to_string(),
                    model: "probe-model".to_string(),
                },
                AdmittedClients {
                    api: Some((gated.config().clone(), allow)),
                    ..AdmittedClients::default()
                },
            )
            .map(|outcome| outcome.text);
        assert_eq!(reply, Ok("notes".to_string()));
        assert_eq!(sent(&requests), 1);
        assert_eq!(sent(&other_requests), 0);
    }

    #[test]
    fn a_projection_whose_worker_ends_after_its_dial_still_names_its_route() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            unusable_patch_reply(),
            unusable_patch_reply(),
        ]));
        let shared = shared_with(LlmBackendSlots {
            api_client: Arc::new(Mutex::new(Some(probe_api_client(&base)))),
            ..empty_slots()
        });
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let (started_tx, release_rx) = (StdMutex::new(started_tx), StdMutex::new(release_rx));
        // The worker runs the projection it takes to its end, dials included,
        // and then panics before the reply is sent.
        let executor = LlmExecutor::with_runner(
            shared,
            Arc::new(move |job| {
                let LlmJob::ProjectionPatch {
                    job,
                    ledger,
                    snapshots,
                    sequence,
                    created_at_ms,
                    provider,
                    backends,
                    attempted_route,
                    usage,
                    response_tx,
                } = job
                else {
                    unreachable!("only projections are queued");
                };
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
                let _ = run_projection_patch(
                    &backends,
                    &provider,
                    &job,
                    &ledger,
                    snapshots.view(),
                    sequence,
                    created_at_ms,
                    &attempted_route,
                    &usage,
                    &mut SpeakerRepairBudget::default(),
                );
                // Still owned here when the unwind starts, as in a real job.
                let _response_tx = response_tx;
                panic!("the worker ends after the dial");
            }),
        );
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let project = || {
            let (executor, provider) = (executor.clone(), provider.clone());
            spawn_caller(move || {
                let (job, ledger) = projection_test_job(ProjectionKind::Notes);
                executor.generate_projection_patch(
                    job,
                    ledger,
                    None::<crate::projections::MaterializedNotes>,
                    provider,
                    1,
                    100,
                )
            })
        };

        let dialled = project();
        started
            .recv_timeout(JOB_WAIT)
            .expect("the first projection starts");
        let never_started = project();
        let deadline = std::time::Instant::now() + JOB_WAIT;
        while executor.queue.0.lock().unwrap().background.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the second projection must be queued behind the first"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        release.send(()).expect("release the first projection");

        let dialled = dialled
            .recv_timeout(JOB_WAIT)
            .expect("the dialled projection's caller");
        assert_eq!(
            dialled.outcome.expect_err("its worker ended"),
            "runtime/internal"
        );
        assert_eq!(
            dialled.attempted_route,
            Some(AttemptedRouteIdentity::for_route(
                route_for_api_endpoint(&base),
                Some(&base)
            ))
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);

        let never_started = never_started
            .recv_timeout(JOB_WAIT)
            .expect("the queued projection's caller");
        assert_eq!(
            never_started.outcome.expect_err("its worker ended"),
            "runtime/internal"
        );
        assert_eq!(never_started.attempted_route, None);
    }

    #[test]
    fn a_projection_whose_dial_unwinds_after_its_request_was_sent_names_its_route() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![unusable_patch_reply()]));
        let shared = shared_with(LlmBackendSlots {
            api_client: Arc::new(Mutex::new(Some(probe_api_client(&base)))),
            ..empty_slots()
        });
        let (receipts_tx, receipts_rx) = std::sync::mpsc::channel();
        let receipts_tx = Mutex::new(receipts_tx);
        // The dial unwinds inside the client, after its first request passed
        // admission and was answered, before the dial returns.
        let executor = LlmExecutor::with_runner(
            shared,
            Arc::new(move |job| {
                let LlmJob::ProjectionPatch {
                    job,
                    ledger,
                    snapshots,
                    sequence,
                    created_at_ms,
                    provider,
                    backends,
                    attempted_route,
                    usage,
                    response_tx,
                } = job
                else {
                    unreachable!("only projections are queued");
                };
                let _response_tx = response_tx;
                crate::llm::http_diag::after_send::set(|| panic!("the dial unwinds"));
                let capture = crate::llm::provider::ReceiptCapture::start();
                let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = run_projection_patch(
                        &backends,
                        &provider,
                        &job,
                        &ledger,
                        snapshots.view(),
                        sequence,
                        created_at_ms,
                        &attempted_route,
                        &usage,
                        &mut SpeakerRepairBudget::default(),
                    );
                }));
                let _ = receipts_tx.lock().expect("receipts").send(capture.finish());
                match unwound {
                    Err(payload) => std::panic::resume_unwind(payload),
                    Ok(()) => unreachable!("the dial unwound"),
                }
            }),
        );
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let (outcome, token_lines) = spawn_caller(move || {
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);
            // As the projection job's own worker does: the token line is
            // armed before generation and given the tally it returns.
            let capture = ThreadLogCapture::start();
            let mut tokens = crate::speech::ProjectionJobTokens::arm(&job);
            let attempt = executor.generate_projection_patch(
                job,
                ledger,
                None::<crate::projections::MaterializedNotes>,
                provider,
                1,
                100,
            );
            tokens.record(attempt.usage);
            // That worker then unwinds too, before the job has an outcome.
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _tokens = tokens;
                panic!("the job's worker unwinds");
            }));
            assert!(unwound.is_err());
            let token_lines: Vec<String> = capture
                .finish()
                .into_iter()
                .filter(|record| record.message.starts_with("projection.job_tokens "))
                .map(|record| record.message)
                .collect();
            (attempt, token_lines)
        })
        .recv_timeout(JOB_WAIT)
        .expect("the projection's caller");

        assert_eq!(
            outcome.outcome.expect_err("its worker ended"),
            "runtime/internal"
        );
        assert_eq!(
            outcome.attempted_route,
            Some(AttemptedRouteIdentity::for_route(
                route_for_api_endpoint(&base),
                Some(&base)
            ))
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        // #613: the call sent before the unwind is counted once, and the job
        // writes exactly one token line, as unfinished.
        assert_eq!((outcome.usage.calls, outcome.usage.repair_calls), (1, 0));
        assert_eq!(
            token_lines,
            [
                "projection.job_tokens lane=notes outcome=unfinished calls=1 repair_calls=0 \
              usage_reports=0 input_tokens=unknown output_tokens=unknown \
              total_tokens=unknown cached_input_tokens=unknown"
            ]
        );
        // #698: the call that unwound after its send still left one receipt,
        // sent, with the closed internal diagnostic.
        let receipts = receipts_rx
            .recv_timeout(JOB_WAIT)
            .expect("the runner's receipts");
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert!(!receipts[0].data_classes.is_empty(), "{receipts:?}");
        assert_eq!(
            receipts[0]
                .terminal_diagnostic
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("runtime/internal")
        );
    }

    // ----- #614 closed generation causes, #613 calls and token counts -------

    fn invalid_graph_draft() -> String {
        serde_json::json!({
            "operations": [{
                "type": "upsert_note",
                "id": "note:wrong-kind",
                "title": "Wrong kind",
                "body": "A note operation in a graph patch."
            }]
        })
        .to_string()
    }

    fn valid_graph_draft() -> String {
        serde_json::json!({
            "operations": [{
                "type": "upsert_graph_node",
                "id": "person:alice",
                "name": "Alice",
                "entity_type": "person",
                "description": "Met Bob.",
                "evidence": {"claim_class": "grounded_inference", "span_id": "span-1"}
            }],
            "confidence": 0.9
        })
        .to_string()
    }

    fn reported(input: u32, output: u32, total: u32, cached: Option<u32>) -> ReportedTokenUsage {
        ReportedTokenUsage {
            input: Some(input),
            output: Some(output),
            total: Some(total),
            cached_input: cached,
        }
    }

    fn with_usage(
        mut output: ProjectionBackendOutput,
        usage: ReportedTokenUsage,
    ) -> ProjectionBackendOutput {
        output.wire.usage = Some(usage);
        output
    }

    /// Run a Graph job whose calls answer in turn from `answers`.
    fn run_graph_job_answering(
        answers: Vec<Result<ProjectionBackendOutput, ProjectionGenerationError>>,
    ) -> (
        Result<ProjectionPatchOutcome, ProjectionGenerationError>,
        ProjectionJobUsage,
    ) {
        let (job, ledger) = projection_test_job(ProjectionKind::Graph);
        let mut answers = answers.into_iter();
        let mut usage = ProjectionJobUsage::default();
        let outcome = run_projection_patch_on_route(
            // Every answer stands for a call whose request was sent.
            |_messages, dispatch| {
                dispatch.mark_sent();
                answers.next().expect("no call beyond the answers")
            },
            &projection_patch_prompt_messages(&job, &ledger, None).expect("initial prompt"),
            &job,
            &ledger,
            None.into(),
            1,
            100,
            &mut SpeakerRepairBudget::default(),
            &mut usage,
        );
        (outcome, usage)
    }

    fn failure(
        cause: Cause,
        phase: ProjectionCallPhase,
        provider_code: Option<&'static str>,
        status_class: Option<audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass>,
    ) -> ProjectionGenerationFailure {
        ProjectionGenerationFailure {
            cause,
            phase: Some(phase),
            provider_code,
            status_class,
        }
    }

    fn http_failure(status: u16) -> ProjectionGenerationError {
        ProjectionGenerationError::provider(&RuntimeDiagnostic::Runtime(
            audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorDiagnostic::from_http_status(
                status,
                true,
                RuntimeDiagnosticContext::new(RuntimeOperation::LanguageModelInference),
            ),
        ))
    }

    #[test]
    fn each_unfinished_completion_is_named_by_its_terminal_status() {
        for (status, cause) in [
            (TerminalStatus::Truncated, Cause::CompletionTruncated),
            (TerminalStatus::Refused, Cause::CompletionRefused),
            (TerminalStatus::Failed, Cause::CompletionFailed),
            (
                TerminalStatus::TransportLost,
                Cause::CompletionTransportLost,
            ),
        ] {
            let mut output = with_usage(
                projection_output(valid_graph_draft(), 9),
                reported(6, 3, 9, None),
            );
            output.wire.terminal_status = status;
            let (outcome, usage) = run_graph_job_answering(vec![Ok(output)]);
            let error = outcome.expect_err("an unfinished completion is not a patch");
            assert_eq!(
                error.failure,
                failure(cause, ProjectionCallPhase::Draft, None, None),
                "{status:?}"
            );
            // The answer was paid for: its counts are kept.
            assert_eq!(
                usage.to_string(),
                "calls=1 repair_calls=0 usage_reports=1 input_tokens=6 output_tokens=3 \
                 total_tokens=9 cached_input_tokens=unknown"
            );
        }
    }

    #[test]
    fn a_draft_call_that_fails_is_a_provider_failure_at_the_draft() {
        let (outcome, usage) = run_graph_job_answering(vec![Err(http_failure(429))]);
        let error = outcome.expect_err("the call failed");
        assert_eq!(error, "runtime/rate_limited");
        assert_eq!(
            error.failure.to_string(),
            "error_code=provider_call_failed phase=draft provider_code=rate_limited \
             status_class=client_error"
        );
        assert_eq!(
            (usage.calls, usage.repair_calls, usage.usage_reports),
            (1, 0, 0)
        );
    }

    #[test]
    fn a_failed_repair_call_is_named_at_the_repair_step() {
        let (outcome, usage) = run_graph_job_answering(vec![
            Ok(with_usage(
                projection_output(invalid_graph_draft(), 12),
                reported(10, 2, 12, Some(4)),
            )),
            Err(http_failure(502)),
        ]);
        let error = outcome.expect_err("the repair failed");
        assert_eq!(
            error.failure,
            failure(
                Cause::ProviderCallFailed,
                ProjectionCallPhase::Repair,
                Some("provider_unavailable"),
                Some(audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass::ServerError),
            )
        );
        // Two calls; only the draft answered, so only its counts are known.
        assert_eq!(
            usage.to_string(),
            "calls=2 repair_calls=1 usage_reports=1 input_tokens=10 output_tokens=2 \
             total_tokens=12 cached_input_tokens=4"
        );
    }

    #[test]
    fn a_repair_that_still_does_not_validate_is_repair_exhausted() {
        let (outcome, usage) = run_graph_job_answering(vec![
            Ok(projection_output(invalid_graph_draft(), 5)),
            Ok(projection_output(invalid_graph_draft(), 5)),
        ]);
        let error = outcome.expect_err("the repair is still invalid");
        assert_eq!(error, "runtime/invalid_response");
        assert_eq!(
            error.failure,
            failure(
                Cause::RepairExhausted,
                ProjectionCallPhase::Repair,
                None,
                None
            )
        );
        // Neither answer carried a usage block: every count is unknown.
        assert_eq!(
            usage.to_string(),
            "calls=2 repair_calls=1 usage_reports=0 input_tokens=unknown \
             output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown"
        );
    }

    #[test]
    fn a_truncated_repair_is_named_at_the_repair_step() {
        let mut truncated = projection_output(valid_graph_draft(), 5);
        truncated.wire.terminal_status = TerminalStatus::Truncated;
        let (outcome, _) = run_graph_job_answering(vec![
            Ok(projection_output(invalid_graph_draft(), 5)),
            Ok(truncated),
        ]);
        assert_eq!(
            outcome.expect_err("a truncated repair").failure,
            failure(
                Cause::CompletionTruncated,
                ProjectionCallPhase::Repair,
                None,
                None
            )
        );
    }

    #[test]
    fn a_job_with_one_repair_sums_both_calls() {
        let (outcome, usage) = run_graph_job_answering(vec![
            Ok(with_usage(
                projection_output(invalid_graph_draft(), 120),
                reported(100, 20, 120, Some(64)),
            )),
            Ok(with_usage(
                projection_output(valid_graph_draft(), 180),
                reported(150, 30, 180, Some(0)),
            )),
        ]);
        let outcome = outcome.expect("the repair validates");
        assert_eq!(outcome.tokens_used, 300, "the existing total is unchanged");
        assert_eq!(
            usage.to_string(),
            "calls=2 repair_calls=1 usage_reports=2 input_tokens=250 output_tokens=50 \
             total_tokens=300 cached_input_tokens=64"
        );
    }

    #[test]
    fn a_job_with_no_client_made_no_call() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let usage = Mutex::default();
        let attempt = run_projection_patch(
            &empty_api_handles(),
            &LlmProvider::Api {
                endpoint: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                model: "test".into(),
            },
            &job,
            &ledger,
            None.into(),
            1,
            100,
            &Mutex::new(None),
            &usage,
            &mut SpeakerRepairBudget::default(),
        );
        let error = attempt.outcome.expect_err("no client");
        assert_eq!(error, "API LLM client is not configured");
        assert_eq!(
            error.failure,
            failure(
                Cause::ClientUnavailable,
                ProjectionCallPhase::Draft,
                None,
                None
            )
        );
        assert_eq!(attempt.usage, ProjectionJobUsage::default());
        assert_eq!(*usage.lock().unwrap(), ProjectionJobUsage::default());
    }

    #[test]
    fn a_provider_without_a_blocking_route_is_route_refused() {
        let (job, ledger) = projection_test_job(ProjectionKind::Graph);
        let attempt = run_projection_patch(
            &empty_handles_for(&bedrock_settings()),
            &LlmProvider::AwsBedrock {
                region: "us-east-1".into(),
                model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
                credential_source: Default::default(),
            },
            &job,
            &ledger,
            None.into(),
            1,
            100,
            &Mutex::new(None),
            &Mutex::default(),
            &mut SpeakerRepairBudget::default(),
        );
        let error = attempt.outcome.expect_err("no blocking route");
        assert_eq!(error.failure.cause, Cause::RouteRefused);
        assert_eq!(attempt.usage.calls, 0);
    }

    #[test]
    fn executor_replies_without_a_patch_are_named() {
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let mismatched = LlmExecutor::with_runner(
            empty_shared(),
            Arc::new(|job| {
                if let LlmJob::ProjectionPatch { response_tx, .. } = job {
                    let _ = response_tx.try_send(LlmJobResult::Chat(Ok(ChatOutcome {
                        text: String::new(),
                        tokens_used: 0,
                    })));
                }
            }),
        );
        let attempt = mismatched.generate_projection_patch(
            job.clone(),
            ledger.clone(),
            None::<crate::projections::MaterializedNotes>,
            LlmProvider::LocalLlama,
            1,
            100,
        );
        assert_eq!(
            attempt.outcome.expect_err("a chat reply").failure,
            ProjectionGenerationFailure::new(Cause::ExecutorMismatch)
        );

        let unanswered =
            LlmExecutor::with_runner(empty_shared(), Arc::new(|job: LlmJob| drop(job)));
        let attempt = unanswered.generate_projection_patch(
            job,
            ledger,
            None::<crate::projections::MaterializedNotes>,
            LlmProvider::LocalLlama,
            1,
            100,
        );
        assert_eq!(
            attempt.outcome.expect_err("no reply").failure,
            ProjectionGenerationFailure::new(Cause::ExecutorUnavailable)
        );
    }

    /// The real client path: the counts come from the provider's usage
    /// blocks, the draft and its repair are both counted, and a count the
    /// repair's block omits is unknown.
    #[test]
    fn an_http_job_logs_the_counts_its_provider_reported() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let answer = |content: String, usage: serde_json::Value| {
            serde_json::json!({
                "choices": [{ "message": { "content": content }, "finish_reason": "stop" }],
                "usage": usage
            })
            .to_string()
        };
        let (base, _) = rt.block_on(spawn_counting_mock(vec![
            answer(
                invalid_graph_draft(),
                serde_json::json!({
                    "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
                    "prompt_tokens_details": { "cached_tokens": 80 }
                }),
            ),
            answer(
                valid_graph_draft(),
                serde_json::json!({
                    "prompt_tokens": 150, "completion_tokens": 30, "total_tokens": 180
                }),
            ),
        ]));
        let (job, ledger) = projection_test_job(ProjectionKind::Graph);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let attempt = std::thread::spawn(move || {
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &Mutex::new(None),
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic");
        let outcome = attempt.outcome.expect("the repair validates");
        assert_eq!(outcome.tokens_used, 300);
        assert_eq!(
            attempt.usage.to_string(),
            "calls=2 repair_calls=1 usage_reports=2 input_tokens=250 output_tokens=50 \
             total_tokens=300 cached_input_tokens=unknown"
        );
    }

    #[test]
    fn an_http_status_failure_logs_its_closed_code_and_class() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, _) = rt.block_on(spawn_capturing_mock_with(
            vec![(
                429,
                "{\"error\":{\"message\":\"quota-text-canary\"}}".to_string(),
            )],
            |_| {},
        ));
        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let attempt = std::thread::spawn(move || {
            run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &Mutex::new(None),
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            )
        })
        .join()
        .expect("worker thread panic");
        let error = attempt.outcome.expect_err("a 429");
        let line = format!("{} {}", error.failure, attempt.usage);
        assert_eq!(
            line,
            "error_code=provider_call_failed phase=draft provider_code=rate_limited \
             status_class=client_error calls=1 repair_calls=0 usage_reports=0 \
             input_tokens=unknown output_tokens=unknown total_tokens=unknown \
             cached_input_tokens=unknown"
        );
        assert_absent(
            &line,
            &["quota-text-canary", "127.0.0.1", "sk-route-removal-probe"],
        );
    }

    /// Run a Notes job against `handles` on a thread of its own (a blocking
    /// client cannot run on the mock's runtime), `before` first on it.
    fn run_api_notes_job(
        handles: BackendHandles,
        endpoint: &str,
        before: impl FnOnce() + Send + 'static,
    ) -> ProjectionPatchAttempt {
        run_api_notes_job_with_receipts(handles, endpoint, None, before).0
    }

    /// [`run_api_notes_job`], with the job's notes snapshot, returning the
    /// receipts this one job recorded on its own thread.
    fn run_api_notes_job_with_receipts(
        handles: BackendHandles,
        endpoint: &str,
        notes: Option<crate::projections::MaterializedNotes>,
        before: impl FnOnce() + Send + 'static,
    ) -> (ProjectionPatchAttempt, Vec<DataMovementReceipt>) {
        let provider = LlmProvider::Api {
            endpoint: endpoint.to_string(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            before();
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);
            let attempt = run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                notes.as_ref().into(),
                1,
                100,
                &Mutex::new(None),
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            );
            (attempt, capture.finish())
        })
        .join()
        .expect("worker thread panic")
    }

    /// #614/#613: the job's client is replaced after the executor's own
    /// check passed and before the transport's check, which refuses the
    /// draft: the cause is the refusal, and nothing was sent.
    #[test]
    fn a_refusal_at_the_transport_before_any_send_is_client_refused_and_counts_no_call() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![completed_reply("notes")]));
        let client = probe_api_client(&base);
        let slot = Arc::new(Mutex::new(Some(client.clone())));
        let handles: BackendHandles = Arc::new(OpenAiCompatLlm::admitted(AdmittedClient::Present(
            client.admitted_from(slot.clone()),
        )));
        let attempt = run_api_notes_job(handles, &base, move || {
            crate::llm::http_diag::before_leave::set(move || {
                slot.lock().unwrap().take();
            });
        });

        let error = attempt.outcome.expect_err("the transport refuses");
        assert_eq!(error, "runtime/policy_blocked", "the text is unchanged");
        assert_eq!(
            error.failure,
            failure(Cause::ClientRefused, ProjectionCallPhase::Draft, None, None)
        );
        assert_eq!(attempt.usage, ProjectionJobUsage::default());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// #613: a call the client stops before its send counts no call, and
    /// keeps the cause and text it had. (A deadline that runs out before the
    /// send cannot be reached here, under a 60 s budget; the transport's own
    /// test shows it reports no send.)
    #[test]
    fn calls_stopped_before_their_send_count_no_call() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![completed_reply("notes")]));
        // The prompt policy blocks cloud content.
        let blocked = probe_api_client(&base).with_content_egress_policy(
            crate::asr::ProviderContentEgressPolicy::block("explicit_policy_required"),
        );
        let attempt = run_api_notes_job(
            Arc::new(OpenAiCompatLlm::admitted(present(blocked))),
            &base,
            || {},
        );
        let error = attempt.outcome.expect_err("the prompt is blocked");
        assert_eq!(error, "runtime/policy_blocked");
        assert_eq!(error.failure.cause, Cause::ProviderCallFailed);
        assert_eq!(error.failure.provider_code, Some("policy_blocked"));
        assert_eq!(attempt.usage, ProjectionJobUsage::default());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);

        // An address that does not parse: the port is out of range.
        let invalid = "http://127.0.0.1:99999/v1";
        let attempt = run_api_notes_job(handles_with_only_api_client(invalid), invalid, || {});
        let error = attempt.outcome.expect_err("the address does not parse");
        assert_eq!(error, "runtime/request_rejected");
        assert_eq!(error.failure.cause, Cause::ProviderCallFailed);
        assert_eq!(error.failure.provider_code, Some("request_rejected"));
        assert_eq!(attempt.usage, ProjectionJobUsage::default());
    }

    /// #613: a reply that carries usage but no choice fails as before, and
    /// the job's tally keeps the usage the provider reported for it.
    #[test]
    fn a_reply_without_a_choice_keeps_its_usage() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            serde_json::json!({
                "choices": [],
                "usage": { "prompt_tokens": 15, "completion_tokens": 2, "total_tokens": 17 }
            })
            .to_string(),
        ]));
        let attempt = run_api_notes_job(handles_with_only_api_client(&base), &base, || {});
        let error = attempt.outcome.expect_err("no choice");
        assert_eq!(error, "runtime/invalid_response", "the text is unchanged");
        assert_eq!(
            error.failure.to_string(),
            "error_code=provider_call_failed phase=draft provider_code=invalid_response \
             status_class=none"
        );
        assert_eq!(
            attempt.usage.to_string(),
            "calls=1 repair_calls=0 usage_reports=1 input_tokens=15 output_tokens=2 \
             total_tokens=17 cached_input_tokens=unknown"
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// #613: a local engine's call with no usage report reports none:
    /// `unknown`, not the legacy zero the schema-constrained path returns.
    #[test]
    fn a_local_answer_without_a_usage_report_is_unknown_not_zero() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_call(ProjectionCallPhase::Draft);
        usage.record_report(local_wire(ConstrainedDecodingGrade::AdvertisedHint, None).usage);
        assert_eq!(
            usage.to_string(),
            "calls=1 repair_calls=0 usage_reports=0 input_tokens=unknown \
             output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown"
        );
        // The JSON-mode fallback keeps its real count.
        usage.record_report(local_wire(ConstrainedDecodingGrade::Unconstrained, Some(42)).usage);
        assert_eq!(usage.total_tokens(), Some(42));
    }

    // ----- the provider contract (#698) ---------------------------------------

    fn reply_with_usage(content: &str, input: u32, cached: u32) -> String {
        serde_json::json!({
            "choices": [{ "message": { "content": content }, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": input,
                "completion_tokens": 17,
                "total_tokens": input + 17,
                "prompt_tokens_details": { "cached_tokens": cached }
            }
        })
        .to_string()
    }

    #[test]
    fn a_chat_turn_records_one_receipt_with_its_usage_and_cache_reads() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![reply_with_usage(
            "notes", 4111, 1777,
        )]));
        let handles = handles_with_api_model(&base, "probe-model");
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };

        let outcome = run_chat(&handles, &provider, &[], "graph context").expect("chat");

        assert_eq!(outcome.text, "notes");
        assert_eq!(outcome.tokens_used, 4128);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let receipts =
            crate::llm::provider::recorded_receipts(|r| r.usage.input_tokens == Some(4111));
        assert_eq!(receipts.len(), 1, "one call, one receipt");
        let receipt = &receipts[0];
        assert_eq!(receipt.route_id, "route.openai_compatible");
        assert_eq!(receipt.provider_id, "llm.api");
        assert_eq!(
            receipt.data_classes,
            vec![
                audio_graph_provider_contract::DataClass::Prompts,
                audio_graph_provider_contract::DataClass::GraphContext,
            ]
        );
        assert_eq!(receipt.usage.total_tokens, Some(4128));
        assert_eq!(receipt.usage.cache_read_tokens, Some(1777));
        assert_eq!(receipt.usage.cache_write_tokens, None);
        assert_eq!(receipt.terminal_diagnostic, None);
    }

    #[test]
    fn every_projection_wire_call_records_a_transcript_receipt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // A reply that is no patch, twice: the draft and its repair each dial.
        let unusable = serde_json::json!({
            "operations": [{ "type": "numbat-draft", "id": "quokka-operation" }]
        })
        .to_string();
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            reply_with_usage(&unusable, 5333, 222),
            reply_with_usage(&unusable, 5333, 222),
        ]));
        let attempt = run_api_notes_job(handles_with_api_model(&base, "probe-model"), &base, || {});

        assert!(attempt.outcome.is_err(), "neither reply is a patch");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let receipts =
            crate::llm::provider::recorded_receipts(|r| r.usage.input_tokens == Some(5333));
        assert_eq!(receipts.len(), 2, "one receipt per wire call");
        for receipt in receipts {
            assert_eq!(receipt.route_id, "route.openai_compatible");
            assert_eq!(
                receipt.data_classes,
                vec![
                    audio_graph_provider_contract::DataClass::Prompts,
                    audio_graph_provider_contract::DataClass::TranscriptText,
                ]
            );
            assert_eq!(receipt.usage.cache_read_tokens, Some(222));
        }
    }

    #[test]
    fn a_projection_under_a_blocked_policy_records_a_receipt_that_moved_nothing() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![completed_reply("notes")]));
        let blocked = probe_api_client_with_model(&base, "blocked-receipt-probe")
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::block(
                "explicit_policy_required",
            ));
        // Only this job's own receipts: captured on its thread.
        let (attempt, receipts) = run_api_notes_job_with_receipts(
            Arc::new(OpenAiCompatLlm::admitted(present(blocked))),
            &base,
            None,
            || {},
        );

        assert!(attempt.outcome.is_err());
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert_eq!(receipts.len(), 1, "one refusal on record: {receipts:?}");
        let receipt = &receipts[0];
        assert_eq!(receipt.route_id, "route.openai_compatible");
        assert!(receipt.data_classes.is_empty(), "nothing moved");
        assert_eq!(
            receipt
                .terminal_diagnostic
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("runtime/policy_blocked")
        );
    }

    /// #698: a Notes projection whose prompt renders the live notes outline
    /// carries `Notes`, minted into its proof and recorded on every receipt.
    #[test]
    fn a_notes_projection_with_its_outline_records_the_notes_class() {
        use audio_graph_provider_contract::DataClass;
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let unusable = serde_json::json!({
            "operations": [{ "type": "numbat-draft", "id": "quokka-operation" }]
        })
        .to_string();
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            reply_with_usage(&unusable, 61, 0),
            reply_with_usage(&unusable, 61, 0),
        ]));
        let (attempt, receipts) = run_api_notes_job_with_receipts(
            handles_with_api_model(&base, "probe-model"),
            &base,
            Some(crate::projections::MaterializedNotes::new("session-1")),
            || {},
        );
        assert!(attempt.outcome.is_err());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(receipts.len(), 2, "one receipt per wire call");
        for receipt in &receipts {
            assert_eq!(
                receipt.data_classes,
                vec![
                    DataClass::Prompts,
                    DataClass::TranscriptText,
                    DataClass::Notes
                ]
            );
        }

        // Without the snapshot the outline is not rendered, and no `Notes`.
        assert_eq!(
            crate::llm::provider::projection_data_classes(false),
            TRANSCRIPT_DATA_CLASSES.to_vec()
        );
    }

    /// #698: a chat its provider refuses before any proof is minted (here,
    /// the job has no client) is on record as a receipt that moved nothing.
    #[test]
    fn a_chat_refused_before_its_mint_records_a_receipt_that_moved_nothing() {
        let handles: BackendHandles = Arc::new(OpenAiCompatLlm::admitted(AdmittedClient::Absent));
        let provider = LlmProvider::Api {
            endpoint: "http://127.0.0.1:9/v1".to_string(),
            api_key: String::new(),
            model: "probe-model".to_string(),
        };
        let (result, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let result = run_chat(&handles, &provider, &[], "graph context");
            (result, capture.finish())
        })
        .join()
        .expect("worker thread panic");

        assert_eq!(
            result.expect_err("no client"),
            executor_failure(Code::InvalidConfiguration)
        );
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert!(receipts[0].data_classes.is_empty(), "nothing moved");
        assert_eq!(
            receipts[0].terminal_diagnostic,
            Some(executor_failure(Code::InvalidConfiguration))
        );
    }

    /// #698: an extraction's receipt keeps the served model and the usage
    /// the provider reported, cache reads included.
    #[test]
    fn an_extraction_receipt_keeps_its_served_model_and_usage() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let extraction = serde_json::json!({ "entities": [], "relations": [] }).to_string();
        let reply = serde_json::json!({
            "model": "served-extraction-model",
            "choices": [{ "message": { "content": extraction }, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 70,
                "completion_tokens": 5,
                "total_tokens": 75,
                "prompt_tokens_details": { "cached_tokens": 33 }
            }
        })
        .to_string();
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![reply]));
        let handles = handles_with_only_api_client(&base);
        let provider = LlmProvider::Api {
            endpoint: base,
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let (result, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let result = run_extraction(&handles, &provider, "Alice met Bob", "Alice", "");
            (result, capture.finish())
        })
        .join()
        .expect("worker thread panic");

        assert!(result.is_some(), "the extraction parsed");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        let receipt = &receipts[0];
        assert_eq!(
            receipt.model_identity_source,
            audio_graph_provider_contract::ModelIdentitySource::Served
        );
        assert!(receipt.served_model.is_some());
        assert_eq!(receipt.usage.input_tokens, Some(70));
        assert_eq!(receipt.usage.total_tokens, Some(75));
        assert_eq!(receipt.usage.cache_read_tokens, Some(33));
        assert_eq!(
            receipt.data_classes,
            TRANSCRIPT_DATA_CLASSES.to_vec(),
            "an extraction carries the transcript"
        );
    }

    /// The vLLM structured-output request a server refuses was sent, so it
    /// keeps its own receipt; the JSON-mode resend that answers gets another.
    #[test]
    fn a_vllm_extraction_fallback_records_one_receipt_per_attempt() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let extraction = serde_json::json!({ "entities": [], "relations": [] }).to_string();
        let reply = serde_json::json!({
            "model": "served-fallback-model",
            "choices": [{ "message": { "content": extraction }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 40, "completion_tokens": 4, "total_tokens": 44 }
        })
        .to_string();
        let (base, bodies) = rt.block_on(spawn_capturing_mock_with(
            vec![(400, "{}".to_string()), (200, reply)],
            |_| {},
        ));
        // A `vllm` path makes the client try structured outputs first.
        let endpoint = format!("{base}/vllm/v1");
        let handles = handles_with_only_api_client(&endpoint);
        let provider = LlmProvider::Api {
            endpoint,
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        let (result, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let result = run_extraction(&handles, &provider, "Alice met Bob", "Alice", "");
            (result, capture.finish())
        })
        .join()
        .expect("worker thread panic");

        assert!(result.is_some(), "the JSON-mode resend parsed");
        assert_eq!(bodies.lock().expect("bodies").len(), 2, "two wire attempts");
        assert_eq!(receipts.len(), 2, "one receipt per attempt: {receipts:?}");
        let refused = &receipts[0];
        assert_eq!(refused.data_classes, TRANSCRIPT_DATA_CLASSES.to_vec());
        assert!(refused.terminal_diagnostic.is_some());
        let answered = &receipts[1];
        assert_eq!(answered.terminal_diagnostic, None);
        assert_eq!(
            answered.served_model.as_deref(),
            Some("served-fallback-model")
        );
        assert_eq!(answered.usage.total_tokens, Some(44));
    }

    /// A job holds one provider, admitted from its own route. Handed one of
    /// another backend, it is refused, never dialled in the route's place.
    #[test]
    fn a_job_is_never_dispatched_to_a_provider_of_another_route() {
        let openrouter = LlmProvider::OpenRouter {
            model: "openai/gpt-5.2".into(),
            base_url: crate::llm::openrouter::DEFAULT_BASE_URL.into(),
            provider_order: None,
            include_usage_in_stream: true,
            api_key: String::new(),
        };
        let local = empty_local_handles();
        assert_eq!(
            run_chat(&local, &openrouter, &[], "ctx").expect_err("another route"),
            executor_failure(Code::PolicyBlocked)
        );
        assert!(run_extraction(&local, &openrouter, "Alice met Bob", "Alice", "").is_none());

        let (job, ledger) = projection_test_job(ProjectionKind::Notes);
        let attempt = run_projection_patch(
            &local,
            &openrouter,
            &job,
            &ledger,
            None.into(),
            1,
            100,
            &Mutex::new(None),
            &Mutex::default(),
            &mut SpeakerRepairBudget::default(),
        );
        assert!(attempt.outcome.is_err());
        assert_eq!(
            attempt.usage,
            ProjectionJobUsage::default(),
            "no call was made"
        );
    }

    /// With a local engine loaded, an OpenRouter job whose client is missing
    /// reports the missing client: the engine is not tried in its place.
    #[cfg(not(feature = "llm-llama"))]
    #[test]
    fn a_loaded_local_engine_never_serves_a_cloud_route() {
        let shared = shared_with(LlmBackendSlots {
            llm_engine: Arc::new(Mutex::new(LlmEngine.into())),
            ..empty_slots()
        });
        let openrouter = LlmProvider::OpenRouter {
            model: "openai/gpt-5.2".into(),
            base_url: crate::llm::openrouter::DEFAULT_BASE_URL.into(),
            provider_order: None,
            include_usage_in_stream: true,
            api_key: String::new(),
        };
        let handles = shared.admit(&openrouter);
        assert_eq!(handles.route().id, "route.openrouter");
        assert_eq!(
            run_chat(&handles, &openrouter, &[], "ctx").expect_err("no client"),
            executor_failure(Code::InvalidConfiguration)
        );
    }

    /// #773 review: a wire call that followed a redirect and then unwound on
    /// the redirected send leaves one receipt per request: the redirected
    /// POST sent with no diagnostic, and the unwound one sent with the
    /// closed `internal` diagnostic. The aggregate counter alone would
    /// record only one.
    #[test]
    fn an_unwind_after_a_followed_redirect_records_both_sends() {
        let provider = api_provider_with_model("http://127.0.0.1:9/v1", "probe-model");
        let auth = provider
            .mint(&crate::llm::provider::CHAT_DATA_CLASSES)
            .expect("mint");
        let template = LlmReceiptTemplate::from_dispatch(&auth, "cloud_http", None, None);
        let receipts = std::thread::spawn(move || {
            let sends = std::cell::Cell::new(0_u64);
            let requests_sent = || sends.get();
            let capture = crate::llm::provider::ReceiptCapture::start();
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = metered_wire(
                    &template,
                    &requests_sent,
                    || -> Result<(), HttpFailure> {
                        sends.set(sends.get() + 1);
                        crate::llm::http_diag::wire_attempts::sent();
                        crate::llm::http_diag::wire_attempts::redirected();
                        sends.set(sends.get() + 1);
                        crate::llm::http_diag::wire_attempts::sent();
                        panic!("the redirected send unwinds");
                    },
                    |_| (None, UsageReport::default()),
                );
            }));
            assert!(unwound.is_err(), "the call unwound");
            capture.finish()
        })
        .join()
        .expect("the test thread");
        assert_eq!(receipts.len(), 2, "{receipts:?}");
        for receipt in &receipts {
            assert_eq!(
                receipt.data_classes,
                crate::llm::provider::CHAT_DATA_CLASSES.to_vec(),
                "each request was sent"
            );
        }
        assert_eq!(
            receipts[0].terminal_diagnostic, None,
            "the followed redirect"
        );
        assert_eq!(
            receipts[1].terminal_diagnostic,
            Some(executor_failure(Code::Internal))
        );
    }

    /// #773 review: a blocking chat whose client unwinds after its request
    /// was sent still leaves exactly one receipt: sent, with the closed
    /// `internal` diagnostic. A chat that returns leaves only its own.
    #[test]
    fn a_blocking_chat_that_unwinds_after_its_send_records_one_sent_receipt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![
            completed_reply("notes"),
            completed_reply("notes"),
        ]));
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };

        let handles = handles_with_only_api_client(&base);
        let unwinding = provider.clone();
        let (unwound, receipts) = std::thread::spawn(move || {
            crate::llm::http_diag::after_send::set(|| panic!("the chat client unwinds"));
            let capture = crate::llm::provider::ReceiptCapture::start();
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = run_chat(&handles, &unwinding, &[], "graph context");
            }));
            (unwound.is_err(), capture.finish())
        })
        .join()
        .expect("the test thread");
        assert!(unwound, "the chat unwound");
        assert_eq!(requests.load(Ordering::SeqCst), 1, "its request was sent");
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(
            receipts[0].data_classes,
            crate::llm::provider::CHAT_DATA_CLASSES.to_vec()
        );
        assert_eq!(
            receipts[0].terminal_diagnostic,
            Some(executor_failure(Code::Internal))
        );

        let handles = handles_with_only_api_client(&base);
        let (outcome, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let outcome = run_chat(&handles, &provider, &[], "graph context");
            (outcome, capture.finish())
        })
        .join()
        .expect("the test thread");
        assert_eq!(outcome.expect("a completed chat").text, "notes");
        assert_eq!(receipts.len(), 1, "one receipt, not two: {receipts:?}");
        assert_eq!(receipts[0].terminal_diagnostic, None);
    }

    /// #773 review: a projection or extraction whose admitted client was
    /// replaced by a save before the worker ran is refused before any proof
    /// is minted, and is on record as one receipt that moved nothing. The
    /// projection still ends as `ClientRefused`; the extraction still falls
    /// back to the local extractor.
    #[test]
    fn a_replaced_client_refusal_is_recorded_for_projection_and_extraction() {
        let _guard = COOLDOWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        EXTRACTION_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, requests) = rt.block_on(spawn_counting_mock(vec![completed_reply("{}")]));
        let (other, _) = rt.block_on(spawn_counting_mock(vec![completed_reply("{}")]));
        let provider = LlmProvider::Api {
            endpoint: base.clone(),
            api_key: "sk-route-removal-probe".to_string(),
            model: "probe-model".to_string(),
        };
        // The job's copy, then a save that points the slot elsewhere.
        let replaced = || -> BackendHandles {
            let slot = Arc::new(Mutex::new(Some(probe_api_client(&base))));
            let copy = AdmittedClient::copy_of(&slot);
            *slot.lock().expect("slot") = Some(probe_api_client(&other));
            Arc::new(OpenAiCompatLlm::admitted(copy))
        };
        let refused = |receipts: &[DataMovementReceipt]| {
            assert_eq!(receipts.len(), 1, "{receipts:?}");
            assert!(receipts[0].data_classes.is_empty(), "nothing moved");
            assert_eq!(
                receipts[0].terminal_diagnostic,
                Some(executor_failure(SendRefused::Replaced.report()))
            );
        };

        let handles = replaced();
        let extraction_provider = provider.clone();
        let (result, receipts) = std::thread::spawn(move || {
            let capture = crate::llm::provider::ReceiptCapture::start();
            let result =
                run_extraction(&handles, &extraction_provider, "Alice met Bob", "Alice", "");
            (result, capture.finish())
        })
        .join()
        .expect("the test thread");
        assert!(result.is_none(), "the local fallback takes over");
        refused(&receipts);

        let handles = replaced();
        let (outcome, receipts) = std::thread::spawn(move || {
            let (job, ledger) = projection_test_job(ProjectionKind::Notes);
            let capture = crate::llm::provider::ReceiptCapture::start();
            let attempt = run_projection_patch(
                &handles,
                &provider,
                &job,
                &ledger,
                None.into(),
                1,
                100,
                &Mutex::new(None),
                &Mutex::default(),
                &mut SpeakerRepairBudget::default(),
            );
            (attempt.outcome, capture.finish())
        })
        .join()
        .expect("the test thread");
        assert!(outcome.is_err(), "the projection is refused");
        refused(&receipts);
        assert_eq!(requests.load(Ordering::SeqCst), 0, "nothing was sent");
    }
}
