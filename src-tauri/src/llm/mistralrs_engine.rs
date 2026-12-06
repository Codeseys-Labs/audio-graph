//! Retired mistral.rs (Candle) LLM backend — compatibility stub only.
//!
//! The `mistralrs` crate and the `llm-mistralrs` Cargo feature were removed in
//! #695: `MistralRsEngine::new` never had a production caller, the backend was
//! CPU-only, could not support ADR-0012 incremental prefill / KV rollback, and
//! duplicated GGUF serving beside `llama-cpp-2` while pulling `zip 7.2`
//! advisories (#443). In-process local LLM serving is consolidated on
//! `llama-cpp-2` (`llm.local_llama`).
//!
//! The type survives so persisted `LlmProvider::MistralRs` settings, the
//! `route.mistralrs` route row, and the backend-handle plumbing keep compiling
//! and fail closed with a typed `Unsupported` diagnostic instead of breaking
//! deserialization. No build can load a model through it.

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};

use crate::graph::entities::ExtractionResult;
use crate::llm::engine::{ChatMessage, engine_failure};

// ---------------------------------------------------------------------------
// MistralRsEngine
// ---------------------------------------------------------------------------

/// Retired mistral.rs engine slot. No build can construct a loaded instance:
/// [`MistralRsEngine::new`] always fails, so `AppState::mistralrs_engine`
/// stays `None` and every inference entry point reports `Unsupported`.
pub struct MistralRsEngine {
    // A user-initiated load grants one automatic rebuild of this generation.
    reload: Option<Box<dyn FnOnce() -> Result<Self, String> + Send + Sync>>,
}

impl MistralRsEngine {
    /// Called by synchronous inference workers (including the streaming blocking
    /// task). Rebuild under the slot lock so competing requests see one result.
    pub(super) fn lock_for_inference(
        slot: &std::sync::Mutex<Option<Self>>,
    ) -> std::sync::MutexGuard<'_, Option<Self>> {
        slot.lock().unwrap_or_else(|poison| {
            let mut guard = poison.into_inner();
            let stale = guard.take();
            *guard = crate::crash_handler::catch_redacted_panic(
                crate::crash_handler::RedactedPanicOp::LlmExecutorJob,
                || stale.and_then(Self::rebuild_after_panic),
            )
            .ok()
            .flatten();
            slot.clear_poison();
            if guard.is_some() {
                log::warn!("llm.mistral_engine_reloaded");
            } else {
                log::warn!("llm.mistral_engine_reload_unavailable");
            }
            guard
        })
    }

    fn rebuild_after_panic(mut self) -> Option<Self> {
        let reload = self.reload.take();
        // Drop the old slot on the synchronous inference worker, outside the
        // unwind, before building another.
        drop(self);
        let mut fresh = reload?().ok()?;
        fresh.reload = None;
        Some(fresh)
    }

    #[cfg(test)]
    pub(super) fn test_with_reload(
        reload: impl FnOnce() -> Result<Self, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            reload: Some(Box::new(reload)),
        }
    }
}

// ---------------------------------------------------------------------------
// Fail-closed API. Same surface the call sites and state plumbing expect.
// ---------------------------------------------------------------------------

/// Returned by [`MistralRsEngine::new`]. Points users at the consolidated
/// llama.cpp backend rather than at a Cargo feature that no longer exists.
pub(crate) const MISTRALRS_RETIRED: &str = "The mistral.rs local LLM backend has been retired (#695). Use Local      llama.cpp (`local_llama`) for in-process local inference, or a cloud LLM provider.";

impl MistralRsEngine {
    pub fn new(_model_dir: &str, _model_filename: &str) -> Result<Self, String> {
        Err(MISTRALRS_RETIRED.to_string())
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
    ) -> Result<String, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn chat_with_usage(
        &self,
        _messages: &[ChatMessage],
        _graph_context: &str,
    ) -> Result<(String, u32), RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn chat_with_history(
        &self,
        _messages: &[ChatMessage],
        _graph_context: &str,
    ) -> Result<String, RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn chat_with_history_usage(
        &self,
        _messages: &[ChatMessage],
        _graph_context: &str,
    ) -> Result<(String, u32), RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn projection_patch_draft_with_usage(
        &self,
        _messages: &[ChatMessage],
    ) -> Result<(String, u32), RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
    pub fn stream_chat(
        &self,
        _messages: Vec<ChatMessage>,
        _graph_context: String,
        _params: crate::llm::engine::LlmChatParams,
        _cancel: tokio_util::sync::CancellationToken,
        _events: tokio::sync::mpsc::Sender<crate::llm::engine::LlmStreamEvent>,
    ) -> Result<(), RuntimeDiagnostic> {
        Err(engine_failure(Code::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::{MISTRALRS_RETIRED, MistralRsEngine};
    use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode as Code;

    #[test]
    fn retired_engine_never_loads() {
        let error = MistralRsEngine::new("models", "model.gguf")
            .err()
            .expect("the retired mistral.rs backend must never load a model");
        assert_eq!(error, MISTRALRS_RETIRED);
        assert!(error.contains("local_llama"));
    }

    #[test]
    fn retired_engine_fails_closed_on_every_inference_entry_point() {
        let engine = MistralRsEngine::test_with_reload(|| Err("no reload".to_string()));
        assert!(!engine.is_loaded());
        assert_eq!(
            engine.extract_entities("text", "speaker").unwrap_err(),
            crate::llm::engine::engine_failure(Code::Unsupported)
        );
        assert!(engine.chat(&[], "").is_err());
        assert!(engine.chat_with_usage(&[], "").is_err());
        assert!(engine.chat_with_history(&[], "").is_err());
        assert!(engine.chat_with_history_usage(&[], "").is_err());
        assert!(engine.projection_patch_draft_with_usage(&[]).is_err());
    }
}
