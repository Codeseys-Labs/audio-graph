//! Both Ollama and vLLM expose the OpenAI-compatible /v1 embeddings skin.
//! Cloud and loopback share parsing, not endpoint admission.
use super::route::{EmbeddingRouteKind, ResolvedEmbeddingRoute};
use crate::settings::names_a_cloud_model;
use async_trait::async_trait;
use audio_graph_ipc_contract::model_id;
use audio_graph_provider_contract::embeddings::*;
use audio_graph_provider_contract::*;
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Model-specific instructions are configured once, not by request callers.
#[derive(Default)]
pub struct EmbeddingPrefixes {
    pub document: String,
    pub query: String,
    pub graph_entity: String,
    pub note_section: String,
}

impl EmbeddingPrefixes {
    fn for_purpose(&self, purpose: EmbeddingPurpose) -> &str {
        match purpose {
            EmbeddingPurpose::Document => &self.document,
            EmbeddingPurpose::Query => &self.query,
            EmbeddingPurpose::GraphEntity => &self.graph_entity,
            EmbeddingPurpose::NoteSection => &self.note_section,
        }
    }
}

pub struct EmbeddingHttpConfig {
    /// OpenAI-compatible API base, including /v1 (or equivalent prefix).
    pub base_url: String,
    pub spec: EmbeddingModelSpec,
    pub credential: Option<Zeroizing<String>>,
    pub prefixes: EmbeddingPrefixes,
    pub content_policy: ProviderContentEgressPolicy,
}

pub struct EmbeddingHttpProvider {
    route: ResolvedEmbeddingRoute,
    config: EmbeddingHttpConfig,
    client: Client,
    embeddings_url: Url,
    models_url: Url,
}

fn failure(code: RuntimeErrorCode) -> RuntimeDiagnostic {
    diagnostic(code, RuntimeTransport::Http)
}

fn endpoints(
    base: &str,
    kind: EmbeddingRouteKind,
    spec: &EmbeddingModelSpec,
) -> Result<(Url, Url), RuntimeDiagnostic> {
    let invalid = || failure(RuntimeErrorCode::InvalidConfiguration);
    let mut url = Url::parse(base).map_err(|_| invalid())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host().is_none()
    {
        return Err(invalid());
    }
    match kind.egress() {
        EgressBoundary::LoopbackEndpoint => {
            let loopback = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if !loopback
                || !matches!(url.scheme(), "http" | "https")
                || names_a_cloud_model(&spec.model_id)
            {
                return Err(invalid());
            }
        }
        EgressBoundary::Cloud if url.scheme() == "https" => {}
        _ => return Err(invalid()),
    }
    url.path_segments_mut()
        .map_err(|_| invalid())?
        .pop_if_empty()
        .push("");
    Ok((
        url.join("embeddings").map_err(|_| invalid())?,
        url.join("models").map_err(|_| invalid())?,
    ))
}

