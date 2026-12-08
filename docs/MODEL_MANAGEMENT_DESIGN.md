# Model Management Design — Gap Closures G1–G6

> **Status:** Implemented baseline; retained as design rationale and gap ledger.
> **Scope:** `src-tauri/src/models/`, `commands.rs`, `state.rs`, `lib.rs`

The backend owns the managed model store, verified downloads and explicit cache unload. Sections 1 and 6 describe the current storage and transfer behavior. The remaining gap ledger records the original design.

---

## 1. Model Directory Resolution Strategy

### Historical Problem (Resolved)

Earlier versions of [`get_models_dir()`](../src-tauri/src/models/mod.rs) returned `PathBuf::from("models")` — relative to CWD. That worked during `cargo tauri dev` (CWD = `src-tauri/`) but broke in production builds where the CWD is unpredictable (e.g., `/` on macOS, `C:\Windows\system32` on Windows).

### Managed model roots

Production uses the app identifier and platform directories. Read-only discovery uses `resolve_models_dir`. A write creates the directory through `get_models_dir`. Model consumers resolve each filename through the same read-through policy. [Root resolution](../src-tauri/src/storage_roots.rs)

| Platform | Default write destination for the desktop app |
|---|---|
| macOS | `~/Library/Application Support/com.rsac.audiograph/models/` |
| Linux | `$XDG_DATA_HOME/com.rsac.audiograph/models/`, normally `~/.local/share/com.rsac.audiograph/models/` |
| Windows | `%LOCALAPPDATA%\com.rsac.audiograph\models\` |

On Windows an existing roaming model remains readable at its original location until a local entry owns that filename. Section 6 describes migration and explicit profile overrides.

### Original Callers Updated by the Implementation

| Caller | Current pattern | Change needed |
|---|---|---|
| [`list_models()`](../src-tauri/src/models/mod.rs) | Originally called `get_models_dir()` with no args | Now receives `AppHandle` through model commands |
| [`download_model()`](../src-tauri/src/models/mod.rs) | Originally called `get_models_dir()` with no args | Now resolves app-data models dir from `AppHandle` |
| [`list_available_models`](../src-tauri/src/commands.rs) | Originally called `list_models()` without app context | Now passes `app_handle` |
| [`download_model_cmd`](../src-tauri/src/commands.rs) | Originally called `list_models()` + `download_model()` without app context | Now owns the filename claim for the asynchronous transfer and its publication |
| [`AsrConfig::default()`](../src-tauri/src/asr/mod.rs) | Hardcoded `"models/ggml-small.en.bin"` | Runtime startup uses `with_models_dir_and_model()` |
| [`run_speech_processor()`](../src-tauri/src/speech/mod.rs) | Originally created `AsrConfig::default()` | Startup resolves models dir from `AppHandle` before spawning the speech thread |

---

## 2. Original async download proposal (G3)

The shipping installer awaits HTTP on the async runtime and sends blocking file verification, extraction and publication to the blocking pool. The following proposal predates that implementation.

### Problem

[`download_model()`](../src-tauri/src/models/mod.rs:98) uses `reqwest::blocking::Client`, which blocks the Tauri command handler thread. Tauri v2 command handlers run on a shared async runtime — blocking them starves other commands.

### Solution: `tokio::task::spawn_blocking` wrapper

Rather than rewriting the entire download loop to async (which complicates progress reporting), keep the blocking download logic but run it off the command handler thread:

```rust
// commands.rs

