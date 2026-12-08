# Technical Specification: Unified Rust-Native Provider Contracts (STT, LLM, TTS, System-One, Embeddings)

**Date:** 2026-12-05
**Status:** Proposed technical specification (reconciled with ADR-0004, ADR-0006, ADR-0027, ADR-0029, ADR-0033, ADR-0034, ADR-0038, ADR-0043, ADR-0049)
**Companion Specs:**
- [`diarization-speaker-separation-pipeline-2026-12-05.md`](diarization-speaker-separation-pipeline-2026-12-05.md)
- [`local-hardware-accelerated-inference-2026-12-05.md`](local-hardware-accelerated-inference-2026-12-05.md)
- [`architecture-critique-and-rust-native-roadmap-2026-12-05.md`](architecture-critique-and-rust-native-roadmap-2026-12-05.md)

---

## 1. Problem Statement & Current Fragmentation

AudioGraph's core product rule is that every pipeline stage supports swappable **local and cloud** providers with identical privacy, egress, diagnostic, and provenance guarantees ([`provider-architecture.md`](provider-architecture.md)). In the current tree (`ee086fb3`), each modality evolved its own contract shape, creating four concrete failure modes:

1. **Four disconnected provider-naming systems:** persisted settings enums (`src-tauri/src/settings/mod.rs`: `AsrProvider` L175, `LlmProvider` L509, `TtsProvider` L678; no `EmbeddingProvider`), registry IDs (`src-tauri/crates/provider-registry/src/lib.rs`: `asr.*`, `llm.*`, `tts.*`, `decision.*`, `realtime_agent.*`), named routes (`src-tauri/src/llm/route.rs:188-281`, `src-tauri/src/decision/route.rs:92-180`; none for ASR/TTS/Embeddings), and execution enums (`BlockingBackend`, `EngineKind`, `EngineRegistry` IDs).
2. **Misplaced, stringly-typed egress guard:** `ProviderContentEgressPolicy` lives inside `crate::asr` (`src-tauri/src/asr/mod.rs:1047-1118`) even though LLM, TTS, Decision, and Realtime Agent modules all import it; its check methods accept raw `&str` labels and return `Result<(), String>` instead of typed `DataClass` and closed `RuntimeDiagnostic`.
3. **Four incompatible usage/accounting shapes & incomplete ledgering:** `StreamUsage` (`llm/stream_contract.rs:27`), `tokens_used: u32` (`llm/executor.rs:250`), `decision_contract::Usage` (`decision-contract/src/lib.rs:154`), and `MovementCounts` (`ipc-contract/src/session_data_movement.rs:245`). Only projection LLM calls and decision routes emit `DataMovementEventType::ProviderCallStarted` structurally in production.
4. **Live correctness & security bugs uncovered during audit:**
   - **Fail-open egress default:** `SystemOneHttpEngine::new` (`src-tauri/src/decision/mod.rs:215`) defaults `content_egress_policy` to `ProviderContentEgressPolicy::allow()`, violating Provider Addition Content-Egress Checklist #4 (`provider-architecture.md:54-56`).
   - **Registry capability drift:** `crates/provider-registry/src/lib.rs:3217` (`llm.aws_bedrock`) and `L3247` (`llm.mistralrs`) declare `supports_streaming: false`, contradicting `commands.rs:4917-4926` (`provider_supports_streaming` returns `true` for all 5 variants) and `llm/route.rs:279` (Bedrock is streaming-only).
   - **Orphaned local LLM slot:** `MistralRsEngine::new` (`src-tauri/src/llm/mistralrs_engine.rs:268`) has **zero production callers** (only unit test L733), yet `llm.mistralrs` is `ProviderStatus::Implemented` and `ui_selectable: true` in `provider-registry` while `state.mistralrs_engine` stays permanently `None`.

### Current Per-Modality Surface

