//! LLM inference engine backed by llama-cpp-2.
//!
//! Wraps [`LlamaBackend`] and [`LlamaModel`] for in-process GGUF model
//! inference.  Supports grammar-constrained entity extraction (via GBNF) and
//! free-form chat generation.
//!
//! ## Persistent-context actor (ADR-0012, Phase 0a)
//!
//! `LlamaContext` is **not** `Send`, so it cannot live in the
//! `Arc<Mutex<LlmSlot>>` shared application state. Previously each
//! inference call created — and threw away — a fresh `LlamaContext`, paying the
//! KV-cache allocation cost every time. Phase 0a moves the model **and** a
//! single long-lived `LlamaContext` onto a dedicated thread (an actor); calls
//! arrive over a channel and replies go back over a one-shot channel, so the
//! public `&self` API (`extract_entities`, `chat`) is unchanged and still
//! synchronous from the caller's perspective.
//!
//! Each call resets the persistent context's KV cache (`clear_kv_cache`) before
//! running the tokenize → decode → sample sequence, so calls are independent
//! and deterministic (extraction is seeded with 42). The wins are eliminating
//! per-call context creation and establishing the warm-context foundation that
//! the instruction-prefix-reuse optimization (Phase 0b) and the real-time S2S
//! agent will build on. This work also fixed a latent bug in the generation
//! loop (tokens were appended at a stale KV position, which `llama_decode`
//! rejects) — previously unhit because the local extraction model's download
//! URL 404'd, so this inference path had never actually executed end-to-end.
//! Because one context now serves every request, calls serialize through the
//! actor (extraction is `Background` priority, so this is acceptable for the
//! notes pipeline).

#[cfg(feature = "llm-llama")]
use std::num::NonZeroU32;
#[cfg(feature = "llm-llama")]
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode as Code, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction as Action, RuntimeTransport,
};
#[cfg(feature = "llm-llama")]
use llama_cpp_2::context::LlamaContext;
#[cfg(feature = "llm-llama")]
use llama_cpp_2::context::params::LlamaContextParams;
#[cfg(feature = "llm-llama")]
use llama_cpp_2::llama_backend::LlamaBackend;
#[cfg(feature = "llm-llama")]
use llama_cpp_2::llama_batch::LlamaBatch;
#[cfg(feature = "llm-llama")]
use llama_cpp_2::model::params::LlamaModelParams;
#[cfg(feature = "llm-llama")]
use llama_cpp_2::model::{AddBos, LlamaModel};
#[cfg(feature = "llm-llama")]
use llama_cpp_2::sampling::LlamaSampler;
use tokio_util::sync::CancellationToken;

use crate::graph::entities::ExtractionResult;
use crate::llm::http_diag::diagnostic;
use crate::llm::stream_contract::FinishReason;

const NATIVE: RuntimeDiagnosticContext =
    RuntimeDiagnosticContext::new(RuntimeOperation::LanguageModelInference)
        .with_transport(RuntimeTransport::Native);

/// Closed diagnostic for an in-process engine. Native error text and model
/// output stop at the engine boundary; only this category leaves it.
pub(super) const fn engine_failure(code: Code) -> RuntimeDiagnostic {
    diagnostic(code, NATIVE)
}

/// The selected local engine has no usable model; loading one is the fix.
pub(super) const fn engine_not_loaded() -> RuntimeDiagnostic {
    RuntimeDiagnostic::Runtime(RuntimeErrorDiagnostic::new(
        Code::ProviderUnavailable,
        false,
        Action::ReviewConfiguration,
        NATIVE,
    ))
}

/// Run a model load so that a panic inside the binding cannot carry the model
/// path past this frame. llama-cpp-2 asserts in debug builds that the path
/// exists and puts the path in the message, and the file can go away after
/// `engine_loop` looked. Inside the scope the crash hook records the operation
/// code alone and prints nothing; the payload is dropped here.
#[cfg(any(test, feature = "llm-llama"))]
fn load_redacted<T>(load: impl FnOnce() -> Option<T>) -> Result<T, RuntimeDiagnostic> {
    crate::crash_handler::catch_redacted_panic(
        crate::crash_handler::RedactedPanicOp::LlmModelLoad,
        load,
    )
    .ok()
    .flatten()
    .ok_or_else(engine_not_loaded)
}

/// Parse a local model's extraction output. A parse failure is classified
/// here so neither the output nor the parser's quote of it leaves the engine.
#[cfg(any(test, feature = "llm-llama"))]
fn parse_extraction(output: &str) -> Result<ExtractionResult, RuntimeDiagnostic> {
    // The fine-tuned model emits JSON directly, but be defensive: slice out the
    // outermost { .. } object in case the model wraps it in prose.
    let json = extract_json_object(output).unwrap_or(output);
    serde_json::from_str(json).map_err(|_| engine_failure(Code::InvalidResponse))
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// A chat message with role and content.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChatMessage {
    pub role: String, // "user", "assistant", "system"
    pub content: String,
}

/// Response from the chat endpoint.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChatResponse {
    pub message: ChatMessage,
    pub tokens_used: u32,
}

/// A completed chat generation plus the token usage the backend reported.
///
/// Internal carrier so the blocking chat path (`LlmExecutor::chat_with_history`
/// → `commands::send_chat_message`) can surface a real `tokens_used` count
/// instead of a hard-coded 0. `tokens_used` is the total (prompt + completion)
/// when the backend exposes it; backends that genuinely do not report usage
/// set it to 0 (never fabricated).
#[derive(Debug, Clone)]
pub struct ChatOutcome {
    pub text: String,
    pub tokens_used: u32,
}

/// Sampling settings used by the local llama.cpp chat loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LlmChatParams {
    pub max_tokens: u32,
    pub temperature: f32,
}

impl Default for LlmChatParams {
    fn default() -> Self {
        Self {
            max_tokens: 512,
            temperature: 0.7,
        }
    }
}

/// Engine-owned stream events emitted by the local llama.cpp actor.
///
/// This is deliberately separate from `streaming::TokenDelta`: the actor owns
/// llama.cpp generation and usage accounting, while `streaming.rs` owns the
/// provider-neutral IPC-facing bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmStreamEvent {
    Delta {
        content: String,
    },
    Done {
        full_text: String,
        finish_reason: FinishReason,
        prompt_tokens: u32,
        completion_tokens: u32,
        total_tokens: u32,
    },
    Cancelled {
        full_text: String,
    },
    Error {
        diagnostic: RuntimeDiagnostic,
        full_text: String,
    },
}

// ---------------------------------------------------------------------------
// LlmEngine — persistent-context actor (ADR-0012 Phase 0a)
// ---------------------------------------------------------------------------

/// Request sent to the engine actor thread. Each variant carries a one-shot
/// reply channel so the calling thread can block for the result, preserving the
/// previous synchronous `&self` API.
#[cfg(feature = "llm-llama")]
enum EngineReq {
    Extract {
        text: String,
        speaker: String,
        reply: SyncSender<Result<ExtractionResult, RuntimeDiagnostic>>,
    },
    Chat {
        messages: Vec<ChatMessage>,
        graph_context: String,
        params: LlmChatParams,
        reply: SyncSender<Result<ChatOutcome, RuntimeDiagnostic>>,
    },
    StreamChat {
        messages: Vec<ChatMessage>,
        graph_context: String,
        params: LlmChatParams,
        cancel: CancellationToken,
        events: tokio::sync::mpsc::Sender<LlmStreamEvent>,
    },
    Shutdown,
}

#[cfg(feature = "llm-llama")]
struct ActorMessage {
    req: EngineReq,
    // The queue owns the claim until dispatch completes, even if the caller cancels.
    _claim: Option<ResidentClaim>,
}

#[cfg(feature = "llm-llama")]
enum ActorResident {
    Idle(audio_graph_local_compute::IdleResident<IdleActor>),
    Active {
        lease: audio_graph_local_compute::ResidentLease,
        token: IdleActor,
        claims: usize,
    },
}

#[cfg(feature = "llm-llama")]
type Residency = std::sync::Arc<std::sync::Mutex<Option<ActorResident>>>;

#[cfg(feature = "llm-llama")]
fn finish_actor_residency(residency: &Residency) {
    let mut resident = residency.lock().unwrap();
    if let Some(ActorResident::Idle(idle)) = resident.as_ref()
        && idle.unload().is_err()
    {
        // Another thread is evicting this actor. Retain its lookup handle so a
        // racing unload can report Busy until that thread releases the lease.
        return;
    }
    resident.take();
}

#[cfg(feature = "llm-llama")]
struct ResidentClaim(Residency);

#[cfg(feature = "llm-llama")]
impl ResidentClaim {
    fn acquire(residency: &Residency) -> Option<Self> {
        let mut slot = residency.lock().unwrap();
        *slot = Some(match slot.take()? {
            ActorResident::Idle(idle) => {
                let (mut token, lease) = match idle.resume_or_return() {
                    Ok(active) => active,
                    Err(idle) => {
                        *slot = Some(ActorResident::Idle(idle));
                        return None;
                    }
                };
                token.armed = false;
                ActorResident::Active {
                    lease,
                    token,
                    claims: 1,
                }
            }
            ActorResident::Active {
                lease,
                token,
                claims,
            } => ActorResident::Active {
                lease,
                token,
                claims: claims + 1,
            },
        });
        Some(Self(residency.clone()))
    }
}

