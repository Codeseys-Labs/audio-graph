# Technical Specification: Local Hardware-Accelerated Inference Runtime

**Date:** 2026-12-05
**Status:** Proposed technical specification (extends ADR-0007, ADR-0012, `docs/MODEL_MANAGEMENT_DESIGN.md`, `docs/designs/d3-native-runtime-2026-10-18.md`, `docs/designs/clef-flash-native-2026-10-18.md`, `docs/agentic-runs/2026-08-23-offline-stt-research/gpu-backend-landscape.md`)
**Companion Specs:**
- [`unified-provider-contract-2026-12-05.md`](unified-provider-contract-2026-12-05.md)
- [`diarization-speaker-separation-pipeline-2026-12-05.md`](diarization-speaker-separation-pipeline-2026-12-05.md)
- [`architecture-critique-and-rust-native-roadmap-2026-12-05.md`](architecture-critique-and-rust-native-roadmap-2026-12-05.md)

---

## 1. Current State & Code-Level Findings

AudioGraph currently carries **five fragmented local ML runtimes** across `src-tauri/Cargo.toml` and `src-tauri/crates/decision-engine/Cargo.toml`, with **zero unified hardware probe, zero VRAM scheduler, and CPU-only defaults on Windows/Linux**:

1. **Runtime fragmentation & dead weight:**
   - `whisper-rs 0.16.0` (whisper.cpp v1.8.3, static ggml — 1 backend baked per binary)
   - `llama-cpp-2 0.1.151` (separate vendored ggml copy; supports `dynamic-backends`, unused)
   - `mistralrs 0.8.1` + `candle-core 0.10.2` (**0 production callers** of `MistralRsEngine::new` — only `#[cfg(test)]` at `src/llm/mistralrs_engine.rs:733` — yet compiled in `default = ["local-ml"]`, CPU-only, pulling 8 ignored `zip 7.2` advisories tracked in `#443`)
   - `ort 2.0.0-rc.12` in two incompatible modes (`load-dynamic` in `decision-engine/laya` vs static inside `parakeet-rs`)
   - `sherpa-onnx 1.13.4` (pre-built static CPU-only C-API + its own static ORT copy, forcing `compile_error!` mutual exclusion with `diarization` at `src-tauri/src/lib.rs:29-33`)
2. **GPUs are dropped even when compiled in:**
   - `EngineCache::native` (`src/decision/route.rs:557`) hardcodes `ExecutionProvider::Cpu` (`crates/decision-engine/src/lib.rs:69`).
   - `LlmEngine` (`src/llm/engine.rs:478`) uses `LlamaModelParams::default()` (never configures `n_gpu_layers`, `main_gpu`, or `n_threads`).
   - `WhisperContext` (`src/speech/mod.rs:6796`) uses `WhisperContextParameters::default()` with hardcoded `n_threads = 4` (`src/asr/mod.rs:1225`).
   - `Sortformer` (`src/diarization/mod.rs:236`) passes `None` execution config; `SherpaStreamingWorker` (`src/asr/sherpa_streaming.rs:82-85`) hardcodes `provider = "cpu"`, `num_threads = 2`.
   - `crates/decision-engine/Cargo.toml:16` maps `vulkan = ["ort?/directml"]` (a misleading Windows-only DirectML mapping that does nothing for Candle `d3`/`clef` or Linux).
3. **CI, storage & lifecycle blindspots:**
   - Zero CI or release workflows compile or test `cuda`, `vulkan`, `metal` (`decision-engine`), `diarization`, or `decision-{laya,d3,clef}`.
   - No `unload_llm_model` / `unload_model` Tauri command exists (`docs/MODEL_MANAGEMENT_DESIGN.md:345` planned it, never wired).
   - Multi-GB models live under `dirs::data_dir()` (`%APPDATA%` **Roaming** on Windows, `src/storage_roots.rs:81-83,199`) instead of `%LOCALAPPDATA%`.
   - Only `LAYA_MULTILINGUAL` has SHA-256 verification (`src/models/mod.rs:170-187`); other models use ±1% size checks and floating HF `resolve/main/` URLs.

---

## 2. Honest Evaluation: Rust-Native vs. `wgpu` vs. ONNX (`ort`) vs. `ggml` vs. `Candle`