| Modality | Current Abstraction | Key Structural Gaps |
|---|---|---|
| **STT / ASR** | None (9-way `if let AsrProvider::...` cascade in `speech/mod.rs:6260-6509`) | 6+ bespoke worker loops & private Tokio runtimes; per-provider event enums; 6× duplicated transcript/projection tail; no sealed `AuthorizedAsrRoute`. |
| **LLM** | Split: `LlmRoute` + 4 concrete slots in `SharedBackends` (`executor.rs:285`) + variant branches in `streaming.rs:437-505` | 6 separate `match BlockingBackend` sites; dual `reqwest::blocking` + async `reqwest`; Bedrock has `blocking_backend: None`; `mistralrs` has no production loader. |
| **TTS** | `TtsProvider` + `TtsSession` in `src-tauri/src/tts/mod.rs:335-365` | Lives in app crate; redundant `voice` arg; no `CancellationToken` or trait-level `ProviderContentEgressPolicy`; duplicate `TtsErrorKind`; `speak_aloud.rs:74-98` still switches on `settings::TtsProvider`. |
| **System-One (Decision)** | `DecisionEngine` (`crates/decision-contract`) + `DECISION_ROUTES` (`src/decision/route.rs`) | Cleanest existing crate; needs `CancellationToken`, `RuntimeDiagnostic` bridge, `RuntimeOperation::DecisionInference`, and fail-closed `SystemOneHttpEngine::new`. |
| **Embeddings** | None | `DataClass::Embeddings` exists in `ipc-contract:110`, but no `ProviderStage::Embeddings`, no trait, no routes, no local/cloud adapters. Must remain strictly separate from biometric speaker embeddings (`diarization/`). |
| **Realtime S2S** | Sibling ad-hoc modules (`gemini/mod.rs`, `openai_realtime/mod.rs`) | Properly separated from composed pipeline (ADR-0006), but duplicates error categories, private Tokio runtimes (`#516`), and egress plumbing. |

---

## 2. Architecture: Zero-Egress `crates/provider-contract`

Introduce one lean, pure-Rust workspace crate: **`src-tauri/crates/provider-contract`** (`audio-graph-provider-contract`).

### Dependency & Zero-Egress Rules
- **Allowed dependencies ONLY:** `audio-graph-ipc-contract`, `async-trait`, `futures-core`, `serde`, `serde_json`, `thiserror`, and `tokio-util` (`default-features = false` for `CancellationToken` only).
- **Forbidden dependencies (CI-enforced via `cargo tree`, mirroring ADR-0049):** `reqwest`, `hyper`, `tokio-tungstenite`, `rustls`, `native-tls`, `aws-*`, `gcp_auth`, `tauri`.
- Because `provider-contract` contains zero networking or TLS code, local inference crates (`audio-graph-decision-engine`, future `audio-graph-embedding-engine`, `audio-graph-local-compute`) can implement its traits directly while preserving machine-checked zero-egress proofs.
- `audio-graph-provider-registry` remains ultra-light (`serde` + `serde_json` only) for fast TS codegen (`src/generated/providerRegistry.ts`), adding `ProviderStage::Embeddings` and `ProviderDataClass::Embeddings`.
- `audio-graph-decision-contract` retains the frozen `/v1/systemone` JSON wire schema (`DecisionRequest`, `DecisionResponse`, `Wire<T>`, `EngineLimits`, `OrderedMap`).

### Shared Core Primitives (`provider_contract::core`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteId(pub &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressBoundary {
    /// In-process local model weights (zero-egress dependency graph).
    LocalInProcess,
    /// Loopback IP-literal HTTP/gRPC server (ADR-0049 §2 rules: no DNS, no proxy, no redirects).
    LoopbackEndpoint,
    /// Off-device cloud endpoint (requires ByokCloud privacy mode + ADR-0033 enablement).
    Cloud,
}

/// Fail-closed defense-in-depth egress guard. Replaces `crate::asr::ProviderContentEgressPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderContentEgressPolicy {
    allows_content: bool,
    privacy_mode: &'static str,
}

impl Default for ProviderContentEgressPolicy {
    fn default() -> Self {
        Self::block("explicit_policy_required")
    }
}

