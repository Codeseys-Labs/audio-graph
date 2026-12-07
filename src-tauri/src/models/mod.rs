//! Model management and downloading.
//!
//! Provides model listing, status checking, and HTTP-based downloading
//! with progress reporting via Tauri events. Replaces the old shell-script
//! based model setup with a cross-platform Rust implementation.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;

use tauri::AppHandle;

use crate::events::MODEL_DOWNLOAD_PROGRESS;

/// Minimum interval between `MODEL_DOWNLOAD_PROGRESS` events for an in-flight
/// download. A chunked HTTP read can fire tens of thousands of times per
/// second on a fast link; emitting at 1 Hz is plenty for a human-readable ETA
/// and keeps the IPC channel from being overwhelmed.
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(1000);

/// How long to wait for the TCP connect + TLS handshake before giving up. A
/// dead/unreachable host should fail fast rather than hang the download thread.
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Overall read timeout for the streaming body. Generous because models are
/// large (multi-GB Whisper variants on slow links), but bounded so a server
/// that accepts the connection and then stalls mid-stream cannot wedge the
/// download thread forever (P4).
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// Build the HTTP client used for every model download.
///
/// A client with **no** timeouts would let a host that accepts the TCP
/// connection and then never sends bytes hang the download thread
/// indefinitely (P4). We pin a connect timeout (fast-fail on dead hosts) and a
/// read timeout (bounded stall tolerance): the response headers, and then each
/// read of the body, must arrive within it. Falls back to a client without
/// the connect timeout only if the builder somehow fails, which is
/// unreachable in practice but keeps the call sites infallible.
///
/// The download task awaits each bounded read on the shared runtime ([`crate::http_client::DownloadClient`]).
fn build_download_client() -> crate::http_client::DownloadClient {
    let client = crate::http_client::build(crate::http_client::ClientSpec::ModelDownload {
        connect_timeout: DOWNLOAD_CONNECT_TIMEOUT,
    })
    .unwrap_or_else(|_| reqwest::Client::new());
    crate::http_client::DownloadClient::new(client, DOWNLOAD_READ_TIMEOUT)
}

// ---------------------------------------------------------------------------
// Model definitions
// ---------------------------------------------------------------------------

/// Internal model definition with expected sizes for verification.
struct ModelDef<'a> {
    name: &'static str,
    filename: &'static str,
    url: &'a str,
    expected_size: Option<u64>, // bytes, with 1% tolerance
    description: &'static str,
    /// When `Some`, this model ships as a `.tar.bz2` archive that extracts into a
    /// directory named `filename`; the slice lists the files that MUST exist
    /// inside it for the model to be considered valid. When `None`, the model is
    /// a single bare file downloaded directly to `filename` (size-verified).
    /// Generalizes the archive path so both the Zipformer ASR model and the
    /// pyannote diarization segmentation model (ADR-0017) share one downloader.
    archive_required_files: Option<&'static [&'static str]>,
    /// When `Some`, this model is a directory assembled from individually
    /// downloaded components under `url`. Moonshine streaming models use this:
    /// each required file lives at `{url}/{component}` and the directory is
    /// valid only when every component is present and non-empty.
    component_required_files: Option<&'static [&'static str]>,
}

pub const WHISPER_MODEL_TINY_EN: &str = "ggml-tiny.en.bin";
pub const WHISPER_MODEL_BASE_EN: &str = "ggml-base.en.bin";
pub const WHISPER_MODEL_SMALL_EN: &str = "ggml-small.en.bin";
pub const WHISPER_MODEL_MEDIUM_EN: &str = "ggml-medium.en.bin";
pub const WHISPER_MODEL_LARGE_V3: &str = "ggml-large-v3.bin";

pub const SILERO_VAD_FILENAME: &str = "silero-vad-v6.3-16k.onnx";
const SILERO_VAD_SHA256: &str = "59892301a48e373121ff29ef512598b4e5ff7ebba1a461e05d490fb3c21b354b";
const SILERO_VAD_SIZE: u64 = 1_250_932;

/// Public so that commands can reference the canonical LLM model filename.
pub const LLM_MODEL_FILENAME: &str = "lfm2-350m-extract-q4_k_m.gguf";
// NOTE: HuggingFace paths are case-sensitive — the published asset is
// `LFM2-350M-Extract-Q4_K_M.gguf` (capitalized). The lowercase form 404s. The
// local on-disk filename above stays lowercase by convention; only the remote
// URL must match the published casing.
const LLM_MODEL_URL: &str = "https://huggingface.co/LiquidAI/LFM2-350M-Extract-GGUF/resolve/main/LFM2-350M-Extract-Q4_K_M.gguf";
const LLM_EXPECTED_SIZE: u64 = 229_000_000; // ~218MB Q4_K_M

const SORTFORMER_MODEL_URL: &str = "https://huggingface.co/altunenes/parakeet-rs/resolve/main/diar_streaming_sortformer_4spk-v2.onnx";
/// Public: canonical Sortformer ONNX model filename for diarization.
pub const SORTFORMER_MODEL_FILENAME: &str = "diar_streaming_sortformer_4spk-v2.onnx";
/// `pub(crate)` (rather than private) so `speech::tests_status`'s
/// `make_diarization_config` tests can size a fixture file to exactly this
/// value without duplicating the magic number.
///
/// audio-graph-586b review follow-up: this used to read `31_500_000`
/// (~30MB), a value the pinned asset has never actually been. Re-verified
/// live against the upstream repo (`x-linked-size` on the `resolve/main`
/// HEAD, and the `/api/models/.../commits/main` history) while fixing the
/// review findings: the file was uploaded exactly once, 2025-11-22, at
/// 492,243,002 bytes (fp32, `sha256:cc520901a8cc25a8d7f7c2c8561a465709b67dd4f1df0572a97530087f3fbc73`
/// per `x-linked-etag`), and the commit that first registered this constant
/// (`b28c368`, 2026-04-02) postdates that upload — so the 31.5MB value was
/// simply wrong from introduction, not a later "drift". With the old wrong
/// constant, `sortformer_readiness` could never return `Ready` for the real
/// asset: a user who had manually placed the genuine (correctly-sized) file
/// regressed from a working neural backend (pre-586b's bare `.exists()`
/// check accepted it) to a permanent, unfixable "re-download it" banner
/// (the in-app download also targets this exact URL+size and would reject
/// the very asset it just downloaded). Correcting the constant restores
/// `Ready` for the genuine file without changing the verification mechanism
/// (still 1%-tolerance size-only — see `verify_model_file` — so a
/// truncated/corrupt download is still honestly `Invalid`). This does NOT
/// reopen the ticket's own `(c)` BLOCKED call on shipping/recommending this
/// download by default — that call stands on independent grounds (492MB
/// unquantized hobbyist re-export, no in-app SHA-256 pinning yet); see the
/// follow-up ticket for pinning `resolve/<sha>/` + the now-known SHA-256.
pub(crate) const SORTFORMER_EXPECTED_SIZE: u64 = 492_243_002; // ~492MB fp32 (verified 2026-08-23)

/// Sherpa-onnx streaming Zipformer model directory name.
pub const SHERPA_ZIPFORMER_20M: &str = "streaming-zipformer-en-20M";
/// Sherpa-onnx Zipformer model archive URL (GitHub releases).
const SHERPA_ZIPFORMER_20M_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17.tar.bz2";
/// Expected archive size (~20MB compressed, ~65MB extracted).
const SHERPA_ZIPFORMER_20M_EXPECTED_SIZE: u64 = 65_000_000;
/// Runtime files required by the Sherpa Zipformer streaming ASR worker.
///
/// Keep this as the single source of truth for model validation and capture
/// preflight; `asr::sherpa_streaming` opens these exact filenames.
pub const SHERPA_ZIPFORMER_REQUIRED_FILES: &[&str] = &[
    "encoder-epoch-99-avg-1.onnx",
    "decoder-epoch-99-avg-1.onnx",
    "joiner-epoch-99-avg-1.onnx",
    "tokens.txt",
];

pub const MOONSHINE_TINY_STREAMING_EN: &str = "moonshine-tiny-streaming-en";
pub const MOONSHINE_SMALL_STREAMING_EN: &str = "moonshine-small-streaming-en";
pub const MOONSHINE_MEDIUM_STREAMING_EN: &str = "moonshine-medium-streaming-en";
pub const MOONSHINE_STREAMING_REQUIRED_FILES: &[&str] = &[
    "adapter.ort",
    "cross_kv.ort",
    "decoder_kv.ort",
    "decoder_kv_with_attention.ort",
    "encoder.ort",
    "frontend.ort",
    "streaming_config.json",
    "tokenizer.bin",
];
const MOONSHINE_TINY_STREAMING_EN_URL: &str =
    "https://download.moonshine.ai/model/tiny-streaming-en/quantized";
const MOONSHINE_SMALL_STREAMING_EN_URL: &str =
    "https://download.moonshine.ai/model/small-streaming-en/quantized";
const MOONSHINE_MEDIUM_STREAMING_EN_URL: &str =
    "https://download.moonshine.ai/model/medium-streaming-en/quantized";

pub const LAYA_ENGLISH: &str = audio_graph_decision_engine::LAYA_ENGLISH;
pub const LAYA_MULTILINGUAL: &str = audio_graph_decision_engine::LAYA_MULTILINGUAL;
const LAYA_BUNDLE_FILES: &[&str] = audio_graph_decision_engine::LAYA_BUNDLE_FILES;
const LAYA_ENGLISH_URL: &str =
    "https://huggingface.co/receptron/laya-onnx/resolve/d42786bdff8a7550316339c5fbf8f46caa83ea1b";
const LAYA_MULTILINGUAL_URL: &str = "https://huggingface.co/soyelmismo/laya-multilingual-onnx/resolve/0966c4fa58da6878b39e7e14cb5e93313b82d828";
const LAYA_MULTILINGUAL_FILES: &[&str] = &[
    "model-fp32.onnx",
    "rl_agent_config.json",
    "tokenizer/tokenizer.json",
    "tokenizer/tokenizer_config.json",
];
const LAYA_MULTILINGUAL_HASHES: &[(&str, &str)] = &[
    (
        "model-fp32.onnx",
        "7147e7651132da5ee2c1791c52ea25d4b9f7d9d187b15b60b1373467a436d626",
    ),
    (
        "rl_agent_config.json",
        "9a669a70961064c3c6cc76d2afb8bc5fb10dcd8349bb66e5f7b9b1afb74440d5",
    ),
    (
        "tokenizer/tokenizer.json",
        "609d8f4c067cd3950f88594c5a802616cea245823836ef5848ee4fc40aab5b6f",
    ),
    (
        "tokenizer/tokenizer_config.json",
        "6c6b2d8e3c84ce0e671c129cd6b374b235d6f9863042a5836358d00a89bbb5a1",
    ),
];

// Decision 3.0 (vllm-sr/d3-*): component directories named after the d3 engine ids, pinned to the
// revisions the d3 parity fixtures were generated from.
const D3_COMMON_FILES: [&str; 4] = [
    "config.json",
    "decision_config.json",
    "readout.safetensors",
    "tokenizer.json",
];
const D3_INDEXED_FILES: &[&str] = &[
    D3_COMMON_FILES[0],
    D3_COMMON_FILES[1],
    D3_COMMON_FILES[2],
    D3_COMMON_FILES[3],
    "model.safetensors.index.json",
    "model-00001-of-00001.safetensors",
];
const D3_NANO_FILES: &[&str] = &[
    D3_COMMON_FILES[0],
    D3_COMMON_FILES[1],
    D3_COMMON_FILES[2],
    D3_COMMON_FILES[3],
    "model.safetensors",
];
const D3_MINI_FILES: &[&str] = &[
    D3_COMMON_FILES[0],
    D3_COMMON_FILES[1],
    D3_COMMON_FILES[2],
    D3_COMMON_FILES[3],
    "model.safetensors.index.json",
    "model-00001-of-00002.safetensors",
    "model-00002-of-00002.safetensors",
];
const D3_EDGE_URL: &str =
    "https://huggingface.co/vllm-sr/d3-edge/resolve/c454ee39b862248d70abd7f84195d2f54ffe6d43";
