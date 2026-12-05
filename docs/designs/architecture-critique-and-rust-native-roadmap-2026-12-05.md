# Architecture Critique & Rust-Native Modularization Roadmap

**Date:** 2026-12-05
**Baseline Commit:** `ee086fb3` (`t3/review-audio-providers-local-ml-runtime`)
**Status:** Architectural review & phased refactor specification
**Companion Specs:**
- [`unified-provider-contract-2026-12-05.md`](unified-provider-contract-2026-12-05.md)
- [`diarization-speaker-separation-pipeline-2026-12-05.md`](diarization-speaker-separation-pipeline-2026-12-05.md)
- [`local-hardware-accelerated-inference-2026-12-05.md`](local-hardware-accelerated-inference-2026-12-05.md)

---

## 1. Whole-Application Footprint & Monolith Map

AudioGraph has shipped strong product invariants (ADR-0020 PCM contract, ADR-0027 durable file-canonical storage, ADR-0033 MVP provider gate, ADR-0034 honest data-movement ledger, ADR-0038/0049 named route tables), but the physical crate and module layout has accumulated severe gravity wells:

- **Backend root crate (`src-tauri/src/`):** **188 Rust files, 321,197 lines** (~129,702 prod / ~191,495 inline `#[cfg(test)]` — 59.6% tests) all compiled in **one monolithic crate** (`audio-graph`).
- **Workspace crates (`src-tauri/crates/`):** 4 small crates (`ipc-contract`, `provider-registry`, `decision-contract`, `decision-engine`) totaling **18,472 lines** — only **5.4%** of total Rust LOC.
- **Supply chain (`src-tauri/Cargo.lock`):** **1,280 package entries** (1,078 unique names, **153 duplicate crate names**), **30 active `cargo-audit` ignores** in `src-tauri/.cargo/audit.toml`.
- **Frontend (`src/`):** 296 TS/TSX/CSS files (**120,273 lines**); lean npm surface (12 runtime packages), but business logic has leaked into large TS controllers/stores.

### Largest Monoliths & Coupling Hotspots

| File | Total LOC | Prod LOC | Structural Coupling |
|---|---:|---:|---|
| `src-tauri/src/commands.rs` | **39,292** | 16,348 | 110 `#[tauri::command]` handlers (66 async, **44 sync on UI thread**), 6 global readiness statics (`L456-464`), 7 global test-hook `Mutex`es, 10 OS thread spawns. |
| `src-tauri/src/speech/mod.rs` | **22,165** | 10,425 | God orchestrator: 2 global Rayon I/O pools (`L26-50`), 10 OS thread spawns (4 detached), 9-way ASR dispatch, diarization, extraction, projections, direct `tauri::AppHandle`. |
| `src-tauri/src/projections.rs` (+ 5 `projection_*.rs`) | **28,243** | 10,204 | Ledger, speaker timeline, basis hashing, materializers, prompts, and coalescing scheduler coupled into root Tauri crate. |
| `src-tauri/src/credentials/` (32 files) | **46,177** | ~17,000 | Carries BOTH legacy v1 (`keyring` + vendored `windows-native-keyring-store` + `zbus 5` + `serde_yaml`) AND dormant v2 (`zbus 6.5` + custom crypto + OS FFI). |
| `src-tauri/src/persistence/` (29 files) | **44,372** | ~20,000 | 5 OS thread spawns, global `LIVE_ASSIST_WRITE_LOCK` (`L294`), legacy + canonical writers, unused `SurrealMemoryRepository`. |
| `src-tauri/src/asr/{deepgram,openai_realtime,soniox,assemblyai,aws_transcribe}.rs` | **19,256** | 7,449 | Five copy-pasted private-Tokio-runtime + WS/HTTP2 reconnect loops. |
| `src-tauri/src/state.rs` | **3,266** | 1,556 | **73-field `AppState` God Struct** (`34 Mutex`, `9 RwLock`, `12 JoinHandle`s) mirrored partially by `ShutdownHandles` (`lib.rs:129-145`). |
| `src/store/index.ts` | **4,834** | — | Monolithic Zustand store + 73 unique `invoke()` commands + TS projection folding (`#422`, `#285`) + streaming→blocking fallback (`#534`). |
| `src/types/index.ts` | **4,237** | — | Hand-maintained DTO mirror beside `src/generated/` (7.2k LOC). |
| `src/components/settings/useSettingsController.tsx` & `providerSetupModes.ts` | **5,305** | — | 65 hardcoded provider IDs, setup-mode classification, and 15 blocker kinds re-derived in TS (`#275`, `#276`). |