impl ProviderContentEgressPolicy {
    pub const fn allow(privacy_mode: &'static str) -> Self { /* ... */ }
    pub const fn block(privacy_mode: &'static str) -> Self { /* ... */ }

    /// Checked immediately before any content byte crosses a transport write primitive.
    /// Returns a content-free closed `RuntimeDiagnostic` (`Code::PolicyBlocked`).
    pub fn check(
        self,
        operation: RuntimeOperation,
        transport: RuntimeTransport,
        data_class: DataClass,
    ) -> Result<(), RuntimeDiagnostic> { /* ... */ }
}

/// Sealed route authorization proof generalized from ADR-0038 & ADR-0049.
/// Private `_seal` is minted exclusively by `provider_contract::authorize_dispatch(...)`
/// (taking ADR-0033 enablement + privacy-mode proofs), so no adapter or caller outside
/// `provider-contract` can forge an authorized dispatch across crate boundaries.
#[derive(Debug, Clone)]
pub struct AuthorizedDispatch {
    pub route_id: RouteId,
    pub provider_id: ProviderId,
    pub egress: EgressBoundary,
    pub egress_policy: ProviderContentEgressPolicy,
    _seal: (),
}

/// Single content-free usage accounting shape across STT, LLM, TTS, System-One, and Embeddings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub audio_ms: Option<u64>,
    pub text_chars: Option<u64>,
    pub embedding_inputs: Option<u64>,
}

/// Content-free accounting receipt emitted by every provider call or closed session.
/// Translates directly into `ipc_contract::session_data_movement::DataMovementEvent` (ADR-0034).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataMovementReceipt {
    pub route_id: String,
    pub provider_id: String,
    pub endpoint_class: &'static str,
    pub egress: EgressBoundary,
    pub requested_model: Option<String>,
    pub served_model: Option<String>,
    pub model_identity_source: ModelIdentitySource,
    pub model_placement: ModelPlacement,
    pub data_classes: Vec<DataClass>,
    pub usage: UsageReport,
    pub terminal_diagnostic: Option<RuntimeDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub provider_id: &'static str,
    pub egress: EgressBoundary,
    pub supports_streaming: bool,
    pub supports_cancellation: bool,
    pub supports_health_probe: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthProbeOutcome {
    pub healthy: bool,
    pub latency_ms: u64,
    pub available_models: Option<Vec<String>>,
}

/// Strictly content-free readiness probe (Content-Egress Checklist #2).
/// Must never transmit audio, transcripts, prompts, notes, graph context, or embedding inputs.
#[async_trait]
pub trait ProviderHealthProbe: Send + Sync {
    fn provider_id(&self) -> ProviderId;
    async fn probe(
        &self,
        privacy_mode: PrivacyMode,
        cancel: CancellationToken,
    ) -> Result<HealthProbeOutcome, RuntimeDiagnostic>;
}
```

---

## 3. Per-Modality Contracts (Identical Seam for Local & Cloud)

### 3.1 STT / ASR (`provider_contract::stt`)
Unifies batch local (`LocalWhisperStt`), batch HTTP (`CloudRestStt`), local streaming (`SherpaOnnxStt`, `MoonshineStt`), and cloud streaming (`DeepgramStt`, `AssemblyAiStt`, `SonioxStt`, `OpenAiRealtimeStt`, `AwsTranscribeStt`, future `Gladia`/`Speechmatics`) behind one push-PCM / pull-`SttEvent` session contract.

- **Execution model encapsulation:** Batch adapters embed a shared VAD-gated `BatchSegmentAccumulator`; sync frame-by-frame local adapters run on a dedicated inference worker thread; cloud streaming adapters share one async WebSocket/stream harness (`#239`) + `AsrWsWriteGuard` on the shared Tokio runtime (zero private Tokio runtimes).
- **Speech orchestrator simplification:** `speech/mod.rs:6260-6509` collapses from a 9-way `AsrProvider` dispatch cascade and 6× duplicated tail into **one** generic session driver: open `SttSession` → feed `PcmAudioFrame`s → admit normalized `SpanObservation`s (`#221`/`#222`) into `TranscriptLedger` + `SpeakerTimeline` + projection scheduler → record `DataMovementReceipt`.

```rust
pub enum SttAudioTopology {
    /// Single isolated capture source lane (default for local STT and 2-lane mono cloud STT).
    MonoLane { source_stream_id: String },
    /// Verified distinct OS capture sources packed into N interleaved channels (Deepgram/AWS).
    MappedChannels { channel_sources: Vec<String> },
    /// Explicit cost-saving mono mix of multiple sources (paired with pre-mix PerSource diarization).
    MixedMono { source_stream_ids: Vec<String> },
}

pub struct PcmAudioFrame {
    pub source_stream_id: String,
    pub clock_generation: u64,
    pub sample_rate_hz: u32,    // 16_000 Hz canonical bus (ADR-0020)
    pub channels: u16,          // 1 mono default; source-native multichannel when verified
    pub samples: Arc<[f32]>,    // zero-copy fan-out across Speech + Diarization + Recording
    pub capture_start_sample: u64,
    pub capture_start_ns: u64,  // fine-grained capture time for sent-audio clock mapping
    pub vad_speech: Option<bool>,
}

pub struct SttSessionRequest {
    pub auth: AuthorizedDispatch,
    pub topology: SttAudioTopology,
    pub language_hints: Vec<String>,
    pub enable_diarization: bool,
    pub keyterms: Vec<String>,
}

pub enum SttEvent {
    Observation(SpanObservation),
    Turn(SpeechTurnValue),
    Status(SttSessionStatus),
    Diagnostic(RuntimeDiagnostic),
    Usage(UsageReport),
}

pub type SttEventStream = Pin<Box<dyn Stream<Item = SttEvent> + Send>>;

#[async_trait]
pub trait SttSession: Send {
    fn push_audio(&self, frame: PcmAudioFrame) -> Result<(), RuntimeDiagnostic>;
    /// Signals end-of-audio and drains pending finals within a bounded deadline (closes #289/#390).
    async fn finish(&mut self, cancel: CancellationToken) -> Result<DataMovementReceipt, RuntimeDiagnostic>;
    fn take_events(&mut self) -> Option<SttEventStream>;
}

#[async_trait]
pub trait SttProvider: Send + Sync {
    fn capabilities(&self) -> ProviderCapabilities;
    async fn open_session(
        &self,
        req: SttSessionRequest,
        cancel: CancellationToken,
    ) -> Result<Box<dyn SttSession>, RuntimeDiagnostic>;
}
```

### 3.2 LLM (`provider_contract::llm`)
Unifies blocking (`executor.rs`) and streaming (`streaming.rs`) behind one `LlmProvider` trait while **strictly preserving ADR-0038**: single admitted `WireSkin::ChatCompletions`, named `LLM_ROUTES`, sealed `AuthorizedDispatch`, **zero automatic cross-provider fallback**, `ConstrainedDecodingGrade`, `WireOutcome`, and `AdmittedClient` snapshot isolation.

```rust
pub struct LlmRequest {
    pub auth: AuthorizedDispatch,
    pub messages: Vec<LlmMessage>,
    pub sampling: LlmSamplingParams,         // max_tokens clamped at route mint
    pub output_form: RequestOutputForm,      // Unconstrained | JsonObject | StrictJsonSchema | VllmStructuredOutputs
    pub cache_hint: Option<PromptCacheHint>, // ADR-0025 §2d
    pub data_classes: Vec<DataClass>,
}

pub struct LlmCompletion {
    pub text: String,
    pub wire: WireOutcome,
    pub usage: UsageReport,
    pub receipt: DataMovementReceipt,
}

pub enum LlmStreamItem {
    Delta { content: String },
    Terminal {
        reason: StreamTerminalReason,        // Done { finish_reason } | Diagnostic(RuntimeDiagnostic) | Cancelled
        full_text: String,
        wire: Option<WireOutcome>,
        usage: Option<UsageReport>,
        receipt: DataMovementReceipt,
    },
}

pub type LlmEventStream = Pin<Box<dyn Stream<Item = LlmStreamItem> + Send>>;

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn capabilities(&self) -> LlmCapabilities;
    async fn complete(
        &self,
        req: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, RuntimeDiagnostic>;
    async fn stream(
        &self,
        req: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, RuntimeDiagnostic>;
}
```

- **Local & cloud adapters:** `LocalLlamaLlm` (`llama-cpp-2` persistent actor), `OpenAiCompatLlm` (loopback Ollama/LM Studio/vLLM and remote OpenAI/Cerebras/SambaNova), `OpenRouterLlm`, and `BedrockLlm` (`ConverseStream` + optional `Converse`, or honest `RuntimeErrorCode::Unsupported` when `supports_blocking == false`).
- **`mistralrs` disposition:** Reconciled with [`local-hardware-accelerated-inference-2026-12-05.md`](local-hardware-accelerated-inference-2026-12-05.md) and [`architecture-critique-and-rust-native-roadmap-2026-12-05.md`](architecture-critique-and-rust-native-roadmap-2026-12-05.md) — remove `llm-mistralrs` from `default = ["local-ml"]` and downgrade `llm.mistralrs` from `Implemented` (or retire the un-wired engine) so the registry never advertises an unloadable local LLM.
- **Single capability authority:** `commands::provider_supports_streaming` derives directly from the registry / `LlmCapabilities` rather than a hand-maintained `matches!` list.

### 3.3 TTS (`provider_contract::tts`)
Promotes the existing `TtsProvider` / `TtsSession` (`src-tauri/src/tts/mod.rs:335-365`) into `provider_contract::tts`:
- Replace `open(&self, voice: &str, config: TtsConfig)` with `open_session(&self, req: TtsSessionRequest, cancel: CancellationToken) -> Result<Box<dyn TtsSession>, RuntimeDiagnostic>` carrying `auth: AuthorizedDispatch` and a single `config.voice`.
- Collapse `TtsErrorKind` into closed `RuntimeDiagnostic`.
- Preserve synchronous `< 50 ms` barge-in `clear()` (ADR-0004) and add `async fn finish(&mut self) -> Result<DataMovementReceipt, RuntimeDiagnostic>`.
- `SpeakAloudPipe` (`src-tauri/src/speak_aloud.rs`) accepts `Arc<dyn TtsProvider>` + `AuthorizedDispatch`, removing inline `match tts_provider` construction and seamlessly supporting both cloud (`DeepgramAuraTts`) and upcoming local ONNX TTS (`KokoroTts`, `PiperTts`, `#347`).

### 3.4 System-One Decision (`decision-contract` + `provider_contract::decision`)
- Keeps `crates/decision-contract` as the frozen Jev `/v1/systemone` JSON wire contract and retains `DECISION_ROUTES` separate from `LLM_ROUTES` (ADR-0049 Option A, `DecisionAuthority::Shadow` until `#328`).
- Adds `CancellationToken` (`system_one_cancellable`) and `From<DecisionError> for RuntimeDiagnostic` (with `RuntimeOperation::DecisionInference`).
- **Immediate P0 fix:** Change `SystemOneHttpEngine::new` (`src-tauri/src/decision/mod.rs:215`) default from `ProviderContentEgressPolicy::allow()` to `ProviderContentEgressPolicy::block("explicit_policy_required")` with a loopback blocked-policy wire test proving zero bytes written.

### 3.5 Semantic Embeddings (`provider_contract::embeddings` — New)
**Hard Boundary:** Semantic text/graph/note embeddings (`ProviderStage::Embeddings`) are **strictly separate** from biometric speaker voiceprints (`diarization/`, TitaNet/3D-Speaker, strictly local-only).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceMetric { Cosine, DotProduct, EuclideanL2 }

/// Asymmetric models (Nomic, E5, BGE, Jina, Qwen3-Embedding) require distinct query/document prefixes.
/// Adapters translate `EmbeddingPurpose` internally so callers never hardcode model-specific prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingPurpose { Document, Query, GraphEntity, NoteSection }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingModelSpec {
    pub model_id: String,
    pub model_pin_digest: Option<String>, // local vector-space pin; HTTP expected weights pin
    pub dimensions: usize,
    pub max_input_tokens: u32,
    pub max_batch_size: usize,
    pub metric: DistanceMetric,
    pub l2_normalized: bool,
    pub supported_matryoshka_dims: Option<Vec<usize>>,
}