No single runtime covers every AudioGraph workload across Windows, macOS, and Linux GPUs/NPUs today. Making the app **as Rust-native as practical** means putting pure Rust everywhere it wins on safety/zero-deps/speed, while consolidating unavoidable native inference into **two clean C-ABI families + one narrow Rust-native specialist**:

| Workload | Pure-Rust / `wgpu` / `candle` / `tract` Reality | Minimal C-ABI (`ggml` / `ort`) Reality | Decision |
|---|---|---|---|
| **VAD & Acoustic DSP** | **Pure Rust wins.** Pure-Rust energy gate + **`tract-onnx`** running Silero VAD (~2 MB ONNX, < 0.5 ms/32 ms frame on 1 CPU core, zero C++ ABI, zero ORT conflict, zero GPU contention). | Pulling ORT/ggml for a 2 MB VAD model adds allocator/session overhead and GPU contention. | **Pure-Rust DSP + `tract-onnx` (CPU)** |
| **Local LLM** (Extraction, Chat, Synthesis) | `mistralrs` (Candle) has **no Vulkan/DirectML** (AMD/Intel Windows GPUs fall back to slow FP32 CPU), lacks public incremental prefill/KV-rollback (rejected in ADR-0012), has **0 production callers**, and pins `zip 7.2` CVEs (`#443`). `wgpu`/`burn` lacks quantized GEMM & FlashAttention maturity. | **`llama-cpp-2` (ggml)**: Vulkan + Metal + CUDA + CPU SIMD, `dynamic-backends` (`GGML_BACKEND_DL`), persistent warm actor (ADR-0012), incremental prefill + KV rollback, partial `n_gpu_layers` offload, full GGUF quant zoo. | **`llama-cpp-2` (ggml) ONLY.** Retire `mistralrs` from `default = ["local-ml"]`. |
| **Local STT** (Live Streaming + Batch) | `candle` lacks Vulkan/DirectML/NPU & streaming transducer/Conformer models; `burn-wgpu` has zero production ASR models and `wgpu` coop-matrix is limited to experimental 8×8 f32. | **ggml** (Vulkan/Metal/opt-in CUDA: `whisper-rs` batch + candidate `transcribe-cpp` streaming) + **shared dynamic `ort`** (DirectML/CoreML/WinML/CUDA: `parakeet-rs`, `sherpa-onnx` shared). | **ggml (Vulkan/Metal/CUDA) + shared `ort` (DirectML/CoreML/WinML)** behind `SttProvider` |
| **Diarization & Speaker Embeddings** | Clustering & stabilization (`kodama` AHC, NME-SC spectral, `stabilize.rs` Hungarian) are **100% pure Rust**. No pure-Rust Sortformer or pyannote/TitaNet weights runtime yet. | **Shared dynamic `ort`** hosts Sortformer + pyannote-3.0 + TitaNet/CAM++ over one `onnxruntime` dylib (eliminating `lib.rs:29-33` static ORT collision). | **Pure-Rust clustering + shared dynamic `ort`** |
| **Semantic Text Embeddings** | `candle` works on CUDA/Metal/CPU but lacks Vulkan/DirectML. | **Shared dynamic `ort`** (BGE/Nomic/E5 ONNX on DirectML/CoreML/WinML/CUDA/CPU) and **`llama-cpp-2`** embedding mode (GGUF on Vulkan/Metal/CUDA/CPU). | **Shared dynamic `ort` + ggml embedding mode** (optional `candle`) |
| **System-One Decision** (`Laya`, `D3`, `Clef-flash`) | **`candle` genuinely wins for `D3` & `Clef-flash`** (already verified to 1e-6 FP32 / 6–15 ms on RTX 5090 in `crates/decision-engine/src/qwen35/`): zero-conversion HF safetensors, exact bidirectional attention + custom NVRTC Gated DeltaNet kernels + host-side embedding/lm_head offload. Needs Metal MSL kernel (`#322`), CPU tuning (`#440`), quantization (`#442`), and Vulkan decision (`#441`). | **`ort` (`load-dynamic`)** runs `Laya` (ModernBERT/mmBERT ONNX) on CPU/CUDA/CoreML/DirectML (`#323`). | **Shared `ort` (`Laya`) + narrow `candle` specialist (`D3`/`Clef`)** |
| **Local TTS** (Kokoro-82M, Piper) | Phonemization + model ecosystem is ONNX-centered. | **Shared dynamic `ort`** runs Kokoro/Piper at 10–30× RT on CPU/DirectML/CoreML with zero new runtime. | **Shared dynamic `ort`** behind `TtsProvider` |