---

## 2. Top 10 Architectural Weaknesses

1. **Monolithic crate gravity well:** 94.6% of Rust code (including 191k lines of inline tests) lives in `src-tauri/src/`, forcing Tauri + AWS SDK + C++ ML re-links on pure-domain edits (`#272`).
2. **Severe runtime & thread proliferation:** **9 ad-hoc `tokio::runtime::Builder` instances** (`deepgram`, `soniox`, `assemblyai`, `asr/openai_realtime`, `aws_transcribe`, `gemini`, `openai_realtime`, `mistralrs_engine`, `surreal`) + **4 `reqwest::blocking::Client` hidden runtimes** + **2 global Rayon pools used for blocking I/O** (`speech/mod.rs:26-50`) + **38 OS thread spawns** including detached handles (`#307`, `#310`).
3. **Sync-over-Tokio bridges & UI-thread stalls:** `rt.block_on(...)` handshakes inside `async` commands (`#516`), `tauri::async_runtime::block_on` called from a Rayon worker (`speech/mod.rs:1634`), and **44 synchronous Tauri commands** executing on the main UI thread while acquiring `Mutex` locks (`#616`), OS keychains, or `sysinfo::System` (`commands.rs:11015`).
4. **Dual blocking + async HTTP & 6 duplicated WS engines:** `openrouter.rs` runs both blocking (`L1370`) and async (`L1270`) `reqwest` clients in the same file; 6 WS clients duplicate reconnect/close loops, generating repeated identical defects (`#289`, `#390`, `#516`, `#528`).
5. **73-field `AppState` & process-global mutable statics:** `ShutdownHandles` (`lib.rs:129-145`) drops `speech_processor_thread`/`asr_worker_thread` (`#310`); 16+ `OnceLock`/`Mutex` globals in `commands.rs`, `executor.rs`, `persistence/mod.rs`, and `analytics/mod.rs` bypass `AppState` and flake tests (`#301`).
6. **Fragile 43-lock hierarchy:** `speech/mod.rs:219-250` relies on a manual 30-line `LOCK-ORDERING AUDIT` comment to prevent `transcript_ledger` ↔ `knowledge_graph` deadlocks; mixed `std::sync::Mutex` + `tokio::sync::Mutex` + `AtomicBool` session rotation drives subtle races (`#624`, `#684`).
7. **Feature-gate explosion & static ORT collision:** `default = ["local-ml"]` compiles **both** `llama-cpp-2` (C++) and `mistralrs` (Candle, **0 production callers**); `lib.rs:29-33` `compile_error!` forbids `diarization` + `diarization-clustering`; `decision-engine` adds a third ORT integration mode.
8. **Dual legacy + v2 overhangs:** v1 + v2 credentials (`zbus 5` AND `zbus 6` on Linux), `llama-cpp-2` + `mistralrs`, legacy flat writers + canonical log + unused `surrealdb`, legacy blocking chat + streaming chat, and `cpal` callback heap allocation (`playback/mod.rs:1116-1128`).
9. **Five hand-rolled WAV codecs:** `audio/wav_io.rs`, `aec_vad/mod.rs:339`, `asr/cloud.rs:153`, `aec_vad_fixtures.rs:408`, and `source_separation_fixtures.rs:429` duplicate RIFF/WAVE parsing & encoding.
10. **Frontend domain drift:** Setup classification (`providerSetupModes.ts`), route predicates (`durableRoute.ts`), agent-queue admission thresholds (`agentQueue.ts`), and projection folding (`store/index.ts`) duplicate Rust backend rules in TypeScript (`#275`, `#276`, `#285`, `#422`, `#474`, `#534`).

---

## 3. Rust-Native & External-Dependency Reduction Audit

### Category 1: Eliminate / Consolidate (Immediate High-ROI Supply-Chain Wins)