#[cfg(feature = "llm-llama")]
impl Drop for ResidentClaim {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap();
        if let Some(ActorResident::Active { claims, .. }) = slot.as_mut() {
            *claims -= 1;
            if *claims == 0
                && let Some(ActorResident::Active {
                    lease, mut token, ..
                }) = slot.take()
            {
                token.armed = true;
                *slot = Some(ActorResident::Idle(lease.park(token)));
            }
        }
    }
}

/// What a load puts in the slot.
///
/// The caller resolves the managed model path. The slot reads current compute
/// settings when it loads the model. Explicit unload also invalidates earlier
/// autoload requests that have yet to acquire the slot.
#[cfg(feature = "llm-llama")]
pub(crate) struct LlmLoadSpec {
    pub path: std::path::PathBuf,
    pub settings: std::sync::Arc<std::sync::RwLock<crate::settings::AppSettings>>,
    pub scheduler: audio_graph_local_compute::LocalResourceScheduler,
}

/// A load a test puts in place of the native one.
#[cfg(all(test, feature = "llm-llama"))]
type TestLoader = fn(&LlmLoadSpec) -> Result<LlmEngine, RuntimeDiagnostic>;

/// The resident handle and the desired model share a lock so concurrent callers
/// serialize eviction recovery and installation.
#[derive(Default)]
pub struct LlmSlot {
    pub(crate) resident: Option<LlmEngine>,
    #[cfg(feature = "llm-llama")]
    desired: Option<LlmLoadSpec>,
    #[cfg(all(test, feature = "llm-llama"))]
    test_loader: Option<TestLoader>,
}

impl LlmSlot {
    pub(crate) fn has_load_target(&self) -> bool {
        #[cfg(feature = "llm-llama")]
        if self.desired.is_some() {
            return true;
        }
        self.resident.is_some()
    }
}

#[cfg(test)]
impl From<LlmEngine> for LlmSlot {
    fn from(engine: LlmEngine) -> Self {
        Self {
            resident: Some(engine),
            #[cfg(feature = "llm-llama")]
            desired: None,
            #[cfg(feature = "llm-llama")]
            test_loader: None,
        }
    }
}

#[cfg(feature = "llm-llama")]
impl LlmSlot {
    fn unload(&mut self) -> Result<bool, Code> {
        let mut removed = false;
        if let Some(engine) = &self.resident {
            let residency = engine.tx.residency.as_ref().ok_or(Code::Unsupported)?;
            let idle = {
                let mut resident = residency.lock().unwrap();
                if matches!(*resident, Some(ActorResident::Active { .. })) {
                    return Err(Code::LocalResourceBusy);
                }
                resident.take()
            };
            // The actor locks residency after dropping its native resources.
            // Never wait for its acknowledgement while holding that lock.
            if let Some(ActorResident::Idle(token)) = idle {
                match token.unload() {
                    Ok(was_resident) => removed = was_resident,
                    Err(code) => {
                        *residency.lock().unwrap() = Some(ActorResident::Idle(token));
                        return Err(code);
                    }
                }
            }
            engine.tx.lifetime.wait();
        }
        self.resident = None;
        self.desired = None;
        Ok(removed)
    }

    pub(super) fn load(
        &mut self,
        spec: Option<LlmLoadSpec>,
        replace: bool,
    ) -> Result<LlmEngine, RuntimeDiagnostic> {
        fn load_pinned(spec: &LlmLoadSpec) -> Result<LlmEngine, RuntimeDiagnostic> {
            let compute = spec
                .settings
                .read()
                .map_err(|_| engine_failure(Code::Internal))?
                .local_compute
                .clone();
            LlmEngine::load_pinned(&spec.path.to_string_lossy(), &compute, &spec.scheduler)
        }
        #[cfg(test)]
        let load_pinned = self.test_loader.unwrap_or(load_pinned);
        self.load_with(spec, replace, load_pinned)
    }

    fn load_with(
        &mut self,
        spec: Option<LlmLoadSpec>,
        replace: bool,
        load: impl FnOnce(&LlmLoadSpec) -> Result<LlmEngine, RuntimeDiagnostic>,
    ) -> Result<LlmEngine, RuntimeDiagnostic> {
        if let Some(engine) = self.resident.as_ref() {
            if !replace && let Ok(engine) = engine.pinned() {
                return Ok(engine);
            }
            if let Some(residency) = &engine.tx.residency {
                let mut resident = residency.lock().unwrap();
                if matches!(*resident, Some(ActorResident::Active { .. })) {
                    return Err(engine_failure(Code::LocalResourceBusy));
                }
                let idle = resident.take();
                drop(resident);
                // Dropping the parked token requests shutdown and waits for
                // native teardown. An eviction in progress owns that token.
                drop(idle);
                engine.tx.lifetime.wait();
            }
        }
        self.resident = None;
        let desired = spec
            .as_ref()
            .or(self.desired.as_ref())
            .ok_or_else(engine_not_loaded)?;
        let result = load(desired);
        // Busy admission is retryable even when autoload has never installed a
        // resident. A permanently invalid replacement keeps the previous target.
        if spec.is_some()
            && (result.is_ok()
                || result.as_ref().err() == Some(&engine_failure(Code::LocalResourceBusy)))
        {
            self.desired = spec;
        }
        let engine = result?;
        let mut cached = engine.clone();
        cached.claim = None;
        self.resident = Some(cached);
        Ok(engine)
    }
}

/// Orders opportunistic loads against explicit unloads of the same application slot.
#[cfg(feature = "llm-llama")]
pub(crate) struct LlmModelLifecycle {
    slot: std::sync::Arc<std::sync::Mutex<LlmSlot>>,
    unload_epoch: std::sync::atomic::AtomicU64,
}

#[cfg(feature = "llm-llama")]
impl LlmModelLifecycle {
    pub(crate) fn new(slot: std::sync::Arc<std::sync::Mutex<LlmSlot>>) -> Self {
        Self {
            slot,
            unload_epoch: Default::default(),
        }
    }

    pub(crate) fn unload(&self) -> Result<bool, Code> {
        let mut slot = self.slot.try_lock().map_err(|err| match err {
            std::sync::TryLockError::WouldBlock => Code::LocalResourceBusy,
            std::sync::TryLockError::Poisoned(_) => Code::Internal,
        })?;
        let removed = slot.unload()?;
        // An empty slot can still have an autoload waiting for a runtime thread.
        self.unload_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(removed)
    }

    pub(crate) fn schedule_autoload(
        self: &std::sync::Arc<Self>,
        workers: &std::sync::Arc<crate::worker_group::SessionWorkerGroup>,
        runtime: &tokio::runtime::Handle,
        spec: LlmLoadSpec,
    ) -> bool {
        use std::sync::atomic::Ordering;
        let epoch = self.unload_epoch.load(Ordering::SeqCst);
        let lifecycle = self.clone();
        let owner = workers.clone();
        workers.submit(runtime, &crate::worker_group::AUTOLOAD, async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut slot = lifecycle
                    .slot
                    .lock()
                    .map_err(|_| engine_failure(Code::Internal))?;
                if !owner.is_closed() && lifecycle.unload_epoch.load(Ordering::SeqCst) == epoch {
                    slot.load(Some(spec), false)?;
                }
                Ok::<(), RuntimeDiagnostic>(())
            })
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(diagnostic)) => log::warn!("Local LLM autoload unavailable: {diagnostic}"),
                Err(error) => log::warn!("llm.autoload_worker_failed panic={}", error.is_panic()),
            }
        })
    }
}

/// Native LLM engine using llama.cpp via llama-cpp-2 bindings.
///
/// A handle to a dedicated actor thread that owns the `LlamaModel` and a
/// long-lived `LlamaContext` (neither of which needs to be `Send` to cross the
/// channel — only the request/reply messages do). The handle itself is
/// `Send + Sync` and lives in the application's shared LLM slot.
#[cfg(feature = "llm-llama")]
#[derive(Clone)]
pub struct LlmEngine {
    tx: std::sync::Arc<ActorSender>,
    claim: Option<std::sync::Arc<ResidentClaim>>,
}

#[cfg(feature = "llm-llama")]
#[derive(Default)]
struct ActorLifetime {
    finished: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

#[cfg(feature = "llm-llama")]
impl ActorLifetime {
    fn wait(&self) {
        let finished = self.finished.lock().unwrap();
        drop(self.wake.wait_while(finished, |done| !*done).unwrap());
    }
}

#[cfg(feature = "llm-llama")]
struct ActorDone(std::sync::Arc<ActorLifetime>);

#[cfg(feature = "llm-llama")]
impl Drop for ActorDone {
    fn drop(&mut self) {
        *self.0.finished.lock().unwrap() = true;
        self.0.wake.notify_all();
    }
}

#[cfg(feature = "llm-llama")]
struct ActorSender {
    residency: Option<Residency>,
    tx: Sender<ActorMessage>,
    lifetime: std::sync::Arc<ActorLifetime>,
}

#[cfg(feature = "llm-llama")]
impl ActorSender {
    fn send(&self, req: EngineReq) -> Result<(), RuntimeDiagnostic> {
        let claim = self.claim()?;
        self.tx
            .send(ActorMessage { req, _claim: claim })
            .map_err(|_| engine_not_loaded())
    }