const D3_LITE_URL: &str =
    "https://huggingface.co/vllm-sr/d3-lite/resolve/03560c26f5199c3c04129a2ccb38960c913635e0";
const D3_NANO_URL: &str =
    "https://huggingface.co/vllm-sr/d3-nano/resolve/462efc366229ea268cf4eed3738b3fc4415e4817";
const D3_MINI_URL: &str =
    "https://huggingface.co/vllm-sr/d3-mini/resolve/bd0090dd758d32ba59ef5c749910a8e87fc4391f";

// Clef-flash (Cloudflare/clef-flash, Apache-2.0), pinned to the revision of fixtures/clef-flash.json. The
// vision tower lives in the same shards, so all four are needed even for text-only use. Only builds with
// the `decision-clef` engine list it: elsewhere the 19 GB download could never be loaded.
#[cfg(feature = "decision-clef")]
const CLEF_FLASH_FILES: &[&str] = &[
    "config.json",
    "tokenizer.json",
    "joint_head_config.json",
    "joint_head.safetensors",
    "model.safetensors.index.json",
    "model-00001-of-00004.safetensors",
    "model-00002-of-00004.safetensors",
    "model-00003-of-00004.safetensors",
    "model-00004-of-00004.safetensors",
];
#[cfg(feature = "decision-clef")]
const CLEF_FLASH_URL: &str =
    "https://huggingface.co/Cloudflare/clef-flash/resolve/8b2e5fd17c09fd49bc2880b805d5323ec7ff4ff3";

// --- Clustering diarization models (ADR-0017 / B16, `diarization-clustering`) -
// Unbounded-speaker diarization needs a pyannote segmentation model + a speaker
// embedding model (URLs verified 200 on 2026-05-30, see
// docs/research/b16-diarization-live-rust-impl.md §4). The segmentation model
// ships as a .tar.bz2 (extracted via the generalized archive path); the
// embedding model is a bare .onnx (direct download, like Sortformer). Both are
// registered in MODELS below; the canonical references live here so the
// downloader + the `ClusteringDiarizer::new(seg, emb, threshold)` call agree on
// one source.

/// pyannote segmentation-3.0 (ONNX), extracted directory name.
pub const DIAR_SEG_PYANNOTE_DIR: &str = "sherpa-onnx-pyannote-segmentation-3-0";
/// pyannote segmentation-3.0 archive URL (k2-fsa GitHub releases). MIT licensed.
const DIAR_SEG_PYANNOTE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2";
/// Preferred model file inside the archive (int8 — ~4x faster, marginal accuracy
/// cost; `model.onnx` fp32 is also present).
pub const DIAR_SEG_PYANNOTE_FILE: &str = "model.int8.onnx";
const DIAR_SEG_PYANNOTE_REQUIRED_FILES: &[&str] = &["model.onnx", "model.int8.onnx"];

/// Speaker embedding model filename (NeMo TitaNet-small, 16 kHz; fast, dim=192).
pub const DIAR_EMB_TITANET_FILENAME: &str = "nemo_en_titanet_small.onnx";
/// NeMo TitaNet-small embedding model URL (k2-fsa GitHub releases; the upstream
/// tag literally spells "recongition").
const DIAR_EMB_TITANET_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/nemo_en_titanet_small.onnx";
/// Minimum acceptable size for the TitaNet embedding `.onnx` (BUG 3f23).
///
/// The published `nemo_en_titanet_small.onnx` is ~38 MB; we don't pin an exact
/// `expected_size` because the upstream release carries no published SHA/size
/// and a tight tolerance would reject a legitimately re-published model. A
/// minimum-size floor is the least-surprising guard: a truncated/interrupted
/// download or an HTML error page is bytes-to-KB, far below this floor, while
/// any real model clears it comfortably. Readiness reports such a file as
/// invalid (not ready) instead of waving it through to a runtime ONNX load
/// failure. 8 MiB leaves a wide margin under the real ~38 MB size.
pub const DIAR_EMB_TITANET_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// Minimum acceptable on-disk size, in bytes, for a bare-file local model,
/// keyed by its filename. `None` means "non-empty is sufficient" (no published
/// size to verify against).
///
/// This is the size floor the descriptor-readiness check consults so a
/// truncated file fails readiness with a clear reason rather than passing the
/// `len() > 0` check and deferring the failure to a runtime model load (BUG
/// 3f23). Only models with a meaningful, stable lower bound are listed.
pub fn min_model_size_bytes(filename: &str) -> Option<u64> {
    match filename {
        DIAR_EMB_TITANET_FILENAME => Some(DIAR_EMB_TITANET_MIN_BYTES),
        // Pinned files: the exact size is the floor. Their digest is checked
        // on download and again on load, not on every readiness poll.
        #[cfg(feature = "embed-onnx")]
        audio_graph_local_compute::embed::WEIGHTS_FILE => {
            Some(audio_graph_local_compute::embed::WEIGHTS_SIZE)
        }
        #[cfg(feature = "embed-onnx")]
        audio_graph_local_compute::embed::TOKENIZER_FILE => {
            Some(audio_graph_local_compute::embed::TOKENIZER_SIZE)
        }
        _ => None,
    }
}

const MODELS: &[ModelDef] = &[
    #[cfg(feature = "embed-onnx")]
    ModelDef {
        name: "MiniLM L6 v2 semantic embeddings (weights)",
        filename: audio_graph_local_compute::embed::WEIGHTS_FILE,
        url: "https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/1110a243fdf4706b3f48f1d95db1a4f5529b4d41/onnx/model.onnx",
        expected_size: Some(audio_graph_local_compute::embed::WEIGHTS_SIZE),
        description: "Optional local semantic text embeddings (Apache-2.0).",
        archive_required_files: None,
        component_required_files: None,
    },
    #[cfg(feature = "embed-onnx")]
    ModelDef {
        name: "MiniLM L6 v2 semantic embeddings (tokenizer)",
        filename: audio_graph_local_compute::embed::TOKENIZER_FILE,
        url: "https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/resolve/1110a243fdf4706b3f48f1d95db1a4f5529b4d41/tokenizer.json",
        expected_size: Some(audio_graph_local_compute::embed::TOKENIZER_SIZE),
        description: "Optional local semantic text tokenizer (Apache-2.0).",
        archive_required_files: None,
        component_required_files: None,
    },
    #[cfg(feature = "vad-silero")]
    ModelDef {
        name: "Silero VAD v6.3 (16 kHz)",
        filename: SILERO_VAD_FILENAME,
        url: "https://raw.githubusercontent.com/snakers4/silero-vad/63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01/src/silero_vad/data/silero_vad_16k_op15.onnx",
        expected_size: Some(SILERO_VAD_SIZE),
        description: "Local voice activity detection for pause-based ASR and diarization (MIT).",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Whisper Tiny (English)",
        filename: WHISPER_MODEL_TINY_EN,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin",
        expected_size: Some(77_700_000),
        description: "Fastest model (~75MB). 5x faster than Small, lower accuracy. Good for weak hardware.",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Whisper Base (English)",
        filename: WHISPER_MODEL_BASE_EN,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin",
        expected_size: Some(147_500_000),
        description: "Best real-time balance (~142MB). 2-3x faster than Small on Apple Silicon.",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Whisper Small (English)",
        filename: WHISPER_MODEL_SMALL_EN,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin",
        expected_size: Some(487_654_400),
        description: "Default model (~466MB). Good accuracy/speed balance.",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Whisper Medium (English)",
        filename: WHISPER_MODEL_MEDIUM_EN,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.en.bin",
        expected_size: Some(1_533_800_000),
        description: "High accuracy (~1.5GB). Requires strong GPU for real-time.",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Whisper Large v3 (Multilingual)",
        filename: WHISPER_MODEL_LARGE_V3,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3.bin",
        expected_size: Some(3_094_600_000),
        description: "Best accuracy (~3GB). Multilingual. Requires powerful GPU.",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "LFM2-350M Extract (Entity Extraction)",
        filename: LLM_MODEL_FILENAME,
        url: LLM_MODEL_URL,
        expected_size: Some(LLM_EXPECTED_SIZE),
        description: "Small language model for entity and relationship extraction",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Sortformer v2 (Speaker Diarization)",
        filename: SORTFORMER_MODEL_FILENAME,
        url: SORTFORMER_MODEL_URL,
        expected_size: Some(SORTFORMER_EXPECTED_SIZE),
        description: "Streaming speaker diarization — up to 4 speakers (NVIDIA Sortformer ONNX)",
        archive_required_files: None,
        component_required_files: None,
    },
    ModelDef {
        name: "Sherpa Zipformer 20M (Streaming ASR)",
        filename: SHERPA_ZIPFORMER_20M,
        url: SHERPA_ZIPFORMER_20M_URL,
        expected_size: Some(SHERPA_ZIPFORMER_20M_EXPECTED_SIZE),
        description: "Streaming ASR via Zipformer transducer — sub-200ms first-word latency (sherpa-onnx)",
        archive_required_files: Some(SHERPA_ZIPFORMER_REQUIRED_FILES),
        component_required_files: None,
    },
    ModelDef {
        name: "Moonshine Tiny Streaming (English)",
        filename: MOONSHINE_TINY_STREAMING_EN,
        url: MOONSHINE_TINY_STREAMING_EN_URL,
        expected_size: None,
        description: "Low-resource Moonshine Voice streaming ASR model assembled from native C API component files",
        archive_required_files: None,
        component_required_files: Some(MOONSHINE_STREAMING_REQUIRED_FILES),
    },
    ModelDef {
        name: "Moonshine Small Streaming (English)",
        filename: MOONSHINE_SMALL_STREAMING_EN,
        url: MOONSHINE_SMALL_STREAMING_EN_URL,
        expected_size: None,
        description: "Default Moonshine Voice streaming ASR model assembled from native C API component files",
        archive_required_files: None,
        component_required_files: Some(MOONSHINE_STREAMING_REQUIRED_FILES),
    },
    ModelDef {
        name: "Moonshine Medium Streaming (English)",
        filename: MOONSHINE_MEDIUM_STREAMING_EN,
        url: MOONSHINE_MEDIUM_STREAMING_EN_URL,
        expected_size: None,
        description: "Higher-accuracy Moonshine Voice streaming ASR model assembled from native C API component files",
        archive_required_files: None,
        component_required_files: Some(MOONSHINE_STREAMING_REQUIRED_FILES),
    },
    ModelDef {
        name: "Laya English",
        filename: LAYA_ENGLISH,
        url: LAYA_ENGLISH_URL,
        expected_size: None,
        description: "Local typed decisions with the ModernBERT-large encoder and decision head",
        archive_required_files: None,
        component_required_files: Some(LAYA_BUNDLE_FILES),
    },
    ModelDef {
        name: "Laya Multilingual",
        filename: LAYA_MULTILINGUAL,
        url: LAYA_MULTILINGUAL_URL,
        expected_size: None,
        description: "Local multilingual typed decisions using the hosted FP32 mmBERT checkpoint",
        archive_required_files: None,
        component_required_files: Some(LAYA_MULTILINGUAL_FILES),
    },
    ModelDef {
        name: "Decision 3.0 edge (0.6B)",
        filename: "d3-edge",
        url: D3_EDGE_URL,
        expected_size: None,
        description: "Local typed decisions with the d3-edge Qwen3.5 encoder and answer-code readout",
        archive_required_files: None,
        component_required_files: Some(D3_INDEXED_FILES),
    },
    ModelDef {
        name: "Decision 3.0 lite (0.8B)",
        filename: "d3-lite",
        url: D3_LITE_URL,
        expected_size: None,
        description: "Local typed decisions with the d3-lite Qwen3.5 encoder and answer-code readout",
        archive_required_files: None,
        component_required_files: Some(D3_INDEXED_FILES),
    },
    ModelDef {
        name: "Decision 3.0 nano (2B)",
        filename: "d3-nano",
        url: D3_NANO_URL,
        expected_size: None,
        description: "Local typed decisions with the d3-nano Qwen3.5 encoder and answer-code readout",
        archive_required_files: None,
        component_required_files: Some(D3_NANO_FILES),
    },
    ModelDef {
        name: "Decision 3.0 mini (4B)",
        filename: "d3-mini",
        url: D3_MINI_URL,
        expected_size: None,
        description: "Local typed decisions with the d3-mini Qwen3.5 encoder and answer-code readout",
        archive_required_files: None,
        component_required_files: Some(D3_MINI_FILES),
    },
    #[cfg(feature = "decision-clef")]
    ModelDef {
        name: "Clef-flash (9B)",
        filename: "clef-flash",
        url: CLEF_FLASH_URL,
        expected_size: None,
        description: "Local typed decisions with the Clef-flash Qwen3.5-9B backbone and joint schema head (about 19 GB)",
        archive_required_files: None,
        component_required_files: Some(CLEF_FLASH_FILES),
    },
    // --- Clustering diarization (ADR-0017 / B16, `diarization-clustering`) ---
    ModelDef {
        name: "Pyannote Segmentation 3.0 (Clustering Diarization)",
        filename: DIAR_SEG_PYANNOTE_DIR,
        url: DIAR_SEG_PYANNOTE_URL,
        // No published SHA/size; the archive verifier only checks the required
        // files exist, so size verification is irrelevant for the archive itself.
        expected_size: None,
        description: "Speaker-segmentation model for unbounded clustering diarization (pyannote-3.0, MIT)",
        archive_required_files: Some(DIAR_SEG_PYANNOTE_REQUIRED_FILES),
        component_required_files: None,
    },
    ModelDef {
        name: "NeMo TitaNet-small (Speaker Embedding)",
        filename: DIAR_EMB_TITANET_FILENAME,
        url: DIAR_EMB_TITANET_URL,
        // No published size — verifier falls back to a non-empty check.
        expected_size: None,
        description: "Speaker-embedding model for unbounded clustering diarization (NeMo TitaNet-small, 16 kHz, dim 192)",
        archive_required_files: None,
        component_required_files: None,
    },
];

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Information about a downloadable model.
#[derive(Debug, Clone, Serialize)]
pub struct ModelInfo {
    pub name: String,
    pub filename: String,
    pub url: String,
    pub size_bytes: Option<u64>,
    pub is_downloaded: bool,
    pub is_valid: bool,
    pub local_path: Option<String>,
    pub description: String,
}