| Dependency | Current Cost | Action |
|---|---|---|
| **`surrealdb 3.3.5` (`kv-mem`)** | Dead optional adapter (`persistence/surreal.rs`, never shipped). Causes **6–7 of 19 non-GTK `cargo-audit` ignores**, 5× `rstar`, `geo`, `object_store`, `reqwest 0.12`, `sysinfo 0.37`, `rkyv 0.7/0.8`. | **Delete** `surrealdb-embedded` & `persistence/surreal.rs` (ADR-0027 committed to file-canonical storage). |
| **`tokio-tungstenite/native-tls`** | **Sole** consumer of `native-tls` + OpenSSL C-lib on Linux (`Cargo.toml:363`). Rest of app uses `rustls 0.23`. | **Switch to `rustls-tls-native-roots`** — drops `native-tls` & OpenSSL completely. |
| **`mistralrs 0.8.1` in `default`** | **0 production callers**, CPU-only, duplicates `llama-cpp-2`, pulls **8 `zip 7.2` `cargo-audit` ignores** into `default` builds (`#443`; note `candle-core` itself also pulls `zip 7.2`, so `decision-d3`/`decision-clef` builds still await `candle` bumping `zip >= 9`) + duplicate `rubato 0.16`, `tokenizers 0.21`, `tokio-tungstenite 0.28`, `sysinfo 0.36`, `serde-saphyr 0.0.16`. | **Remove `llm-mistralrs` from `default = ["local-ml"]`** (retire/deprecate in favor of `llama-cpp-2`). Combined with dropping `surrealdb`, clears all `surrealdb` advisories globally and clears `zip 7.2` from default/cloud builds. |
| **`reqwest/blocking`** | Spawns 4 hidden Tokio runtimes & duplicates async client/diagnostics. | **Migrate 4 call sites** (`api_client`, `openrouter`, `asr/cloud`, `models`) to shared async `reqwest::Client` and remove `"blocking"`. |
| **Root `rayon`** | Used solely for 2 blocking I/O pools in `speech/mod.rs:26-50`. | **Remove from root `Cargo.toml`**; replace with bounded Tokio semaphore + tasks (keep optional `rayon` only in `decision-engine`). |
| **`serde_yaml` (`0.9.34+deprecated`)** | Unmaintained; `serde-saphyr` is already in `dev-dependencies`. | **Migrate YAML I/O to `serde-saphyr`** and drop `serde_yaml`. |
| **`toml 0.8` & `sysinfo 0.39`** | Causes 3× `toml` (`0.8`/`0.9`/`1.1`) and 4× `sysinfo` (`0.36`–`0.39`) in `Cargo.lock`. | **Bump `toml` to `1`** (or replace 79-line `default.toml` with Rust constants/JSON); **pin `sysinfo = "0.38"`** matching `rsac 0.5.0`. |
| **`aws-sdk-*` + `gcp_auth` (always-on)** | Compiles 100+ Smithy crates + **both** `aws-lc-sys` AND `ring` C/ASM crypto libs even when AWS/Vertex are deferred. | **Feature-gate behind `provider-aws` / `provider-vertex`** (extracted into provider crates); unify `rustls` on a single crypto provider when AWS is off. |
| **Dual v1 + v2 credentials (`keyring`, `zbus 5`, `secret-service`, `vendor/windows-native-keyring-store`)** | 46k LOC maintaining two full stacks + vendored patch. | Retire v1 once `#521` / ADR-0056 decision closes (either finish v2 cutover or remove dormant v2 on 2027-02-01). |

### Category 2: Replace with Pure Rust
- **5 hand-rolled WAV codecs** → single pure-Rust `audio/wav_io.rs`.
- **VAD (`webrtc-vad` C / `sherpa-onnx` C++)** → pure-Rust energy pre-gate + **`tract-onnx` Silero VAD** (CPU, 1 thread).
- **Speaker clustering (`sherpa-onnx` C++ complete-linkage)** → pure-Rust **`kodama` average-linkage AHC** + **NME-SC spectral** (`faer`/`nalgebra`).
- **`bzip2` (C `libbz2`, 2× in lock)** → `bzip2-rs` or `.tar.zst`/`.tar.gz` (`flate2` `rust_backend` / `ruzstd`).