    fn claim(&self) -> Result<Option<ResidentClaim>, RuntimeDiagnostic> {
        if *self.lifetime.finished.lock().unwrap() {
            return Err(engine_not_loaded());
        }
        self.residency
            .as_ref()
            .map(|resident| ResidentClaim::acquire(resident).ok_or_else(engine_not_loaded))
            .transpose()
    }
}

#[cfg(feature = "llm-llama")]
impl Drop for ActorSender {
    fn drop(&mut self) {
        let _ = self.tx.send(ActorMessage {
            req: EngineReq::Shutdown,
            _claim: None,
        });
    }
}

#[cfg(feature = "llm-llama")]
struct IdleActor {
    tx: Sender<ActorMessage>,
    lifetime: std::sync::Arc<ActorLifetime>,
    actor: std::thread::ThreadId,
    armed: bool,
}

#[cfg(feature = "llm-llama")]
impl Drop for IdleActor {
    fn drop(&mut self) {
        if self.armed && self.actor != std::thread::current().id() {
            let _ = self.tx.send(ActorMessage {
                req: EngineReq::Shutdown,
                _claim: None,
            });
            self.lifetime.wait();
        }
    }
}

#[cfg(feature = "llm-llama")]
impl LlmEngine {
    /// Load a GGUF model from disk and start the engine actor thread.
    ///
    /// Blocks until the thread has loaded the model + created the persistent
    /// context, so load failures surface synchronously (as before).
    pub fn new(model_path: &str) -> Result<Self, String> {
        Self::with_compute(
            model_path,
            &Default::default(),
            &crate::settings::compute::scheduler(),
        )
        .map_err(|d| d.to_string())
    }