/// Progress event payload emitted during model downloads.
///
/// `total_bytes` is `0` when the server didn't send a `Content-Length` header
/// — the frontend must treat that as "unknown" and skip ETA computation.
/// `elapsed_ms` measures wall time from the start of the download so the
/// frontend can compute a running ETA.
#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    /// Stable identifier — the model filename (e.g. `ggml-small.en.bin`).
    pub model_id: String,
    /// Human-readable name kept for display-side consumers that already key
    /// off the friendly name (legacy compatibility).
    pub model_name: String,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
    pub percent: f32,
    /// One of: "downloading", "complete", "error"
    pub status: String,
}

/// Readiness state for a single model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ModelReadiness {
    Ready,
    NotDownloaded,
    /// File exists but wrong size (possibly corrupt or incomplete).
    Invalid,
}

/// Aggregated status of all required models.
#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub whisper: ModelReadiness,
    pub llm: ModelReadiness,
    pub sortformer: ModelReadiness,
}

// ---------------------------------------------------------------------------
// Directory resolution (G6)
// ---------------------------------------------------------------------------

/// Resolve the managed models directory without creating it on disk.
///
/// Read-only paths (transcription startup, model/provider readiness, local
/// model lookup, and deletion) use this so a read-only app-data directory that
/// does not yet have a `models` child does not block cloud-only sessions or
/// readiness queries, while still failing closed when the app-data root itself
/// cannot be resolved.
pub fn resolve_models_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    Ok(crate::storage_roots::models_root(app)?)
}

/// Resolve the managed models directory and create it on first use.
pub fn get_models_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let dir = resolve_models_dir(app)?;
    fs::create_dir_all(&dir)
        .map_err(|error| format!("Could not create the models directory: {}", error.kind()))?;
    Ok(dir)
}

/// Construct a backend using the same app-data model root as ASR and LLMs.
pub fn create_decision_engine(
    app: &AppHandle,
    id: &str,
    execution_provider: audio_graph_decision_engine::ExecutionProvider,
    allow_large_choice_sets: bool,
) -> Result<
    std::sync::Arc<dyn audio_graph_decision_engine::DecisionEngine>,
    audio_graph_decision_engine::DecisionError,
> {
    let models_dir = resolve_models_dir(app).map_err(|error| {
        log::warn!("{error}");
        audio_graph_decision_engine::DecisionError::Internal
    })?;
    let mut config = audio_graph_decision_engine::EngineConfig::new(models_dir);
    config.execution_provider = execution_provider;
    config.allow_large_choice_sets = allow_large_choice_sets;
    #[cfg_attr(
        not(any(feature = "decision-d3", feature = "decision-clef")),
        allow(unused_mut)
    )]
    let mut registry = audio_graph_decision_engine::EngineRegistry::default();
    #[cfg(feature = "decision-d3")]
    audio_graph_decision_engine::d3::register(&mut registry);
    #[cfg(feature = "decision-clef")]
    audio_graph_decision_engine::clef::register(&mut registry);
    registry.create(id, &config)
}