### Category 3: Isolate Behind Dynamic ABI / Two Execution-Boundary Crates
- **Zero-Egress Native Crate (`crates/local-compute`):** Consolidates **all** in-process ML (`stt`, `llm`, `tts`, `diarization`, `decision/{laya,d3,clef}`, `embed/{onnx,gguf,candle}`, `vad` via `tract-onnx` Silero, private biometric `voiceprint`) under one `pub(crate)` runtime layer (`HardwareProbe`, `VramBudget`, single `ort` `load-dynamic` pinned once in `[workspace.dependencies]`, `GGML_BACKEND_DL`, narrow `candle`). `LocalComputeService::open_*` is the sole public loader so every model passes `VramBudget` admission by construction. `default = []`; migrate existing `crates/decision-engine` **last** after matching CI `cargo tree --all-features --target all --edges normal` (+ build-edge review) and verifying warm `cargo check` speed. Model downloads stay outside this crate.
- **Network-Capable Provider Crate (`crates/providers-net`):** Consolidates **all** socket-opening adapters — both **cloud** (`stt`, `llm`, `tts`, `realtime`, `decision/{jev,clef_flash_cloudflare}`, `embed/{openai_compat,bedrock}`, opt-in `provider-aws`/`provider-vertex`) and **loopback HTTP** (`ollama_loopback`, `vllm_loopback`, which require `reqwest` and therefore must NEVER live inside zero-egress `local-compute`). `EgressBoundary` (`LocalInProcess` vs `LoopbackEndpoint` vs `Cloud`) is a route property; "can it open a socket?" is the crate boundary.

### Category 4: Keep (Unavoidable OS / Hardware Boundaries)
- `tauri 2.11` (+ single-instance & global-shortcut plugins), `rsac 0.5.0`, `cpal 0.17` + `ringbuf 0.5` + `rubato 3.0`, direct OS FFI (`windows 0.62`, `rustix`, `nix`, `security-framework`, `objc2-foundation`, `zbus 6.5`), and lean pure-Rust core (`petgraph`, `serde`/`serde_json`, `tokio`, `crossbeam-channel`, `thiserror`, `strsim`, `regex`, `chrono`, `uuid`, `sha2`, `hex`, `zeroize`, `dirs`, `sentry` over `reqwest`+`rustls`).

---

## 4. Target Workspace Crate & Capability Architecture

*(Refined 2026-12-05 after cross-model architecture panel review: rolled local decision & semantic embeddings into `crates/local-compute` and hosted/loopback HTTP decision & embeddings into `crates/providers-net`, separated compile-time crate dependencies from runtime audio/intelligence dataflow, and hardened the zero-egress trust boundary.)*

### Diagram 4A: Compile-Time Workspace Crate DAG & Egress Trust Boundaries
*Every solid arrow = `Cargo.toml` dependency (`A --> B` means `A` depends on `B`). Forbidden edges (CI-enforced): `local-compute` and `providers-net` never depend on each other; `audio-spine` depends on neither; no crate inside the Zero-Egress Zone may link `reqwest`, `hyper`, `tokio-tungstenite`, `rustls`, `native-tls`, `hf-hub`, or cloud SDKs.*

