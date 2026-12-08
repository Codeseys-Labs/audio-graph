//! Semantic text embeddings only. Biometric voiceprints are not providers.

use crate::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistanceMetric {
    Cosine,
    DotProduct,
    EuclideanL2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingPurpose {
    Document,
    Query,
    GraphEntity,
    NoteSection,
}

pub struct EmbeddingInput {
    pub text: String,
    pub purpose: EmbeddingPurpose,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbeddingModelSpec {
    pub model_id: String,
    /// The adapter's verified vector-space pin, or an expected weights pin for
    /// HTTP providers that require independent served-model verification.
    pub model_pin_digest: Option<String>,
    pub dimensions: usize,
    pub max_input_tokens: u32,
    pub max_batch_size: usize,
    pub metric: DistanceMetric,
    pub l2_normalized: bool,
    pub supported_matryoshka_dims: Option<Vec<usize>>,
}

impl EmbeddingModelSpec {
    pub fn supports_dimensions(&self, dimensions: usize) -> bool {
        dimensions != 0
            && (dimensions == self.dimensions
                || self
                    .supported_matryoshka_dims
                    .as_ref()
                    .is_some_and(|dims| dimensions < self.dimensions && dims.contains(&dimensions)))
    }
}

pub struct EmbeddingRequest {
    pub auth: AuthorizedDispatch,
    pub inputs: Vec<EmbeddingInput>,
    pub dimensions: Option<usize>,
    pub source_data_classes: Vec<DataClass>,
}

impl EmbeddingRequest {
    pub fn check_egress(&self) -> Result<(), RuntimeDiagnostic> {
        let blocked = || diagnostic(RuntimeErrorCode::PolicyBlocked, self.auth.transport());
        if self.auth.operation() != RuntimeOperation::EmbeddingGeneration
            || self.source_data_classes.is_empty()
        {
            return Err(blocked());
        }
        for &class in &self.source_data_classes {
            if !matches!(
                class,
                DataClass::TranscriptText
                    | DataClass::Prompts
                    | DataClass::Notes
                    | DataClass::GraphContext
            ) {
                return Err(blocked());
            }
            self.auth.check(class)?;
        }
        for input in &self.inputs {
            let required = match input.purpose {
                EmbeddingPurpose::GraphEntity => Some(DataClass::GraphContext),
                EmbeddingPurpose::NoteSection => Some(DataClass::Notes),
                EmbeddingPurpose::Document | EmbeddingPurpose::Query => None,
            };
            if required.is_some_and(|class| !self.source_data_classes.contains(&class)) {
                return Err(blocked());
            }
        }
        Ok(())
    }

    pub fn validate(&self, spec: &EmbeddingModelSpec) -> Result<(), RuntimeDiagnostic> {
        self.check_egress()?;
        if self.inputs.is_empty()
            || self.inputs.len() > spec.max_batch_size
            || !spec.supports_dimensions(self.dimensions.unwrap_or(spec.dimensions))
        {
            return Err(diagnostic(
                RuntimeErrorCode::RequestRejected,
                self.auth.transport(),
            ));
        }
        Ok(())
    }
}

/// A malformed response never becomes a vector batch a consumer can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingResponseError {
    VectorCount,
    Dimensions,
    NonFinite,
    TruncationCount,
}

pub struct EmbeddingResponse {
    vectors: Vec<Vec<f32>>,
    truncated_inputs: Option<Vec<bool>>,
    dimensions: usize,
    metric: DistanceMetric,
    l2_normalized: bool,
    receipt: DataMovementReceipt,
}

impl EmbeddingResponse {
    pub fn try_new(
        request: &EmbeddingRequest,
        spec: &EmbeddingModelSpec,
        vectors: Vec<Vec<f32>>,
        truncated_inputs: Option<Vec<bool>>,
        receipt: DataMovementReceipt,
    ) -> Result<Self, EmbeddingResponseError> {
        if vectors.len() != request.inputs.len() {
            return Err(EmbeddingResponseError::VectorCount);
        }
        if truncated_inputs
            .as_ref()
            .is_some_and(|flags| flags.len() != request.inputs.len())
        {
            return Err(EmbeddingResponseError::TruncationCount);
        }
        let dimensions = request.dimensions.unwrap_or(spec.dimensions);
        if !spec.supports_dimensions(dimensions) || vectors.iter().any(|v| v.len() != dimensions) {
            return Err(EmbeddingResponseError::Dimensions);
        }
        if vectors.iter().flatten().any(|value| !value.is_finite()) {
            return Err(EmbeddingResponseError::NonFinite);
        }
        Ok(Self {
            vectors,
            truncated_inputs,
            dimensions,
            metric: spec.metric,
            l2_normalized: spec.l2_normalized,
            receipt,
        })
    }

    pub fn vectors(&self) -> &[Vec<f32>] {
        &self.vectors
    }
    pub fn into_vectors(self) -> Vec<Vec<f32>> {
        self.vectors
    }
    /// One flag per input, in request order. `None` means the provider has
    /// not reported whether it truncated any inputs, not that none were cut.
    pub fn truncated_inputs(&self) -> Option<&[bool]> {
        self.truncated_inputs.as_deref()
    }
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }
    pub fn metric(&self) -> DistanceMetric {
        self.metric
    }
    pub fn l2_normalized(&self) -> bool {
        self.l2_normalized
    }
    pub fn served_model(&self) -> Option<&str> {
        self.receipt.served_model.as_deref()
    }
    pub fn model_identity_source(&self) -> ModelIdentitySource {
        self.receipt.model_identity_source
    }
    pub fn usage(&self) -> &UsageReport {
        &self.receipt.usage
    }
    pub fn receipt(&self) -> &DataMovementReceipt {
        &self.receipt
    }
}