    pub fn with_compute(
        model_path: &str,
        settings: &crate::settings::LocalComputeSettings,
        scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Result<Self, RuntimeDiagnostic> {
        let mut engine = Self::load_pinned(model_path, settings, scheduler)?;
        engine.claim.take();
        Ok(engine)
    }

    fn load_pinned(
        model_path: &str,
        settings: &crate::settings::LocalComputeSettings,
        scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Result<Self, RuntimeDiagnostic> {
        let settings = settings.clone();
        let scheduler = scheduler.clone();
        let lifetime = std::sync::Arc::new(ActorLifetime::default());
        let (tx, rx) = channel::<ActorMessage>();
        let (ready_tx, ready_rx) = sync_channel::<Result<ResidentClaim, RuntimeDiagnostic>>(1);
        let eviction_tx = tx.clone();
        let actor_lifetime = lifetime.clone();
        let residency: Residency = Default::default();
        let sender = std::sync::Arc::new(ActorSender {
            tx,
            lifetime,
            residency: Some(residency.clone()),
        });
        let path = model_path.to_string();

        let actor = std::sync::Arc::downgrade(&sender);
        crate::worker_group::finalization_workers()
            .spawn_service(
                "llm-engine",
                move || {
                    let _done = ActorDone(actor_lifetime.clone());
                    engine_loop(
                        &path,
                        &settings,
                        &scheduler,
                        rx,
                        ready_tx,
                        IdleActor {
                            tx: eviction_tx,
                            lifetime: actor_lifetime,
                            actor: std::thread::current().id(),
                            armed: false,
                        },
                        &residency,
                    );
                    finish_actor_residency(&residency);
                },
                move || {
                    if let Some(actor) = actor.upgrade() {
                        let _ = actor.tx.send(ActorMessage {
                            req: EngineReq::Shutdown,
                            _claim: None,
                        });
                    }
                },
            )
            .map_err(|_| engine_failure(Code::Internal))?;

        // Wait for the actor to report model-load + context-creation status.
        match ready_rx.recv() {
            Ok(Ok(claim)) => Ok(Self {
                tx: sender,
                claim: Some(std::sync::Arc::new(claim)),
            }),
            Ok(Err(diagnostic)) => {
                sender.lifetime.wait();
                Err(diagnostic)
            }
            Err(_) => {
                sender.lifetime.wait();
                Err(engine_failure(Code::Internal))
            }
        }
        // On error the sender's final drop asks the actor to shut down.
    }

    /// Serialize lookup, replacement and installation on the application slot.
    /// The returned handle pins the resident across the gap to its first send.
    pub(crate) fn load_slot(
        slot: &std::sync::Mutex<LlmSlot>,
        spec: Option<LlmLoadSpec>,
        replace: bool,
    ) -> Result<Self, RuntimeDiagnostic> {
        slot.lock()
            .map_err(|_| engine_failure(Code::Internal))?
            .load(spec, replace)
    }

    pub(super) fn pinned(&self) -> Result<Self, RuntimeDiagnostic> {
        let mut engine = self.clone();
        engine.claim = self.tx.claim()?.map(std::sync::Arc::new);
        Ok(engine)
    }

    /// Check if model is loaded and ready.
    pub fn is_loaded(&self) -> bool {
        !*self.tx.lifetime.finished.lock().unwrap()
    }

    /// Extract entities and relations from text using grammar-constrained
    /// generation. The output is forced to match the JSON schema expected by
    /// [`ExtractionResult`].
    pub fn extract_entities(
        &self,
        text: &str,
        speaker: &str,
    ) -> Result<ExtractionResult, RuntimeDiagnostic> {
        let (reply, reply_rx) = sync_channel(1);
        self.tx
            .send(EngineReq::Extract {
                text: text.to_string(),
                speaker: speaker.to_string(),
                reply,
            })
            .map_err(|_| engine_not_loaded())?;
        reply_rx.recv().map_err(|_| engine_not_loaded())?
    }

    /// Chat with the LLM, providing graph context in the system prompt.
    ///
    /// Returns the generated text plus the real token usage (prompt +
    /// completion) the local inference loop counted, so the blocking chat path
    /// can report accurate telemetry.
    pub fn chat(
        &self,
        messages: &[ChatMessage],
        graph_context: &str,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        self.chat_with_params(messages, graph_context, LlmChatParams::default())
    }

    /// [`Self::chat`] with the caller's sampling: the blocking provider path
    /// honours a request's `max_tokens` and `temperature` as streaming does.
    pub fn chat_with_params(
        &self,
        messages: &[ChatMessage],
        graph_context: &str,
        params: LlmChatParams,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        let (reply, reply_rx) = sync_channel(1);
        self.tx
            .send(EngineReq::Chat {
                messages: messages.to_vec(),
                graph_context: graph_context.to_string(),
                params,
                reply,
            })
            .map_err(|_| engine_not_loaded())?;
        reply_rx.recv().map_err(|_| engine_not_loaded())?
    }

    /// Start a true token-streaming chat request on the actor thread.
    ///
    /// The returned result only indicates whether the actor accepted the request.
    /// Generated tokens and terminal state are delivered through `events`. The
    /// actor checks `cancel` between generated tokens; the safe llama-cpp-2 API
    /// cannot interrupt an in-progress `ctx.decode` call.
    pub fn stream_chat(
        &self,
        messages: Vec<ChatMessage>,
        graph_context: String,
        params: LlmChatParams,
        cancel: CancellationToken,
        events: tokio::sync::mpsc::Sender<LlmStreamEvent>,
    ) -> Result<(), RuntimeDiagnostic> {
        self.tx
            .send(EngineReq::StreamChat {
                messages,
                graph_context,
                params,
                cancel,
                events,
            })
            .map_err(|_| engine_not_loaded())
    }

    #[cfg(test)]
    pub(crate) fn test_with_stream_pieces(
        pieces: Vec<String>,
        delay_between_pieces: std::time::Duration,
        prompt_tokens: u32,
    ) -> Self {
        let (tx, rx) = channel::<ActorMessage>();
        std::thread::Builder::new()
            .name("llm-engine-stream-test".to_string())
            .spawn(move || {
                for message in rx {
                    match message.req {
                        EngineReq::Shutdown => break,
                        EngineReq::Extract { reply, .. } => {
                            let _ = reply.send(Err(engine_failure(Code::Unsupported)));
                        }
                        EngineReq::Chat { reply, .. } => {
                            let text = pieces.concat();
                            let tokens_used = prompt_tokens.saturating_add(pieces.len() as u32);
                            let _ = reply.send(Ok(ChatOutcome { text, tokens_used }));
                        }
                        EngineReq::StreamChat { events, cancel, .. } => {
                            let mut full_text = String::new();
                            for piece in &pieces {
                                if delay_between_pieces > std::time::Duration::ZERO {
                                    std::thread::sleep(delay_between_pieces);
                                }
                                if cancel.is_cancelled() {
                                    let _ = events.blocking_send(LlmStreamEvent::Cancelled {
                                        full_text: full_text.clone(),
                                    });
                                    break;
                                }
                                full_text.push_str(piece);
                                if events
                                    .blocking_send(LlmStreamEvent::Delta {
                                        content: piece.clone(),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                if cancel.is_cancelled() {
                                    let _ = events.blocking_send(LlmStreamEvent::Cancelled {
                                        full_text: full_text.clone(),
                                    });
                                    break;
                                }
                            }
                            if !cancel.is_cancelled() {
                                let completion_tokens = pieces.len() as u32;
                                let total_tokens = prompt_tokens.saturating_add(completion_tokens);
                                let _ = events.blocking_send(LlmStreamEvent::Done {
                                    full_text,
                                    finish_reason: FinishReason::Stop,
                                    prompt_tokens,
                                    completion_tokens,
                                    total_tokens,
                                });
                            }
                        }
                    }
                }
            })
            .expect("spawn stream test LLM engine thread");
        Self::test_sender(tx)
    }

    /// A test engine whose blocking chat answers `text` and records the
    /// sampling each chat request carried.
    #[cfg(test)]
    pub(crate) fn test_recording_chat_params(
        text: &str,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<LlmChatParams>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let text = text.to_string();
        let (tx, rx) = channel::<ActorMessage>();
        std::thread::Builder::new()
            .name("llm-engine-params-test".to_string())
            .spawn(move || {
                for message in rx {
                    match message.req {
                        EngineReq::Shutdown => break,
                        EngineReq::Extract { reply, .. } => {
                            let _ = reply.send(Err(engine_failure(Code::Unsupported)));
                        }
                        EngineReq::Chat { params, reply, .. } => {
                            recorded.lock().unwrap().push(params);
                            let _ = reply.send(Ok(ChatOutcome {
                                text: text.clone(),
                                tokens_used: 9,
                            }));
                        }
                        EngineReq::StreamChat { params, events, .. } => {
                            recorded.lock().unwrap().push(params);
                            let _ = events.blocking_send(LlmStreamEvent::Done {
                                full_text: text.clone(),
                                finish_reason: FinishReason::Stop,
                                prompt_tokens: 0,
                                completion_tokens: 0,
                                total_tokens: 0,
                            });
                        }
                    }
                }
            })
            .expect("spawn params test LLM engine thread");
        (Self::test_sender(tx), seen)
    }

    #[cfg(test)]
    pub(crate) fn test_with_stream_error(diagnostic: RuntimeDiagnostic) -> Self {
        let (tx, rx) = channel::<ActorMessage>();
        std::thread::Builder::new()
            .name("llm-engine-stream-error-test".to_string())
            .spawn(move || {
                for message in rx {
                    match message.req {
                        EngineReq::Shutdown => break,
                        EngineReq::Extract { reply, .. } => {
                            let _ = reply.send(Err(engine_failure(Code::Unsupported)));
                        }
                        EngineReq::Chat { reply, .. } => {
                            let _ = reply.send(Err(diagnostic.clone()));
                        }
                        EngineReq::StreamChat { events, .. } => {
                            let _ = events.blocking_send(LlmStreamEvent::Error {
                                diagnostic: diagnostic.clone(),
                                full_text: String::new(),
                            });
                        }
                    }
                }
            })
            .expect("spawn stream error test LLM engine thread");
        Self::test_sender(tx)
    }

    #[cfg(test)]
    fn test_sender(tx: Sender<ActorMessage>) -> Self {
        Self {
            tx: std::sync::Arc::new(ActorSender {
                tx,
                lifetime: Default::default(),
                residency: None,
            }),
            claim: None,
        }
    }
}

// Final handle drop sends shutdown. The actor releases its reservation only
// after the model and context have unwound; idle eviction waits for that point.

/// Process-global llama backend.
///
/// `LlamaBackend::init()` is a one-shot process-global initialization — calling
/// it a second time returns `BackendAlreadyInitialized`. Since multiple engine
/// instances (e.g. across a model reload) each need a backend reference, we
/// initialize once and hand out a `'static` borrow. `LlamaBackend` is a ZST, so
/// sharing it across threads is sound. The init result is cached: a failure is
/// permanent for the process.
#[cfg(feature = "llm-llama")]
fn global_backend() -> Result<&'static LlamaBackend, RuntimeDiagnostic> {
    use std::sync::LazyLock;
    // llama.cpp logs to stderr by default, and a failed load prints the model
    // path there before Rust sees the error. Discard its log before any load.
    static BACKEND: LazyLock<Option<LlamaBackend>> = LazyLock::new(|| {
        let mut backend = LlamaBackend::init().ok()?;
        backend.void_logs();
        Some(backend)
    });
    BACKEND.as_ref().ok_or(engine_failure(Code::Internal))
}

/// Actor thread entry point: owns the model and one persistent `LlamaContext`
/// (borrowing the process-global backend), then services requests until the
/// channel closes.
///
/// `model` and `ctx` are declared in dependency order so that `ctx` (which
/// borrows the model + the `'static` backend) drops first — satisfying the
/// borrow checker for the `!Send` context held across the loop.
#[cfg(feature = "llm-llama")]
fn engine_loop(
    model_path: &str,
    settings: &crate::settings::LocalComputeSettings,
    scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    rx: Receiver<ActorMessage>,
    ready: SyncSender<Result<ResidentClaim, RuntimeDiagnostic>>,
    token: IdleActor,
    residency: &Residency,
) {
    let backend = match global_backend() {
        Ok(b) => b,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };

    // The binding's debug assertion on a missing path would name the path. A
    // missing file is an ordinary load failure; `load_redacted` covers the file
    // going away after this check.
    let Some(metadata) = std::fs::metadata(model_path).ok().filter(|m| m.is_file()) else {
        let _ = ready.send(Err(engine_not_loaded()));
        return;
    };

    use audio_graph_local_compute::{GpuLayerBudget, WorkloadKind};
    use llama_cpp_2::LlamaBackendDeviceType::{Gpu, IntegratedGpu};
    let devices = llama_cpp_2::list_llama_ggml_backend_devices()
        .into_iter()
        .filter(|d| matches!(d.device_type, Gpu | IntegratedGpu))
        .map(|d| (d.index, d.backend));
    let request = crate::settings::compute::model_request(WorkloadKind::Llm, metadata.len(), false);
    let (profile, device, mut lease) = match crate::settings::compute::ggml_admit(
        scheduler,
        settings,
        WorkloadKind::Llm,
        devices,
        request,
    ) {
        Ok(admitted) => admitted,
        Err(code) => {
            let _ = ready.send(Err(engine_failure(code)));
            return;
        }
    };
    let layers = match profile.n_gpu_layers {
        GpuLayerBudget::All => i32::MAX as u32,
        GpuLayerBudget::Partial(n) => n,
        GpuLayerBudget::None => 0,
    };
    let model = match load_redacted(|| {
        let params = LlamaModelParams::default()
            .with_n_gpu_layers(layers)
            .with_devices(device.as_slice())
            .ok()?;
        // ggml opens a UTF-16 path with the Windows CRT. Rust's verbatim
        // absolute path also works when the managed profile exceeds MAX_PATH.
        #[cfg(windows)]
        let model_path = std::fs::canonicalize(model_path).ok()?;
        LlamaModel::load_from_file(backend, model_path, &params).ok()
    }) {
        Ok(m) => m,
        Err(diagnostic) => {
            let _ = ready.send(Err(diagnostic));
            return;
        }
    };

    let ctx_params = LlamaContextParams::default()
        .with_n_threads(i32::from(profile.cpu_threads))
        .with_n_threads_batch(i32::from(profile.cpu_threads))
        .with_n_ctx(Some(NonZeroU32::new(2048).unwrap()));
    let mut ctx = match model.new_context(backend, ctx_params) {
        Ok(c) => c,
        Err(_) => {
            let _ = ready.send(Err(engine_failure(Code::Internal)));
            return;
        }
    };

    lease.mark_loaded();
    log::info!("LLM model loaded (persistent-context actor)");
    *residency.lock().unwrap() = Some(ActorResident::Active {
        lease,
        token,
        claims: 1,
    });
    if ready.send(Ok(ResidentClaim(residency.clone()))).is_err() {
        return; // Caller gave up; nothing to serve.
    }

    for message in rx {
        match message.req {
            EngineReq::Shutdown => break,
            EngineReq::Extract {
                text,
                speaker,
                reply,
            } => {
                let _ = reply.send(do_extract(&model, &mut ctx, &text, &speaker));
            }
            EngineReq::Chat {
                messages,
                graph_context,
                params,
                reply,
            } => {
                let _ = reply.send(do_chat(&model, &mut ctx, &messages, &graph_context, params));
            }
            EngineReq::StreamChat {
                messages,
                graph_context,
                params,
                cancel,
                events,
            } => {
                do_stream_chat(
                    &model,
                    &mut ctx,
                    &messages,
                    &graph_context,
                    params,
                    cancel,
                    events,
                );
            }
        }
    }
}

/// Entity extraction on the persistent context (generate-then-validate).
///
/// Prompts the model with its native **ChatML** template and a system prompt
/// that pins the exact JSON schema, then decodes **greedily** (the LFM2-Extract
/// model card recommends temperature=0) and parses the result. We do *not* use
/// a GBNF grammar sampler: it aborts inside llama.cpp on this model/version
/// (`llama-grammar.cpp: GGML_ASSERT(!stacks.empty())`, an uncatchable C++
/// `abort()`), and `llama-cpp-2` 0.1.146 is already the latest release.
/// LFM2-350M-**Extract** is fine-tuned to emit schema-conformant JSON when
/// prompted in its ChatML format with a schema system prompt; if parsing still
/// fails, the executor falls back to other providers / rule-based extraction.
///
/// `str_to_token` tokenizes with `parse_special=true`, so the `<|im_start|>` /
/// `<|im_end|>` control tokens are recognized; `AddBos::Always` supplies the
/// leading `<|startoftext|>` BOS, and `<|im_end|>` is the EOG that stops decode.
#[cfg(feature = "llm-llama")]
fn do_extract(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    text: &str,
    speaker: &str,
) -> Result<ExtractionResult, RuntimeDiagnostic> {
    // ADR-0008 follow-up #1: use the shared conversation ontology as the single
    // source of truth for the extraction vocabulary/schema (kills the prompt
    // drift that came from a hard-coded type list here). The LFM2-specific
    // ChatML wrapper is preserved — `extraction_system_prompt()` only supplies
    // the system *content*; the `<|im_start|>` framing remains the model's
    // template. ExtractionResult still accepts outputs that omit the additive
    // speaker endpoint mask, treating those endpoints as literal names.
    let system_prompt = crate::ontology::extraction_system_prompt();

    // LFM2 ChatML template. BOS (<|startoftext|>) is added by AddBos::Always.
    let prompt = format!(
        "<|im_start|>system\n{system}<|im_end|>\n\
         <|im_start|>user\n{speaker}: {text}<|im_end|>\n\
         <|im_start|>assistant\n",
        system = system_prompt,
        speaker = speaker,
        text = text,
    );

    // Greedy decoding for deterministic, schema-faithful extraction (temp=0,
    // per the model card), with a repetition penalty in front: pure greedy on
    // this 350M model degenerates into repeating the same relation object until
    // the token cap truncates the JSON. The penalty breaks that loop while
    // staying fully deterministic (no RNG), so extraction remains reproducible.
    let sampler = LlamaSampler::chain_simple([
        LlamaSampler::penalties(256, 1.3, 0.0, 0.0),
        LlamaSampler::greedy(),
    ]);

    // Extraction discards the token count: it flows back to the caller as an
    // `ExtractionResult`, not a `ChatResponse`, so usage telemetry is N/A here.
    let output = run_inference(model, ctx, &prompt, 512, sampler)?
        .text
        .trim()
        .to_string();

    parse_extraction(&output)
}

/// Return the substring spanning the first `{` to the last `}` (inclusive), or
/// `None` if no balanced-looking object is present.
#[cfg(any(test, feature = "llm-llama"))]
fn extract_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end > start {
        Some(&s[start..=end])
    } else {
        None
    }
}

/// Free-form chat generation on the persistent context.
#[cfg(feature = "llm-llama")]
fn do_chat(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    messages: &[ChatMessage],
    graph_context: &str,
    params: LlmChatParams,
) -> Result<ChatOutcome, RuntimeDiagnostic> {
    let generation = build_chat_generation(messages, graph_context, params);
    let outcome = run_inference(
        model,
        ctx,
        &generation.prompt,
        generation.params.max_tokens,
        generation.sampler,
    )?;
    Ok(ChatOutcome {
        text: outcome.text.trim().to_string(),
        tokens_used: outcome.total_tokens,
    })
}

#[cfg(feature = "llm-llama")]
fn do_stream_chat(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    messages: &[ChatMessage],
    graph_context: &str,
    params: LlmChatParams,
    cancel: CancellationToken,
    events: tokio::sync::mpsc::Sender<LlmStreamEvent>,
) {
    let generation = build_chat_generation(messages, graph_context, params);
    let result = run_streaming_inference(
        model,
        ctx,
        &generation.prompt,
        generation.params.max_tokens,
        generation.sampler,
        &cancel,
        &events,
    );

    match result {
        Ok(InferenceRun::Done(outcome)) => {
            let _ = events.blocking_send(LlmStreamEvent::Done {
                full_text: outcome.text,
                finish_reason: outcome.finish_reason,
                prompt_tokens: outcome.prompt_tokens,
                completion_tokens: outcome.completion_tokens,
                total_tokens: outcome.total_tokens,
            });
        }
        Ok(InferenceRun::Cancelled { full_text }) => {
            let _ = events.blocking_send(LlmStreamEvent::Cancelled { full_text });
        }
        Err(diagnostic) => {
            let _ = events.blocking_send(LlmStreamEvent::Error {
                diagnostic,
                full_text: String::new(),
            });
        }
    }
}

#[cfg(feature = "llm-llama")]
struct ChatGeneration {
    prompt: String,
    params: LlmChatParams,
    sampler: LlamaSampler,
}

#[cfg(feature = "llm-llama")]
fn build_chat_generation(
    messages: &[ChatMessage],
    graph_context: &str,
    params: LlmChatParams,
) -> ChatGeneration {
    let mut prompt = String::new();
    prompt.push_str(
        "<|system|>\nYou are a helpful assistant that answers questions about an \
         audio conversation and its knowledge graph. Use the following context from \
         the knowledge graph and recent transcript to answer questions.\n\n",
    );
    prompt.push_str("Knowledge Graph Context:\n");
    prompt.push_str(graph_context);
    prompt.push_str("\n</s>\n");

    for msg in messages {
        match msg.role.as_str() {
            "user" => {
                prompt.push_str("<|user|>\n");
                prompt.push_str(&msg.content);
                prompt.push_str("\n</s>\n");
            }
            "assistant" => {
                prompt.push_str("<|assistant|>\n");
                prompt.push_str(&msg.content);
                prompt.push_str("\n</s>\n");
            }
            _ => {}
        }
    }
    prompt.push_str("<|assistant|>\n");

    // Non-deterministic seed for chat (unlike seed-42 extraction).
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let sampler = LlamaSampler::chain_simple([
        LlamaSampler::top_k(40),
        LlamaSampler::top_p(0.95, 1),
        LlamaSampler::temp(params.temperature),
        LlamaSampler::dist(seed),
    ]);

    ChatGeneration {
        prompt,
        params,
        sampler,
    }
}

#[cfg(feature = "llm-llama")]
struct InferenceOutcome {
    text: String,
    finish_reason: FinishReason,
    prompt_tokens: u32,
    completion_tokens: u32,
    total_tokens: u32,
}

#[cfg(feature = "llm-llama")]
enum InferenceRun {
    Done(InferenceOutcome),
    Cancelled { full_text: String },
}

/// Core inference loop shared by grammar-constrained and free-form generation.
///
/// Runs on the actor's **persistent** [`LlamaContext`]. The KV cache is fully
/// cleared first so each call is independent and deterministic — only the
/// per-call context allocation is eliminated (ADR-0012 Phase 0a).
///
/// Returns `(output_text, total_tokens)` where `total_tokens` is the prompt
/// token count plus the number of tokens actually generated (excluding the EOG
/// stop token, which is sampled but never appended). Callers that report chat
/// telemetry use this; extraction discards it.
#[cfg(feature = "llm-llama")]
fn run_inference(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    prompt: &str,
    max_tokens: u32,
    mut sampler: LlamaSampler,
) -> Result<InferenceOutcome, RuntimeDiagnostic> {
    match run_inference_inner(
        model,
        ctx,
        prompt,
        max_tokens,
        &mut sampler,
        None,
        None::<&mut dyn FnMut(&str) -> Result<(), RuntimeDiagnostic>>,
    )? {
        InferenceRun::Done(outcome) => Ok(outcome),
        // Unreachable without a cancellation token; fail closed if it happens.
        InferenceRun::Cancelled { .. } => Err(engine_failure(Code::Internal)),
    }
}

#[cfg(feature = "llm-llama")]
fn run_streaming_inference(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    prompt: &str,
    max_tokens: u32,
    mut sampler: LlamaSampler,
    cancel: &CancellationToken,
    events: &tokio::sync::mpsc::Sender<LlmStreamEvent>,
) -> Result<InferenceRun, RuntimeDiagnostic> {
    let mut emit_piece = |piece: &str| {
        if piece.is_empty() {
            return Ok(());
        }
        events
            .blocking_send(LlmStreamEvent::Delta {
                content: piece.to_string(),
            })
            // The consumer left; nobody is listening for this terminal.
            .map_err(|_| engine_failure(Code::Cancelled))
    };

    run_inference_inner(
        model,
        ctx,
        prompt,
        max_tokens,
        &mut sampler,
        Some(cancel),
        Some(&mut emit_piece),
    )
}

#[cfg(any(test, feature = "llm-llama"))]
fn generation_positions(prompt_len: i32, max_tokens: u32) -> std::ops::Range<i32> {
    // max_tokens is an upper bound. Keep the whole sequence length representable
    // by llama.cpp, including the positions already occupied by the prompt.
    let budget = i32::try_from(max_tokens).unwrap_or(i32::MAX);
    prompt_len..prompt_len.saturating_add(budget)
}

#[cfg(feature = "llm-llama")]
#[allow(clippy::type_complexity)]
fn run_inference_inner(
    model: &LlamaModel,
    ctx: &mut LlamaContext,
    prompt: &str,
    max_tokens: u32,
    sampler: &mut LlamaSampler,
    cancel: Option<&CancellationToken>,
    mut on_piece: Option<&mut dyn FnMut(&str) -> Result<(), RuntimeDiagnostic>>,
) -> Result<InferenceRun, RuntimeDiagnostic> {
    // Reset the persistent context to an empty-KV state (== fresh context).
    ctx.clear_kv_cache();

    if cancel.is_some_and(|token| token.is_cancelled()) {
        return Ok(InferenceRun::Cancelled {
            full_text: String::new(),
        });
    }

    let tokens = model
        .str_to_token(prompt, AddBos::Always)
        .map_err(|_| engine_failure(Code::Internal))?;

    let mut batch = LlamaBatch::new(2048, 1);
    for (i, token) in tokens.iter().enumerate() {
        let is_last = i == tokens.len() - 1;
        batch
            .add(*token, i as i32, &[0], is_last)
            .map_err(|_| engine_failure(Code::Internal))?;
    }

    ctx.decode(&mut batch)
        .map_err(|_| engine_failure(Code::Internal))?;

    if cancel.is_some_and(|token| token.is_cancelled()) {
        return Ok(InferenceRun::Cancelled {
            full_text: String::new(),
        });
    }

    let mut output = String::new();
    let mut decoder = encoding_rs::UTF_8.new_decoder();

    // The prompt occupies KV positions [0, prompt_len); each generated token
    // continues from there. Using the absolute position
    // (rather than a stale/zero batch position) is required — appending at a
    // position that collides with the prompt's KV entries makes `llama_decode`
    // fail with ret=-1.
    let prompt_len = tokens.len() as i32;
    // Count tokens we actually generate (the EOG stop token is sampled but
    // never appended, so it is excluded). total = prompt + completion, matching
    // the OpenAI-style `total_tokens` the streaming path reports.
    let mut completion_tokens: u32 = 0;

    // Leaving the loop any way but the stop token means the budget ran out.
    let mut finish_reason = FinishReason::Length;
    for position in generation_positions(prompt_len, max_tokens) {
        if cancel.is_some_and(|token| token.is_cancelled()) {
            return Ok(InferenceRun::Cancelled { full_text: output });
        }

        // Sample from the logits of the last decoded token in the current
        // batch (prompt batch on the first pass, single-token batch after).
        let new_token = sampler.sample(ctx, batch.n_tokens() - 1);
        sampler.accept(new_token);

        if model.is_eog_token(new_token) {
            finish_reason = FinishReason::Stop;
            break;
        }

        let piece = model
            .token_to_piece(new_token, &mut decoder, false, None)
            .map_err(|_| engine_failure(Code::Internal))?;
        output.push_str(&piece);
        completion_tokens += 1;

        if let Some(on_piece) = on_piece.as_deref_mut() {
            on_piece(&piece)?;
        }

        if cancel.is_some_and(|token| token.is_cancelled()) {
            return Ok(InferenceRun::Cancelled { full_text: output });
        }

        batch.clear();
        batch
            .add(new_token, position, &[0], true)
            .map_err(|_| engine_failure(Code::Internal))?;

        ctx.decode(&mut batch)
            .map_err(|_| engine_failure(Code::Internal))?;
    }

    let total_tokens = (prompt_len as u32).saturating_add(completion_tokens);
    Ok(InferenceRun::Done(InferenceOutcome {
        text: output,
        finish_reason,
        prompt_tokens: prompt_len as u32,
        completion_tokens,
        total_tokens,
    }))
}

#[cfg(all(test, feature = "llm-llama"))]
pub(super) fn scheduled_test_slot() -> (std::sync::Mutex<LlmSlot>, LlmLoadSpec) {
    use audio_graph_local_compute::{LocalResourceScheduler, VramBudget, VramProbe};
    struct Cpu;
    impl VramProbe for Cpu {
        fn sample(&self) -> Option<VramBudget> {
            None
        }
    }
    let spec = LlmLoadSpec {
        path: "desired.gguf".into(),
        settings: Default::default(),
        scheduler: LocalResourceScheduler::new(Cpu, 3 << 30, 3),
    };
    let slot = LlmSlot {
        test_loader: Some(scheduled_test_load),
        ..Default::default()
    };
    (std::sync::Mutex::new(slot), spec)
}

#[cfg(all(test, feature = "llm-llama"))]
// A scheduled actor with no native model. It has the same shutdown
// acknowledgement and initial claim as a successful native load.
fn scheduled_test_load(spec: &LlmLoadSpec) -> Result<LlmEngine, RuntimeDiagnostic> {
    use audio_graph_local_compute::WorkloadKind;
    use std::sync::Arc;
    let mut lease = spec
        .scheduler
        .admit(crate::settings::compute::model_request(
            WorkloadKind::Llm,
            100,
            false,
        ))
        .map_err(engine_failure)?;
    lease.mark_loaded();
    let lifetime = Arc::new(ActorLifetime::default());
    let (tx, rx) = channel::<ActorMessage>();
    let residency: Residency = Default::default();
    let actor = std::thread::spawn({
        let lifetime = lifetime.clone();
        let residency = residency.clone();
        move || {
            let _done = ActorDone(lifetime);
            for message in rx {
                match message.req {
                    EngineReq::Shutdown => break,
                    EngineReq::Chat { reply, .. } => {
                        let _ = reply.send(Ok(ChatOutcome {
                            text: "reloaded".into(),
                            tokens_used: 1,
                        }));
                    }
                    _ => panic!("unexpected test request"),
                }
            }
            finish_actor_residency(&residency);
        }
    });
    let token = IdleActor {
        tx: tx.clone(),
        lifetime: lifetime.clone(),
        actor: actor.thread().id(),
        armed: false,
    };
    *residency.lock().unwrap() = Some(ActorResident::Active {
        lease,
        token,
        claims: 1,
    });
    Ok(LlmEngine {
        tx: Arc::new(ActorSender {
            tx,
            lifetime,
            residency: Some(residency.clone()),
        }),
        claim: Some(Arc::new(ResidentClaim(residency))),
    })
}

// ---------------------------------------------------------------------------
// Model-backed tests (ADR-0012 Phase 0a)
//
// These exercise the real llama.cpp inference path, so they need a GGUF model
// on disk. They are gated on the `AG_LLM_TEST_MODEL` env var (path to a GGUF)
// and no-op when it's unset — CI has no model, so it skips them. Run locally:
//   AG_LLM_TEST_MODEL=/path/LFM2-350M-Extract-Q4_K_M.gguf \
//     cargo test --lib model_backed_tests -- --nocapture --test-threads=1
// ---------------------------------------------------------------------------
#[cfg(all(test, feature = "llm-llama"))]
mod model_backed_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn app_exit_fences_a_previously_scheduled_autoload() {
        let (slot, spec) = scheduled_test_slot();
        let slot = std::sync::Arc::new(slot);
        let scheduler = spec.scheduler.clone();
        let workers = std::sync::Arc::new(crate::worker_group::SessionWorkerGroup::default());
        let lifecycle = std::sync::Arc::new(LlmModelLifecycle::new(slot.clone()));
        assert!(lifecycle.schedule_autoload(&workers, &tokio::runtime::Handle::current(), spec));
        // No task can start on this runtime until the drain yields.
        workers.close();
        assert!(workers.drain(std::time::Duration::from_secs(3)).await);
        assert!(!slot.lock().unwrap().has_load_target());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
    }

    #[test]
    fn request_acceptance_pins_resident_until_stream_terminal() {
        use audio_graph_local_compute::*;
        use std::sync::Arc;
        struct Cpu;
        impl VramProbe for Cpu {
            fn sample(&self) -> Option<VramBudget> {
                None
            }
        }
        let scheduler = LocalResourceScheduler::new(Cpu, 4 << 30, 3);
        let request = |kind| crate::settings::compute::model_request(kind, 1024, false);
        let lease = scheduler.admit(request(WorkloadKind::Llm)).unwrap();
        let (tx, rx) = channel::<ActorMessage>();
        let (dispatch, paused) = sync_channel(0);
        let (parked, ready) = sync_channel(0);
        let lifetime = Arc::new(ActorLifetime::default());
        let residency: Residency = Default::default();
        let actor = std::thread::spawn({
            let lifetime = lifetime.clone();
            let tx = tx.clone();
            let residency = residency.clone();
            move || {
                let _done = ActorDone(lifetime.clone());
                let token = IdleActor {
                    tx,
                    lifetime,
                    actor: std::thread::current().id(),
                    armed: true,
                };
                *residency.lock().unwrap() = Some(ActorResident::Idle(lease.park(token)));
                parked.send(()).unwrap();
                paused.recv().unwrap();
                let message = rx.recv().unwrap();
                if let EngineReq::StreamChat { events, .. } = message.req {
                    events
                        .blocking_send(LlmStreamEvent::Done {
                            full_text: String::new(),
                            finish_reason: FinishReason::Stop,
                            prompt_tokens: 0,
                            completion_tokens: 0,
                            total_tokens: 0,
                        })
                        .unwrap();
                } else {
                    panic!("expected accepted stream");
                }
                drop(message._claim);
                parked.send(()).unwrap();
                assert!(matches!(rx.recv().unwrap().req, EngineReq::Shutdown));
            }
        });
        ready.recv().unwrap();
        let engine = LlmEngine {
            tx: Arc::new(ActorSender {
                tx,
                lifetime,
                residency: Some(residency),
            }),
            claim: None,
        };
        let (events, mut results) = tokio::sync::mpsc::channel(1);
        let send = || {
            engine.stream_chat(
                vec![],
                String::new(),
                Default::default(),
                CancellationToken::new(),
                events.clone(),
            )
        };
        send().unwrap();
        let live = request(WorkloadKind::SttLive);
        assert_eq!(scheduler.admit(live).err(), Some(Code::LocalResourceBusy));
        dispatch.send(()).unwrap();
        assert!(matches!(
            results.blocking_recv(),
            Some(LlmStreamEvent::Done { .. })
        ));
        ready.recv().unwrap();
        let _live = scheduler.admit(live).unwrap();
        assert_eq!(send().unwrap_err(), engine_not_loaded());
        actor.join().unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unload_supersedes_a_previously_scheduled_autoload() {
        let (slot, spec) = scheduled_test_slot();
        let slot = std::sync::Arc::new(slot);
        let scheduler = spec.scheduler.clone();
        let lifecycle = std::sync::Arc::new(LlmModelLifecycle::new(slot.clone()));
        let workers = std::sync::Arc::new(crate::worker_group::SessionWorkerGroup::default());
        let wait_for_autoload = || async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while workers.pending() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("autoload task finished");
        };
        let submit = || {
            let request = LlmLoadSpec {
                path: spec.path.clone(),
                settings: spec.settings.clone(),
                scheduler: scheduler.clone(),
            };
            assert!(lifecycle.schedule_autoload(
                &workers,
                &tokio::runtime::Handle::current(),
                request
            ));
        };
        // The current-thread runtime cannot start the submitted task until we yield.
        submit();
        assert_eq!(lifecycle.unload(), Ok(false));
        wait_for_autoload().await;
        assert!(!slot.lock().unwrap().has_load_target());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
        submit();
        wait_for_autoload().await;
        assert!(slot.lock().unwrap().has_load_target());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 1);
        submit();
        assert_eq!(lifecycle.unload(), Ok(true));
        wait_for_autoload().await;
        assert!(!slot.lock().unwrap().has_load_target());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
    }

