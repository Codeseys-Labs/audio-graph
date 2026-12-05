# Technical Specification: Diarization-Assisted Pipeline Configuration for Speaker Separation

**Date:** 2026-12-05
**Status:** Proposed technical specification (extends ADR-0017, ADR-0020, ADR-0050, ADR-0057; builds on `docs/designs/lazy-speaker-identification.md`, `docs/research/diarization-clustering-bench-2026-11-22.md`, `docs/research/speaker-channel-routing-2026-06-26.md`, `docs/research/source-separation-bakeoff-2026-06-26.md`, `docs/research/spike-0bdc-vad-aec-bakeoff.md`)
**Companion Specs:**
- [`unified-provider-contract-2026-12-05.md`](unified-provider-contract-2026-12-05.md)
- [`local-hardware-accelerated-inference-2026-12-05.md`](local-hardware-accelerated-inference-2026-12-05.md)
- [`architecture-critique-and-rust-native-roadmap-2026-12-05.md`](architecture-critique-and-rust-native-roadmap-2026-12-05.md)

---

## 1. Diagnosis: Why Current Pipeline Configuration Degrades Speaker Separation

Code audit of `src-tauri/src/{audio,speech,diarization,identity}/` (`ee086fb3`) shows six structural bottlenecks where pipeline wiring actively undermines speaker separation before any ML model runs:

1. **Premature mono mixing destroys free OS-level acoustic separation:**
   - `src-tauri/src/speech/mod.rs` wraps `processed_rx` in `audio::mixer::spawn_mixer` for **Deepgram** (`:6297`), **Soniox** (`:6363`), and **OpenAI Realtime** (`:6398`). `audio/mixer.rs:29,143-153` collapses all sources into synthetic `source_id = "mixed"`, strips `timestamp: None` and `metadata: Default::default()`, and sums frames (`1/sqrt(N)`).
   - A headset microphone (`AudioChannelProvenanceKind::Physical`) and Zoom/Teams loopback (`AppProcessDerived`/`Mixed`) — already 100% separated by the OS — are permanently fused prior to ASR and diarization, defeating `identity/channel.rs:47-112`'s zero-ML `self` prior.
   - Conversely, AssemblyAI (`:6329`), AWS Transcribe (`:6427`), and Sherpa-ONNX (`:6452`) skip `spawn_mixer` and read `PerSource` chunks directly onto one socket/recognizer, risking sequential cross-source interleaving whenever 2+ sources are active.
   - `audio/pipeline.rs:271,598-617` unconditionally downmixes multi-channel captures to mono, and every provider currently declares `supports_multichannel: false` (`crates/provider-registry/src/lib.rs:646-757`).
2. **No VAD gating + 33% clustering clock-skew bug:**
   - `AudioAccumulator` (`speech/mod.rs:1863-1867, 5932-6089`) blindly chops 2.0 s windows (`32_000` frames) with 0.5 s overlap (`8_000` frames) regardless of pauses or speaker changes.
   - `run_asr_worker` (`speech/mod.rs:6880-6886`) feeds `&segment.audio` — **including the 0.5 s overlap tail** — into `clustering.push(...)`. Because `LiveDiarizationWorker` timestamps spans from `total_fed` (`diarization/worker.rs:186-188, 468-469`), feeding 2.0 s every 1.5 s inflates `total_fed` by **+33%**, steadily drifting clustering timestamps away from transcript time.
   - `LiveDiarizationWorker` runs pyannote + TitaNet on every 3 s hop even across silence, wasting CPU and perturbing centroids.
3. **No production AEC for open-speaker echo bleed:** `aec_vad/mod.rs` is a test harness (`FakeAecAdapter`) only; loudspeaker bleed of remote speakers into the mic creates ghost clusters and trips `identity/channel.rs` `< 60%` co-activity bleed vetoes.
4. **Release blindspot, ORT linker collision, and severe clustering miscalibration:**
   - Default/release builds compile **neither** `diarization` (`parakeet-rs` Sortformer) **nor** `diarization-clustering` (`sherpa-onnx`), falling back to `DiarizationBackend::Simple` (3 scalar RMS/ZCR/MAD stats → phantom speakers; `#235`).
   - `src-tauri/src/lib.rs:29-33` enforces a `compile_error!` mutual exclusion between `diarization` and `diarization-clustering` because both statically link incompatible `libonnxruntime` builds.
   - `diarization/clustering.rs:27-32` uses `threshold = 0.5` with `sherpa-onnx` 1.13.4's hardcoded complete-linkage (`HCLUST_METHOD_COMPLETE`) on 192-D `nemo_en_titanet_small.onnx` embeddings — yielding **55.03% confusion (+20.78 Δk)** on synthetic benchmarks and **34.38%** even tuned on AMI, versus **5.75%** for NME-SC spectral and **7.38%** for average-linkage AHC (`docs/research/diarization-clustering-bench-2026-11-22.md:30,74`; `#344`).