**Explicitly rejected:** `wgpu`/WebGPU compute for ASR/LLM inference (immature quantized GEMM/cooperative-matrix, zero ASR ecosystem, experimental ORT WebGPU EP excluded from WinML 1.8), `rocm`/`hipblas` (Linux-only in `whisper-rs`, Windows HIP SDK drops RDNA2; Vulkan strictly dominates on AMD at 0 MB redistributable), `cuda-oxide` (abandoned 2021), `sherpa-rs` (archived), `mlx-rs` (stale).

### Target Runtime Consolidation: 5 Runtimes → 2 Core Families + 1 Narrow Specialist Inside One Zero-Egress Crate (`crates/local-compute`)
All in-process local inference (`stt`, `llm`, `tts`, `diar`, `decision/{laya,d3,clef}`, `embed/{onnx,gguf,candle}`, `vad` via `tract-onnx` Silero, private biometric `voiceprint`) rolls up into **`crates/local-compute`** (`default = []`) with `pub(crate)` engine constructors so **`LocalComputeService::open_*` is the sole public loader** — guaranteeing every local model passes `VramBudget` admission by construction. Hosted & loopback HTTP decision/embedding adapters (`Jev`, `Cloudflare`, `Ollama`/`vLLM`) live in `crates/providers-net` so `local-compute` stays 100% zero-egress (CI `cargo tree --all-features --target all --edges normal` + build-edge audit).

1. **Core Family 1 — `ggml` (`GGML_BACKEND_DL` dynamic backends):** `llama-cpp-2` (LLM + GGUF text embeddings) and `whisper-rs` (or unified `system-ggml` / `transcribe-cpp`).
2. **Core Family 2 — Single Shared `ort` (`load-dynamic`):** Pinned once in `[workspace.dependencies]` (`ort = "=2.0.0-rc.12"`, `default-features = false`, `tokenizers` `default-features = false, features = ["fancy-regex"]` to prevent Resolver-3 feature unification from pulling `ureq`/`hf-hub`); one process-wide `onnxruntime` dylib shared by `decision-laya`, `parakeet-rs`, `sherpa-onnx` (`shared`), local TTS, and ONNX embeddings — **deleting `lib.rs:29-33` `compile_error!`**. (Land `#712` before migrating `decision-engine` so `--all-features` stays additive.)
3. **Narrow Rust-Native Specialist:** Minimal `candle-core`/`candle-nn` strictly for `decision-d3`/`decision-clef` (migrated from `crates/decision-engine` **last** after matching CI zero-egress coverage and measuring warm `cargo check` times; note `candle-core` itself pulls `zip 7.2`, so retiring `mistralrs` clears `zip` advisories from `default` builds while `decision-d3`/`decision-clef` builds still await `candle` bumping `zip >= 9` per `#443`) + pure-Rust `tract-onnx` CPU for Silero VAD. Model downloads remain in the app shell outside `local-compute`.

---

## 3. Cross-Platform Acceleration Matrix