```mermaid
flowchart TB
    UI["React UI (src/)<br/>Pure Display, Settings Forms & Control"]
    SHELL["apps/tauri-shell<br/>Thin async Tauri commands, tray, shortcuts,<br/>AppHandle EventSink, Model Downloads, Sentry"]

    subgraph ORCH_LAYER["Runtime Composition & OS Boundaries (1 Shared Tokio Runtime)"]
        ORCH["crates/session-runtime<br/>SessionActor, SpeechOrchestrator, ProjectionScheduler,<br/>Bus Consumer Registration, Concrete Adapter Wiring"]
        CREDS["crates/credentials<br/>OS Keychain Authority, Scoped Zeroizing Leases"]
    end

    subgraph NET_ZONE["Network-Capable Provider Zone (Async reqwest + rustls WsHarness; Sealed AuthorizedDispatch)"]
        PNET["crates/providers-net<br/>transport/{http, ws_harness, sse, loopback_guard, egress_guard}<br/>Cloud: stt, llm, tts, realtime (ADR-0006), decision (Jev/CF), embed<br/>Loopback HTTP: Ollama / vLLM (IP-literal, no_proxy, no redirects)<br/>Opt-in features: provider-aws, provider-vertex"]
    end

    subgraph ZERO_EGRESS["Zero-Egress Trust Zone (CI cargo tree --all-features --target all denies network/TLS crates)"]
        LOCAL["crates/local-compute (default = [])<br/>runtime/{probe, vram_budget, scheduler, leases, profile}<br/>backends/{ort_dynamic, ggml_dl, candle_dev} [pub(crate)]<br/>vad/ (tract Silero) · stt/ · llm/ · tts/ · diar/<br/>decision/{laya, d3, clef, qwen35} · embed/{onnx, gguf, candle}<br/>voiceprint/ (private biometric — NEVER EmbeddingProvider)<br/>Public surface: LocalComputeService::open_* only"]
        AUDIO["crates/audio-spine<br/>rsac Per-Source Capture, Pre-Bus aec-rs (SpeexDSP),<br/>16 kHz ConsumerBus (Arc&lt;[f32]&gt;), Zero-Dep Energy Gate,<br/>ChannelMuxer, Mixer, wav_io, Lock-Free cpal Playback"]
        SDOM["crates/session-domain<br/>TranscriptLedger, SpeakerTimeline + SpeakerTimelineJoiner,<br/>HybridReconciler, Pure-Rust kodama AHC &amp; NME-SC Clustering,<br/>TemporalGraph, Projections, Ontology"]
        SSTORE["crates/session-store<br/>CanonicalLog, Manifests, Encrypted Voiceprint Vault,<br/>ADR-0029 Rebuildable Vector Index, DataMovement Ledger"]
        PCON["crates/provider-contract<br/>Traits: Stt, Llm, Tts, Decision, Embedding, Realtime, Vad<br/>Fail-Closed ProviderContentEgressPolicy, Route Tables &amp;<br/>Sole AuthorizedDispatch Mint, UsageReport, DataMovementReceipt"]
        IPC["crates/ipc-contract + provider-registry + decision-contract<br/>Frozen Wire Schemas, RuntimeDiagnostic, TS Codegen"]
    end

    UI -.->|"Typed IPC + ipc::Channel"| SHELL
    SHELL --> ORCH
    SHELL --> CREDS
    SHELL --> SSTORE
    ORCH --> AUDIO
    ORCH --> CREDS
    ORCH --> SDOM
    ORCH --> SSTORE
    ORCH --> PCON
    ORCH --> LOCAL
    ORCH --> PNET
    LOCAL --> PCON
    PNET --> PCON
    AUDIO --> IPC
    SDOM --> IPC
    SSTORE --> IPC
    PCON --> IPC
```

### Diagram 4B: Runtime Audio, Optional Diarization & Intelligence Dataflow
*Solid arrows = primary live dataflow; dotted arrows = optional / sidecar / post-session paths. Notice: **OS-separated capture lanes** stay isolated (or pack into `MappedChannels` for proven multichannel cloud STT); **mixed single-lane multi-speaker audio** uses parallel `PerSource` diarization + `(source_id, clock_gen, sample_range)` metadata stitching — never live neural waveform separation into STT. `LlmProvider`, `DecisionEngine`, and `EmbeddingProvider` consume authorized text/graph state downstream, never raw PCM.*