impl EmbeddingHttpProvider {
    pub fn new(
        route: ResolvedEmbeddingRoute,
        config: EmbeddingHttpConfig,
    ) -> Result<Self, RuntimeDiagnostic> {
        let (embeddings_url, models_url) =
            endpoints(&config.base_url, route.route().kind, &config.spec)?;
        if config.spec.model_id.trim().is_empty()
            || config.spec.dimensions == 0
            || config.spec.max_batch_size == 0
            || config.spec.max_input_tokens == 0
        {
            return Err(failure(RuntimeErrorCode::InvalidConfiguration));
        }
        if route.route().kind.egress() == EgressBoundary::Cloud
            && config
                .credential
                .as_ref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(failure(RuntimeErrorCode::CredentialRejected));
        }
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| failure(RuntimeErrorCode::Internal))?;
        Ok(Self {
            route,
            config,
            client,
            embeddings_url,
            models_url,
        })
    }

    /// Build an index key only when the caller has independently verified the
    /// weights served by this endpoint. The HTTP model name supplies no digest.
    pub fn index_key(
        &self,
        verified_served_pin: &[u8; 32],
        requested_dimensions: Option<usize>,
    ) -> Option<super::route::EmbeddingIndexKey> {
        super::route::EmbeddingIndexKey::for_http(
            self.route.route(),
            &self.embeddings_url,
            &self.config,
            verified_served_pin,
            requested_dimensions,
        )
    }

    fn authenticated(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.config.credential {
            Some(key) => request.bearer_auth(key.as_str()),
            None => request,
        }
    }

    fn admit(
        &self,
        request: &EmbeddingRequest,
        cancel: &CancellationToken,
    ) -> Result<(), RuntimeDiagnostic> {
        let route = self.route.route();
        let auth = &request.auth;
        if auth.route_id() != route.id
            || auth.provider_id() != route.provider_id
            || auth.egress() != route.kind.egress()
            || auth.transport() != RuntimeTransport::Http
        {
            return Err(failure(RuntimeErrorCode::PolicyBlocked));
        }
        request.validate(&self.config.spec)?;
        for &class in &request.source_data_classes {
            self.config.content_policy.check(
                RuntimeOperation::EmbeddingGeneration,
                RuntimeTransport::Http,
                class,
            )?;
        }
        if cancel.is_cancelled() {
            return Err(failure(RuntimeErrorCode::Cancelled));
        }
        Ok(())
    }

    fn receipt(
        &self,
        classes: Vec<DataClass>,
        served_model: Option<String>,
        usage: UsageReport,
        terminal_diagnostic: Option<RuntimeDiagnostic>,
    ) -> DataMovementReceipt {
        let route = self.route.route();
        let placement = ModelPlacement::at(self.embeddings_url.as_str());
        let identity = if served_model.is_some() {
            ModelIdentitySource::Served
        } else {
            ModelIdentitySource::Requested
        };
        DataMovementReceipt {
            route_id: route.id.0.into(),
            provider_id: route.provider_id.0.into(),
            endpoint_class: match route.kind.egress() {
                EgressBoundary::LoopbackEndpoint => "loopback_http",
                _ => "openai_compatible_http",
            }
            .into(),
            egress: route.kind.egress(),
            requested_model: Some(
                model_id::for_place(&self.config.spec.model_id, placement.ran_remotely()).into(),
            ),
            served_model: served_model
                .map(|m| model_id::owned_for_place(m, placement.ran_remotely())),
            model_identity_source: identity,
            model_placement: placement,
            data_classes: classes,
            usage,
            terminal_diagnostic,
        }
    }

    fn error(
        &self,
        classes: Vec<DataClass>,
        diagnostic: RuntimeDiagnostic,
        invalid_response: Option<EmbeddingResponseError>,
    ) -> EmbeddingCallError {
        EmbeddingCallError {
            receipt: Box::new(self.receipt(
                classes,
                None,
                UsageReport::default(),
                Some(diagnostic),
            )),
            invalid_response,
        }
    }
}

#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    input: Vec<std::borrow::Cow<'a, str>>,
    encoding_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