5. **Local clustering is unwired on all cloud/Sherpa ASR paths and drops provenance:**
   - `SourceClustering::new` exists **only** at `speech/mod.rs:6835` (LocalWhisper) and `:7104` (diarization-only), leaving `DiarizationMode::Local` and `Hybrid` non-functional on Deepgram, AssemblyAI, Soniox, OpenAI Realtime, AWS, Cloud API, and Sherpa.
   - `run_clustering_emit_loop` (`speech/mod.rs:2412-2443`) emits empty `basis_asr_span_ids` (`#415`); `DiarizationMode::Off` still runs `DiarizationWorker` (`#315`); `worker.rs:77-123` embeds overlapped multi-speaker frames (`#453`).
6. **Winner-take-all overlap collapse & missing settings surface:** Both `dominant_speaker()` (`diarization/mod.rs:511`) and `overlap_speaker_for_segment()` (`:861-893`) return `Option<u32>`, discarding simultaneous speakers. Settings UI (`SttPanel.tsx`) exposes only `mode`/`speaker_count`/`max_speakers` with no routing policy, engine selector, VAD/AEC toggles, live retune, or honest clustering readiness (`#240`).

---

## 2. Target Architecture: Four-Stage Speaker Separation Pipeline

### Key Structural Shift: First-Class `PerSource` Diarization Bus Consumer
Register local diarization as a first-class **`ProcessedAudioConsumerStage::Diarization`** subscriber on `ProcessedAudioConsumerRegistry` (`src-tauri/src/audio/consumer.rs`) with `mixing_mode: PerSource` and bounded drop telemetry:
- Runs orthogonally beside **every** ASR provider (local or cloud) with zero provider-specific spawning in `speech/mod.rs`.
- Receives clean, non-overlapping 16 kHz per-source chunks directly from the bus — eliminating the +33% `OVERLAP_FRAMES` double-feed clock skew completely.

### Stage 1: Topology-First Separation (Zero-ML, Pure Rust)

**Core rule (multiplexed audio vs. metadata join):** Only preserve or channel-multiplex audio before STT when separation already comes from **OS capture topology** (`Physical` mic vs `AppProcessDerived` Zoom loopback). Inside a single mixed mono lane with multiple remote speakers, **never** slice or neurally separate waveforms before live STT — use parallel `PerSource` diarization + event-sourced metadata stitching (`SpeakerTimelineJoiner`) keyed by `(source_id, clock_generation, sample/ns_range)` with a per-STT-adapter **sent-audio clock** mapping provider stream time back to capture time across reconnects, gaps, and VAD-skipped stretches.

Exploit OS-separated capture sources *before* invoking ML models:

| `AudioRoutingPolicy` | Selection Condition | Data Flow & Provenance | Separation Benefit | Guardrails |
|---|---|---|---|---|
| **`PerSourceIndependent`** *(default for local STT AND 2-lane mono cloud STT)* | Local Whisper/Sherpa/Moonshine, or 2 OS-separated lanes on mono-only cloud STT | Each source remains an isolated 16 kHz mono lane (`SttAudioTopology::MonoLane`). Local STT shares one model context; mono cloud STT opens one session per lane (avoiding double-talk that mixing creates). `Physical` mic lane carries the `self` prior; loopback lane runs remote diarization. | **Zero-ML 100% separation** between local user and remote participants; eliminates artificial cross-source double-talk; cuts remote diarizer speaker count by 1. | Preserve ADR-0020 source clocks; guard multi-person room mics via 80% dominance gate (`channel.rs:13`); note 2× cloud streaming cost vs opt-in `MixedMono`. |
| **`SourceMappedMultichannel`** *(only legitimate pre-STT channel mux)* | Proven multichannel cloud STT: Deepgram (`multichannel=true&channels=N`, ≤20 ch), AWS Transcribe (2 ch), Speechmatics | Pack verified distinct `PerSource` lanes (`SttAudioTopology::MappedChannels`) into sample-aligned interleaved PCM over **one** socket (handling device-clock drift explicitly); persist deterministic `channel_map` in session manifest. Remote speakers inside a Zoom channel still join via provider labels or parallel `PerSource` diarization. | Single-socket cost/simplicity **with** true acoustic separation during simultaneous mic+remote overlap. | Never synthesize channels from mono diarization (`speaker-channel-routing-2026-06-26.md`); never treat raw stereo L/R as speakers; flip `supports_multichannel = true` only with adapter + replay proof. |
| **`MixedMonoWithParallelPerSourceDiar`** *(explicit cost-saving fallback for mono-only single-socket cloud STT)* | User opts into single-socket billing on Soniox, OpenAI Realtime, or AssemblyAI | ASR consumes `spawn_mixer` mono stream (`SttAudioTopology::MixedMono`, with `mixer.rs` fixed to preserve monotonic capture timestamps and discontinuities); **in parallel**, `ProcessedAudioConsumerStage::Diarization` reads pre-mix `PerSource` lanes. | Cuts cloud STT streams to 1× while `PerSource` diarization + `identity/channel.rs` still project per-source provenance onto mono spans (emitting multi-speaker/uncertain on overlap). | Guard mono-only non-mixed providers against raw cross-source chunk interleaving. |
| **Pre-Bus AEC (`AecMode::Off \| SpeexDsp`)** | Open speakers / laptop mic with audible loopback | Tap active remote loopback + `playback::AudioPlayer` render audio as time-aligned far-end reference into `aec-rs` (SpeexDSP, MIT) on `Physical` mic frames **before** bus fan-out. | Removes remote speaker echo bleed from the mic lane, preventing ghost clusters and bleed vetoes. | Measure `stream_delay_ms`; never stack two cancellers; default `Off` on headsets. |