/// Route pins and readiness share the model manager's download definitions.
pub(crate) fn decision_model_metadata(id: &str) -> Option<(&'static str, &'static [&'static str])> {
    MODELS
        .iter()
        .find(|model| model.filename == id)
        .and_then(|model| {
            model
                .component_required_files
                .map(|files| (model.url, files))
        })
}

pub(crate) fn decision_model_cached(models_dir: &Path, id: &str) -> bool {
    MODELS
        .iter()
        .find(|model| model.filename == id)
        .is_some_and(|model| model_exists_and_is_valid(&models_dir.join(id), model).1)
}

/// Directory layouts `Model::load` reads for a Laya checkpoint: the `export/` bundle (`laya.onnx` with
/// external data and `laya_config.json`, what `multilingual.py` writes) and, for multilingual, the hosted
/// repository layout its model-manager entry downloads.
fn laya_layouts(checkpoint: &str) -> Option<&'static [&'static [&'static str]]> {
    match checkpoint {
        LAYA_ENGLISH => Some(&[LAYA_BUNDLE_FILES]),
        LAYA_MULTILINGUAL => Some(&[LAYA_MULTILINGUAL_FILES, LAYA_BUNDLE_FILES]),
        _ => None,
    }
}

/// Whether `path` holds a Laya bundle in a layout other than the one the model manager downloads (an
/// imported multilingual `export/` bundle). It is valid as is, so a download must not replace it.
fn is_imported_laya_layout(path: &Path, filename: &str, hosted: Option<&[&str]>) -> bool {
    laya_layouts(filename).is_some_and(|layouts| {
        layouts
            .iter()
            .any(|files| Some(*files) != hosted && verify_archive_dir(path, files))
    })
}

/// Serializes Laya imports: the single-instance app then owns every `.importing` directory it finds.
static LAYA_IMPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Install a one-off exported checkpoint without introducing another cache.
pub fn install_laya_bundle(
    app: &AppHandle,
    checkpoint: &str,
    source: &Path,
) -> Result<PathBuf, String> {
    install_laya_bundle_into(&get_models_dir(app)?, checkpoint, source)
}

fn install_laya_bundle_into(
    root: &Path,
    checkpoint: &str,
    source: &Path,
) -> Result<PathBuf, String> {
    let layouts = laya_layouts(checkpoint).ok_or("Unknown Laya checkpoint")?;
    let files = layouts
        .iter()
        .copied()
        .find(|files| verify_archive_dir(source, files))
        .ok_or("Laya export is missing required non-empty bundle files")?;
    // Held from the target check to the final rename so no import removes another's staging directory.
    let _import = LAYA_IMPORT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target = root.join(checkpoint);
    if target.exists() {
        return Err(
            "Model already exists; delete it explicitly before importing a replacement".into(),
        );
    }
    let staging = root.join(format!("{checkpoint}.importing"));
    // Imports are serialized, so a leftover staging directory is a killed import's; remove it.
    if staging.exists() {
        remove_path(&staging)?;
    }
    fs::create_dir(&staging).map_err(|e| format!("Failed to create import directory: {e}"))?;
    let result = (|| {
        for component in files {
            let destination = staging.join(component);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create bundle directory: {e}"))?;
            }
            fs::copy(source.join(component), destination)
                .map_err(|e| format!("Failed to copy bundle component: {e}"))?;
        }
        fs::rename(&staging, &target).map_err(|e| format!("Failed to install Laya bundle: {e}"))?;
        Ok(target)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
}

// ---------------------------------------------------------------------------
// Verification (G5)
// ---------------------------------------------------------------------------

/// Verify a model file exists and has approximately the expected size.
///
/// Returns `true` if the file exists, is non-empty, and (if an expected size
/// is given) is within 1% of the expected size.
fn verify_model_file(path: &Path, expected_size: Option<u64>) -> bool {
    if let Ok(metadata) = fs::metadata(path) {
        let size = metadata.len();
        if size == 0 {
            return false;
        }
        if let Some(expected) = expected_size {
            let tolerance = expected / 100; // 1%
            size >= expected.saturating_sub(tolerance) && size <= expected + tolerance
        } else {
            true // No expected size, just check non-empty
        }
    } else {
        false
    }
}

/// Verify an extracted archive directory contains all of `required_files`,
/// each present as a **non-empty** regular file.
///
/// A zero-byte `model.onnx` / `tokens.txt` is a corrupt extraction (e.g. a
/// truncated/interrupted unpack), not a ready model — `is_file()` alone would
/// wave it through and defer the failure to runtime model load. We require a
/// positive byte length so `list_models` never reports such a directory ready.
fn verify_archive_dir(path: &Path, required_files: &[&str]) -> bool {
    path.is_dir()
        && required_files.iter().all(|file| {
            fs::metadata(path.join(file))
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false)
        })
}

fn component_digest_matches(path: &Path, expected: &str) -> bool {
    let mut expected_bytes = [0_u8; 32];
    if hex::decode_to_slice(expected, &mut expected_bytes).is_err() {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65_536];
    loop {
        match std::io::Read::read(&mut file, &mut buffer) {
            Ok(0) => break,
            Ok(count) => digest.update(&buffer[..count]),
            Err(_) => return false,
        }
    }
    digest.finalize()[..] == expected_bytes
}

pub fn silero_vad_valid(path: &Path) -> bool {
    verify_model_file(path, Some(SILERO_VAD_SIZE))
        && component_digest_matches(path, SILERO_VAD_SHA256)
}

fn verify_bare_model(path: &Path, filename: &str, expected_size: Option<u64>) -> bool {
    #[cfg(feature = "embed-onnx")]
    {
        use audio_graph_local_compute::embed::*;
        let pin = match filename {
            WEIGHTS_FILE => Some(WEIGHTS_SHA256),
            TOKENIZER_FILE => Some(TOKENIZER_SHA256),
            _ => None,
        };
        if let Some(pin) = pin {
            return verify_model_file(path, expected_size) && component_digest_matches(path, pin);
        }
    }
    if filename == SILERO_VAD_FILENAME {
        silero_vad_valid(path)
    } else {
        verify_model_file(path, expected_size)
    }
}

fn model_exists_and_is_valid(path: &Path, def: &ModelDef) -> (bool, bool) {
    if let Some(required) = def.archive_required_files {
        let exists = path.exists();
        return (exists, exists && verify_archive_dir(path, required));
    }
    if let Some(required) = def.component_required_files {
        let exists = path.exists();
        // An imported Laya export is installed even though it is not the downloaded layout.
        let valid = verify_archive_dir(path, required)
            || is_imported_laya_layout(path, def.filename, def.component_required_files);
        return (exists, exists && valid);
    }

    let exists = path.exists();
    (
        exists,
        exists && verify_bare_model(path, def.filename, def.expected_size),
    )
}

/// Check readiness of a single model file.
fn check_model_readiness(
    models_dir: &Path,
    filename: &str,
    expected_size: Option<u64>,
) -> ModelReadiness {
    let path = models_dir.join(filename);
    if !path.exists() {
        ModelReadiness::NotDownloaded
    } else if verify_model_file(&path, expected_size) {
        ModelReadiness::Ready
    } else {
        ModelReadiness::Invalid
    }
}

/// Readiness of the Sortformer diarization ONNX asset at `models_dir`, using
/// the same size-tolerance verification `get_model_status` uses — NOT a bare
/// existence check (audio-graph-586b).
///
/// `speech::make_diarization_config` used to select the Sortformer backend
/// via `sortformer_path.exists()` alone: a truncated download or an
/// interrupted extraction would still pass `.exists()`, get handed to the
/// ONNX loader, and fail there with no honest degradation reported anywhere.
/// Routing through the exact same `verify_model_file` check `get_model_status`
/// uses makes the two paths agree: a file this function calls `Ready` is a
/// file `list_models`/`get_model_status` would also call ready, and a corrupt
/// or wrong-sized file is honestly `Invalid`, not silently accepted.
///
/// (Review follow-up, not this ticket's own finding: an earlier revision of
/// this comment claimed the pinned upstream URL had "silently started
/// serving a different-sized file" — re-verified against the live repo's
/// commit history and that is false; the file has been served at its current
/// size since its one and only upload. See `SORTFORMER_EXPECTED_SIZE`'s doc
/// comment for the corrected provenance.)
pub fn sortformer_readiness(models_dir: &Path) -> ModelReadiness {
    check_model_readiness(
        models_dir,
        SORTFORMER_MODEL_FILENAME,
        Some(SORTFORMER_EXPECTED_SIZE),
    )
}

// ---------------------------------------------------------------------------
// Status (G1)
// ---------------------------------------------------------------------------

/// Get the readiness status of all known models.
pub fn get_model_status(app: &AppHandle) -> Result<ModelStatus, String> {
    let dir = resolve_models_dir(app)?;
    Ok(ModelStatus {
        whisper: check_model_readiness(&dir, WHISPER_MODEL_SMALL_EN, Some(487_654_400)),
        llm: check_model_readiness(&dir, LLM_MODEL_FILENAME, Some(LLM_EXPECTED_SIZE)),
        sortformer: check_model_readiness(
            &dir,
            SORTFORMER_MODEL_FILENAME,
            Some(SORTFORMER_EXPECTED_SIZE),
        ),
    })
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// List all known models and their download/validation status.
pub fn list_models(app: &AppHandle) -> Result<Vec<ModelInfo>, String> {
    let models_dir = resolve_models_dir(app)?;

    Ok(MODELS
        .iter()
        .map(|def| {
            let path = models_dir.join(def.filename);
            let (exists, valid) = model_exists_and_is_valid(&path, def);
            ModelInfo {
                name: def.name.to_string(),
                filename: def.filename.to_string(),
                url: def.url.to_string(),
                size_bytes: def.expected_size,
                is_downloaded: exists,
                is_valid: valid,
                local_path: if exists {
                    Some(path.to_string_lossy().to_string())
                } else {
                    None
                },
                description: def.description.to_string(),
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------

/// Time-based gate that limits how often progress events are emitted.
///
/// A byte-count heuristic ("emit every 1 MB") is unreliable: fast links can
/// exceed 1 MB/tick but slow links may crawl for many seconds without ever
/// hitting the threshold, so the UI goes silent. Gating on wall time gives
/// the frontend a steady cadence regardless of throughput.
struct ProgressThrottle {
    interval: Duration,
    last_emit: Option<Instant>,
}

impl ProgressThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_emit: None,
        }
    }

    /// Returns true if enough time has elapsed since the previous emit (or if
    /// no emit has happened yet). Records `now` as the most recent emit when
    /// it returns true.
    fn should_emit(&mut self, now: Instant) -> bool {
        let emit = match self.last_emit {
            None => true,
            Some(last) => now.duration_since(last) >= self.interval,
        };
        if emit {
            self.last_emit = Some(now);
        }
        emit
    }
}

/// Compute the progress percent from byte counters. Returns `0.0` when
/// `total` is `0` (unknown size) — the frontend renders "N MB" instead of a
/// percentage in that case.
fn compute_percent(downloaded: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        (downloaded as f32 / total as f32) * 100.0
    }
}

/// Build a `DownloadProgress` snapshot. Extracted so the payload shape can be
/// unit-tested without touching the HTTP or Tauri layers.
fn build_progress(
    def: &ModelDef,
    downloaded: u64,
    total: u64,
    elapsed: Duration,
    status: &str,
) -> DownloadProgress {
    DownloadProgress {
        model_id: def.filename.to_string(),
        model_name: def.name.to_string(),
        bytes_downloaded: downloaded,
        total_bytes: total,
        elapsed_ms: elapsed.as_millis() as u64,
        percent: compute_percent(downloaded, total),
        status: status.to_string(),
    }
}

// Archive extraction, hashing existing files, and recursive removal can take
// substantial time. Release the blocking slot before awaiting the network.
async fn download_disk_work<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("Download task failed: {e}"))?
}

async fn create_download_file(
    path: &Path,
) -> std::io::Result<tokio::io::BufWriter<tokio::fs::File>> {
    // Batch the 8 KiB progress reads into fewer blocking-pool file writes.
    let file = tokio::fs::File::create(path).await?;
    Ok(tokio::io::BufWriter::with_capacity(64 * 1024, file))
}

async fn valid_downloaded_file(path: &Path, def: &ModelDef<'_>) -> Result<bool, String> {
    let path = path.to_owned();
    let filename = def.filename;
    let size = def.expected_size;
    download_disk_work(move || Ok(verify_bare_model(&path, filename, size))).await
}

async fn remove_download_path(path: &Path) -> Result<(), String> {
    let path = path.to_owned();
    download_disk_work(move || remove_path(&path)).await
}

async fn valid_download_directory(
    path: &Path,
    required: &'static [&'static str],
) -> Result<bool, String> {
    let path = path.to_owned();
    download_disk_work(move || Ok(verify_archive_dir(&path, required))).await
}

async fn component_download_is_cached(
    target: &Path,
    def: &ModelDef<'_>,
    required: &'static [&'static str],
    hashes: &[(&str, &str)],
) -> Result<bool, String> {
    let target = target.to_owned();
    let filename = def.filename;
    let hosted = def.component_required_files;
    let files: Vec<_> = hashes
        .iter()
        .map(|(name, hash)| (target.join(name), hash.to_string()))
        .collect();
    download_disk_work(move || {
        // Preserve an imported export bundle even if its layout differs from the hosted files.
        Ok(is_imported_laya_layout(&target, filename, hosted)
            || (verify_archive_dir(&target, required)
                && files
                    .iter()
                    .all(|(path, hash)| component_digest_matches(path, hash))))
    })
    .await
}

/// Download a model file by filename with progress reporting via Tauri events.
///
/// Looks up the model definition by filename. If the file already exists and
/// is valid, returns its path immediately. Otherwise performs an HTTP
/// download on the shared runtime, emitting `model-download-progress` events at most once per
/// second (plus a final event on completion or error). Each event includes
/// `elapsed_ms` so the frontend can compute `(total - downloaded) * elapsed /
/// downloaded` as an ETA.
pub async fn download_model(app: &AppHandle, filename: &str) -> Result<String, String> {
    use tauri::Emitter;

    let def = MODELS
        .iter()
        .find(|m| m.filename == filename)
        .ok_or_else(|| format!("Unknown model filename: {}", filename))?;

    let handle = app.clone();
    let models_dir = download_disk_work(move || get_models_dir(&handle)).await?;
    let target_path = models_dir.join(filename);

    if let Some(required) = def.component_required_files {
        return download_component_directory_model(app, def, required, &models_dir, &target_path)
            .await;
    }

    if let Some(required) = def.archive_required_files {
        return download_archive_model(app, def, required, &models_dir, &target_path).await;
    }

    download_bare_model(def, &models_dir, |progress| {
        let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, progress);
    })
    .await
}

async fn download_bare_model(
    def: &ModelDef<'_>,
    models_dir: &Path,
    mut emit_progress: impl FnMut(&DownloadProgress),
) -> Result<String, String> {
    let filename = def.filename;
    let target_path = models_dir.join(filename);
    if valid_downloaded_file(&target_path, def).await? {
        return Ok(target_path.to_string_lossy().to_string());
    }

    // Keep the existing entry, including a symlink with an unavailable target,
    // until the verified file can replace it in one rename.
    // Download to a sibling `.download` temp file and rename onto `target_path`
    // only AFTER verification (P3). Writing straight to `target_path` means a
    // kill mid-download leaves a truncated file that, for `expected_size:None`
    // models, passes `verify_model_file` and is reported ready. The archive
    // path already uses this temp+rename idiom; mirror it here.
    let download_path = models_dir.join(format!("{filename}.download"));
    let _ = tokio::fs::remove_file(&download_path).await;

    let client = build_download_client();
    let response = client
        .get(def.url)
        .await
        .map_err(|e| format!("Download failed: {}", e))?
        // A 404/403/HTML error page would otherwise stream into the file and
        // (for `expected_size:None` models) pass verification as a ready model
        // (P1). Reject any non-2xx status immediately.
        .error_for_status()
        .map_err(|e| format!("Download failed: {}", e))?;

    // `content_length()` is `None` when the server omits `Content-Length`.
    // We encode that as `0` on the wire so the payload type stays a plain
    // `u64` and the frontend can branch on `total_bytes === 0`.
    let total_size = response.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;

    let mut file = create_download_file(&download_path)
        .await
        .map_err(|e| format!("Failed to create file: {}", e))?;

    let mut reader = response;
    let mut buffer = vec![0u8; 8192];

    let start = Instant::now();
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);

    loop {
        let bytes_read = match reader.read(&mut buffer).await {
            Ok(n) => n,
            Err(e) => {
                let err_msg = format!("Read error: {}", e);
                drop(file);
                let _ = tokio::fs::remove_file(&download_path).await;
                let progress =
                    build_progress(def, downloaded, total_size, start.elapsed(), "error");
                emit_progress(&progress);
                return Err(err_msg);
            }
        };
        if bytes_read == 0 {
            break;
        }

        file.write_all(&buffer[..bytes_read])
            .await
            .map_err(|e| format!("Write error: {}", e))?;

        downloaded += bytes_read as u64;

        if throttle.should_emit(Instant::now()) {
            let progress =
                build_progress(def, downloaded, total_size, start.elapsed(), "downloading");
            emit_progress(&progress);
        }
    }
    // Finish buffered writes before checking the file size and digest.
    file.flush()
        .await
        .map_err(|e| format!("Write error: {e}"))?;
    drop(file);

    if !valid_downloaded_file(&download_path, def).await? {
        let actual_size = tokio::fs::metadata(&download_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let _ = tokio::fs::remove_file(&download_path).await;
        let err_msg = format!(
            "Download verification failed for '{}': got {} bytes, expected ~{:?} bytes",
            filename, actual_size, def.expected_size
        );
        let progress = build_progress(def, downloaded, total_size, start.elapsed(), "error");
        emit_progress(&progress);
        return Err(err_msg);
    }

    // Atomic install: rename the verified temp file onto the canonical path so
    // a concurrent reader never observes a partial file under `target_path`.
    if let Err(e) = tokio::fs::rename(&download_path, &target_path).await {
        let _ = tokio::fs::remove_file(&download_path).await;
        return Err(format!("Failed to install downloaded model: {e}"));
    }

    let progress = build_progress(def, downloaded, total_size, start.elapsed(), "complete");
    // Force percent=100 on completion even if the server misreported total.
    let progress = DownloadProgress {
        percent: 100.0,
        ..progress
    };
    emit_progress(&progress);

    Ok(target_path.to_string_lossy().to_string())
}