#[derive(Deserialize)]
struct WireVector {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct WireResponse {
    data: Vec<WireVector>,
    model: Option<String>,
    usage: Option<WireUsage>,
}

fn http_code(status: reqwest::StatusCode) -> RuntimeErrorCode {
    match status.as_u16() {
        401 | 403 => RuntimeErrorCode::CredentialRejected,
        429 => RuntimeErrorCode::RateLimited,
        400..=499 => RuntimeErrorCode::RequestRejected,
        _ => RuntimeErrorCode::ProviderUnavailable,
    }
}

fn transport_code(error: &reqwest::Error) -> RuntimeErrorCode {
    if error.is_builder() {
        RuntimeErrorCode::InvalidConfiguration
    } else if error.is_timeout() {
        RuntimeErrorCode::Timeout
    } else if error.is_decode() {
        RuntimeErrorCode::InvalidResponse
    } else {
        RuntimeErrorCode::NetworkUnreachable
    }
}

#[async_trait]
impl EmbeddingProvider for EmbeddingHttpProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            provider_id: self.route.route().provider_id.0.into(),
            egress: self.route.route().kind.egress(),
            supports_streaming: false,
            supports_cancellation: true,
            supports_health_probe: true,
        }
    }

    fn spec(&self) -> &EmbeddingModelSpec {
        &self.config.spec
    }

    async fn embed(
        &self,
        request: EmbeddingRequest,
        cancel: CancellationToken,
    ) -> Result<EmbeddingResponse, EmbeddingCallError> {
        self.admit(&request, &cancel)
            .map_err(|d| self.error(Vec::new(), d, None))?;
        let wire = WireRequest {
            model: &self.spec().model_id,
            input: request
                .inputs
                .iter()
                .map(|input| {
                    let prefix = self.config.prefixes.for_purpose(input.purpose);
                    if prefix.is_empty() {
                        std::borrow::Cow::Borrowed(input.text.as_str())
                    } else {
                        std::borrow::Cow::Owned(format!("{prefix}{}", input.text))
                    }
                })
                .collect(),
            encoding_format: "float",
            dimensions: request.dimensions,
        };
        // Once polled, the attempt may have transferred content even on failure.
        let mut attempted = false;
        let exchange = async {
            attempted = true;
            let response = self
                .authenticated(self.client.post(self.embeddings_url.clone()))
                .json(&wire)
                .send()
                .await
                .map_err(|error| {
                    // A builder error is a known refusal before transport.
                    attempted = !error.is_builder();
                    transport_code(&error)
                })?;
            if !response.status().is_success() {
                return Err(http_code(response.status()));
            }
            response
                .json::<WireResponse>()
                .await
                .map_err(|e| transport_code(&e))
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(RuntimeErrorCode::Cancelled),
            result = exchange => result,
        };
        let mut response = result.map_err(|code| {
            self.error(
                if attempted {
                    request.source_data_classes.clone()
                } else {
                    Vec::new()
                },
                failure(code),
                None,
            )
        })?;
        let usage = UsageReport {
            input_tokens: response.usage.as_ref().and_then(|u| u.prompt_tokens),
            total_tokens: response.usage.as_ref().and_then(|u| u.total_tokens),
            embedding_inputs: Some(request.inputs.len() as u64),
            ..UsageReport::default()
        };
        let receipt = self.receipt(
            request.source_data_classes.clone(),
            response.model.take(),
            usage,
            None,
        );
        // The endpoint answered and may have billed the call, so an answer
        // rejected below keeps the usage and served model it reported.
        let rejected = |receipt: DataMovementReceipt, invalid_response| EmbeddingCallError {
            receipt: Box::new(DataMovementReceipt {
                terminal_diagnostic: Some(failure(RuntimeErrorCode::InvalidResponse)),
                ..receipt
            }),
            invalid_response,
        };
        response.data.sort_unstable_by_key(|item| item.index);
        if response
            .data
            .iter()
            .enumerate()
            .any(|(index, item)| item.index != index)
        {
            return Err(rejected(receipt, None));
        }
        let vectors = response
            .data
            .into_iter()
            .map(|item| item.embedding)
            .collect();
        EmbeddingResponse::try_new(&request, self.spec(), vectors, None, receipt.clone())
            .map_err(|error| rejected(receipt, Some(error)))
    }
}

#[async_trait]
impl ProviderHealthProbe for EmbeddingHttpProvider {
    fn provider_id(&self) -> ProviderId {
        self.route.route().provider_id
    }

    async fn probe(
        &self,
        privacy_mode: PrivacyMode,
        cancel: CancellationToken,
    ) -> Result<HealthProbeOutcome, RuntimeDiagnostic> {
        let start = Instant::now();
        let probe_diagnostic = |code| {
            RuntimeErrorDiagnostic::new(
                code,
                false,
                match code {
                    RuntimeErrorCode::PolicyBlocked => RuntimeSafeRecoveryAction::ReviewPolicy,
                    RuntimeErrorCode::InvalidConfiguration => {
                        RuntimeSafeRecoveryAction::ReviewConfiguration
                    }
                    RuntimeErrorCode::CredentialRejected => {
                        RuntimeSafeRecoveryAction::ReenterCredential
                    }
                    _ => RuntimeSafeRecoveryAction::None,
                },
                RuntimeDiagnosticContext::new(RuntimeOperation::ProviderReadiness)
                    .with_transport(RuntimeTransport::Http),
            )
            .into()
        };
        if self.route.route().kind.egress() == EgressBoundary::Cloud
            && privacy_mode != PrivacyMode::ByokCloud
        {
            return Err(probe_diagnostic(RuntimeErrorCode::PolicyBlocked));
        }
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(probe_diagnostic(RuntimeErrorCode::Cancelled)),
            result = self.authenticated(self.client.get(self.models_url.clone())).send() => result.map_err(|e| probe_diagnostic(transport_code(&e)))?,
        };
        if !response.status().is_success() {
            return Err(probe_diagnostic(http_code(response.status())));
        }
        // No request body or model identifier, and no response payload is logged.
        Ok(HealthProbeOutcome {
            healthy: true,
            latency_ms: start.elapsed().as_millis().min(u64::MAX as u128) as u64,
            available_models: None,
        })
    }
}

#[cfg(test)]
mod tests;