### Stage 2: Orthogonal `DiarizationPolicy` Strategy Modes

Replace the ambiguous 4-variant `DiarizationMode` with explicit composable modes:

| Mode | Engine(s) | Speaker Cap | Latency | Best Use Case | Authority / Reconciliation |
|---|---|---|---|---|---|
| **`Off`** | None (hard-gates `DiarizationWorker` & clustering, fixing `#315`) | 0 | 0 ms | Minimal CPU / attribution-free capture | Emits `speaker_id: None`, zero `DiarizationSpanRevision`s. |
| **`SourceOnly`** *(Zero-ML Pure Rust)* | Source-lane router + `AudioChannelProvenanceKind` + pure-Rust VAD | 1 per capture source | < 32 ms | 1:1 headset mic + remote app calls; cloud-only builds | Emits `provider: "source_topology"`, `timeline_id: source_id`; zero ML deps. |
| **`ProviderNative`** | Deepgram / AWS / AssemblyAI / Soniox / Speechmatics labels | Provider-controlled (`Auto`/`Unbounded`/`Fixed(N)`) | Provider streaming | Cloud sessions minimizing local CPU | Normalizes into `DiarizationSpanRevision` (`provider_speaker_id` as provenance only); enforces `RelabelScope::Segments` (ADR-0050). |
| **`LocalStreaming`** | Sortformer v2/v2.1 (shared dynamic `ort`, ≤4 spk) or spike-gated Nemotron-3 (`#455`, ≤8 spk) | 4 / 8 | ~0.32–1.04 s | Low-latency offline small-group meetings | Continuous `PerSource` bus tap; preserves multi-speaker simultaneous frame posteriors. |
| **`LocalUnbounded`** | Pyannote segmentation-3.0 + TitaNet-small/CAM++ embeddings + **pure-Rust average-linkage AHC (`kodama`) / NME-SC spectral** + `SpeakerRegistry` (Hungarian) | Unbounded | `hop_secs` (2–3 s) | Large meetings (>4 speakers), offline sessions | Per-source `LiveDiarizationWorker`, VAD silence skip, overlap-exclusive embeddings (`#453`), real `basis_asr_span_ids` (`#415`), `Provisional → Stable` revisions. |
| **`Hybrid`** | Source lanes + Provider ASR/diarization + Local overlap-exclusive embedding sidecar (`SpeakerRegistry` + optional self-voiceprint) | Unbounded | Live + ~2 s verify | Recommended production mode for cloud ASR + multi-source calls | **Deterministic Precedence:** `UserConfirmed` > `SourceLane(Physical, bleed-free)` > `EnrolledVoiceprint(≥10s clean, τ_bind)` > `HybridFused(reconnect-stitched)` > `ProviderNative` > `LocalProvisional`. Automatically stitches Deepgram reconnect speaker-ID resets (`:connection-N`). |
| **`PostSessionRefine`** *(orthogonal opt-in)* | Offline full-session segmentation + overlap-exclusive embeddings + pure-Rust **NME-SC spectral** / **average-linkage AHC** | Unbounded | ~0.5–6 s CPU / hr | High-accuracy meeting archive when `OriginalSessionAudio` retained | Emits `Merge`/`Split` `SpeakerRelabelBatch` proposals (ADR-0050); auto-applies only without `UserConfirmed` conflict; gated on ≥2 pp DER gain (`#454`). |