    #[test]
    fn app_shutdown_releases_an_idle_actor_reservation_while_the_slot_still_exists() {
        let (slot, spec) = scheduled_test_slot();
        let scheduler = spec.scheduler.clone();
        drop(LlmEngine::load_slot(&slot, Some(spec), false).unwrap());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 1);
        let engine = slot.lock().unwrap().resident.clone().unwrap();
        engine
            .tx
            .tx
            .send(ActorMessage {
                req: EngineReq::Shutdown,
                _claim: None,
            })
            .unwrap();
        engine.tx.lifetime.wait();
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
        assert_eq!(engine.pinned().err(), Some(engine_not_loaded()));
    }

    #[test]
    fn unload_keeps_in_flight_work_and_its_lease_then_clears_the_reload_target() {
        let (slot, spec) = scheduled_test_slot();
        let scheduler = spec.scheduler.clone();
        let handle = LlmEngine::load_slot(&slot, Some(spec), false).unwrap();
        let (reply, receive) = sync_channel(0);
        handle
            .tx
            .send(EngineReq::Chat {
                messages: vec![],
                graph_context: String::new(),
                params: Default::default(),
                reply,
            })
            .unwrap();
        drop(handle);
        // The queue's claim survives dropping the requesting handle. The actor
        // cannot finish dispatch until we receive its synchronous reply.
        assert_eq!(slot.lock().unwrap().unload(), Err(Code::LocalResourceBusy));
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 1);
        assert_eq!(receive.recv().unwrap().unwrap().text, "reloaded");
        let old = slot.lock().unwrap().resident.clone().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match slot.lock().unwrap().unload() {
                Ok(true) => break,
                Err(Code::LocalResourceBusy) if std::time::Instant::now() < deadline => {
                    std::thread::yield_now()
                }
                result => panic!("unload failed: {result:?}"),
            }
        }
        assert!(!old.is_loaded());
        assert_eq!(old.pinned().err(), Some(engine_not_loaded()));
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
        assert_eq!(slot.lock().unwrap().unload(), Ok(false));
        assert_eq!(
            LlmEngine::load_slot(&slot, None, false).err(),
            Some(engine_not_loaded())
        );
        assert!(
            scheduler
                .admit(crate::settings::compute::model_request(
                    audio_graph_local_compute::WorkloadKind::SttLive,
                    100,
                    false
                ))
                .is_ok()
        );
    }

    #[test]
    fn concurrent_slot_loads_preserve_the_winner_and_reload_after_eviction() {
        use audio_graph_local_compute::*;
        use std::sync::Arc;
        let (slot, spec) = scheduled_test_slot();
        let scheduler = spec.scheduler.clone();
        let (entered, loading) = sync_channel(0);
        let (release, resume) = sync_channel(0);
        std::thread::scope(|scope| {
            let slot = &slot;
            let first = scope.spawn(move || {
                slot.lock()
                    .unwrap()
                    .load_with(Some(spec), true, |spec| {
                        entered.send(()).unwrap();
                        resume.recv().unwrap();
                        scheduled_test_load(spec)
                    })
                    .unwrap()
            });
            loading.recv().unwrap();
            assert!(slot.try_lock().is_err());
            let second = scope.spawn(move || {
                slot.lock()
                    .unwrap()
                    .load_with(None, false, |_| panic!("duplicate load"))
                    .unwrap()
            });
            release.send(()).unwrap();
            let first = first.join().unwrap();
            let second = second.join().unwrap();
            assert!(Arc::ptr_eq(&first.tx, &second.tx));
            assert_eq!(
                LlmEngine::load_slot(slot, None, true).err(),
                Some(engine_failure(Code::LocalResourceBusy))
            );
        });
        let previous = slot.lock().unwrap().resident.clone().unwrap();
        let replacement = LlmEngine::load_slot(&slot, None, true).unwrap();
        assert!(!previous.is_loaded());
        assert!(replacement.is_loaded());
        drop(replacement);
        let stt = scheduler
            .admit(crate::settings::compute::model_request(
                WorkloadKind::SttLive,
                100,
                false,
            ))
            .unwrap();
        assert_eq!(
            LlmEngine::load_slot(&slot, None, false).err(),
            Some(engine_failure(Code::LocalResourceBusy))
        );
        drop(stt);
        let recovered = LlmEngine::load_slot(&slot, None, false).unwrap();
        assert!(recovered.is_loaded());
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 1);
    }

    #[test]
    fn busy_autoload_retains_the_target_for_the_next_load_slot() {
        let (slot, spec) = scheduled_test_slot();
        let stt = spec
            .scheduler
            .admit(crate::settings::compute::model_request(
                audio_graph_local_compute::WorkloadKind::SttLive,
                100,
                false,
            ))
            .unwrap();
        assert_eq!(
            LlmEngine::load_slot(&slot, Some(spec), false).err(),
            Some(engine_failure(Code::LocalResourceBusy))
        );
        {
            let slot = slot.lock().unwrap();
            assert!(slot.resident.is_none());
            assert!(slot.has_load_target());
        }
        drop(stt);
        assert!(
            LlmEngine::load_slot(&slot, None, false)
                .unwrap()
                .is_loaded()
        );
    }

    fn test_model_path() -> Option<String> {
        std::env::var("AG_LLM_TEST_MODEL")
            .ok()
            .filter(|p| !p.is_empty())
    }

    /// Free-form (non-grammar) generation exercises the shared `run_inference`
    /// path — persistent-context reset (`clear_kv_cache`), prompt decode, and
    /// the corrected generation-loop position tracking. Two successful,
    /// non-empty replies prove the Phase 0a persistent-context mechanism is
    /// correct (no cross-call contamination, no KV-position collision).
    #[test]
    fn chat_free_form_generation_runs_on_persistent_context() {
        let Some(path) = test_model_path() else {
            eprintln!(
                "skipping chat_free_form_generation_runs_on_persistent_context: \
                 set AG_LLM_TEST_MODEL to a GGUF path to run"
            );
            return;
        };
        let engine = LlmEngine::new(&path).expect("engine should load the test model");
        let msgs = [ChatMessage {
            role: "user".to_string(),
            content: "Say hello in one short sentence.".to_string(),
        }];
        let r1 = engine.chat(&msgs, "").expect("first chat should succeed");
        let r2 = engine.chat(&msgs, "").expect("second chat should succeed");
        assert!(!r1.text.trim().is_empty(), "chat reply should be non-empty");
        assert!(
            !r2.text.trim().is_empty(),
            "second chat reply on the reused context should be non-empty"
        );
        // A non-empty reply means at least one prompt + one completion token,
        // so the usage count surfaced to the blocking path must be non-zero.
        assert!(
            r1.tokens_used > 0,
            "a non-empty local chat reply must report a non-zero token count"
        );
    }

    /// Entity extraction (generate-then-validate) must (a) run without aborting
    /// — proving the grammar-sampler crash is gone — and (b) be deterministic
    /// and isolated across calls on the reused context: identical inputs yield
    /// identical results (seed 42), and an interleaved different extraction must
    /// not contaminate a later identical one (proves `clear_kv_cache` fully
    /// resets the persistent context per call).
    #[test]
    fn extraction_is_deterministic_and_isolated() {
        let Some(path) = test_model_path() else {
            eprintln!("skipping extraction_is_deterministic_and_isolated: set AG_LLM_TEST_MODEL");
            return;
        };
        let engine = LlmEngine::new(&path).expect("engine should load");
        let input = ("Alice met Bob at Acme Corp in Paris.", "Speaker 1");

        let a = engine
            .extract_entities(input.0, input.1)
            .expect("extraction should succeed (no grammar abort)");
        let b = engine
            .extract_entities(input.0, input.1)
            .expect("repeat extraction should succeed");
        let _c = engine
            .extract_entities(
                "The quarterly budget was approved by the board.",
                "Speaker 2",
            )
            .expect("interleaved extraction should succeed");
        let d = engine
            .extract_entities(input.0, input.1)
            .expect("post-interleave extraction should succeed");

        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "repeated identical extraction must be deterministic (seed 42)"
        );
        assert_eq!(
            format!("{a:?}"),
            format!("{d:?}"),
            "identical extraction after an interleaved call must be unchanged \
             — proves the persistent context's KV cache is reset per call"
        );
    }

    /// Needs no model: a path with no file, then a file that is not a GGUF.
    /// llama.cpp's own log would print the second path to stderr, which no
    /// Rust-side capture can observe, so it is voided before any load.
    #[test]
    fn a_failed_load_returns_only_the_closed_token() {
        let missing = std::env::temp_dir().join("marmot-missing-model.gguf");
        let invalid =
            std::env::temp_dir().join(format!("marmot-invalid-model-{}.gguf", std::process::id()));
        std::fs::write(&invalid, b"not a gguf").expect("write the invalid model file");
        let scheduler = crate::settings::compute::scheduler();
        let settings = crate::settings::LocalComputeSettings {
            backend: audio_graph_local_compute::ComputeBackend::Cpu,
            ..Default::default()
        };

        for path in [&missing, &invalid] {
            let error = LlmEngine::with_compute(&path.to_string_lossy(), &settings, &scheduler)
                .err()
                .expect("the model cannot load");
            assert_eq!(error, engine_not_loaded());
            let ledger = scheduler.try_snapshot().unwrap();
            assert_eq!(ledger.active_residents, 0);
            assert_eq!(ledger.idle_residents, 0);
            assert_eq!(ledger.reserved_ram_bytes, 0);
            assert_eq!(ledger.reserved_threads, 0);
            assert_eq!(ledger.pending_vram_bytes, 0);
        }
        let _ = std::fs::remove_file(&invalid);
    }
}