```mermaid
flowchart LR
    subgraph SPINE["crates/audio-spine (OS Realtime Threads)"]
        MIC["Physical Mic Capture<br/>(rsac, own clock)"]
        APP["App / System Loopback<br/>(rsac, own clock)"]
        AEC["Pre-Bus SpeexDSP AEC<br/>(Mic Bleed Cancellation)"]
        BUS{{"16 kHz PerSource ConsumerBus<br/>Arc&lt;[f32]&gt; + ADR-0020 Clocks &amp; Discontinuities"}}
        PLAY["cpal Lock-Free Playback<br/>(Zero Callback Heap Alloc)"]
        MIC --> AEC --> BUS
        APP --> BUS
        PLAY -.->|"Far-End Render Ref"| AEC
        APP -.->|"Loopback Ref"| AEC
    end

    subgraph ROUTING["Parallel Bus Consumers (crates/session-runtime)"]
        VAD["Optional Per-Source VAD Stamp<br/>(Energy Gate OR local-compute tract Silero)"]
        SHAPE["Speech Input Shaper (SttAudioTopology)<br/>MonoLane (per-source default) |<br/>MappedChannels (Deepgram/AWS + channel_map) |<br/>MixedMono (opt-in cost saver)"]
        DIAR_TAP["Optional Pre-Mix Diarization Tap<br/>(Always PerSource — Zero +33% Overlap Skew)"]
    end

    subgraph EXEC["Provider Execution (Sealed AuthorizedDispatch + VramBudget)"]
        STT["dyn SttSession<br/>local-compute (Whisper/Parakeet/Sherpa)<br/>OR providers-net (Deepgram/Soniox/AAI/OAI/AWS)<br/>+ Sent-Audio Clock Mapper"]
        DIAR["Optional Diarization<br/>SourceOnly (Pure-Rust Topology) OR<br/>local-compute (Sortformer / Pyannote+TitaNet)"]
        S2S["Sibling dyn RealtimeAgentSession<br/>(Gemini Live / OpenAI Realtime — ADR-0006)"]
        INT["Downstream Intelligence (Text &amp; Graph Only)<br/>dyn LlmProvider · dyn DecisionEngine (Shadow)<br/>dyn EmbeddingProvider (local-compute OR providers-net)"]
        TTS["dyn TtsSession<br/>(local-compute Kokoro/Piper OR providers-net Aura)"]
    end

    subgraph DOMAIN["crates/session-domain &amp; session-store"]
        JOIN["SpeakerTimelineJoiner + HybridReconciler<br/>(Pure-Rust kodama AHC / NME-SC + Precedence Rules;<br/>Join Key: source_id + clock_gen + sample/ns range)"]
        STATE["TranscriptLedger + SpeakerTimeline<br/>+ TemporalGraph + Living Notes"]
        STORE["CanonicalLog + Manifests + Vector Index<br/>+ ADR-0034 DataMovementReceipts"]
        REFINE["PostSessionRefine (P5, Opt-In)<br/>Offline Clustering + Gated Overlap Separation<br/>(GeneratedSourceSeparation, source_native=false)"]
    end

    BUS ==> VAD
    VAD ==> SHAPE ==>|"PcmAudioFrame (Arc&lt;[f32]&gt;)"| STT
    VAD -.->|"When Diarization != Off/ProviderOnly"| DIAR_TAP -.-> DIAR
    STT -->|"SpanObservation (capture time + word spans)"| JOIN
    STT -.->|"Provider Speaker / Channel Labels"| JOIN
    DIAR -.->|"DiarizationSpanRevision (Provisional -> Stable)"| JOIN
    JOIN --> STATE
    STATE -->|"Coalesced ProjectionScheduler"| INT
    INT -->|"Validated Patches + DecisionRecords + Vectors"| STATE
    STATE --> STORE
    STT & INT & TTS & S2S -.->|"Content-Free Receipts"| STORE
    INT -.->|"SpeakAloud"| TTS ==> PLAY
    BUS -.->|"Sibling S2S Mode"| S2S -.-> PLAY
    STORE -.->|"Retained OriginalSessionAudio"| REFINE -.->|"Relabel Batch Proposals"| JOIN
```

### Core Architectural Invariants
1. **One shared Tokio runtime** (`tauri::async_runtime::handle()`) for all `providers-net` WS/HTTP/SSE/downloads — **zero** per-client Tokio builders, **zero** `reqwest::blocking`.
2. **OS threads ONLY where required by realtime/OS `!Send` boundaries** (`rsac`, DSP pipeline/mixer, `cpal` playback, disk fsync writer, local ML compute), every thread owned by an RAII join handle — **zero detached threads** and **zero heap allocation in `cpal` audio callbacks**.
3. **Six cohesive sub-services replacing 73-field `AppState`:** `AudioRuntime`, `SessionRuntime`, `ProviderHub`, `LocalComputeService`, `PersistenceService`, `ReadinessService` — eliminating `ShutdownHandles` drift and process-global mutable statics.
4. **Hard trust-zone & modality walls:** `local-compute` is zero-egress (CI `cargo tree`), `providers-net` holds all socket-capable adapters (cloud + loopback HTTP), `audio-spine` has zero provider dependencies, and `LocalComputeService::open_*` enforces `VramBudget` admission for every local load by construction.
5. **Thin React UI:** Setup modes, route classification, agent-queue admission, and projection folding live in Rust; `src/types/index.ts` shrinks via `ipc-contract` codegen.