pub struct EmbeddingRequest {
    pub auth: AuthorizedDispatch,
    pub inputs: Vec<EmbeddingInput>,
    pub dimensions: Option<usize>,
    pub source_data_classes: Vec<DataClass>,
}

pub struct EmbeddingResponse {
    /// Adapter invariants: `vectors.len() == inputs.len()`, uniform `dimensions`, all values `f32::is_finite()`.
    pub vectors: Vec<Vec<f32>>,
    pub truncated_inputs: Option<Vec<bool>>, // one flag per input; None = unknown
    pub dimensions: usize,
    pub metric: DistanceMetric,
    pub l2_normalized: bool,
    pub served_model: Option<String>,
    pub model_identity_source: ModelIdentitySource,
    pub usage: UsageReport,
    pub receipt: DataMovementReceipt,
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn capabilities(&self) -> ProviderCapabilities;
    fn spec(&self) -> &EmbeddingModelSpec;
    async fn embed(
        &self,
        req: EmbeddingRequest,
        cancel: CancellationToken,
    ) -> Result<EmbeddingResponse, RuntimeDiagnostic>;
}
```

- **Named route table `EMBEDDING_ROUTES` (`src-tauri/src/embeddings/route.rs`):** Zero automatic fallback, sealed `AuthorizedDispatch`, all routes start `ui_selectable: false` until Checklist + ADR-0033 gates pass:
  - **Local In-Process (`crates/local-compute::embed`, zero-egress CI audited — rolled into `local-compute` rather than a separate crate so it shares `VramBudget`, `ort`, `ggml`, and `qwen35`):**
    1. Shared `ort` (`load-dynamic`) ONNX text encoders (BGE/Nomic/E5/MiniLM — reaches DirectML/CoreML/Windows ML/CUDA/CPU across all GPU vendors + NPUs with zero new runtime),
    2. `ggml` (`llama-cpp-2` embedding mode) when sharing the local LLM Vulkan/Metal/CUDA runtime on AMD/Intel Windows GPUs,
    3. Optional `candle` path reusing `local-compute`'s pinned `candle-core`/`candle-nn` + `qwen35` for CUDA/Metal/CPU.
  - **Network-Capable Adapters (`crates/providers-net::embed`):**
    - **Loopback HTTP (`route.embedding.ollama_loopback`, `route.embedding.vllm_loopback`):** Lives in `providers-net` (never `local-compute`) because it uses `reqwest`; enforces ADR-0049 §2 loopback IP-literal rules, rejects `:cloud` tags, no proxy/redirects, never auto-selected.
    - **Cloud Opt-In (`route.embedding.openai_compatible`, `route.embedding.aws_bedrock`):** The HTTP adapter checks the current session mode before each readiness probe. Only BYOK cloud permits its authenticated model-list request. The Provider Addition Content-Egress Checklist also requires a blocked-policy wire test and zero payload echo.
- **ADR-0029 rebuildable index key.** A vector index records the route ID, verified model pin, effective output dimensions, distance metric, L2 normalization flag and provider configuration fingerprint. A change to any field requires a rebuild from canonical data. An older manifest missing a field also requires a rebuild. Cross-session User World embeddings require `EgressBoundary::LocalInProcess`, matching ADR-0049 M6.
- **HTTP configuration identity.** The fingerprint uses SHA-256 over the validated, canonical embedding request URL (including its deployment path), the exact requested model ID and the four exact UTF-8 prefixes in document, query, graph entity and note section order. Each field is byte-length-prefixed within the versioned fingerprint. The manifest stores the digest. Credential rotation and equivalent URL spellings preserve the key.
- **HTTP pin evidence.** A configured pin states which weights are expected. An OpenAI-compatible embedding response can report a model name but provides no verified weight digest. Before using a persistent HTTP index, a caller must independently verify the weights served for this endpoint and model, and supply their SHA-256 to the provider's key constructor. A missing or mismatched configured pin prevents key construction. With the current response alone, vectors are available for immediate use only.
- **Local model pin evidence.** The native MiniLM pin is a versioned SHA-256 over the verified ONNX weights and tokenizer SHA-256 strings, the fixed preprocessing/pooling/normalization pipeline identifier (each field byte-length-prefixed), and the maximum model token count (big-endian u64). Reverify both loaded artifacts on each load/reload. Changes to any of these, including vector-affecting implementation changes requiring a pipeline version bump, invalidate an earlier weights-only pin and require an index rebuild. The fixed native route has no external endpoint or mutable prefixes; its local vector-space pin can also serve as the configuration fingerprint. Use the spec of a successfully opened provider, not a filename or readiness estimate, to construct a future local manifest.
- **Local input length.** The MiniLM adapter preserves its 256-token right-truncation behavior (including special tokens), reports one truncation flag per original request input, and counts only tokens actually embedded in usage. HTTP responses do not attest truncation, so their flags are unknown rather than false. The first local product caller must chunk text to approximately 128 model tokens, accounting for special tokens, and rechunk or refuse any truncated input before indexing. MiniLM is English-only; a multilingual model needs a separately verified pin and its own vector space (#803).

### 3.6 Sibling Native S2S (`provider_contract::realtime`)
Preserves ADR-0006 separation from the composed STT→LLM→TTS pipeline while adopting `AuthorizedDispatch`, fail-closed `ProviderContentEgressPolicy`, `RuntimeDiagnostic`, `UsageReport`, `DataMovementReceipt`, and `CancellationToken` across `gemini/` and `openai_realtime/` (unblocking `#516`).