/// Download + extract a `.tar.bz2` model archive into a directory named
/// `def.filename`, verifying it contains all `required_files`. Generalizes the
/// original Zipformer-only path so the Zipformer ASR model and the pyannote
/// diarization segmentation model (ADR-0017) share one implementation.
async fn download_archive_model(
    app: &AppHandle,
    def: &ModelDef<'_>,
    required_files: &'static [&'static str],
    models_dir: &Path,
    target_path: &Path,
) -> Result<String, String> {
    use tauri::Emitter;

    if valid_download_directory(target_path, required_files).await? {
        return Ok(target_path.to_string_lossy().to_string());
    }

    if tokio::fs::try_exists(target_path).await.unwrap_or(false) {
        remove_download_path(target_path).await?;
    }

    let archive_path = models_dir.join(format!("{}.tar.bz2.download", def.filename));
    let _ = tokio::fs::remove_file(&archive_path).await;

    let client = build_download_client();
    let response = client
        .get(def.url)
        .await
        .map_err(|e| format!("Download failed: {}", e))?
        // Reject 404/403/HTML error pages before they stream into the archive
        // file (P1): a non-2xx body would otherwise be handed to the bzip2/tar
        // decoder and fail with an opaque "Failed to extract archive" error
        // instead of a clear HTTP-status message.
        .error_for_status()
        .map_err(|e| format!("Download failed: {}", e))?;

    let total_size = response.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut file = create_download_file(&archive_path)
        .await
        .map_err(|e| format!("Failed to create archive: {}", e))?;
    let mut reader = response;
    let mut buffer = vec![0u8; 8192];

    let start = Instant::now();
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);

    loop {
        let bytes_read = match reader.read(&mut buffer).await {
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&archive_path).await;
                let progress =
                    build_progress(def, downloaded, total_size, start.elapsed(), "error");
                let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, &progress);
                return Err(format!("Read error: {}", e));
            }
        };
        if bytes_read == 0 {
            break;
        }

        file.write_all(&buffer[..bytes_read])
            .await
            .map_err(|e| format!("Write error: {}", e))?;
        downloaded += bytes_read as u64;

        if throttle.should_emit(Instant::now()) {
            let progress =
                build_progress(def, downloaded, total_size, start.elapsed(), "downloading");
            let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, &progress);
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Write error: {e}"))?;
    drop(file);

    let name = def.filename;
    let archive = archive_path.clone();
    let root = models_dir.to_owned();
    let target = target_path.to_owned();
    download_disk_work(move || extract_archive(name, required_files, &archive, &root, &target))
        .await?;
    let _ = tokio::fs::remove_file(&archive_path).await;

    if !valid_download_directory(target_path, required_files).await? {
        let progress = build_progress(def, downloaded, total_size, start.elapsed(), "error");
        let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, &progress);
        return Err(format!(
            "Model extraction did not produce required files in '{}'",
            target_path.display()
        ));
    }

    let progress = DownloadProgress {
        percent: 100.0,
        ..build_progress(def, downloaded, total_size, start.elapsed(), "complete")
    };
    let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, &progress);

    Ok(target_path.to_string_lossy().to_string())
}

async fn download_component_directory_model(
    app: &AppHandle,
    def: &ModelDef<'_>,
    required_files: &'static [&'static str],
    models_dir: &Path,
    target_path: &Path,
) -> Result<String, String> {
    use tauri::Emitter;
    let hashes = if def.filename == LAYA_MULTILINGUAL {
        LAYA_MULTILINGUAL_HASHES
    } else {
        &[]
    };
    download_component_directory(
        def,
        required_files,
        hashes,
        models_dir,
        target_path,
        |progress| {
            let _ = app.emit(MODEL_DOWNLOAD_PROGRESS, progress);
        },
    )
    .await
}

async fn download_component_directory(
    def: &ModelDef<'_>,
    required_files: &'static [&'static str],
    expected_hashes: &[(&str, &str)],
    models_dir: &Path,
    target_path: &Path,
    mut emit_progress: impl FnMut(&DownloadProgress),
) -> Result<String, String> {
    if !expected_hashes.is_empty()
        && !required_files
            .iter()
            .all(|name| expected_hashes.iter().any(|(file, _)| file == name))
    {
        return Err("Model component SHA-256 metadata is incomplete".into());
    }

    if component_download_is_cached(target_path, def, required_files, expected_hashes).await? {
        return Ok(target_path.to_string_lossy().to_string());
    }

    if tokio::fs::try_exists(target_path).await.unwrap_or(false) {
        remove_download_path(target_path).await?;
    }

    let install_dir = models_dir.join(format!("{}.downloading", def.filename));
    if tokio::fs::try_exists(&install_dir).await.unwrap_or(false) {
        remove_download_path(&install_dir).await?;
    }
    tokio::fs::create_dir_all(&install_dir)
        .await
        .map_err(|e| format!("Failed to create model component directory: {}", e))?;

    let client = build_download_client();
    let mut downloaded_total = 0_u64;
    let mut expected_total = 0_u64;
    let start = Instant::now();
    let mut throttle = ProgressThrottle::new(PROGRESS_EMIT_INTERVAL);
    let base_url = def.url.trim_end_matches('/');

    for component in required_files {
        let expected_digest = expected_hashes
            .iter()
            .find(|(name, _)| name == component)
            .map(|(_, expected)| {
                let mut bytes = [0_u8; 32];
                hex::decode_to_slice(expected, &mut bytes)
                    .map_err(|_| "Invalid model component SHA-256 metadata".to_string())?;
                Ok::<_, String>(bytes)
            })
            .transpose()?;
        let mut digest = expected_digest.as_ref().map(|_| Sha256::new());
        let component_url = format!("{}/{}", base_url, component);
        let component_path = install_dir.join(component);
        let component_tmp_path = install_dir.join(format!("{}.download", component));
        if let Some(parent) = component_tmp_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create model component directory: {}", e))?;
        }
        let _ = tokio::fs::remove_file(&component_tmp_path).await;

        let response = match client
            .get(&component_url)
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(response) => response,
            Err(error) => {
                let _ = remove_download_path(&install_dir).await;
                let progress = build_progress(
                    def,
                    downloaded_total,
                    expected_total,
                    start.elapsed(),
                    "error",
                );
                emit_progress(&progress);
                return Err(format!(
                    "Download failed for model component '{}': {}",
                    component, error
                ));
            }
        };

        let content_length = response.content_length().unwrap_or(0);
        expected_total = expected_total.saturating_add(content_length);
        let mut file = create_download_file(&component_tmp_path)
            .await
            .map_err(|e| format!("Failed to create component file: {}", e))?;
        let mut reader = response;
        let mut buffer = vec![0u8; 8192];

        loop {
            let bytes_read = match reader.read(&mut buffer).await {
                Ok(n) => n,
                Err(error) => {
                    drop(file);
                    let _ = remove_download_path(&install_dir).await;
                    let progress = build_progress(
                        def,
                        downloaded_total,
                        expected_total,
                        start.elapsed(),
                        "error",
                    );
                    emit_progress(&progress);
                    return Err(format!(
                        "Read error for model component '{}': {}",
                        component, error
                    ));
                }
            };
            if bytes_read == 0 {
                break;
            }

            file.write_all(&buffer[..bytes_read])
                .await
                .map_err(|e| format!("Write error for component '{}': {}", component, e))?;
            if let Some(digest) = &mut digest {
                digest.update(&buffer[..bytes_read]);
            }
            downloaded_total = downloaded_total.saturating_add(bytes_read as u64);

            if throttle.should_emit(Instant::now()) {
                let progress = build_progress(
                    def,
                    downloaded_total,
                    expected_total,
                    start.elapsed(),
                    "downloading",
                );
                emit_progress(&progress);
            }
        }
        file.flush()
            .await
            .map_err(|e| format!("Write error for component '{component}': {e}"))?;
        drop(file);
        let digest_valid = match (digest, expected_digest) {
            (Some(actual), Some(expected)) => actual.finalize()[..] == expected,
            (None, None) => true,
            _ => false,
        };

        let nonempty = tokio::fs::metadata(&component_tmp_path)
            .await
            .is_ok_and(|m| m.len() > 0);
        if !nonempty || !digest_valid {
            let _ = remove_download_path(&install_dir).await;
            let progress = build_progress(
                def,
                downloaded_total,
                expected_total,
                start.elapsed(),
                "error",
            );
            emit_progress(&progress);
            return Err(format!(
                "Download size/SHA-256 verification failed for model component '{}'",
                component
            ));
        }

        if let Err(e) = tokio::fs::rename(&component_tmp_path, &component_path).await {
            let _ = remove_download_path(&install_dir).await;
            return Err(format!(
                "Failed to install model component '{}': {}",
                component, e
            ));
        }
    }

    if !valid_download_directory(&install_dir, required_files).await? {
        let _ = remove_download_path(&install_dir).await;
        let progress = build_progress(
            def,
            downloaded_total,
            expected_total,
            start.elapsed(),
            "error",
        );
        emit_progress(&progress);
        return Err(format!(
            "Component download did not produce required files: {}",
            required_files.join(", ")
        ));
    }

    tokio::fs::rename(&install_dir, target_path)
        .await
        .map_err(|e| format!("Failed to install model directory: {}", e))?;

    let progress = DownloadProgress {
        percent: 100.0,
        ..build_progress(
            def,
            downloaded_total,
            expected_total,
            start.elapsed(),
            "complete",
        )
    };
    emit_progress(&progress);

    Ok(target_path.to_string_lossy().to_string())
}