### Stage 3: Diarization-Assisted Pipeline Knobs & Attribution Contract

1. **Pure-Rust VAD Cascade (Reconciled with Local Inference & Crate Boundaries):**
   - Zero-dep pure-Rust energy pre-gate in `crates/audio-spine` (so `SourceOnly` and cloud-only builds work with zero ML weights) → optional **pure-Rust `tract-onnx` Silero VAD** in `crates/local-compute::vad` (~2 MB SHA-256 managed ONNX, < 0.5 ms per 32 ms frame on 1 CPU thread, zero C++ build deps, zero ORT conflict, zero GPU contention) injected into `session-runtime` via `provider_contract::VadDetector` so VAD runs **once per source** and stamps `PcmAudioFrame.vad_speech` before STT and Diarization.
   - Replaces blind 2 s `AudioAccumulator` chopping with VAD-endpointed utterances (`vad_min_silence_ms` default `300`, `vad_max_utterance_secs` default `15`) and skips ONNX diarization hops over silence.
2. **Speaker-Change Turn Splits (`split_turns_on_speaker_change: bool`):**
   - Local segmentation posteriors (pyannote powerset / Sortformer) or source-lane switches emit speaker-change timestamps that split local ASR accumulation windows and word-timestamped ASR segments at actual turn boundaries instead of single-winner attribution.
3. **Overlap Preservation & Gated Offline Separation:**
   - **Live:** `exclusive_cluster_sample_ranges` (`#453`) excludes overlapped frames before speaker-embedding extraction; `SpeakerTimeline` emits concurrent overlapping `DiarizationSpanRevision`s instead of collapsing via `dominant_speaker()` / `overlap_speaker_for_segment()`.
   - **Offline only:** Gated on `OriginalSessionAudio` + overlap ≥ 15% + `#250`/`#251` fixtures; leakage-suppressed 16 kHz separation runs strictly as `GeneratedSourceSeparation` (`source_native = false`) for identity evidence, never fed into live ASR.
4. **Encrypted Self-Voiceprint Enrollment (`#452`):**
   - 20–30 s mic enrollment rejecting > 0.5 s overlap; encrypted `app_data_dir()/identity/voiceprints.agvp` (XChaCha20-Poly1305, OS keychain key, zero plaintext fallback); `EmbeddingModelPin` (model_id + sha256 + dim); scored against overlap-exclusive `SpeakerRegistry::snapshot()` centroids (≥ 10 s clean speech, TPR ≥ 0.9 @ FAR ≤ 0.01).
5. **Live Retune & Honest Settings Controls (`SttPanel.tsx`, `#240`):**
   - Wire `set_config` live retune for `clustering_threshold`, `registry_sim_threshold`, `window_secs`, `hop_secs` (ADR-0017 P2), separating within-window distance from cross-window cosine similarity with model-pinned defaults (`TitaNet-small` vs `CAM++`).
   - Surface basic defaults (`SourceOnly` / `Provider` / `Local` / `Hybrid`) + an Advanced disclosure for `AudioRoutingPolicy`, local engine (`Simple` / `Sortformer-4` / `Clustering-∞`), VAD/AEC toggles, `PostSessionRefine`, and truthful compiled + downloaded readiness badges per backend.
6. **Event-Sourced Attribution Invariant:** Every speaker revision carries `span_id`, `timeline_id` (= `source_id`), `source_id`, `channel`, `basis_asr_span_ids`, `basis_transcript_segment_ids`, and `SpeakerIdentityStamp`; relabels commit as atomic `speaker_revisions` v2 `SpeakerRelabelBatch`es (ADR-0050) and resolve dynamically in Notes via anchored references (ADR-0057).

### Stage 4: Rust-Native / Minimal-Dep Execution Path