---

## 4. Phased Migration Plan

| Wave | Scope | Invariants Preserved |
|---|---|---|
| **Wave 0** | Fix `SystemOneHttpEngine::new` fail-open default; fix `supports_streaming` registry drift (`llm.aws_bedrock`, `llm.mistralrs`) + parity test; retire/downgrade un-wired `llm.mistralrs` from `default` `local-ml`. | Closes Content-Egress Checklist #4 gap; eliminates registry/runtime drift. |
| **Wave 1** | Create zero-egress `crates/provider-contract` + CI `cargo tree` gate; add `RuntimeOperation::{DecisionInference, EmbeddingGeneration}` to `ipc-contract`; re-export `ProviderContentEgressPolicy` shim from `crate::asr`. | Zero breaking caller changes; zero-egress proof green. |
| **Wave 2** | Migrate `TtsProvider`/`TtsSession` & `DecisionEngine` onto `provider-contract`; emit `DataMovementReceipt` from `speak_aloud` and `decision/route`. | Preserves ADR-0004 50 ms barge-in and ADR-0049 `Shadow` authority. |
| **Wave 3** | Wrap all LLM adapters behind `LlmProvider`; replace `SharedBackends`'s 4 concrete fields and 6 `BlockingBackend` switches + `streaming.rs` branches with route-resolved `Arc<dyn LlmProvider>`. | Preserves ADR-0038 (no fallback walker, single skin, served-model provenance). |
| **Wave 4** | Wrap batch, local-streaming, and cloud-streaming ASR adapters behind `SttProvider`/`SttSession` emitting `SpanObservation` v2 (`#221`/`#222`) over shared WS harness (`#239`); collapse `speech/mod.rs` 9-way dispatch. | Unblocks Gladia (`#243`), Speechmatics (`#242`), Moonshine (`#179`), composed S2S (`#118`). |
| **Wave 5** | Add `ProviderStage::Embeddings` + `EMBEDDING_ROUTES` + local `crates/local-compute::embed` (zero-egress) + `crates/providers-net::embed` (loopback/cloud) with blocked-policy tests and ADR-0029 index keying. | Enables `#247`, `#446`, `#332` while keeping biometric speaker embeddings isolated. |
| **Wave 6** | Align sibling `RealtimeAgentProvider` (`gemini/`, `openai_realtime/`) onto shared core primitives; drop `crate::asr::ProviderContentEgressPolicy` shim. | Completes ADR-0034 structural receipt coverage across all stages. |

