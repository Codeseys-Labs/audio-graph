//! Native speech-to-speech sessions (ADR-0006), independent of composed STT/LLM/TTS.

use crate::core::*;
use async_trait::async_trait;

/// A native realtime session admits both setup prompts and microphone audio.
/// It cannot reuse a proof minted for a different route or modality.
///
/// ```compile_fail
/// use audio_graph_provider_contract::{AuthorizedDispatch, realtime::RealtimeSessionRequest};
/// fn unchecked(auth: AuthorizedDispatch) -> RealtimeSessionRequest {
///     RealtimeSessionRequest { auth }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct RealtimeSessionRequest {
    auth: AuthorizedDispatch,
}

impl RealtimeSessionRequest {
    /// Mint the proof at the composition boundary, after registry and privacy admission.
    pub fn authorize_cloud(
        provider: ProviderId,
        route: RouteId,
        route_enabled: bool,
        privacy_mode: PrivacyMode,
        policy: ProviderContentEgressPolicy,
    ) -> Result<Self, RuntimeDiagnostic> {
        let auth = authorize_dispatch(DispatchAdmission {
            route_id: route,
            provider_id: provider,
            egress: EgressBoundary::Cloud,
            route_enabled,
            privacy_mode,
            egress_policy: policy,
            operation: RuntimeOperation::RealtimeConversation,
            transport: RuntimeTransport::Websocket,
            data_classes: vec![DataClass::Prompts, DataClass::AudioStream],
        })?;
        Ok(Self { auth })
    }

    pub fn check_cloud(
        &self,
        provider: ProviderId,
        route: RouteId,
    ) -> Result<(), RuntimeDiagnostic> {
        if self.auth.provider_id() != provider
            || self.auth.route_id() != route
            || self.auth.egress() != EgressBoundary::Cloud
            || self.auth.operation() != RuntimeOperation::RealtimeConversation
            || self.auth.transport() != RuntimeTransport::Websocket
        {
            return Err(policy_blocked());
        }
        self.auth.check(DataClass::Prompts)?;
        self.auth.check(DataClass::AudioStream)
    }

    /// Model identity is deliberately omitted unless independently redacted.
    pub fn receipt(&self) -> DataMovementReceipt {
        DataMovementReceipt {
            route_id: self.auth.route_id().0.into(),
            provider_id: self.auth.provider_id().0.into(),
            endpoint_class: "cloud".into(),
            egress: self.auth.egress(),
            requested_model: None,
            served_model: None,
            model_identity_source: ModelIdentitySource::Requested,
            model_placement: ModelPlacement::Remote,
            data_classes: self.auth.data_classes().to_vec(),
            usage: UsageReport::default(),
            terminal_diagnostic: None,
        }
    }
}

pub fn check_cloud_content(
    policy: ProviderContentEgressPolicy,
    class: DataClass,
) -> Result<(), RuntimeDiagnostic> {
    policy.check(
        RuntimeOperation::RealtimeConversation,
        RuntimeTransport::Websocket,
        class,
    )
}

pub fn policy_blocked() -> RuntimeDiagnostic {
    check_cloud_content(
        ProviderContentEgressPolicy::default(),
        DataClass::AudioStream,
    )
    .unwrap_err()
}

pub fn cancelled() -> RuntimeDiagnostic {
    RuntimeErrorDiagnostic::new(
        RuntimeErrorCode::Cancelled,
        false,
        RuntimeSafeRecoveryAction::None,
        RuntimeDiagnosticContext::new(RuntimeOperation::RealtimeConversation)
            .with_transport(RuntimeTransport::Websocket),
    )
    .into()
}

/// Per-turn provider counters; missing fields remain unknown, not zero.
pub fn accumulate_usage(total: &mut UsageReport, turn: &UsageReport) {
    fn add(total: &mut Option<u64>, turn: Option<u64>) {
        if let Some(value) = turn {
            *total = Some(total.unwrap_or_default().saturating_add(value));
        }
    }
    add(&mut total.input_tokens, turn.input_tokens);
    add(&mut total.output_tokens, turn.output_tokens);
    add(&mut total.total_tokens, turn.total_tokens);
    add(&mut total.cache_read_tokens, turn.cache_read_tokens);
    add(&mut total.cache_write_tokens, turn.cache_write_tokens);
    add(&mut total.audio_ms, turn.audio_ms);
    add(&mut total.text_chars, turn.text_chars);
    add(&mut total.embedding_inputs, turn.embedding_inputs);
}