/// Every failed dispatch carries content-free accounting, even before send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingCallError {
    pub receipt: Box<DataMovementReceipt>,
    pub invalid_response: Option<EmbeddingResponseError>,
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn capabilities(&self) -> ProviderCapabilities;
    fn spec(&self) -> &EmbeddingModelSpec;
    async fn embed(
        &self,
        req: EmbeddingRequest,
        cancel: CancellationToken,
    ) -> Result<EmbeddingResponse, EmbeddingCallError>;
}

pub fn diagnostic(code: RuntimeErrorCode, transport: RuntimeTransport) -> RuntimeDiagnostic {
    let action = match code {
        RuntimeErrorCode::PolicyBlocked => RuntimeSafeRecoveryAction::ReviewPolicy,
        RuntimeErrorCode::InvalidConfiguration | RuntimeErrorCode::RequestRejected => {
            RuntimeSafeRecoveryAction::ReviewConfiguration
        }
        RuntimeErrorCode::CredentialRejected => RuntimeSafeRecoveryAction::ReenterCredential,
        _ => RuntimeSafeRecoveryAction::None,
    };
    RuntimeErrorDiagnostic::new(
        code,
        false,
        action,
        RuntimeDiagnosticContext::new(RuntimeOperation::EmbeddingGeneration)
            .with_transport(transport),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_invariants_are_constructive() {
        let auth = authorize_dispatch(DispatchAdmission {
            route_id: RouteId("route.embedding.test"),
            provider_id: ProviderId("embedding.test"),
            egress: EgressBoundary::LocalInProcess,
            route_enabled: true,
            privacy_mode: PrivacyMode::LocalOnly,
            egress_policy: ProviderContentEgressPolicy::allow("local_only"),
            operation: RuntimeOperation::EmbeddingGeneration,
            transport: RuntimeTransport::Native,
            data_classes: vec![DataClass::Prompts],
        })
        .unwrap();
        let mut request = EmbeddingRequest {
            auth,
            inputs: vec![EmbeddingInput {
                text: "example".into(),
                purpose: EmbeddingPurpose::Query,
            }],
            dimensions: None,
            source_data_classes: vec![DataClass::Prompts],
        };
        let spec = EmbeddingModelSpec {
            model_id: "test".into(),
            model_pin_digest: None,
            dimensions: 2,
            max_input_tokens: 128,
            max_batch_size: 4,
            metric: DistanceMetric::Cosine,
            l2_normalized: false,
            supported_matryoshka_dims: Some(vec![1]),
        };
        let receipt = DataMovementReceipt {
            route_id: "route.embedding.test".into(),
            provider_id: "embedding.test".into(),
            endpoint_class: "native".into(),
            egress: EgressBoundary::LocalInProcess,
            requested_model: None,
            served_model: None,
            model_identity_source: ModelIdentitySource::Requested,
            model_placement: ModelPlacement::Local,
            data_classes: vec![DataClass::Prompts],
            usage: UsageReport::default(),
            terminal_diagnostic: None,
        };
        for (vectors, error) in [
            (vec![], EmbeddingResponseError::VectorCount),
            (vec![vec![1.0]], EmbeddingResponseError::Dimensions),
            (vec![vec![f32::NAN, 0.0]], EmbeddingResponseError::NonFinite),
            (
                vec![vec![1.0, f32::INFINITY]],
                EmbeddingResponseError::NonFinite,
            ),
        ] {
            assert_eq!(
                EmbeddingResponse::try_new(&request, &spec, vectors, None, receipt.clone()).err(),
                Some(error)
            );
        }
        assert_eq!(
            EmbeddingResponse::try_new(
                &request,
                &spec,
                vec![vec![1.0, 2.0]],
                Some(vec![]),
                receipt.clone(),
            )
            .err(),
            Some(EmbeddingResponseError::TruncationCount)
        );
        let response = EmbeddingResponse::try_new(
            &request,
            &spec,
            vec![vec![1.0, 2.0]],
            Some(vec![true]),
            receipt.clone(),
        )
        .unwrap();
        assert_eq!(response.vectors(), &[vec![1.0, 2.0]]);
        assert_eq!(response.truncated_inputs(), Some([true].as_slice()));
        request.dimensions = Some(1);
        let response =
            EmbeddingResponse::try_new(&request, &spec, vec![vec![1.0]], None, receipt).unwrap();
        assert_eq!(response.dimensions(), 1);
        assert_eq!(response.truncated_inputs(), None);
        request.source_data_classes.push(DataClass::Notes);
        assert!(request.check_egress().is_err());
    }
}