---

## 5. Filed GitHub Issues

- **Parent Epic:** `#690` — *EPIC: Unified Rust-native provider contracts (STT, LLM, TTS, System-One, Embeddings — local & cloud)* (coordinates with `#119`, `#133`, `#118`, `#126`)
- `#693` (`P0`, `bug`) — `SystemOneHttpEngine::new` defaults `ProviderContentEgressPolicy` to `allow()` (fail-open)
- `#694` (`P2`, `bug`) — Provider registry `supports_streaming` drift for `llm.aws_bedrock` and `llm.mistralrs`
- `#695` (`P1`, `task`) — Retire un-wired `mistralrs` from default `local-ml` build and consolidate local LLM on `llama-cpp-2`
- `#696` (`P1`, `task`) — Extract zero-egress `crates/provider-contract` core primitives
- `#697` (`P1`, `enhancement`) — Define `SttProvider` / `SttSession` contract and eliminate 9-way ASR dispatch in `speech/mod.rs`
- `#698` (`P1`, `enhancement`) — Unify blocking and streaming LLM dispatch behind `provider_contract::llm::LlmProvider`
- `#699` (`P2`, `enhancement`) — Harmonize TTS (`TtsProvider`/`TtsSession`) and System-One (`DecisionEngine`) onto `provider-contract`
- `#700` (`P2`, `enhancement`) — Add semantic `EmbeddingProvider` contract, `ProviderStage::Embeddings`, and zero-egress local `embedding-engine`
- `#701` (`P2`, `enhancement`) — Align sibling native S2S (`RealtimeAgent`) modules with shared `provider-contract` core primitives