fn extract_archive(
    model_dir_name: &str,
    required_files: &[&str],
    archive_path: &Path,
    models_dir: &Path,
    target_path: &Path,
) -> Result<(), String> {
    let extract_dir = models_dir.join(format!("{}.extracting", model_dir_name));
    if extract_dir.exists() {
        remove_path(&extract_dir)?;
    }
    fs::create_dir_all(&extract_dir).map_err(|e| format!("Failed to create extract dir: {}", e))?;

    let archive_file =
        fs::File::open(archive_path).map_err(|e| format!("Failed to open archive: {}", e))?;
    let decoder = bzip2::read::BzDecoder::new(archive_file);
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(&extract_dir)
        .map_err(|e| format!("Failed to extract archive: {}", e))?;

    let model_root = find_archive_model_root(&extract_dir, required_files).ok_or_else(|| {
        format!(
            "Archive did not contain required files: {}",
            required_files.join(", ")
        )
    })?;

    if target_path.exists() {
        remove_path(target_path)?;
    }
    fs::rename(&model_root, target_path)
        .map_err(|e| format!("Failed to install extracted model: {}", e))?;

    if extract_dir.exists() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    Ok(())
}

/// Recursively locate the directory inside an extracted archive tree that holds
/// every `required_files` entry (archives often nest the model under a
/// release-named subdirectory).
fn find_archive_model_root(path: &Path, required_files: &[&str]) -> Option<PathBuf> {
    if verify_archive_dir(path, required_files) {
        return Some(path.to_path_buf());
    }

    let entries = fs::read_dir(path).ok()?;
    for entry in entries.flatten() {
        let child = entry.path();
        if child.is_dir()
            && let Some(found) = find_archive_model_root(&child, required_files)
        {
            return Some(found);
        }
    }
    None
}

fn remove_path(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|e| format!("Failed to remove directory '{}': {}", path.display(), e))
    } else {
        fs::remove_file(path)
            .map_err(|e| format!("Failed to remove file '{}': {}", path.display(), e))
    }
}

// ---------------------------------------------------------------------------
// Deletion
// ---------------------------------------------------------------------------