/// Shared content-free session accounting, updated by the transport worker
/// independently of whether the UI consumes the event stream.
#[derive(Clone)]
pub struct RealtimeSessionAccounting(std::sync::Arc<std::sync::Mutex<DataMovementReceipt>>);

impl RealtimeSessionAccounting {
    pub fn new(request: &RealtimeSessionRequest) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(
            request.receipt(),
        )))
    }

    pub fn record_usage(&self, report: &UsageReport) {
        accumulate_usage(&mut self.0.lock().expect("receipt lock").usage, report);
    }

    pub fn record_terminal(&self, diagnostic: RuntimeDiagnostic) {
        self.0
            .lock()
            .expect("receipt lock")
            .terminal_diagnostic
            .get_or_insert(diagnostic);
    }

    pub fn receipt(&self) -> DataMovementReceipt {
        self.0.lock().expect("receipt lock").clone()
    }
}

/// Fixed capabilities for the native cloud websocket adapters.
pub fn cloud_capabilities(provider: ProviderId) -> ProviderCapabilities {
    ProviderCapabilities {
        provider_id: provider.0.into(),
        egress: EgressBoundary::Cloud,
        supports_streaming: true,
        supports_cancellation: true,
        supports_health_probe: false,
    }
}

pub fn operation_failed() -> RuntimeDiagnostic {
    RuntimeErrorDiagnostic::new(
        RuntimeErrorCode::Internal,
        false,
        RuntimeSafeRecoveryAction::RestartApplication,
        RuntimeDiagnosticContext::new(RuntimeOperation::RealtimeConversation)
            .with_transport(RuntimeTransport::Native),
    )
    .into()
}

/// Events for native model turns, not STT observations or composed LLM deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeEvent {
    Connected,
    Disconnected,
    Reconnecting {
        attempt: u32,
        backoff_secs: u64,
    },
    Reconnected {
        resumed: bool,
    },
    InputTranscription {
        text: String,
        is_final: bool,
    },
    ModelResponse {
        text: String,
    },
    OutputTranscription {
        text: String,
    },
    Audio {
        data_base64: String,
        sample_rate: u32,
    },
    UserSpeechStarted,
    UserSpeechStopped,
    Interrupted,
    GenerationComplete,
    TurnComplete {
        usage: Option<UsageReport>,
    },
    Diagnostic(RuntimeDiagnostic),
}

/// Start boundary for native audio workers. Opening never blocks the calling
/// thread, so it is safe to await on a runtime worker. Implementations own
/// their transport scheduling; cancellation must interrupt the open and session.
#[async_trait]
pub trait RealtimeAgentProvider: Send + Sync {
    type Session: RealtimeAgentSession;
    fn capabilities(&self) -> ProviderCapabilities;
    async fn open_session(
        &self,
        request: RealtimeSessionRequest,
        cancel: CancellationToken,
    ) -> Result<Self::Session, RuntimeDiagnostic>;
}

#[async_trait]
pub trait RealtimeAgentSession: Send {
    /// Canonical mono f32 PCM at 16 kHz. Nonblocking, including during reconnect.
    fn push_audio(&self, samples: &[f32]) -> Result<(), RuntimeDiagnostic>;
    fn end_turn(&self) -> Result<(), RuntimeDiagnostic>;
    /// Single consumer; adapters may also expose their legacy IPC event stream.
    fn try_event(&self) -> Option<RealtimeEvent>;
    /// Stop the session and wait, within a bounded deadline, for its worker
    /// to end. Never blocks the calling thread.
    async fn finish(&mut self) -> Result<DataMovementReceipt, RuntimeDiagnostic>;
}
