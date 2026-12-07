use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use audio_graph_ipc_contract::{
    model_id::ModelPlacement,
    runtime_diagnostic::{
        RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic,
        RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
    },
    session_data_movement::{DataClass, PrivacyMode},
};
pub use tokio_util::sync::CancellationToken;

/// Static identifiers from trusted provider and route descriptors, not user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ProviderId(pub &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct RouteId(pub &'static str);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressBoundary {
    LocalInProcess,
    /// Requires an independently validated IP-literal endpoint, no DNS, proxy or redirects.
    LoopbackEndpoint,
    Cloud,
}

/// Defense-in-depth content gate. Readiness probes use a separate content-free contract.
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
    pub const fn allow(privacy_mode: &'static str) -> Self {
        Self {
            allows_content: true,
            privacy_mode,
        }
    }

    pub const fn block(privacy_mode: &'static str) -> Self {
        Self {
            allows_content: false,
            privacy_mode,
        }
    }

    pub const fn allows_content(self) -> bool {
        self.allows_content
    }

    pub const fn privacy_mode(self) -> &'static str {
        self.privacy_mode
    }

    /// Check immediately before a content write. All data classes are denied
    /// when blocked, including metadata mislabeled as readiness traffic.
    pub fn check(
        self,
        operation: RuntimeOperation,
        transport: RuntimeTransport,
        _data_class: DataClass,
    ) -> Result<(), RuntimeDiagnostic> {
        if self.allows_content {
            Ok(())
        } else {
            Err(policy_blocked(operation, transport))
        }
    }
}

fn policy_blocked(operation: RuntimeOperation, transport: RuntimeTransport) -> RuntimeDiagnostic {
    RuntimeErrorDiagnostic::new(
        RuntimeErrorCode::PolicyBlocked,
        false,
        RuntimeSafeRecoveryAction::ReviewPolicy,
        RuntimeDiagnosticContext::new(operation).with_transport(transport),
    )
    .into()
}

/// Admission inputs from the trusted composition layer. `route_enabled` is
/// the result of the ADR-0033 registry gate (or local ADR-0049 admission).
/// Loopback endpoint validation remains the responsibility of that layer and
/// the transport adapter; this crate never resolves or opens endpoints.
#[derive(Debug, Clone)]
pub struct DispatchAdmission {
    pub route_id: RouteId,
    pub provider_id: ProviderId,
    pub egress: EgressBoundary,
    pub route_enabled: bool,
    pub privacy_mode: PrivacyMode,
    pub egress_policy: ProviderContentEgressPolicy,
    pub operation: RuntimeOperation,
    pub transport: RuntimeTransport,
    pub data_classes: Vec<DataClass>,
}

/// Immutable proof that a specific route and content dispatch passed admission.
/// No public constructor, mutation or deserialization path exists.
///
/// ```compile_fail
/// use audio_graph_provider_contract::{AuthorizedDispatch, ProviderId};
/// fn change_provider(proof: &mut AuthorizedDispatch) {
///     proof.provider_id = ProviderId("other");
/// }
/// ```
/// ```compile_fail
/// use audio_graph_provider_contract::*;
/// let proof = AuthorizedDispatch {
///     route_id: RouteId("route"), provider_id: ProviderId("provider"),
///     egress: EgressBoundary::Cloud,
///     egress_policy: ProviderContentEgressPolicy::allow("byok_cloud"),
///     operation: RuntimeOperation::DecisionInference,
///     transport: RuntimeTransport::Http,
///     data_classes: vec![DataClass::Prompts], _seal: (),
/// };
/// ```
#[derive(Debug, Clone)]
pub struct AuthorizedDispatch {
    route_id: RouteId,
    provider_id: ProviderId,
    egress: EgressBoundary,
    egress_policy: ProviderContentEgressPolicy,
    operation: RuntimeOperation,
    transport: RuntimeTransport,
    data_classes: Vec<DataClass>,
    _seal: (),
}

impl AuthorizedDispatch {
    pub fn route_id(&self) -> RouteId {
        self.route_id
    }

    pub fn provider_id(&self) -> ProviderId {
        self.provider_id
    }

    pub fn egress(&self) -> EgressBoundary {
        self.egress
    }

    pub fn egress_policy(&self) -> ProviderContentEgressPolicy {
        self.egress_policy
    }

    pub fn operation(&self) -> RuntimeOperation {
        self.operation
    }

    pub fn transport(&self) -> RuntimeTransport {
        self.transport
    }

    pub fn data_classes(&self) -> &[DataClass] {
        &self.data_classes
    }

    /// Recheck the policy and the admitted data classes at the write boundary.
    pub fn check(&self, data_class: DataClass) -> Result<(), RuntimeDiagnostic> {
        if !self.data_classes.contains(&data_class) {
            return Err(policy_blocked(self.operation, self.transport));
        }
        self.egress_policy
            .check(self.operation, self.transport, data_class)
    }
}

/// The sole mint for content dispatch proofs. Deferred routes, unauthorized
/// cloud transfers, inconsistent transports and empty classifications fail closed.
pub fn authorize_dispatch(
    admission: DispatchAdmission,
) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
    let DispatchAdmission {
        route_id,
        provider_id,
        egress,
        route_enabled,
        privacy_mode,
        egress_policy,
        operation,
        transport,
        data_classes,
    } = admission;
    let transport_matches_boundary = matches!(
        (egress, transport),
        (EgressBoundary::LocalInProcess, RuntimeTransport::Native)
            | (
                EgressBoundary::LoopbackEndpoint | EgressBoundary::Cloud,
                RuntimeTransport::Http | RuntimeTransport::Websocket | RuntimeTransport::Sdk
            )
    );
    if !route_enabled
        || !transport_matches_boundary
        || (egress == EgressBoundary::Cloud && privacy_mode != PrivacyMode::ByokCloud)
        || data_classes.is_empty()
    {
        return Err(policy_blocked(operation, transport));
    }
    for &data_class in &data_classes {
        egress_policy.check(operation, transport, data_class)?;
    }
    Ok(AuthorizedDispatch {
        route_id,
        provider_id,
        egress,
        egress_policy,
        operation,
        transport,
        data_classes,
        _seal: (),
    })
}

/// Provider-reported counters. `None` is unknown, not zero.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelIdentitySource {
    Served,
    #[default]
    Requested,
}

/// Content-free accounting receipt. Identifiers and model names must be
/// pre-redacted according to the IPC ledger's model-placement and metadata rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataMovementReceipt {
    pub route_id: String,
    pub provider_id: String,
    pub endpoint_class: String,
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
    pub provider_id: String,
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

/// Readiness probe that must never transmit audio, transcripts, prompts,
/// notes, graph context, or embedding inputs.
/// Callers supply the current session mode on each probe.
#[async_trait]
pub trait ProviderHealthProbe: Send + Sync {
    fn provider_id(&self) -> ProviderId;
    async fn probe(
        &self,
        privacy_mode: PrivacyMode,
        cancel: CancellationToken,
    ) -> Result<HealthProbeOutcome, RuntimeDiagnostic>;
}

/// Stateful, per-source detector for canonical 16 kHz mono PCM. One detector
/// is owned by each source lane, independently of the inference backend.
pub trait VadDetector: Send {
    fn detect(&mut self, pcm: &[f32]) -> Result<bool, RuntimeDiagnostic>;
    /// Discard history on a source clock discontinuity or session reset.
    fn reset(&mut self);
}