/// Delete a downloaded model file
pub fn delete_model(app: &AppHandle, filename: &str) -> Result<String, String> {
    // Validate filename - prevent path traversal
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return Err("Invalid filename".to_string());
    }

    let models_dir = resolve_models_dir(app)?;
    let model_path = models_dir.join(filename);

    // Verify the file is actually in the models directory
    if !model_path.starts_with(&models_dir) {
        return Err("Invalid model path".to_string());
    }

    if !model_path.exists() {
        return Err(format!("Model file not found: {}", filename));
    }

    remove_path(&model_path).map_err(|e| format!("Failed to delete model: {}", e))?;

    log::info!("Deleted model: {}", filename);
    Ok(format!("Model '{}' deleted successfully", filename))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_emits_first_call_then_gates_until_interval_elapses() {
        // A download loop may iterate thousands of times before 1 s has
        // passed. The throttle must let the first tick through (so the UI
        // shows immediate feedback) and then suppress every follow-up read
        // that arrives inside the same interval.
        let mut throttle = ProgressThrottle::new(Duration::from_millis(1000));
        let start = Instant::now();

        assert!(
            throttle.should_emit(start),
            "first emit must fire so the UI sees progress immediately",
        );

        // A burst of rapid reads inside the interval must all be suppressed.
        for offset_ms in &[1_u64, 10, 100, 500, 999] {
            let t = start + Duration::from_millis(*offset_ms);
            assert!(
                !throttle.should_emit(t),
                "emit at +{}ms should be throttled",
                offset_ms,
            );
        }

        // Once the interval has elapsed, the next tick should fire again.
        let t_after = start + Duration::from_millis(1000);
        assert!(
            throttle.should_emit(t_after),
            "emit at +1000ms must fire — interval boundary is inclusive",
        );

        // And immediately re-gates.
        let t_just_after = start + Duration::from_millis(1001);
        assert!(
            !throttle.should_emit(t_just_after),
            "post-emit tick must be throttled again",
        );
    }

    #[test]
    fn compute_percent_handles_zero_total_as_unknown() {
        // When the server omits Content-Length we serialize total_bytes as
        // `0`. The percent must stay at 0 so the frontend can detect the
        // "unknown size" case and skip ETA rendering instead of showing a
        // garbage division-by-zero bar.
        assert_eq!(compute_percent(0, 0), 0.0);
        assert_eq!(compute_percent(12_345, 0), 0.0);

        // Normal case: halfway through a known-size download.
        assert!((compute_percent(50, 100) - 50.0).abs() < f32::EPSILON);
        assert!((compute_percent(100, 100) - 100.0).abs() < f32::EPSILON);
    }

    #[test]
    fn build_progress_includes_model_id_and_elapsed_ms() {
        // Guards the on-wire shape the frontend depends on: filename as
        // `model_id`, monotonic elapsed_ms, and `total_bytes=0` for unknown.
        let def = &MODELS[0];
        let p = build_progress(def, 1024, 0, Duration::from_millis(250), "downloading");

        assert_eq!(p.model_id, def.filename);
        assert_eq!(p.bytes_downloaded, 1024);
        assert_eq!(p.total_bytes, 0);
        assert_eq!(p.elapsed_ms, 250);
        assert_eq!(p.percent, 0.0);
        assert_eq!(p.status, "downloading");
    }

    #[test]
    fn silero_model_hash_rejects_same_size_wrong_bytes() {
        let path = crate::storage_roots::test_root::process_root().join("wrong-silero-vad.onnx");
        fs::write(&path, vec![0; SILERO_VAD_SIZE as usize]).unwrap();
        assert!(verify_model_file(&path, Some(SILERO_VAD_SIZE)));
        assert!(!silero_vad_valid(&path));
        fs::remove_file(&path).unwrap();
        if let Some(pinned) = std::env::var_os("AG_SILERO_VAD_MODEL") {
            assert!(silero_vad_valid(Path::new(&pinned)));
        }
    }

    #[cfg(feature = "embed-onnx")]
    #[test]
    fn semantic_embeddings_files_reject_same_size_wrong_bytes() {
        use audio_graph_local_compute::embed::*;
        let path =
            crate::storage_roots::test_root::process_root().join("wrong-semantic-tokenizer.json");
        let def = MODELS
            .iter()
            .find(|def| def.filename == TOKENIZER_FILE)
            .unwrap();
        fs::write(&path, vec![0; TOKENIZER_SIZE as usize]).unwrap();
        assert!(verify_model_file(&path, Some(TOKENIZER_SIZE)));
        assert!(!verify_bare_model(&path, def.filename, def.expected_size));
        fs::remove_file(&path).unwrap();
        assert!(
            MODELS
                .iter()
                .any(|def| def.filename == WEIGHTS_FILE && def.expected_size == Some(WEIGHTS_SIZE))
        );
    }

    #[test]
    fn sortformer_readiness_distinguishes_missing_from_corrupt_from_ready() {
        // audio-graph-586b: `speech::make_diarization_config` must consult
        // this (size-verified) readiness, not a bare `.exists()` — a
        // truncated/wrong-sized file on disk must never be waved through as
        // "the neural backend is ready" only to fail inside the ONNX loader
        // with no honest degradation reported anywhere.
        let root = std::env::temp_dir().join(format!(
            "audiograph-sortformer-readiness-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();

        assert_eq!(sortformer_readiness(&root), ModelReadiness::NotDownloaded);

        let path = root.join(SORTFORMER_MODEL_FILENAME);
        fs::write(&path, vec![0u8; 1024]).unwrap(); // far below the expected size
        assert_eq!(sortformer_readiness(&root), ModelReadiness::Invalid);

        // Sparse file: exercises the exact-size branch without allocating or
        // writing real bytes at `SORTFORMER_EXPECTED_SIZE`.
        let file = fs::File::create(&path).unwrap();
        file.set_len(SORTFORMER_EXPECTED_SIZE).unwrap();
        drop(file);
        assert_eq!(sortformer_readiness(&root), ModelReadiness::Ready);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sherpa_zipformer_validation_requires_runtime_files() {
        let root =
            std::env::temp_dir().join(format!("audiograph-sherpa-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();

        for file in SHERPA_ZIPFORMER_REQUIRED_FILES {
            fs::write(root.join(file), b"test").unwrap();
        }

        assert!(verify_archive_dir(&root, SHERPA_ZIPFORMER_REQUIRED_FILES));
        fs::remove_file(root.join("tokens.txt")).unwrap();
        assert!(!verify_archive_dir(&root, SHERPA_ZIPFORMER_REQUIRED_FILES));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn moonshine_streaming_validation_requires_runtime_components() {
        let root = std::env::temp_dir().join(format!(
            "audiograph-moonshine-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();

        for file in MOONSHINE_STREAMING_REQUIRED_FILES {
            fs::write(root.join(file), b"component").unwrap();
        }

        assert!(verify_archive_dir(
            &root,
            MOONSHINE_STREAMING_REQUIRED_FILES
        ));
        fs::remove_file(root.join("streaming_config.json")).unwrap();
        assert!(!verify_archive_dir(
            &root,
            MOONSHINE_STREAMING_REQUIRED_FILES
        ));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn archive_dir_rejects_zero_byte_required_files() {
        // A truncated/interrupted extraction can leave a required file present
        // but zero-length. `is_file()` alone would call that valid and defer
        // the failure to runtime model load; verify_archive_dir must reject it.
        let root = std::env::temp_dir().join(format!(
            "audiograph-archive-empty-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();

        // All required files present and non-empty → valid.
        for file in SHERPA_ZIPFORMER_REQUIRED_FILES {
            fs::write(root.join(file), b"x").unwrap();
        }
        assert!(verify_archive_dir(&root, SHERPA_ZIPFORMER_REQUIRED_FILES));

        // Truncate one required file to zero bytes → must be rejected.
        fs::write(root.join("tokens.txt"), b"").unwrap();
        assert_eq!(fs::metadata(root.join("tokens.txt")).unwrap().len(), 0);
        assert!(
            !verify_archive_dir(&root, SHERPA_ZIPFORMER_REQUIRED_FILES),
            "a zero-byte required file is a corrupt extraction, not ready"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn finds_sherpa_model_root_inside_extracted_archive_tree() {
        let root = std::env::temp_dir().join(format!(
            "audiograph-sherpa-find-test-{}",
            uuid::Uuid::new_v4()
        ));
        let nested = root.join("sherpa-onnx-streaming-zipformer-en-20M-2023-02-17");
        fs::create_dir_all(&nested).unwrap();

        for file in SHERPA_ZIPFORMER_REQUIRED_FILES {
            fs::write(nested.join(file), b"test").unwrap();
        }

        assert_eq!(
            find_archive_model_root(&root, SHERPA_ZIPFORMER_REQUIRED_FILES),
            Some(nested)
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pyannote_segmentation_archive_validation_requires_model_files() {
        // ADR-0017 / B16: the pyannote segmentation archive verifier uses the
        // same archive-dir path as Zipformer but with its own required files.
        let root =
            std::env::temp_dir().join(format!("audiograph-pyannote-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();

        for file in DIAR_SEG_PYANNOTE_REQUIRED_FILES {
            fs::write(root.join(file), b"test").unwrap();
        }
        assert!(verify_archive_dir(&root, DIAR_SEG_PYANNOTE_REQUIRED_FILES));

        // The int8 file we actually load must be among the required files.
        assert!(DIAR_SEG_PYANNOTE_REQUIRED_FILES.contains(&DIAR_SEG_PYANNOTE_FILE));

        fs::remove_file(root.join(DIAR_SEG_PYANNOTE_FILE)).unwrap();
        assert!(!verify_archive_dir(&root, DIAR_SEG_PYANNOTE_REQUIRED_FILES));

        let _ = fs::remove_dir_all(root);
    }

    /// Spawn a one-shot blocking HTTP/1.1 server on an ephemeral port that
    /// answers the first request with `status`/`status_text` and `body`, then
    /// closes. Returns the base URL. Used to prove the download path rejects a
    /// non-2xx error page instead of streaming it into the target file (P1).
    fn spawn_oneshot_http(
        status: u16,
        status_text: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // Drain the request headers so the client's write side doesn't
                // get a RST before it reads our response.
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    fn hashed_component_fixture(url: &str) -> ModelDef<'_> {
        ModelDef {
            name: "Hashed component fixture",
            filename: "hashed-component",
            url,
            expected_size: None,
            description: "Integrity test fixture",
            archive_required_files: None,
            component_required_files: Some(&["tokenizer/tokenizer.json"]),
        }
    }

    #[tokio::test]
    async fn component_hash_failure_never_installs_or_reports_complete() {
        let url = spawn_oneshot_http(200, "OK", "application/octet-stream", "corrupt");
        let def = hashed_component_fixture(&url);
        let root = std::env::temp_dir().join(format!(
            "audiograph-component-hash-{}",
            uuid::Uuid::new_v4()
        ));
        let target = root.join(def.filename);
        let expected = hex::encode(Sha256::digest(b"model-bytes"));
        let hashes = [("tokenizer/tokenizer.json", expected.as_str())];
        let mut statuses = Vec::new();
        let error = download_component_directory(
            &def,
            def.component_required_files.unwrap(),
            &hashes,
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .unwrap_err();
        assert!(error.contains("SHA-256"));
        assert!(!target.exists());
        assert!(!root.join("hashed-component.downloading").exists());
        assert_eq!(statuses.last().map(String::as_str), Some("error"));
        assert!(!statuses.iter().any(|status| status == "complete"));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn component_cache_hash_mismatch_forces_verified_redownload() {
        let url = spawn_oneshot_http(200, "OK", "application/octet-stream", "model-bytes");
        let def = hashed_component_fixture(&url);
        let root = std::env::temp_dir().join(format!(
            "audiograph-component-cache-{}",
            uuid::Uuid::new_v4()
        ));
        let target = root.join(def.filename);
        let component = target.join("tokenizer/tokenizer.json");
        fs::create_dir_all(component.parent().unwrap()).unwrap();
        fs::write(&component, b"tampered-but-nonempty").unwrap();
        let expected = hex::encode(Sha256::digest(b"model-bytes"));
        let hashes = [("tokenizer/tokenizer.json", expected.as_str())];
        let mut statuses = Vec::new();
        download_component_directory(
            &def,
            def.component_required_files.unwrap(),
            &hashes,
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(component).unwrap(), b"model-bytes");
        assert_eq!(statuses.last().map(String::as_str), Some("complete"));
        assert!(!root.join("hashed-component.downloading").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn error_for_status_rejects_non_2xx_html_body() {
        // P1 regression guard: a 404 that returns an HTML error page must be
        // rejected at the HTTP layer via `.error_for_status()`, NOT streamed
        // into the target file. Before the fix, `download_model`/`
        // download_archive_model` called `.send()` without `.error_for_status()`,
        // so a 404 HTML body would write to disk and (for `expected_size:None`
        // models) pass `verify_model_file` as a ready model. This exercises the
        // exact builder + send + error_for_status chain the downloaders use.
        let url = spawn_oneshot_http(
            404,
            "Not Found",
            "text/html",
            "<!DOCTYPE html><html><body>404: model not found</body></html>",
        );

        let client = build_download_client();
        let result = client.get(&url).await.and_then(|r| r.error_for_status());

        let err = result.expect_err("a 404 HTML page must be rejected, not accepted as a model");
        assert!(
            err.status() == Some(reqwest::StatusCode::NOT_FOUND),
            "the mapped error must carry the 404 status, got {err:?}"
        );
    }

    #[tokio::test]
    async fn error_for_status_passes_2xx() {
        // Complement: a normal 200 must NOT be turned into an error so real
        // downloads still proceed.
        let url = spawn_oneshot_http(200, "OK", "application/octet-stream", "model-bytes");
        let client = build_download_client();
        let resp = client
            .get(&url)
            .await
            .and_then(|r| r.error_for_status())
            .expect("a 200 response must pass error_for_status");
        assert!(resp.status().is_success());
    }

    #[test]
    fn download_client_has_timeouts_configured() {
        // P4 guard: the download client must be the timeout-configured builder
        // output, not the no-timeout `Client::new()`. We can't read the timeout
        // back off a built Client, so this is a construction smoke test that the
        // builder path is wired and doesn't panic; the constants are asserted
        // directly to document the chosen values.
        let _client = build_download_client();
        assert_eq!(DOWNLOAD_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(DOWNLOAD_READ_TIMEOUT, Duration::from_secs(300));
    }

    #[test]
    fn clustering_diarization_models_are_registered() {
        // The two ADR-0017 models must appear in MODELS so the downloader + UI
        // can see them: segmentation as an archive, embedding as a bare file.
        let seg = MODELS
            .iter()
            .find(|m| m.filename == DIAR_SEG_PYANNOTE_DIR)
            .expect("pyannote segmentation registered");
        assert!(
            seg.archive_required_files.is_some(),
            "segmentation is an extracted archive"
        );
        assert_eq!(seg.expected_size, None, "no published size for the archive");

        let emb = MODELS
            .iter()
            .find(|m| m.filename == DIAR_EMB_TITANET_FILENAME)
            .expect("TitaNet embedding registered");
        assert!(
            emb.archive_required_files.is_none(),
            "embedding is a bare .onnx download"
        );
        assert_eq!(emb.expected_size, None, "non-empty check only");
    }

    #[test]
    fn moonshine_streaming_models_are_registered_as_component_directories() {
        let moonshine: Vec<_> = MODELS
            .iter()
            .filter(|model| model.filename.starts_with("moonshine-"))
            .collect();

        assert_eq!(moonshine.len(), 3);
        assert!(moonshine.iter().any(|model| {
            model.filename == MOONSHINE_TINY_STREAMING_EN
                && model.url == MOONSHINE_TINY_STREAMING_EN_URL
        }));
        assert!(moonshine.iter().any(|model| {
            model.filename == MOONSHINE_SMALL_STREAMING_EN
                && model.url == MOONSHINE_SMALL_STREAMING_EN_URL
        }));
        assert!(moonshine.iter().any(|model| {
            model.filename == MOONSHINE_MEDIUM_STREAMING_EN
                && model.url == MOONSHINE_MEDIUM_STREAMING_EN_URL
        }));

        for model in moonshine {
            assert_eq!(model.archive_required_files, None);
            assert_eq!(
                model.component_required_files,
                Some(MOONSHINE_STREAMING_REQUIRED_FILES)
            );
            assert_eq!(model.expected_size, None);
        }
    }

    #[test]
    fn d3_models_are_registered_as_pinned_component_directories() {
        const D3_IDS: [&str; 4] = ["d3-edge", "d3-lite", "d3-nano", "d3-mini"];
        // The engine opens `<models_dir>/<engine id>/`, so the download directories must use its ids.
        #[cfg(feature = "decision-d3")]
        assert_eq!(
            audio_graph_decision_engine::d3::CHECKPOINTS
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            D3_IDS
        );
        for id in D3_IDS {
            let model = MODELS
                .iter()
                .find(|m| m.filename == id)
                .unwrap_or_else(|| panic!("{id} registered"));
            // The parity fixtures pin these revisions; `main` could change the weights under them.
            assert!(
                model.url.contains("/resolve/") && !model.url.ends_with("/main"),
                "{id} must download a pinned revision"
            );
            let files = model.component_required_files.expect("component directory");
            for required in D3_COMMON_FILES {
                assert!(files.contains(&required), "{id} lacks {required}");
            }
            let sharded = files.contains(&"model.safetensors.index.json")
                && files
                    .iter()
                    .any(|f| f.starts_with("model-") && f.ends_with(".safetensors"));
            assert!(
                sharded || files.contains(&"model.safetensors"),
                "{id} has no weights"
            );
        }
    }

    #[cfg(not(feature = "decision-clef"))]
    #[test]
    fn clef_flash_is_not_offered_without_its_engine() {
        // list_models and download_model both read MODELS, so the UI cannot offer it either.
        assert!(MODELS.iter().all(|m| m.filename != "clef-flash"));
    }

    #[cfg(feature = "decision-clef")]
    #[test]
    fn clef_flash_is_registered_with_every_weight_shard() {
        assert_eq!(audio_graph_decision_engine::clef::CLEF_FLASH, "clef-flash");
        let model = MODELS
            .iter()
            .find(|m| m.filename == "clef-flash")
            .expect("clef-flash registered");
        assert!(
            model
                .url
                .contains("/resolve/8b2e5fd17c09fd49bc2880b805d5323ec7ff4ff3")
        );
        let files = model.component_required_files.expect("component directory");
        // The loader opens every shard named by model.safetensors.index.json; a missing one fails at load.
        for shard in 1..=4 {
            let name = format!("model-{shard:05}-of-00004.safetensors");
            assert!(files.contains(&name.as_str()), "missing {name}");
        }
        for required in [
            "config.json",
            "tokenizer.json",
            "joint_head_config.json",
            "joint_head.safetensors",
        ] {
            assert!(files.contains(&required), "missing {required}");
        }
    }

    #[test]
    fn laya_import_accepts_the_export_layout_and_the_hosted_multilingual_layout() {
        let base =
            std::env::temp_dir().join(format!("audiograph-laya-import-{}", uuid::Uuid::new_v4()));
        let bundle = |name: &str, files: &[&str]| {
            let dir = base.join(name);
            for file in files {
                let path = dir.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"x").unwrap();
            }
            dir
        };
        let export = bundle("export", LAYA_BUNDLE_FILES);
        let hosted = bundle("hosted", LAYA_MULTILINGUAL_FILES);
        let multilingual = MODELS
            .iter()
            .find(|m| m.filename == LAYA_MULTILINGUAL)
            .unwrap();

        // `multilingual.py` output, after a killed import left its staging directory behind.
        let root = base.join("models-a");
        fs::create_dir_all(root.join(format!("{LAYA_MULTILINGUAL}.importing"))).unwrap();
        let installed = install_laya_bundle_into(&root, LAYA_MULTILINGUAL, &export).unwrap();
        assert!(verify_archive_dir(&installed, LAYA_BUNDLE_FILES));
        assert_eq!(
            model_exists_and_is_valid(&installed, multilingual),
            (true, true)
        );

        let root = base.join("models-b");
        fs::create_dir_all(&root).unwrap();
        let installed = install_laya_bundle_into(&root, LAYA_MULTILINGUAL, &hosted).unwrap();
        assert!(verify_archive_dir(&installed, LAYA_MULTILINGUAL_FILES));
        assert_eq!(
            model_exists_and_is_valid(&installed, multilingual),
            (true, true)
        );

        // English has only the export layout.
        assert!(install_laya_bundle_into(&base.join("models-c"), LAYA_ENGLISH, &hosted).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn laya_import_never_removes_a_concurrent_import_staging_directory() {
        let base = std::env::temp_dir().join(format!(
            "audiograph-laya-import-race-{}",
            uuid::Uuid::new_v4()
        ));
        let write_bundle = |dir: &Path, contents: &[u8]| {
            for file in LAYA_BUNDLE_FILES {
                let path = dir.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
        };
        let source = base.join("export");
        write_bundle(&source, b"bundle");
        let spawn_import = |root: &Path| {
            let (root, source) = (root.to_path_buf(), source.clone());
            std::thread::spawn(move || install_laya_bundle_into(&root, LAYA_MULTILINGUAL, &source))
        };

        // An import in progress holds the lock while it fills its staging directory.
        let root = base.join("models");
        let staging = root.join(format!("{LAYA_MULTILINGUAL}.importing"));
        let in_progress = LAYA_IMPORT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("laya.onnx"), b"partial").unwrap();
        let second = spawn_import(&root);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!second.is_finished());
        assert_eq!(fs::read(staging.join("laya.onnx")).unwrap(), b"partial");
        write_bundle(&staging, b"first");
        fs::rename(&staging, root.join(LAYA_MULTILINGUAL)).unwrap();
        drop(in_progress);
        let error = second.join().unwrap().unwrap_err();
        assert!(error.contains("already exists"));
        for file in LAYA_BUNDLE_FILES {
            assert_eq!(
                fs::read(root.join(LAYA_MULTILINGUAL).join(file)).unwrap(),
                b"first"
            );
        }
        assert!(!staging.exists());

        // Racing imports: exactly one installs, and its bundle is complete.
        let root = base.join("models-race");
        fs::create_dir_all(&root).unwrap();
        let imports: Vec<_> = (0..8).map(|_| spawn_import(&root)).collect();
        let installed = imports
            .into_iter()
            .filter_map(|import| import.join().unwrap().ok())
            .count();
        assert_eq!(installed, 1);
        for file in LAYA_BUNDLE_FILES {
            assert_eq!(
                fs::read(root.join(LAYA_MULTILINGUAL).join(file)).unwrap(),
                b"bundle"
            );
        }
        assert!(!root.join(format!("{LAYA_MULTILINGUAL}.importing")).exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn failed_multilingual_download_keeps_an_imported_export_bundle() {
        let url = spawn_oneshot_http(404, "Not Found", "text/html", "<html>missing</html>");
        let def = ModelDef {
            name: "Laya multilingual fixture",
            filename: LAYA_MULTILINGUAL,
            url: &url,
            expected_size: None,
            description: "Imported-bundle preservation fixture",
            archive_required_files: None,
            component_required_files: Some(LAYA_MULTILINGUAL_FILES),
        };
        let root =
            std::env::temp_dir().join(format!("audiograph-laya-download-{}", uuid::Uuid::new_v4()));
        let target = root.join(LAYA_MULTILINGUAL);
        for file in LAYA_BUNDLE_FILES {
            let path = target.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"imported").unwrap();
        }
        let mut statuses = Vec::new();
        let installed = download_component_directory(
            &def,
            LAYA_MULTILINGUAL_FILES,
            LAYA_MULTILINGUAL_HASHES,
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .unwrap();
        assert_eq!(Path::new(&installed), target);
        assert!(statuses.is_empty());
        for file in LAYA_BUNDLE_FILES {
            assert_eq!(fs::read(target.join(file)).unwrap(), b"imported");
        }
        let multilingual = MODELS
            .iter()
            .find(|m| m.filename == LAYA_MULTILINGUAL)
            .unwrap();
        assert_eq!(
            model_exists_and_is_valid(&target, multilingual),
            (true, true)
        );
        assert!(
            !root
                .join(format!("{LAYA_MULTILINGUAL}.downloading"))
                .exists()
        );
        fs::remove_dir_all(root).unwrap();
    }

    // ----- #717 part 2: the async download client ---------------------------

    // A lost production deadline must terminate the fixture independently.
    const STALL_FIXTURE_DEADLINE: Duration = Duration::from_secs(5);

    /// Accepts one connection, reads the request head, writes `reply` and
    /// then either closes (`hold == false`) or keeps the connection open
    /// until the client closes it or the fixture deadline expires.
    fn spawn_raw_http(reply: String, hold: bool) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                stream
                    .set_read_timeout(Some(STALL_FIXTURE_DEADLINE))
                    .unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
                if hold {
                    let _ = stream.read(&mut buf);
                }
            }
        });
        format!("http://{addr}")
    }

    fn fresh_root(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("audiograph-{label}-{}", uuid::Uuid::new_v4()))
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn bare_model_replaces_the_existing_entry_only_after_verification() {
        async fn download(root: &Path, url: &str) -> Result<String, String> {
            let def = ModelDef {
                name: "fixture",
                filename: "fixture.onnx",
                url,
                expected_size: Some(11),
                description: "",
                archive_required_files: None,
                component_required_files: None,
            };
            download_bare_model(&def, root, |_| {}).await
        }

        let root = fresh_root("verified-replacement");
        fs::create_dir(&root).unwrap();
        let target = root.join("fixture.onnx");
        let backing = root.join("external-model");
        #[cfg(unix)]
        let link = std::os::unix::fs::symlink(&backing, &target);
        #[cfg(windows)]
        let link = std::os::windows::fs::symlink_file(&backing, &target);
        let linked = match link {
            Ok(()) => true,
            // Windows can require a privilege to create a symlink. Still
            // exercise failed and successful replacement of a regular file.
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(1314) => {
                fs::write(&target, b"old").unwrap();
                false
            }
            Err(error) => panic!("could not create fixture symlink: {error}"),
        };

        let unavailable = spawn_oneshot_http(503, "Unavailable", "text/plain", "later");
        assert!(
            download(&root, &unavailable)
                .await
                .unwrap_err()
                .contains("503")
        );
        if linked {
            // The backing file becomes available again after the failed GET.
            fs::write(&backing, b"old").unwrap();
        }
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(target.is_symlink(), linked);

        let invalid = spawn_oneshot_http(200, "OK", "application/octet-stream", "short");
        assert!(
            download(&root, &invalid)
                .await
                .unwrap_err()
                .contains("verification failed")
        );
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(target.is_symlink(), linked);
        assert!(!root.join("fixture.onnx.download").exists());

        let verified = spawn_oneshot_http(200, "OK", "application/octet-stream", "model-bytes");
        download(&root, &verified).await.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"model-bytes");
        assert!(!target.is_symlink());
        if linked {
            assert_eq!(fs::read(&backing).unwrap(), b"old");
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// #717 part 2: a model host's redirect to another host (its CDN) is
    /// still followed, and the bytes from there are verified and installed.
    ///
    /// Control: the redirecting host alone serves no model bytes, so the
    /// download completes only by following the redirect.
    #[tokio::test]
    async fn a_redirect_to_another_host_is_followed() {
        let cdn = spawn_oneshot_http(200, "OK", "application/octet-stream", "model-bytes");
        let host = spawn_raw_http(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {cdn}/blob/tokenizer.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
            false,
        );
        let def = hashed_component_fixture(&host);
        let root = fresh_root("component-redirect");
        let target = root.join(def.filename);
        let expected = hex::encode(Sha256::digest(b"model-bytes"));
        let hashes = [("tokenizer/tokenizer.json", expected.as_str())];
        let mut statuses = Vec::new();
        download_component_directory(
            &def,
            def.component_required_files.unwrap(),
            &hashes,
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .expect("the redirect is followed");
        assert_eq!(
            fs::read(target.join("tokenizer/tokenizer.json")).unwrap(),
            b"model-bytes"
        );
        assert_eq!(statuses.last().map(String::as_str), Some("complete"));
        fs::remove_dir_all(root).unwrap();
    }

    /// #717 part 2: a transfer cut off part-way is a read error, as before:
    /// the partial download is removed, nothing is installed, and the last
    /// progress the UI sees is "error".
    ///
    /// Control: `component_cache_hash_mismatch_forces_verified_redownload`
    /// installs the same fixture when the whole body arrives.
    #[tokio::test]
    async fn a_transfer_cut_off_part_way_removes_the_partial_download() {
        let host = spawn_raw_http(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\nConnection: close\r\n\r\nmodel-by"
                .to_string(),
            false,
        );
        let def = hashed_component_fixture(&host);
        let root = fresh_root("component-cut-off");
        let target = root.join(def.filename);
        let expected = hex::encode(Sha256::digest(b"model-bytes"));
        let hashes = [("tokenizer/tokenizer.json", expected.as_str())];
        let mut statuses = Vec::new();
        let error = download_component_directory(
            &def,
            def.component_required_files.unwrap(),
            &hashes,
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Read error for model component 'tokenizer/tokenizer.json': request or response body error"
        );
        assert!(!target.exists());
        assert!(!root.join("hashed-component.downloading").exists());
        assert_eq!(statuses.last().map(String::as_str), Some("error"));
        let _ = fs::remove_dir_all(root);
    }

    /// #717 part 2: an empty component fails the size check, as before.
    ///
    /// Control: `component_cache_hash_mismatch_forces_verified_redownload`
    /// installs a non-empty body through the same path.
    #[tokio::test]
    async fn an_empty_component_fails_verification_and_is_not_installed() {
        let host = spawn_oneshot_http(200, "OK", "application/octet-stream", "");
        let def = hashed_component_fixture(&host);
        let root = fresh_root("component-empty");
        let target = root.join(def.filename);
        let mut statuses = Vec::new();
        let error = download_component_directory(
            &def,
            def.component_required_files.unwrap(),
            &[],
            &root,
            &target,
            |progress| statuses.push(progress.status.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Download size/SHA-256 verification failed for model component 'tokenizer/tokenizer.json'"
        );
        assert!(!target.exists());
        assert!(!root.join("hashed-component.downloading").exists());
        assert_eq!(statuses.last().map(String::as_str), Some("error"));
        let _ = fs::remove_dir_all(root);
    }

    /// #717 part 2: no response headers within the read timeout fails the
    /// request with the blocking client's error text.
    ///
    /// Control: the same server with a reply (`error_for_status_passes_2xx`)
    /// answers within the timeout.
    #[tokio::test]
    async fn a_host_that_never_answers_fails_at_the_read_timeout() {
        let host = spawn_raw_http(String::new(), true);
        let url = format!("{host}/model.bin");
        let timeout = Duration::from_millis(300);
        let started = Instant::now();
        let client = crate::http_client::DownloadClient::new(reqwest::Client::new(), timeout);
        let error = client.get(&url).await.unwrap_err();
        assert!(matches!(
            error,
            crate::http_client::DownloadError::HeadersTimedOut(_)
        ));
        let elapsed = started.elapsed();
        assert_eq!(
            error.to_string(),
            format!("error sending request for url ({url})")
        );
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(elapsed < STALL_FIXTURE_DEADLINE, "{elapsed:?}");
    }

    /// #717 part 2: a body that stops sending fails the read at the read
    /// timeout, with the blocking client's error text, after the bytes that
    /// did arrive.
    ///
    /// Control: the bytes before the stall are read.
    #[tokio::test]
    async fn a_body_that_stalls_fails_the_read_at_the_read_timeout() {
        let host = spawn_raw_http(
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nmodel-by".to_string(),
            true,
        );
        let timeout = Duration::from_millis(300);
        let client = crate::http_client::DownloadClient::new(reqwest::Client::new(), timeout);
        let mut response = client
            .get(&format!("{host}/model.bin"))
            .await
            .and_then(|response| response.error_for_status())
            .expect("the headers arrive");
        let mut buf = [0u8; 64];
        let n = response
            .read(&mut buf)
            .await
            .expect("the first bytes arrive");
        assert_eq!(&buf[..n], b"model-by");
        let started = Instant::now();
        let error = response.read(&mut buf).await.unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(error.to_string(), "error decoding response body");
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(elapsed < STALL_FIXTURE_DEADLINE, "{elapsed:?}");
    }
}