---

## 5. Phased Incremental Refactor Plan (Zero Big-Bang Rewrite)

- **Phase 0 — Immediate Supply-Chain & Hygiene Wins (1–2 PRs):** Drop `surrealdb-embedded`; switch `tokio-tungstenite` to `rustls-tls-native-roots`; retire `llm-mistralrs` from `default`; collapse 5 WAV codecs onto `audio/wav_io.rs`; replace `serde_yaml` with `serde-saphyr`; align `toml 1` & `sysinfo 0.38`; fix `cpal` callback heap alloc (`playback/mod.rs:1116-1128`); make blocking sync commands `async` + `spawn_blocking`.
- **Phase 1 — Runtime & Transport Unification (2–3 PRs):** Inject shared Tokio `Handle` into all 7 WS/streaming clients (deleting 9 ad-hoc runtimes, fixing `#516`, enabling `#239`); migrate 4 `reqwest::blocking` sites to async & drop `reqwest/blocking`; replace root `rayon` I/O pools with bounded Tokio semaphores; join all detached worker threads (`#307`, `#310`).
- **Phase 2 — Monolith Deconstruction Inside `src-tauri/src/` (3–4 PRs):** Split `commands.rs` (39k LOC) into domain submodules + sibling `*_tests.rs`; split `speech/mod.rs` (22k LOC) behind a `SpeechEventSink` trait; decompose 73-field `AppState` into 6 typed sub-services; move 6 readiness globals into `ReadinessService` (`#274`).
- **Phase 3 — Workspace Crate Extraction & Feature Pruning (3–4 PRs):** Extract `crates/provider-contract`, `crates/session-domain`, `crates/session-store`, `crates/audio-spine`, `crates/local-compute` (absorbing local STT/LLM/TTS/diarization/VAD/embeddings and migrating `crates/decision-engine` last after matching CI zero-egress + compile benchmarks), and `crates/providers-net` (cloud + loopback HTTP, feature-gating `provider-aws` / `provider-vertex`); unify ONNX Runtime via single `ort` `load-dynamic` pinned once in `[workspace.dependencies]`.
- **Phase 4 — Frontend Boundary Thinning (2–3 PRs):** Move `providerSetupModes.ts`, `durableRoute.ts`, and `agentQueue.ts` rules into Rust (`#275`, `#276`, `#474`); split `src/store/index.ts` into slices; expand `ipc-contract` TS generation to eliminate `src/types/index.ts` drift.

---

## 6. Filed GitHub Issues

- **Parent Epic:** `#692` — *EPIC: Whole-app modularization, runtime unification, and Rust-native dependency simplification* (coordinates with `#272`, `#313`, `#443`, `#516`)
- `#695` (`P1`, `task`) — Retire un-wired `mistralrs` from default `local-ml` build and consolidate local LLM on `llama-cpp-2`
- `#712` (`P1`, `task`) — Unify ONNX Runtime via single shared `ort` (`load-dynamic`)
- `#716` (`P1`, `task`) — Remove dead `surrealdb-embedded` adapter and switch `tokio-tungstenite` from `native-tls` to `rustls`
- `#717` (`P1`, `task`) — Eliminate 9 ad-hoc Tokio runtimes, `reqwest::blocking`, and root `rayon` I/O pools
- `#718` (`P1`, `task`) — Split `commands.rs` (39k LOC) and `speech/mod.rs` (22k LOC) into domain submodules with non-blocking IPC handlers
- `#719` (`P2`, `bug`) — Remove heap allocations in realtime `cpal` playback callback and fix asymmetric `i16->f32` & non-finite bus scrubbing
- `#720` (`P2`, `task`) — Decompose 73-field `AppState` into typed sub-services and retire duplicated `ShutdownHandles`
- `#721` (`P2`, `task`) — Rust-native dependency cleanup: migrate `serde_yaml`, consolidate 5 WAV codecs, dedup `toml`/`sysinfo`, feature-gate AWS/Vertex SDKs
- `#722` (`P2`, `task`) — Extract pure-Rust domain crates (`session-domain`, `session-store`, `audio-spine`) and thin frontend setup/route/queue/store boundary