| Component | Target Rust-Native / Minimal-Dep Implementation | External Dependency Reduction |
|---|---|---|
| **Topology & Source Attribution (`SourceOnly`, `channel.rs`)** | 100% pure `std` Rust | Zero external deps; works in cloud-only builds. |
| **VAD Front-End** | Pure-Rust energy pre-gate + **`tract-onnx`** Silero VAD (CPU, 1 thread) | Eliminates C++ `webrtc-vad` build dep AND decouples VAD from `sherpa-onnx` ORT. |
| **Within-Window & Offline Clustering** | Pure-Rust **average-linkage AHC (`kodama` 0.3, ~44 ms / 1k emb)** and **NME-SC spectral** (`faer`/`nalgebra`, ~645 ms / 1k emb, 5.75% TitaNet / 3.38% CAM++ AMI confusion) | Fixes `#344`'s 55% complete-linkage bug in pure Rust; zero Faiss, zero PyTorch, zero AGPL `genieclust`. |
| **Cross-Window Label Stabilization (`stabilize.rs`)** | Already 100% pure `std` Rust (rectangular Hungarian + L2 centroid registry) | Keep as-is; add overlap-exclusive centroid snapshot (`#453`). |
| **Segmentation & Speaker Embedding Inference** | **Single shared `ort` (`load-dynamic`)** initialized by `LocalComputeRuntime` (Sortformer + pyannote-3.0 + TitaNet/CAM++ sharing one `onnxruntime` dylib, or `sherpa-onnx` `shared` mode) | Eliminates `lib.rs:29-33` `compile_error!` mutual exclusion and removes duplicate static ORT copies (`#235`). Long-term: run pyannote (~6 MB) + TitaNet (~35 MB) directly on `ort` or `candle` to retire `sherpa-onnx` C++ wrapper completely. |
| **Pre-Bus AEC** | `aec-rs` (SpeexDSP, MIT, vendored C across 3 OSes) | Zero meson/ninja/abseil (unlike WebRTC AEC3). |

---

## 3. Existing vs. Net-New Issue Mapping

- **Reused existing open issues (do not duplicate):** `#122`, `#123`, `#132`, `#181`, `#235`, `#240`, `#241`, `#250`, `#251`, `#257`, `#315`, `#342`–`#346`, `#415`, `#434`, `#435`, `#451`–`#457`, `#482`.
- **Net-new issues filed from this spec:**
  1. Register `ProcessedAudioConsumerStage::Diarization` (`PerSource`) & preserve timestamps through `audio/mixer.rs` (eliminates +33% overlap double-feed skew and unlocks local/hybrid diarization on all ASR providers).
  2. Add `DiarizationMode::SourceOnly` (zero-ML topology attribution) & `SourceMappedMultichannel` mux with persisted `channel_map` (Deepgram/AWS).
  3. Wire pure-Rust `tract-onnx` Silero VAD cascade to gate `AudioAccumulator` and `LiveDiarizationWorker`.
  4. Wire far-end playback/loopback reference tap + `aec-rs` (SpeexDSP) pre-bus AEC stage.
  5. Implement pure-Rust average-linkage AHC (`kodama`) & NME-SC spectral clustering over extracted embeddings (fixes `#344` & powers `#454`).
  6. Implement `HybridReconciler` precedence & cross-reconnect provider speaker-ID stitching.
  7. Preserve overlapping multi-speaker spans on `SpeakerTimeline` & split local ASR turns on speaker-change boundaries.
  8. Expose pipeline separation knobs, live clustering `set_config` retune, and honest per-engine readiness in `SttPanel.tsx` (extends `#240`).

---

## 4. Filed GitHub Issues

- **Parent Epics:** `#123` (updated with spec index), `#122`, `#132`
- `#702` (`P1`, `task`) — Register local diarization as `PerSource` `ProcessedAudioConsumerStage` and fix mixer timestamp loss & +33% overlap skew
- `#703` (`P1`, `enhancement`) — Add `DiarizationMode::SourceOnly` (zero-ML topology attribution) and `SourceMappedMultichannel` mux for Deepgram/AWS
- `#704` (`P1`, `enhancement`) — Wire pure-Rust `tract-onnx` Silero VAD cascade (CPU-pinned) to gate `AudioAccumulator` and `LiveDiarizationWorker`
- `#705` (`P1`, `enhancement`) — Add pure-Rust average-linkage AHC (`kodama`) & NME-SC spectral clustering over speaker embeddings (fixes `#344`)
- `#706` (`P2`, `enhancement`) — Wire far-end loopback/playback reference tap + `aec-rs` (SpeexDSP) pre-bus AEC to eliminate mic echo bleed
- `#707` (`P2`, `enhancement`) — Implement `Hybrid` diarization reconciliation policy & cross-reconnect provider speaker-ID stitching
- `#708` (`P2`, `enhancement`) — Preserve overlapping multi-speaker spans, split local ASR turns on speaker changes, and expose separation/retune knobs in Settings
- *(Cross-epic dependency)* `#712` (`P1`, `task`) — Unify ONNX Runtime via single shared `ort` (`load-dynamic`) and dissolve `diarization` XOR `diarization-clustering` conflict