#[tauri::command]
pub async fn download_model_cmd(
    model_filename: String,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let models = crate::models::list_models(&app_handle)?;
    let model = models
        .iter()
        .find(|m| m.filename == model_filename)
        .ok_or_else(|| format!("Model not found: {}", model_filename))?
        .clone();

    let handle = app_handle.clone();
    let path = tokio::task::spawn_blocking(move || {
        crate::models::download_model(&model.name, &model.url, &model.filename, &handle)
    })
    .await
    .map_err(|e| format!("Download task panicked: {}", e))?
    .map_err(|e| format!("Download failed: {}", e))?;

    Ok(path.to_string_lossy().to_string())
}
```

**Why `spawn_blocking` and not full async reqwest:**
- `reqwest` async is already in `Cargo.toml` (the `blocking` feature is additive). Either approach works.
- `spawn_blocking` is simpler — the existing download loop with progress events can be kept as-is.
- The blocking thread emits progress events to the frontend via `app_handle.emit()`, which is `Send + Sync` and works from any thread.

**Alternative (for a future iteration):** Replace with `reqwest` async streaming (`response.chunk().await`) for true async download. This is cleaner but requires rewriting the progress loop. Not needed for the initial fix.

### Preventing concurrent downloads of the same model

Add an `Arc<Mutex<HashSet<String>>>` to `AppState` (or a dedicated `DownloadState`):

```rust
// state.rs
pub downloads_in_progress: Arc<Mutex<HashSet<String>>>,
```

Check and insert before downloading; remove on completion/error. Return a clear error if already downloading.

---

## 3. New/Modified Tauri Commands

### 3.1 `get_model_status` — new (G1)

Returns the readiness status of all models. Called by the frontend at startup.

```rust
#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub whisper: ModelReadiness,
    pub llm: ModelReadiness,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status")]
pub enum ModelReadiness {
    /// File exists and passed verification.
    Ready { path: String },
    /// File exists but verification failed.
    Invalid { path: String, reason: String },
    /// File is currently being downloaded.
    Downloading { percent: f32 },
    /// File not present — needs download.
    NotDownloaded,
}