| OS / Arch | ggml Default | ggml Opt-In Pack | ORT Default | ORT Opt-In / Next-Gen | Candle (`d3`/`clef`) | CPU Fallback |
|---|---|---|---|---|---|---|
| **Windows x64** | **Vulkan** (`ggml-vulkan.dll`, 0 MB vendor redist via driver `vulkan-1.dll`; NVIDIA + AMD RDNA2/3/4 + Intel Arc/iGPU) | **CUDA 13** (`ggml-cuda.dll` + cuBLAS/cudart ~550 MB downloaded via Model Manager, gated on NVML driver ≥ 580) | **DirectML** (shared `onnxruntime.dll` + `DirectML.dll` ~12.5–18.5 MB, DX12 floor, fixed shapes, `mem_pattern=false`, `parallel=false`) | **Windows ML EP Catalog** (Win11 24H2+: `WinMLEpCatalog*` C API → `ort::register_ep_library` for TensorRT-RTX / OpenVINO / MIGraphX / VitisAI — 0 vendor bytes in installer) + opt-in CUDA pack | **CUDA** → **CPU** (`#441` tracks Vulkan decision) | `GGML_CPU_ALL_VARIANTS` (SSE4.2/AVX2) + ORT MLAS |
| **Windows ARM64** | **Vulkan** (Adreno ICD) → CPU | None | **DirectML** (Adreno) | **Windows ML QNN EP** (Snapdragon NPU) | CPU | NEON / dotprod |
| **macOS ARM64** | **Metal** (OS-provided, `GGML_METAL_EMBED_LIBRARY=ON`, 0 MB redist) | Optional CoreML Whisper encoder (`.mlmodelc`) | **CoreML EP** (Tauri-bundled signed `libonnxruntime.dylib` per `#324`) | — | **Metal** (needs MSL GDN kernel `#322`) | Accelerate / NEON |
| **macOS x64** | **Metal** → CPU | None | **CPU** (source-built signed dylib per `#324`) | — | CPU | AVX2 / Accelerate |
| **Linux x64** | **Vulkan** (Mesa RADV/ANV or NVIDIA ICD, 0 MB redist) | **CUDA** (dynamic pack, gated on `libnvidia-ml.so.1`) | **CPU** (~9.6 MiB) | **CUDA** / **OpenVINO** pack | **CUDA** → CPU | ggml CPU / ORT MLAS |

---

## 4. `LocalComputeRuntime` Architecture (`crates/local-compute`)

A zero-egress workspace crate shared by `audio-graph`, `decision-engine`, and future `embedding-engine`.

### 4.1 Zero-SDK `HardwareProbe`
Runs once off the UI thread at startup; caches results keyed by `(app_version, os_build, adapter_luids, driver_versions)`:
- **Windows:** `IDXGIFactory6` / `IDXGIAdapter4` via the **`windows 0.62.2` crate already in `Cargo.toml`** (adding `Win32_Graphics_Dxgi` only); `libloading` `vulkan-1.dll` enumerate-only check; `nvml-wrapper` (`dlopen` `nvml.dll`) to gate CUDA 13 driver ≥ 580; optional `WinMLEpCatalogEnumProviders` on Win11 24H2+ (build ≥ 26100).
- **macOS:** `MTLCreateSystemDefaultDevice` (`recommendedMaxWorkingSetSize`, `hasUnifiedMemory`), `sysctlbyname("hw.perflevel0.physicalcpu")` (P-core vs E-core count), Apple Silicon ANE check.
- **Linux:** `/sys/class/drm/card*/device/{vendor,device,mem_info_vram_total}`, `libloading` `libvulkan.so.1`, `libnvidia-ml.so.1`.
- **CPU / RAM:** `sysinfo` (aligned with `rsac` version) + Rust `is_x86_feature_detected!` / `is_aarch64_feature_detected!`.

### 4.2 Orthogonal Cargo Features & `ComputeBackend` / `ExecutionProfile`
Fix the `vulkan -> directml` misnomer by splitting Cargo features cleanly (keeping temporary compat aliases for `cuda`/`vulkan`/`metal`):
- `gpu-vulkan` (ggml Vulkan only)
- `gpu-directml` (Windows ORT DirectML only)
- `gpu-coreml` (macOS ORT CoreML only)
- `gpu-metal` (macOS Metal for ggml + Candle)
- `gpu-cuda` (opt-in CUDA for ggml + ORT + Candle)
- `gpu-winml` (Win11 24H2+ dynamic WinML EP catalog)
- `ggml-dynamic` (`llama-cpp-2/dynamic-backends` + dynamic Whisper ggml)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ComputeBackend {
    #[default]
    Auto,
    Cpu,
    Metal,
    Vulkan,
    Cuda,
    DirectMl,
    CoreMl,
    WindowsMl,
}