// ---------------------------------------------------------------------------
// Stub when local llama is not compiled in (cloud-only build).
// Keeps the type + API so the Arc<Mutex<LlmSlot>> plumbing and all
// call sites compile unchanged; every operation reports `unsupported`.
// ---------------------------------------------------------------------------

#[cfg(not(feature = "llm-llama"))]
#[derive(Clone)]
pub struct LlmEngine;

#[cfg(not(feature = "llm-llama"))]
impl LlmEngine {
    pub fn new(_model_path: &str) -> Result<Self, String> {
        Err(engine_failure(Code::Unsupported).to_string())
    }
    pub fn with_compute(
        _model_path: &str,
        _settings: &crate::settings::LocalComputeSettings,
        _scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Result<Self, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn is_loaded(&self) -> bool {
        false
    }
    pub fn extract_entities(
        &self,
        _text: &str,
        _speaker: &str,
    ) -> Result<ExtractionResult, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn chat(
        &self,
        _messages: &[ChatMessage],
        _graph_context: &str,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn chat_with_params(
        &self,
        _messages: &[ChatMessage],
        _graph_context: &str,
        _params: LlmChatParams,
    ) -> Result<ChatOutcome, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn stream_chat(
        &self,
        _messages: Vec<ChatMessage>,
        _graph_context: String,
        _params: LlmChatParams,
        _cancel: CancellationToken,
        _events: tokio::sync::mpsc::Sender<LlmStreamEvent>,
    ) -> Result<(), RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_admission_rejections_are_closed_runtime_diagnostics() {
        assert_eq!(
            engine_failure(Code::LocalVramExhausted).to_string(),
            "runtime/local_vram_exhausted"
        );
        assert_eq!(
            engine_failure(Code::LocalResourceBusy).to_string(),
            "runtime/local_resource_busy"
        );
    }

    #[cfg(feature = "llm-llama")]
    #[test]
    fn idle_actor_eviction_waits_for_native_teardown() {
        use audio_graph_local_compute::{
            GpuPolicy, LocalResourceScheduler, Priority, Request, ThreadPartition, VramBudget,
            VramProbe,
        };
        struct Cpu;
        impl VramProbe for Cpu {
            fn sample(&self) -> Option<VramBudget> {
                None
            }
        }
        struct Model(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Model {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let scheduler = LocalResourceScheduler::new(Cpu, 4096, 3);
        let request = Request {
            priority: Priority::P4Elastic,
            gpu: GpuPolicy::CpuOnly,
            host_bytes: 1024,
            gpu_overhead: 0,
            layers: 0,
            bytes_per_layer: 0,
            host_includes_weights: false,
            threads: ThreadPartition {
                llama: 1,
                ..Default::default()
            },
        };
        let lease = scheduler.admit(request).unwrap();
        let lifetime = std::sync::Arc::new(ActorLifetime::default());
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let model = Model(dropped.clone());
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = sync_channel(0);
        let actor = std::thread::spawn(move || {
            let _done = ActorDone(lifetime.clone());
            let _model = model;
            let idle = lease.park(IdleActor {
                tx,
                lifetime,
                actor: std::thread::current().id(),
                armed: true,
            });
            ready_tx.send(()).unwrap();
            assert!(matches!(rx.recv().unwrap().req, EngineReq::Shutdown));
            assert!(idle.resume().is_none());
        });
        ready_rx.recv().unwrap();
        assert_eq!(scheduler.try_snapshot().unwrap().idle_residents, 1);
        let admitted = scheduler
            .admit(Request {
                priority: Priority::P1LiveStt,
                ..request
            })
            .unwrap();
        assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_ram_bytes, 1024);
        actor.join().unwrap();
        drop(admitted);
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
    }

    #[test]
    fn generation_positions_clamp_large_budgets_without_wrapping() {
        assert_eq!(generation_positions(3, 2).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(generation_positions(3, 0).next(), None);
        for limit in [1 << 31, u32::MAX, i32::MAX as u32] {
            assert_eq!(generation_positions(3, limit).next(), Some(3));
            assert_eq!(
                generation_positions(i32::MAX - 2, limit)
                    .take(3)
                    .collect::<Vec<_>>(),
                [i32::MAX - 2, i32::MAX - 1]
            );
        }
    }

    #[cfg(not(feature = "llm-llama"))]
    #[test]
    fn cloud_only_constructor_reports_unsupported() {
        assert_eq!(
            LlmEngine::new("meadow").err().as_deref(),
            Some("runtime/unsupported")
        );
    }

    #[test]
    fn malformed_extraction_output_never_leaves_the_engine() {
        use crate::test_log_capture::{ThreadLogCapture, render};

        let capture = ThreadLogCapture::start();
        let output = r#"engine-output-canary {"entities": engine-value-canary"#;
        let error = parse_extraction(output).expect_err("malformed extraction output");
        assert_eq!(error.to_string(), "runtime/invalid_response");
        // Parsing logs nothing today; the capture is for the day something does.
        let observed = format!("{error:?}\n{}", render(&capture.finish()));
        assert!(!observed.contains("canary"), "{observed}");
    }

    #[test]
    fn extraction_output_wrapped_in_prose_still_parses() {
        let result = parse_extraction(r#"Sure: {"entities":[],"relations":[]} Done."#)
            .expect("the JSON object inside the prose");
        assert!(result.entities.is_empty() && result.relations.is_empty());
    }

    const LOAD_PANIC_CHILD: &str = "AUDIOGRAPH_TEST_LLM_LOAD_PANIC";
    const MODEL_PATH_CANARY: &str = "marmot-private-model-dir";

    #[test]
    #[ignore = "invoked in isolation by a_load_panic_reaches_no_error_log_or_crash_report"]
    fn load_panic_child() {
        use crate::test_log_capture::{ThreadLogCapture, render};

        if std::env::var_os(LOAD_PANIC_CHILD).is_none() {
            return;
        }
        crate::crash_handler::install();
        let capture = ThreadLogCapture::start();
        // What llama-cpp-2's debug assertion says when the file is gone.
        let result = load_redacted::<()>(|| {
            panic!("\"/home/{MODEL_PATH_CANARY}/model.gguf\" does not exist")
        });
        let logs = render(&capture.finish());

        assert_eq!(result, Err(engine_not_loaded()));
        let observed = format!("{result:?}\n{logs}");
        assert!(!observed.contains(MODEL_PATH_CANARY), "{observed}");
    }

    #[test]
    fn a_load_panic_reaches_no_error_log_or_crash_report() {
        let root = crate::storage_roots::test_root::process_root()
            .join(format!("audiograph-llm-load-{}", uuid::Uuid::new_v4()));
        let output = crate::storage_roots::test_root::child_command(&root)
            .args([
                "--exact",
                "llm::engine::tests::load_panic_child",
                "--ignored",
                "--nocapture",
            ])
            .env(crate::user_data::DATA_DIR_ENV, &root)
            .env(LOAD_PANIC_CHILD, "1")
            .env("RUST_BACKTRACE", "0")
            .output()
            .unwrap();
        assert!(output.status.success(), "child status {}", output.status);
        let reports: Vec<_> = std::fs::read_dir(root.join("crashes"))
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        std::fs::remove_dir_all(root).unwrap();

        // The hook ran, and recorded the operation and nothing else.
        assert_eq!(
            reports,
            ["AudioGraph crash report\n\nPayload:\n[redacted panic payload: llm.model_load]\n"]
        );
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !printed.contains(MODEL_PATH_CANARY),
            "model path in child output"
        );
    }
}