#[tauri::command]
pub async fn get_model_status(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ModelStatus, String> {
    let models_dir = crate::models::get_models_dir(&app_handle)?;

    let whisper = check_model_readiness(
        &models_dir,
        WHISPER_MODEL_FILENAME,
        Some(WHISPER_MODEL_SIZE),
        &state.downloads_in_progress,
    );
    let llm = check_model_readiness(
        &models_dir,
        LLM_MODEL_FILENAME,
        Some(LLM_MODEL_EXPECTED_SIZE),
        &state.downloads_in_progress,
    );

    Ok(ModelStatus { whisper, llm })
}
```

**Frontend usage:** Call `get_model_status` on mount. If whisper is `NotDownloaded`, show download prompt. If `Ready`, enable the "Start Capture" button.

### 3.2 `load_llm_model` — new (G2)

Initializes the `LlmEngine` from a downloaded GGUF file. Must run on a background thread because `llama-cpp-2` model loading is blocking and slow (~1–5s).

```rust
#[tauri::command]
pub async fn load_llm_model(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let models_dir = crate::models::get_models_dir(&app_handle)?;
    let model_path = models_dir.join(LLM_MODEL_FILENAME);

    if !model_path.exists() {
        return Err(format!(
            "LLM model not found at {}. Download it first.",
            model_path.display()
        ));
    }

    let path_str = model_path.to_string_lossy().to_string();
    let engine_arc = state.llm_engine.clone();

    tokio::task::spawn_blocking(move || {
        let engine = LlmEngine::new(&path_str)?;
        let mut guard = engine_arc
            .lock()
            .map_err(|e| format!("Lock error: {}", e))?;
        *guard = Some(engine);
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("Load task panicked: {}", e))??;

    log::info!("LLM model loaded successfully");
    Ok(())
}
```

**Frontend flow:**
1. Call `get_model_status` → LLM shows `Ready`.
2. Call `load_llm_model` → engine initialized in `AppState.llm_engine`.
3. Entity extraction and chat now use the native engine.

### 3.3 Modified: `list_available_models` → accepts `AppHandle`

```rust
#[tauri::command]
pub async fn list_available_models(
    app_handle: tauri::AppHandle,
) -> Result<Vec<crate::models::ModelInfo>, String> {
    crate::models::list_models(&app_handle)
}
```

Change from sync `pub fn` to `pub async fn` — returns `Result` now instead of bare `Vec` to propagate path resolution errors.

### 3.4 Modified: `download_model_cmd` → async wrapper

As described in section 2.

### 3.5 Command registration

```rust
// lib.rs — add to generate_handler![]
commands::get_model_status,
commands::load_llm_model,
```

### Summary of command surface changes

| Command | Change | Breaking? |
|---|---|---|
| `list_available_models` | Returns `Result<Vec<ModelInfo>, String>` instead of `Vec<ModelInfo>` | No — Tauri commands already wrap in Result at IPC level |
| `download_model_cmd` | Now `async`, uses `spawn_blocking` internally | No — same IPC signature |
| `get_model_status` | **New** | No |
| `load_llm_model` | **New** | No |

---

## 4. Model Status Reporting (G1)

### Event-based approach for downloads

The existing `model-download-progress` event is kept. The `DownloadProgress` struct already has a `status` field (`"downloading"`, `"complete"`, `"error"`).

### Startup flow

```
Frontend mount
  ├── invoke("get_model_status")
  │     └── Returns { whisper: Ready/NotDownloaded, llm: Ready/NotDownloaded }
  ├── If whisper NotDownloaded → show download UI
  ├── If llm NotDownloaded → show optional download prompt
  └── If llm Ready → optionally invoke("load_llm_model") to pre-warm
```

### Frontend type additions

```typescript
// types/index.ts

type ModelReadiness =
    | { status: "Ready"; path: string }
    | { status: "Invalid"; path: string; reason: string }
    | { status: "Downloading"; percent: number }
    | { status: "NotDownloaded" };

interface ModelStatus {
    whisper: ModelReadiness;
    llm: ModelReadiness;
}
```

### Store additions

```typescript
// store/index.ts

modelStatus: ModelStatus | null;
llmLoaded: boolean;
fetchModelStatus: () => Promise<void>;
loadLlmModel: () => Promise<void>;
```

---

## 5. LLM Initialization Flow (G2)

### Current state

[`AppState.llm_engine`](../src-tauri/src/state.rs:89) is `Arc<Mutex<Option<LlmEngine>>>`, initialized as `None`. There is no code path that sets it to `Some(...)` — the native LLM engine is never loaded. Chat and entity extraction always fall through to the API client or rule-based extractor.

### New flow

```
┌─────────────────────────────────────────────────────────────┐
│                     Frontend                                 │
├─────────────────────────────────────────────────────────────┤
│  1. get_model_status -> llm: Ready                          │
│  2. load_llm_model   -> spawns blocking task                │
│  3. UI shows Loading... spinner                             │
│  4. Command returns Ok -> UI shows LLM Ready checkmark      │
│  5. send_chat_message -> native LLM responds                │
└─────────────────────────────────────────────────────────────┘
         │                           │
         ▼                           ▼
   ┌─ spawn_blocking ──┐    ┌─ command handler ──┐
   │  LlmEngine::new() │    │  engine.chat()     │
   │  model = load GGUF │    │  creates fresh     │
   │  *guard = Some(..) │    │  LlamaContext      │
   └────────────────────┘    └────────────────────┘
```

### Loading and unloading

The llama.cpp actor owns its native model and persistent context. Its scheduler lease stays active while a caller or queued request holds a claim. When idle, the actor parks the lease and can be evicted.

Invoke `unload_local_model` with `{"slot":"llm"}` or use the no-argument `unload_llm_model` alias. An explicit unload waits for idle actor teardown, releases that resident's lease, and clears its automatic reload target. The `decision` slot tears down the native decision cache. The result is `unloaded`, `already_unloaded`, `busy` during loading or inference, or `unsupported` for a workload with no application-owned cache in this build. A new explicit load or session can request the model again.

A successful unload also invalidates autoloads queued before it, including when the slot was already empty.

## 6. Managed model storage and verification

On Windows the default write destination is `%LOCALAPPDATA%/<app identifier>/models`. The backend logs a warning when it detects the previous roaming folder. It resolves each model by name, preferring an existing local entry and otherwise reading the previous store. Both stores can be populated at once. Discovery leaves the original files in place. An explicit profile uses its own `app-data/models` directory. The separate session data override keeps its existing scope.

The download manifest records the exact byte count and SHA-256 for each managed payload. Archives also carry member sizes and digests. The model list uses the compressed transfer size for archives and the sum of the required files for bundles. Ordinary readiness polling uses inexpensive file/layout checks. Requesting a managed download verifies an existing managed candidate before reusing it. [Payload manifest](../src-tauri/src/models/pins.json)

Laya import writes `.audiograph-laya-imported` alongside the checkpoint files. Download preserves a complete imported checkpoint even when its filenames match the hosted model. Older multilingual exports can also be recognized by their layout. If an unmarked hosted layout differs from the pinned bytes, Download asks for explicit deletion before replacement. A complete unmarked import remains available for inference. Multilingual readiness and native loading use the export graph and configuration when the hosted layout is incomplete. They prefer the hosted layout when both are complete.

### Pin provenance, verified 2026-12-07

- Hugging Face URLs contain immutable commit IDs. For LFS payloads, the manifest uses the revision API's `siblings[].lfs.sha256` and size. For ordinary Git files, the audit fetched that revision's bytes, checked the Git blob ID over the Git object header and content, and calculated SHA-256 over just the content. [Hugging Face Hub API](https://huggingface.co/docs/hub/api)
- The k2-fsa release assets were hashed directly from their publisher URLs. The GitHub API confirmed their byte counts and reported a null digest for Zipformer (asset 143510207), pyannote (197666131), and TitaNet (198917204). Each archive member was sized and hashed from the verified compressed input. [Zipformer metadata](https://api.github.com/repos/k2-fsa/sherpa-onnx/releases/assets/143510207), [pyannote metadata](https://api.github.com/repos/k2-fsa/sherpa-onnx/releases/assets/197666131), [TitaNet metadata](https://api.github.com/repos/k2-fsa/sherpa-onnx/releases/assets/198917204)
- The 24 Moonshine components were sized and hashed from the publisher's HTTPS endpoints. Silero was hashed from its pinned GitHub source. A publisher changing bytes behind an existing URL requires a reviewed manifest update. The catalog currently offers no runtime pack. [Publisher URLs and digests](../src-tauri/src/models/pins.json)

Before opening a transfer, the installer checks free bytes on the destination volume for remaining payloads plus archive expansion. A model-scoped OS lock protects resumable partials and publication. Retries request the remaining byte range and validate the response boundaries. The complete SHA-256 covers the retained prefix and every new byte. Only verified files are renamed into place. Replacing a non-empty directory uses a recoverable rename pair. If the process exits between those renames, the next claim restores the previous installation.

After an interrupted first download, choose Download to resume. If the previous model is still installed and the replacement is staged, choose Retry. A complete verified stage can be published offline. If a file is temporarily unreadable, the installer keeps it for the next retry.

Confirming Delete removes the model and its saved transfer data. For an unavailable model link, Delete removes the link itself. On a default Windows profile, deletion includes any copy with the same filename in the legacy Roaming store. The filename lock prevents deletion during an active installation.

---

## 7. LFM2 Model URL Alignment (G4)

### Previous mismatch

Three sources previously referenced the LFM2 model with different URLs, repos,
quantizations, and filenames:

| Source | Repo | File | Quantization |
|---|---|---|---|
| [Rust `models/mod.rs`](../src-tauri/src/models/mod.rs:17) | `LiquidAI/LFM2-350M-Extract-GGUF` | `lfm2-350m-extract-q4_k_m.gguf` | Q4_K_M |
| [Shell `download-models.sh`](../scripts/download-models.sh:35) | `LiquidAI/LFM2-350M-Extract-GGUF` | `lfm2-350m-extract-q4_k_m.gguf` | Q4_K_M |
| [PowerShell `download-models.ps1`](../scripts/download-models.ps1:37) | `LiquidAI/LFM2-350M-Extract-GGUF` | `lfm2-350m-extract-q4_k_m.gguf` | Q4_K_M |
| [Config `default.toml`](../src-tauri/config/default.toml:24) | N/A | `lfm2-350m-extract-q4_k_m.gguf` | Q4_K_M |

### Decision: Standardize on Q4_K_M from LiquidAI

**Rationale:**
- Q4_K_M is significantly smaller (~218 MB vs ~350 MB for Q8_0), making downloads faster.
- Quality difference is negligible for 350M-parameter models — quantization loss matters more at larger scales.
- `LiquidAI` is the official model author's org on HuggingFace.
- The Rust code already uses Q4_K_M with the correct URL.

### Implemented changes

| File | Change |
|---|---|
| `models/mod.rs` | **No change** — already correct |
| `download-models.sh` | Uses `LFM2_MODEL_REPO` and `LFM2_MODEL_FILENAME` variables for the canonical LiquidAI Q4_K_M URL and filename |
| `download-models.ps1` | Uses `$Lfm2ModelRepo` and `$Lfm2ModelFilename` variables for the same canonical URL and filename |
| `config/default.toml` | `[sidecar] model_path` points at `models/lfm2-350m-extract-q4_k_m.gguf` |
| `README.md` | References the Q4_K_M filename and approximate size |

---

## 8. Migration Plan: Scripts → Rust-Native

### Current state

Model downloading is available through three paths:
1. **Shell scripts** (`download-models.sh` / `.ps1`) — manual, pre-first-run
2. **Rust `download_model_cmd`** — invoked from frontend UI
3. **Manual download** — documented in README

### Target state

The Rust-native path becomes the **primary** mechanism:

```
App launch
  └── Frontend calls get_model_status()
        ├── whisper: NotDownloaded → prompt + download_model_cmd("ggml-small.en.bin")
        ├── whisper: Ready → proceed
        ├── llm: NotDownloaded → optional prompt
        └── llm: Ready → optional load_llm_model()
```

### Script deprecation

The shell scripts remain for:
- CI environments where the app isn't running
- Pre-populating models before first launch
- Users who prefer CLI

Add a deprecation notice to the scripts:
```bash
# NOTE: This script is provided for convenience. The recommended approach
# is to use the in-app model manager which downloads models on first run.
```

Update the scripts to use the **same URLs and filenames** as the Rust code (section 7).

### Implementation order

1. **G6: Fix `get_models_dir()`** — highest impact, prerequisite for everything else
2. **G3: Make download async** — required for non-blocking UX
3. **G1: Add `get_model_status`** — enables startup checks
4. **G5: Add verification** — prevents corrupt model loading
5. **G4: Align URLs** — data consistency fix
6. **G2: Add `load_llm_model`** — enables native LLM from frontend

Each step is independently shippable. G6 + G3 together form a minimal viable improvement.

---

## Appendix A: Files modified per gap

| Gap | Files to modify |
|---|---|
| **G1** `get_model_status` | `models/mod.rs`, `commands.rs`, `lib.rs`, `state.rs` |
| **G2** `load_llm_model` | `commands.rs`, `lib.rs` |
| **G3** Async download | `models/mod.rs`, `commands.rs` |
| **G4** URL alignment | `models/mod.rs`, `scripts/download-models.sh`, `scripts/download-models.ps1`, `config/default.toml` |
| **G5** Verification | `models/mod.rs` |
| **G6** Models dir | `models/mod.rs`, `commands.rs`, `asr/mod.rs`, `speech/mod.rs` |

## Appendix B: Frontend type/store changes

```typescript
// New types
type ModelReadiness = { status: "Ready"; path: string }
    | { status: "Invalid"; path: string; reason: string }
    | { status: "Downloading"; percent: number }
    | { status: "NotDownloaded" };

interface ModelStatus {
    whisper: ModelReadiness;
    llm: ModelReadiness;
}

// New store fields
modelStatus: ModelStatus | null;
llmLoaded: boolean;

// New store actions
fetchModelStatus: () => Promise<void>;  // invoke("get_model_status")
loadLlmModel: () => Promise<void>;      // invoke("load_llm_model")
```