pub struct LocalComputeSettings {
    pub backend: ComputeBackend,
    pub preferred_adapter_id: Option<String>,
    pub performance_tier: PerformanceTier, // LowPower | Balanced | MaxPerformance
    pub max_vram_fraction: f32,            // Default 0.75 (0.60 on unified memory / Apple Silicon)
    pub max_cpu_threads: Option<usize>,    // Default: clamp(physical_cores - 2, 1..=8)
    pub allow_cuda_pack: bool,
    pub per_workload_override: BTreeMap<WorkloadKind, ComputeBackend>,
}

pub struct ExecutionProfile {
    pub workload: WorkloadKind,            // Vad | SttLive | SttBatch | DiarizationLive | DiarizationRefine | Llm | Decision | Embeddings | Tts
    pub resolved_backend: ComputeBackend,  // Never `Auto`
    pub adapter_id: Option<String>,
    pub precision: ComputePrecision,
    pub n_gpu_layers: GpuLayerBudget,      // All | Partial(u32) | None
    pub cpu_threads: usize,
    pub fixed_shape_padding: bool,         // True for DirectML/TensorRT
    pub fallback_reason: Option<String>,   // Surfaced honestly in Settings UI
}
```

### 4.3 Central `VramBudget` & `LocalResourceScheduler`
Prevents OOMs and CPU core oversubscription when VAD + STT + Diarization + LLM + Decision + Embeddings run concurrently:

| Priority | Workload | Typical Footprint | Hardware Affinity & Spill / Eviction Policy |
|---|---|---|---|
| **P0 (Pinned)** | **VAD (`tract` Silero)** | ~10 MB RAM, 0 VRAM | 1 CPU thread; never touches GPU; never evicted. |
| **P1 (Realtime)** | **Live STT** | 0.5–1.5 GiB | Primary GPU reserved first; on driver TDR/device-lost, demotes to CPU without dropping audio. |
| **P2 (Realtime)** | **Live Diarization** | 0.2–0.5 GiB | GPU if ≥ 1 GiB headroom remains, else 2 CPU threads; spills before touching Live STT. |
| **P3 (Interactive)** | **System-One Decision** | 0.5–14.2 GiB | GPU if fits in free budget; host-offload embed/`lm_head`; spills to CPU or demotes `d3-nano`→`d3-edge`; 5 min LRU idle TTL. |
| **P4 (Elastic)** | **Local LLM & Embeddings** | 0.35–6.0 GiB | Computes exact `n_gpu_layers` from remaining `VramBudget`; evicts idle chat model for higher priority; supports `unload_local_model`. |
| **P5 (Deferred)** | **Batch Refine / Unbounded Diarization / TTS** | 0.2–3.0 GiB | Runs post-stop or opportunistically; may evict idle P3/P4 leases. |

- **Live OS free-VRAM safety margin:** Before GPU admission, query live free VRAM (`IDXGIAdapter3::QueryVideoMemoryInfo` / Vulkan `VK_EXT_memory_budget` / macOS `min(host_statistics64(HOST_VM_INFO64) free+reclaimable unified memory, Metal recommendedMaxWorkingSetSize - currentAllocatedSize)`) and cap admission at `min(budget_remaining, os_free - 512 MiB)` so external apps (video calls, browser) never trigger GPU TDR or unified-memory pressure.
- **CPU Thread Partitioning:** Reserve 2 physical cores for OS + UI + `rsac` audio capture + `rubato` + P0 VAD; partition remaining `N - 2` cores explicitly across `LlamaContextParams::with_n_threads`, `WhisperFullParams::set_n_threads`, `ORT intra_op_num_threads`, and scoped `rayon::ThreadPool`s (never global Rayon).
- **Closed diagnostics:** GPU/RAM exhaustion returns a closed `LocalVramExhausted` / `LocalResourceBusy` diagnostic rather than cloud `capacity_exhausted` (`#597`).

### 4.4 Dynamic Backends, Packaging & Model Lifecycle
1. **`GGML_BACKEND_DL` + `GGML_CPU_ALL_VARIANTS`:** Enable `llama-cpp-2/dynamic-backends` and resolve `whisper-rs-sys`'s single-backend static link (upstream/patch `GGML_BACKEND_DL` + `system-ggml`, or `transcribe-cpp` for streaming + Vulkan Whisper fallback). Default installer ships `ggml-cpu-*` + `ggml-vulkan` (~2–4 MB, 0 MB vendor SDK); CUDA 13 runtime pack downloads on demand to `models_root/runtimes/ggml-cuda/<ver>/` only when NVML driver ≥ 580.
2. **Single Shared Dynamic ORT + Windows ML:** Centralize one `ort::init_from(abs_path)` inside `LocalComputeRuntime` (`#324`), switch `parakeet-rs` to `load-dynamic`, and run `sherpa-onnx` in `shared` mode against the same dylib. Phase-2 Win11 24H2+ lane adds ~300-line C-API bindings to `WinMLEpCatalog.h` → `ort::Environment::register_ep_library` → `with_auto_device()`.
3. **Storage, Integrity & Unload Lifecycle:**
   - Move Windows `models_root()` from `%APPDATA%` (Roaming) to `dirs::data_local_dir()` (`%LOCALAPPDATA%`) with read-through fallback warning for existing installs.
   - Pin all HF `resolve/main/` URLs in `src/models/mod.rs` to commit SHAs, require SHA-256 verification on every bare model, archive, component bundle, and downloaded runtime pack, add HTTP `Range` resume + free-disk preflight.
   - Wire `unload_llm_model` / `unload_local_model(slot)` and `get_local_compute_status` ("doctor") Tauri commands.

### 4.5 Two-Tier CI & Verification Matrix
- **Tier 1 (PR/Push CPU Runners):** Zero-egress `cargo tree` gate on `local-compute` + `decision-engine`; unit tests with synthetic 4/8/16/32 GB GPU & 16 GB Apple Silicon unified-memory fixtures; `cargo check --locked` compile gates for `cloud,diarization` (`#434`), `cloud,decision-laya,decision-d3,decision-clef`, `local-ml,gpu-vulkan` (Win+Linux), `cloud,decision-laya,gpu-directml` (Win), `local-ml,decision-d3,gpu-metal` (macOS, `#322`), and simultaneous `diarization,diarization-clustering,decision-laya`.
- **Tier 2 (Nightly / Self-Hosted Hardware Smoke):** `blacksmith-6vcpu-macos-15` real Metal smoke (Whisper, LFM2, `d3-edge` parity); Windows GPU co-scheduling stress test (Live STT + Sortformer + LFM2 + `d3-edge` under capped `VramBudget` + clean `unload_model` VRAM reclamation) + clean-machine startup test without CUDA/Vulkan SDKs.

---

## 5. Filed GitHub Issues

- **Parent Epic:** `#691` — *EPIC: Local hardware-accelerated inference runtime (HardwareProbe, VramBudget, dynamic ggml/ORT, cross-platform GPU)* (coordinates with `#313`, `#133`, `#120`)
- `#695` (`P1`, `task`) — Retire un-wired `mistralrs` from default `local-ml` build and consolidate local LLM on `llama-cpp-2`
- `#704` (`P1`, `enhancement`) — Wire pure-Rust `tract-onnx` Silero VAD cascade (CPU-pinned)
- `#709` (`P1`, `task`) — Unify `ComputeBackend`/`ExecutionProfile` and split overloaded `vulkan->directml` Cargo features across `decision-engine` and `audio-graph`
- `#710` (`P1`, `enhancement`) — Implement zero-SDK `HardwareProbe` and `get_local_compute_status` ("doctor") command
- `#711` (`P1`, `enhancement`) — Implement central `VramBudget` and `LocalResourceScheduler` (admission, `n_gpu_layers`, CPU spill/eviction, thread partitioning)
- `#712` (`P1`, `task`) — Unify ONNX Runtime via single shared `ort` (`load-dynamic`) and dissolve `diarization` XOR `diarization-clustering` conflict
- `#713` (`P2`, `enhancement`) — Enable `GGML_BACKEND_DL` dynamic backends (Vulkan default + opt-in CUDA 13 runtime pack) across `llama-cpp-2` and Whisper
- `#714` (`P2`, `enhancement`) — Add `unload_local_model` commands, move Windows models root to `%LOCALAPPDATA%`, and enforce universal SHA-256 + commit-SHA pinning
- `#715` (`P2`, `task`) — CI: add cross-platform GPU feature compile gates, nightly Apple Silicon Metal smoke, and Windows ML EP Catalog spike
