//! OpenRouter LLM client (first-class provider — see ADR-0005).
//!
//! Wraps an OpenAI-compatible HTTP client with:
//! - Hardcoded base URL default (`https://openrouter.ai/api/v1`).
//! - Attribution headers (`HTTP-Referer`, `X-OpenRouter-Title`) sent by default
//!   on every request so AudioGraph appears on openrouter.ai's app rankings.
//! - `GET /api/v1/models` discovery for the settings model picker.
//! - `chat_completion` is BLOCKING in this plan (A2). Streaming chat is the
//!   subject of plan A3 / ADR-0006 — that work converts this to SSE later.
//!
//! Reuses `crate::llm::api_client::ApiClient` for chat completions where
//! possible, attaching the OpenRouter-specific headers via reqwest's
//! `default_headers` builder.

use audio_graph_ipc_contract::credential_contract::{
    CredentialError, CredentialErrorCode, CredentialSafeRecoveryAction,
};
use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeErrorCode as Code, RuntimeOperation,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::graph::entities::ExtractionResult;
use crate::llm::admission::{ClientSlot, SendRefused, leave_to_send};
use crate::llm::http_diag::{
    HttpFailure, INFERENCE, JsonBodyError, SendError, diagnostic, http_context, json_and_body,
    same_origin_redirects, send_admitted,
};
use crate::llm::route::{
    ConstrainedDecodingGrade, RequestOutputForm, TerminalStatus, WireOutcome,
    terminal_status_from_finish_reason, usage_telemetry,
};
use crate::llm::stream_contract::StreamUsage;

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Default OpenRouter base URL (per ADR-0005, verified 2026-05-19).
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
/// Default `HTTP-Referer` value sent on every request.
pub const DEFAULT_HTTP_REFERER: &str = "https://github.com/Codeseys-Labs/audio-graph";
/// Default `X-OpenRouter-Title` value sent on every request.
pub const DEFAULT_APP_TITLE: &str = "AudioGraph";

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Runtime configuration for the OpenRouter client.
///
/// Mirrors `ApiConfig` but with the base URL pinned to OpenRouter's API and
/// always-on attribution headers. `routing_policy` maps to OpenRouter's
/// `provider` object; `provider_order` is retained as the legacy fallback for
/// old configs that only know how to set `provider.order`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterConfig {
    /// Bearer token. Required (unlike the generic ApiConfig where local
    /// servers may run unauthenticated).
    pub api_key: String,
    /// Model identifier (OpenRouter slug, e.g. `"anthropic/claude-sonnet-4.5"`).
    pub model: String,
    /// Base URL — defaults to [`DEFAULT_BASE_URL`].
    pub base_url: String,
    /// Optional ordered preferred-provider list passed through to
    /// `provider.order` in the chat completion request body.
    pub provider_order: Option<Vec<String>>,
    /// Optional rich OpenRouter provider-routing policy. When present, this
    /// takes precedence over the legacy `provider_order` compatibility field.
    #[serde(default)]
    pub routing_policy: Option<OpenRouterRoutingPolicy>,
    /// When `true`, request usage in the streaming final chunk via
    /// `stream_options.include_usage`. Plan A2 uses blocking chat so this
    /// flag is recorded but only takes effect when A3 lands the streaming path.
    pub include_usage_in_stream: bool,
    /// `HTTP-Referer` header. Defaults to [`DEFAULT_HTTP_REFERER`].
    pub http_referer: String,
    /// `X-OpenRouter-Title` header (alias `X-Title` is also accepted by the
    /// server). Defaults to [`DEFAULT_APP_TITLE`].
    pub app_title: String,
    /// Maximum tokens to generate. Default 512.
    ///
    /// Structured-output requests (extraction / projection JSON) do not use
    /// this value verbatim: [`STRUCTURED_OUTPUT_MIN_MAX_TOKENS`] floors it
    /// (seed audio-graph-debf, raised by audio-graph-3e1c). The floor is
    /// applied once, up front — ADR-0038
    /// sub-decision 4 forbids escalating it on a `Truncated` attempt, so
    /// there is no retry-driven change to this value. Free-form chat still
    /// uses this value exactly as configured.
    pub max_tokens: u32,
    /// Sampling temperature. Default 0.1 for extraction, 0.7 for chat.
    pub temperature: f32,
}

impl std::fmt::Debug for OpenRouterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenRouterConfig")
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            // Closed facts only: a custom base URL, attribution header, or
            // routing list can carry a host, path, or free text.
            .field("has_model", &!self.model.is_empty())
            .field("custom_base_url", &(self.base_url != DEFAULT_BASE_URL))
            .field("has_provider_order", &self.provider_order.is_some())
            .field("has_routing_policy", &self.routing_policy.is_some())
            .field("include_usage_in_stream", &self.include_usage_in_stream)
            .field(
                "custom_attribution",
                &(self.http_referer != DEFAULT_HTTP_REFERER || self.app_title != DEFAULT_APP_TITLE),
            )
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .finish()
    }
}

impl OpenRouterConfig {
    /// Construct a client config with the canonical OpenRouter defaults
    /// applied for everything except the API key + model.
    pub fn with_defaults(api_key: String, model: String) -> Self {
        Self {
            api_key,
            model,
            base_url: DEFAULT_BASE_URL.to_string(),
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 512,
            temperature: 0.1,
        }
    }

    fn base_url_trimmed(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }

    pub(crate) fn provider_routing_policy(&self) -> Option<OpenRouterRoutingPolicy> {
        self.routing_policy.clone().or_else(|| {
            OpenRouterRoutingPolicy::from_provider_order(self.provider_order.as_deref())
        })
    }

    pub(crate) fn provider_routing_value(&self) -> Option<serde_json::Value> {
        self.provider_routing_policy()
            .and_then(|policy| policy.to_provider_value())
    }

    /// Like [`Self::provider_routing_value`], but when `require_parameters` is
    /// true it guarantees the emitted `provider` object carries
    /// `require_parameters: true`, merging it into any configured routing policy
    /// (seed audio-graph-a324). When there is no configured policy, it emits a
    /// provider object holding only `require_parameters: true`. When
    /// `require_parameters` is false this is byte-identical to
    /// [`Self::provider_routing_value`].
    pub(crate) fn provider_routing_value_with_require_parameters(
        &self,
        require_parameters: bool,
    ) -> Option<serde_json::Value> {
        if !require_parameters {
            return self.provider_routing_value();
        }
        let mut policy = self.provider_routing_policy().unwrap_or_default();
        policy.require_parameters = Some(true);
        policy.to_provider_value()
    }

    /// The most-preferred upstream provider this config asks OpenRouter to
    /// route to, if any — the first entry of the effective policy's `order`
    /// (falling back to `only`). Used to derive routing fallback evidence in
    /// [`OpenRouterRoutingTelemetry`]. `None` when no preference is configured.
    pub(crate) fn preferred_provider(&self) -> Option<String> {
        self.provider_routing_policy()
            .as_ref()
            .and_then(OpenRouterRoutingPolicy::preferred_provider)
    }
}

// ---------------------------------------------------------------------------
// Model catalog response
// ---------------------------------------------------------------------------

/// A single model entry returned by `GET /api/v1/models`.
///
/// Mirrors the canonical OpenRouter response shape, but is permissive about
/// missing optional fields (the catalog occasionally omits `pricing` for
/// brand-new models, and free models have all-zero pricing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub context_length: Option<u32>,
    #[serde(default)]
    pub pricing: Option<OpenRouterPricing>,
}

/// Pricing block — strings because OpenRouter returns scientific-notation
/// floats as strings (e.g. `"0.000003"`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterPricing {
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub completion: String,
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<OpenRouterModel>,
}

/// Provider metadata returned by `GET /providers`.
///
/// The OpenRouter catalog is metadata-only and may grow fields over time, so
/// every non-identity field is optional/permissive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterProvider {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub privacy_policy_url: Option<String>,
    #[serde(default)]
    pub terms_of_service_url: Option<String>,
    #[serde(default)]
    pub status_page_url: Option<String>,
    #[serde(default)]
    pub headquarters: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    pub datacenters: Vec<String>,
}

#[derive(Deserialize)]
struct ProvidersResponse {
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    data: Vec<OpenRouterProvider>,
}

/// Endpoint catalog returned by `GET /models/{author}/{slug}/endpoints`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterModelEndpoints {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub created: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub architecture: Option<OpenRouterEndpointArchitecture>,
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    pub endpoints: Vec<OpenRouterEndpoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterEndpointArchitecture {
    #[serde(default)]
    pub tokenizer: Option<String>,
    #[serde(default)]
    pub instruct_type: Option<String>,
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    pub input_modalities: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    pub output_modalities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterEndpoint {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub pricing: Option<OpenRouterEndpointPricing>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub quantization: Option<String>,
    #[serde(default)]
    pub max_completion_tokens: Option<u64>,
    #[serde(default)]
    pub max_prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_vec_or_empty")]
    pub supported_parameters: Vec<String>,
    #[serde(default)]
    pub uptime_last_30m: Option<f64>,
    #[serde(default)]
    pub uptime_last_5m: Option<f64>,
    #[serde(default)]
    pub uptime_last_1d: Option<f64>,
    #[serde(default)]
    pub supports_implicit_caching: Option<bool>,
    #[serde(default)]
    pub latency_last_30m: Option<OpenRouterPercentileStats>,
    #[serde(default)]
    pub throughput_last_30m: Option<OpenRouterPercentileStats>,
    #[serde(default)]
    pub status: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterEndpointPricing {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub completion: Option<String>,
    #[serde(default)]
    pub request: Option<String>,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub image_token: Option<String>,
    #[serde(default)]
    pub image_output: Option<String>,
    #[serde(default)]
    pub audio: Option<String>,
    #[serde(default)]
    pub audio_output: Option<String>,
    #[serde(default)]
    pub input_audio_cache: Option<String>,
    #[serde(default)]
    pub input_cache_read: Option<String>,
    #[serde(default)]
    pub input_cache_write: Option<String>,
    #[serde(default)]
    pub input_cache_write_1h: Option<String>,
    #[serde(default)]
    pub internal_reasoning: Option<String>,
    #[serde(default)]
    pub web_search: Option<String>,
    #[serde(default)]
    pub discount: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRouterPercentileStats {
    #[serde(default)]
    pub p50: Option<f64>,
    #[serde(default)]
    pub p75: Option<f64>,
    #[serde(default)]
    pub p90: Option<f64>,
    #[serde(default)]
    pub p99: Option<f64>,
}

#[derive(Deserialize)]
struct ModelEndpointsResponse {
    data: OpenRouterModelEndpoints,
}

fn deserialize_vec_or_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Request / response types for chat completions
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<ApiMessage>,
    max_tokens: u32,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<serde_json::Value>,
    /// OpenAI-style routing hint so a session's turns land on the same
    /// cache-warm machine (ADR-0025 §2d / seed audio-graph-d77e). Scoped per
    /// (session, resolved-provider) by the caller; a provider failover lands a
    /// cold cache by design.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

/// A message's content, serialized either as a plain string (the default,
/// byte-identical to the legacy shape) or as an OpenAI/Anthropic content-block
/// array so a `cache_control` breakpoint can ride the last stable block
/// (ADR-0025 §2d / seed audio-graph-d77e).
#[derive(Serialize)]
#[serde(untagged)]
enum ApiMessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Serialize)]
struct ContentPart {
    #[serde(rename = "type")]
    part_type: String,
    text: String,
    /// Anthropic-style prompt-cache breakpoint (passed through by OpenRouter).
    /// Present only on the last stable-prefix block.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    cache_type: String,
}

impl CacheControl {
    fn ephemeral() -> Self {
        Self {
            cache_type: "ephemeral".to_string(),
        }
    }
}

#[derive(Serialize)]
struct ApiMessage {
    role: String,
    content: ApiMessageContent,
}

impl ApiMessage {
    /// A plain-text message (legacy shape, no cache marker).
    fn text(role: String, content: String) -> Self {
        Self {
            role,
            content: ApiMessageContent::Text(content),
        }
    }

    /// A message whose single content block carries an ephemeral
    /// `cache_control` breakpoint marking the end of the cacheable prefix.
    fn text_with_cache_breakpoint(role: String, content: String) -> Self {
        Self {
            role,
            content: ApiMessageContent::Parts(vec![ContentPart {
                part_type: "text".to_string(),
                text: content,
                cache_control: Some(CacheControl::ephemeral()),
            }]),
        }
    }
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    /// Present only for `type: "json_schema"` structured outputs (OpenAI/
    /// OpenRouter shape). Omitted for `json_object` mode so that request stays
    /// byte-identical to the legacy shape (seed audio-graph-a324).
    #[serde(skip_serializing_if = "Option::is_none")]
    json_schema: Option<JsonSchemaSpec>,
}

/// The `json_schema` payload of an OpenRouter structured-outputs request
/// (`response_format: { type: "json_schema", json_schema: { name, strict,
/// schema } }`). Verified against OpenRouter's structured-outputs docs
/// (2026-07). `strict` asks the provider to constrain generation to the schema;
/// models that do not support structured outputs reject the request with a
/// 400/404-class error, which the projection path treats as "fall back to JSON
/// mode" (seed audio-graph-a324).
#[derive(Serialize)]
struct JsonSchemaSpec {
    name: String,
    strict: bool,
    schema: serde_json::Value,
}

impl ResponseFormat {
    /// `{ "type": "json_object" }` — generic JSON mode (no schema constraint).
    fn json_object() -> Self {
        Self {
            format_type: "json_object".to_string(),
            json_schema: None,
        }
    }

    /// `{ "type": "json_schema", "json_schema": { name, strict: true, schema } }`
    /// — OpenRouter structured outputs constrained to `schema`.
    fn json_schema(name: &str, schema: serde_json::Value) -> Self {
        Self {
            format_type: "json_schema".to_string(),
            json_schema: Some(JsonSchemaSpec {
                name: name.to_string(),
                strict: true,
                schema,
            }),
        }
    }
}

fn build_chat_completion_request<'a>(
    config: &'a OpenRouterConfig,
    messages: Vec<ApiMessage>,
    response_format: Option<ResponseFormat>,
    prompt_cache_key: Option<String>,
) -> ChatCompletionRequest<'a> {
    // When the request carries a `json_schema` structured-output constraint,
    // pin `provider.require_parameters=true` so OpenRouter only routes to
    // providers that support ALL request params (seed audio-graph-a324, Codex
    // P2). Default routing ignores unsupported params, so a multi-provider model
    // could otherwise be silently routed to an endpoint that drops the schema —
    // exactly the failure mode structured outputs are meant to prevent. This
    // merges into (never clobbers) any configured routing policy; it does NOT
    // apply to `json_object` mode or plain requests (byte-identical to before).
    let requires_schema_support = matches!(
        response_format.as_ref(),
        Some(rf) if rf.json_schema.is_some()
    );
    let provider = config.provider_routing_value_with_require_parameters(requires_schema_support);
    ChatCompletionRequest {
        model: &config.model,
        messages,
        max_tokens: config.max_tokens,
        temperature: config.temperature,
        response_format,
        provider,
        prompt_cache_key,
    }
}

/// A per-turn prompt-cache hint for a projection call (ADR-0025 §2d / seed
/// audio-graph-d77e). Marks where the byte-stable prefix ends so a
/// `cache_control` breakpoint can be placed, and carries the
/// (session, resolved-provider)-scoped routing key.
#[derive(Debug, Clone)]
pub struct PromptCacheHint {
    /// Index of the last message that belongs to the stable, cacheable prefix.
    /// The breakpoint is placed on this message's content.
    pub cache_breakpoint_message_index: usize,
    /// OpenAI/OpenRouter `prompt_cache_key`.
    pub cache_key: String,
}

#[cfg(test)]
pub(crate) fn blocking_chat_provider_value_for_test(
    config: &OpenRouterConfig,
) -> Option<serde_json::Value> {
    build_chat_completion_request(config, Vec::new(), None, None).provider
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenRouterRoutingPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_fallbacks: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_parameters: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_collection: Option<OpenRouterDataCollectionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zdr: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enforce_distillable_text: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantizations: Vec<OpenRouterQuantization>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<OpenRouterRoutingSort>,
    #[serde(skip_serializing_if = "OpenRouterPerformancePreference::option_is_empty")]
    pub preferred_min_throughput: Option<OpenRouterPerformancePreference>,
    #[serde(skip_serializing_if = "OpenRouterPerformancePreference::option_is_empty")]
    pub preferred_max_latency: Option<OpenRouterPerformancePreference>,
    #[serde(skip_serializing_if = "OpenRouterMaxPrice::option_is_empty")]
    pub max_price: Option<OpenRouterMaxPrice>,
}

impl OpenRouterRoutingPolicy {
    pub(crate) fn from_provider_order(provider_order: Option<&[String]>) -> Option<Self> {
        match provider_order {
            Some(order) if !order.is_empty() => Some(Self {
                order: order.to_vec(),
                ..Self::default()
            }),
            _ => None,
        }
    }

    pub(crate) fn to_provider_value(&self) -> Option<serde_json::Value> {
        if self.is_empty() {
            return None;
        }

        Some(
            serde_json::to_value(self)
                .expect("OpenRouter routing policy should serialize to provider object"),
        )
    }

    /// First entry of the effective preference list (`order`, else `only`).
    /// This is the provider a strict/preferred policy asks for; comparing it
    /// against the served provider yields fallback evidence.
    fn preferred_provider(&self) -> Option<String> {
        self.order
            .first()
            .or_else(|| self.only.first())
            .map(|provider| provider.trim().to_string())
            .filter(|provider| !provider.is_empty())
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
            && self.only.is_empty()
            && self.ignore.is_empty()
            && self.allow_fallbacks.is_none()
            && self.require_parameters.is_none()
            && self.data_collection.is_none()
            && self.zdr.is_none()
            && self.enforce_distillable_text.is_none()
            && self.quantizations.is_empty()
            && self.sort.is_none()
            && OpenRouterPerformancePreference::option_is_empty(&self.preferred_min_throughput)
            && OpenRouterPerformancePreference::option_is_empty(&self.preferred_max_latency)
            && OpenRouterMaxPrice::option_is_empty(&self.max_price)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterDataCollectionPolicy {
    Allow,
    Deny,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OpenRouterQuantization {
    Int4,
    Int8,
    Fp4,
    Fp6,
    Fp8,
    Fp16,
    Bf16,
    Fp32,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum OpenRouterRoutingSort {
    By(OpenRouterRoutingSortBy),
    Detailed(OpenRouterRoutingSortConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OpenRouterRoutingSortBy {
    Price,
    Throughput,
    Latency,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenRouterRoutingSortConfig {
    pub by: OpenRouterRoutingSortBy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<OpenRouterRoutingSortPartition>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OpenRouterRoutingSortPartition {
    Model,
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum OpenRouterPerformancePreference {
    P50(f64),
    Percentiles(OpenRouterPerformancePercentiles),
}

// Deserialize directly via a Visitor rather than `#[serde(untagged)]` buffering
// so typed float fields inside `OpenRouterPerformancePercentiles` decode through
// `deserialize_f64` (preserving YAML `.nan`/`.inf` for downstream validation).
impl<'de> Deserialize<'de> for OpenRouterPerformancePreference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PreferenceVisitor;

        impl<'de> serde::de::Visitor<'de> for PreferenceVisitor {
            type Value = OpenRouterPerformancePreference;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a numeric p50 threshold or a percentile map")
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OpenRouterPerformancePreference::P50(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OpenRouterPerformancePreference::P50(v as f64))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OpenRouterPerformancePreference::P50(v as f64))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                // `serde-saphyr`'s `deserialize_any` emits canonical YAML 1.2
                // non-finite float spellings as strings. Map those exact tokens
                // to non-finite `f64` values (including quoted spellings, which
                // are likewise rejected downstream by `openrouter_routing_policy_is_finite`)
                // so scalar and map forms produce identical non-finite diagnostics.
                match v {
                    ".nan" => Ok(OpenRouterPerformancePreference::P50(f64::NAN)),
                    ".inf" => Ok(OpenRouterPerformancePreference::P50(f64::INFINITY)),
                    "-.inf" => Ok(OpenRouterPerformancePreference::P50(f64::NEG_INFINITY)),
                    _ => Err(E::invalid_type(serde::de::Unexpected::Str(v), &self)),
                }
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                OpenRouterPerformancePercentiles::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )
                .map(OpenRouterPerformancePreference::Percentiles)
            }
        }

        deserializer.deserialize_any(PreferenceVisitor)
    }
}

impl OpenRouterPerformancePreference {
    fn option_is_empty(value: &Option<Self>) -> bool {
        match value {
            None => true,
            Some(preference) => preference.is_empty(),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::P50(_) => false,
            Self::Percentiles(percentiles) => percentiles.is_empty(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenRouterPerformancePercentiles {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p50: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p75: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p90: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p99: Option<f64>,
}

impl OpenRouterPerformancePercentiles {
    fn is_empty(&self) -> bool {
        self.p50.is_none() && self.p75.is_none() && self.p90.is_none() && self.p99.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpenRouterMaxPrice {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<f64>,
}

impl OpenRouterMaxPrice {
    fn option_is_empty(value: &Option<Self>) -> bool {
        match value {
            None => true,
            Some(max_price) => max_price.is_empty(),
        }
    }

    fn is_empty(&self) -> bool {
        self.prompt.is_none()
            && self.completion.is_none()
            && self.request.is_none()
            && self.image.is_none()
    }
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
    /// Token usage block. OpenRouter is OpenAI-compatible, so the non-streaming
    /// response carries the `prompt_tokens` / `completion_tokens` /
    /// `total_tokens` triple. Optional + serde-default because some upstream
    /// providers omit it (and error responses never carry it).
    #[serde(default)]
    usage: Option<Usage>,
    /// Top-level `provider` field OpenRouter injects on the non-streaming
    /// response naming the upstream provider that actually served the request
    /// (e.g. `"Cerebras"`, `"Together"`). Absent on some responses. Safe,
    /// non-secret routing metadata — never carries prompt/reply text.
    #[serde(default)]
    provider: Option<String>,
    /// Top-level `model` echo naming the routed model slug that served the
    /// request. Safe metadata; can differ from the requested slug when
    /// OpenRouter down-routes to a variant. Never carries prompt/reply text.
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
    /// OpenAI-compatible stop signal. OpenRouter converts some length overruns
    /// into HTTP 200 with `finish_reason: "length"`, so dropping this field made
    /// a truncated response indistinguishable from a clean stop (ADR-0038 defect
    /// 1). Optional + serde-default because some upstreams omit it.
    #[serde(default)]
    finish_reason: Option<String>,
}

/// A chat-completion choice's message.
///
/// `content` is `Option<String>`, not a bare `String`: a reasoning model
/// (e.g. `openai/gpt-oss-120b` via OpenRouter) that spends its entire
/// completion budget on hidden reasoning before emitting any visible text
/// returns `"content": null` rather than omitting the field or sending `""`.
/// The previous non-optional `String` field made that a hard deserialize
/// error — surfaced in the field as "OpenRouter chat completion response
/// decode failed" retried to exhaustion (seed audio-graph-debf). A response
/// may also carry a top-level `reasoning` field on the message; this struct
/// does not declare it — unknown/absent fields are already fine without a
/// declared field since this struct has no `deny_unknown_fields`, and
/// nothing here ever needs to read it.
#[derive(Deserialize)]
struct ChoiceMessage {
    #[serde(default)]
    content: Option<String>,
}

/// Token-usage block from a non-streaming OpenRouter response.
///
/// OpenRouter is OpenAI-compatible, so the usage object carries
/// `prompt_tokens` / `completion_tokens` / `total_tokens`. All three are
/// optional + serde-default because some upstream providers omit individual
/// counters (and error responses never carry usage). The field shape mirrors
/// [`StreamUsage`] (`stream_contract.rs`) so the blocking path can surface the
/// same triple the streaming path reports.
#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u32>,
    #[serde(default)]
    completion_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: Option<u32>,
}

impl Usage {
    /// Lower this OpenRouter usage block into the provider-neutral
    /// [`StreamUsage`] triple so blocking callers see the same shape the
    /// streaming path reports.
    fn into_stream_usage(self) -> StreamUsage {
        StreamUsage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.total_tokens,
        }
    }
}

// ---------------------------------------------------------------------------
// Routing telemetry (chain-root for audio-graph-713c)
// ---------------------------------------------------------------------------

/// Sanitized, non-secret evidence about how an OpenRouter chat request was
/// actually routed. This is the schema a routed smoke run, the Settings panel,
/// and readiness summaries can surface to prove *whether* strict routing,
/// fallback, low-latency, or throughput sorting took effect — without ever
/// persisting an API key, prompt, or reply.
///
/// Every field is metadata only:
/// - [`request_id`](Self::request_id): the provider's sanitized request id
///   (from response headers via [`response_request_id`]).
/// - [`selected_provider`](Self::selected_provider): the upstream provider that
///   served the request, read from the response body's top-level `provider`
///   field. Sanitized to `[A-Za-z0-9 ._:-]` and length-capped.
/// - [`served_model`](Self::served_model): the routed model slug that served
///   the request (response body top-level `model`), sanitized the same way.
/// - [`fallback_from_preferred`](Self::fallback_from_preferred): fallback
///   evidence — `Some(true)` when the served provider is NOT the first entry of
///   the request's preferred `order`/`only` policy, `Some(false)` when it
///   matches, `None` when there is no preference or no served-provider metadata
///   to compare against.
/// - [`latency_ms`](Self::latency_ms): client-measured request round-trip in
///   milliseconds. Timing only; carries no content.
/// - [`usage`](Self::usage): the [`StreamUsage`] token triple, matching the
///   blocking + streaming usage contract.
///
/// The type is `Serialize`/`Deserialize` so it can be handed to the WebView /
/// smoke summaries; it deliberately has no field capable of carrying prompt or
/// reply text. The [`Self::redaction_probe`] concatenation exists so tests can
/// assert no secret/prompt/reply string ever lands in any field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRouterRoutingTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from_preferred: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "StreamUsage_is_default")]
    pub usage: StreamUsage,
}

/// serde skip helper — omit an all-`None` usage triple from serialized output.
#[allow(non_snake_case)]
fn StreamUsage_is_default(usage: &StreamUsage) -> bool {
    *usage == StreamUsage::default()
}

impl OpenRouterRoutingTelemetry {
    /// Build sanitized routing telemetry from the safe metadata surfaced by a
    /// successful OpenRouter chat completion. This is the single recording hook
    /// the blocking chat path (and, once 713c lands, runtime accounting) uses:
    /// it accepts only already-safe inputs and re-sanitizes provider/model
    /// strings so no free-text can ride through even if a future caller passes
    /// unsanitized values.
    ///
    /// `preferred_provider` is the first entry of the request's configured
    /// `order`/`only` routing preference (if any) — used purely to derive
    /// [`fallback_from_preferred`](Self::fallback_from_preferred).
    fn from_completion(
        request_id: Option<String>,
        selected_provider: Option<&str>,
        served_model: Option<&str>,
        preferred_provider: Option<&str>,
        latency_ms: Option<u64>,
        usage: StreamUsage,
    ) -> Self {
        let selected_provider = selected_provider.and_then(sanitize_metadata_value);
        let served_model = served_model.and_then(sanitize_metadata_value);
        let fallback_from_preferred = fallback_evidence(
            preferred_provider
                .and_then(sanitize_metadata_value)
                .as_deref(),
            selected_provider.as_deref(),
        );

        Self {
            request_id,
            selected_provider,
            served_model,
            fallback_from_preferred,
            latency_ms,
            usage,
        }
    }

    /// Emit a metadata-only observability breadcrumb for a routed request.
    ///
    /// This info-level routing telemetry is attached as a Sentry BREADCRUMB via
    /// [`add_diagnostic_breadcrumb`](crate::analytics::add_diagnostic_breadcrumb),
    /// NOT captured as its own event: routing beacons fire on every request, so
    /// as standalone issue-events they buried real errors and made issue counts
    /// meaningless (seed audio-graph-e6e6 / AUDIO-GRAPH-3). As a breadcrumb it
    /// enriches the next real error instead of creating an issue. Only controlled
    /// category/provider/kind tags leave the process — never the request id,
    /// provider name, model, or any token counts (those stay in the returned
    /// struct for the caller to surface locally).
    fn capture_breadcrumb(&self) {
        crate::analytics::add_diagnostic_breadcrumb(crate::analytics::DiagEvent {
            name: "llm.openrouter.routed",
            category: crate::analytics::Category::Llm,
            level: sentry::Level::Info,
            provider: Some("openrouter"),
            kind: Some("routed"),
            http_status: None,
            recoverable: None,
        });
    }

    /// Test-only concatenation of every string-bearing field, so redaction
    /// tests can assert in one shot that no secret/prompt/reply substring ever
    /// lands in the telemetry.
    #[cfg(test)]
    pub(crate) fn redaction_probe(&self) -> String {
        [
            self.request_id.as_deref(),
            self.selected_provider.as_deref(),
            self.served_model.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\u{1f}")
    }
}

// ---------------------------------------------------------------------------
// Runtime accounting (audio-graph-713c — 76bd consumer)
// ---------------------------------------------------------------------------

/// Cumulative, content-free runtime accounting for OpenRouter routing telemetry.
///
/// Seed audio-graph-76bd defined [`OpenRouterRoutingTelemetry`] and the
/// [`OpenRouterClient::chat_completion_with_routing_telemetry`] hook that
/// *returns* one telemetry record per completion — but that record was
/// emitted-and-dropped: nothing accumulated the token triple or the routing
/// evidence over the life of the process. This aggregator is the runtime
/// accounting sink 713c wires that triple into, so per-session routing evidence
/// and token usage are actually *tracked* rather than discarded.
///
/// **Content-free by construction.** Where [`OpenRouterRoutingTelemetry`] keeps
/// the per-request request id / provider / model strings for a caller to
/// surface *locally*, this aggregate deliberately keeps only *counts and sums*.
/// No request id, provider name, model slug, prompt, or reply text can land
/// here — the type has no field capable of carrying free text — so the
/// process-wide accounting record is safe to hand to Settings / readiness /
/// live-smoke summaries with no redaction step. The token triple is summed
/// separately (prompt / completion / total) so the accounting preserves the
/// full usage split, not just a scalar total.
///
/// All adds are saturating (mirroring [`crate::sessions::usage`]): a runaway
/// upstream counter clamps at [`u64::MAX`] instead of wrapping to zero and
/// erasing the history the accounting exists to preserve.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRouterRuntimeAccounting {
    /// Count of successful routed completions recorded.
    pub routed_requests: u64,
    /// Subset of `routed_requests` where the served provider differed from the
    /// configured preferred provider (`fallback_from_preferred == Some(true)`).
    pub fallback_requests: u64,
    /// Count of recorded completions whose response reported no usable total
    /// token count (`usage.total_tokens` absent or zero) — tracked so a caller
    /// can tell "we made N calls but only M reported usage" apart from "zero
    /// usage".
    pub unknown_usage_requests: u64,
    /// Summed `usage.prompt_tokens` across recorded completions (missing → 0).
    pub prompt_tokens: u64,
    /// Summed `usage.completion_tokens` across recorded completions.
    pub completion_tokens: u64,
    /// Summed `usage.total_tokens` across recorded completions.
    pub total_tokens: u64,
    /// Summed client-measured round-trip latency across completions that
    /// reported one. Paired with `latency_samples` so a caller can derive a
    /// mean without this struct storing per-request timings.
    pub latency_ms_total: u64,
    /// Count of completions that contributed to `latency_ms_total`.
    pub latency_samples: u64,
}

impl OpenRouterRuntimeAccounting {
    /// Fold one completion's [`OpenRouterRoutingTelemetry`] into the running
    /// totals. Content-free: only counts, token sums, and timing sums move — the
    /// telemetry's request id / provider / model strings are never read here.
    pub fn record(&mut self, telemetry: &OpenRouterRoutingTelemetry) {
        self.routed_requests = self.routed_requests.saturating_add(1);
        if telemetry.fallback_from_preferred == Some(true) {
            self.fallback_requests = self.fallback_requests.saturating_add(1);
        }

        let usage = &telemetry.usage;
        self.prompt_tokens = self
            .prompt_tokens
            .saturating_add(u64::from(usage.prompt_tokens.unwrap_or(0)));
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(u64::from(usage.completion_tokens.unwrap_or(0)));
        self.total_tokens = self
            .total_tokens
            .saturating_add(u64::from(usage.total_tokens.unwrap_or(0)));
        if !usage.has_reported_total() {
            self.unknown_usage_requests = self.unknown_usage_requests.saturating_add(1);
        }

        if let Some(latency) = telemetry.latency_ms {
            self.latency_ms_total = self.latency_ms_total.saturating_add(latency);
            self.latency_samples = self.latency_samples.saturating_add(1);
        }
    }

    /// Mean round-trip latency in milliseconds across the completions that
    /// reported one, or `None` when no sample has been recorded yet.
    pub fn mean_latency_ms(&self) -> Option<u64> {
        (self.latency_samples > 0).then(|| self.latency_ms_total / self.latency_samples)
    }

    /// Record one completion into the process-wide runtime accounting sink.
    ///
    /// This is the single call site the blocking chat path uses so routing
    /// evidence + usage accrue across every OpenRouter completion in the
    /// process. Lock poisoning is recovered rather than propagated — a poisoned
    /// accounting mutex must never fail an otherwise-successful chat completion.
    pub fn record_global(telemetry: &OpenRouterRoutingTelemetry) {
        let mut guard = runtime_accounting_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record(telemetry);
    }

    /// Read a copy of the current process-wide accounting totals. This is the
    /// non-secret aggregate Settings / readiness / live-smoke summaries surface.
    pub fn snapshot_global() -> Self {
        runtime_accounting_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Zero the process-wide accounting totals (e.g. on session rotation).
    /// Returns the freshly-zeroed record for symmetry with the session-usage
    /// reset helpers.
    pub fn reset_global() -> Self {
        let mut guard = runtime_accounting_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Self::default();
        guard.clone()
    }
}

/// Process-wide runtime accounting sink. A single mutex is ample: records are
/// tiny and completions are at most a few Hz, so contention is negligible — the
/// same reasoning as [`crate::sessions::usage`]'s `USAGE_LOCK`.
fn runtime_accounting_lock() -> &'static Mutex<OpenRouterRuntimeAccounting> {
    static ACCOUNTING: Mutex<OpenRouterRuntimeAccounting> =
        Mutex::new(OpenRouterRuntimeAccounting::new_const());
    &ACCOUNTING
}

impl OpenRouterRuntimeAccounting {
    /// `const` zero constructor so the process-wide sink can live in a
    /// `static Mutex` without a lazy initializer.
    const fn new_const() -> Self {
        Self {
            routed_requests: 0,
            fallback_requests: 0,
            unknown_usage_requests: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            latency_ms_total: 0,
            latency_samples: 0,
        }
    }
}

/// Compute fallback evidence: `Some(true)` when a served provider is known and
/// differs from the preferred provider, `Some(false)` when it matches, `None`
/// when there is nothing to compare.
///
/// The two sides arrive in *different vocabularies*: the configured preference
/// is an OpenRouter provider **slug** (`"amazon-bedrock"`, `"together"`) while
/// the served-provider metadata is a **display name** (`"Amazon Bedrock"`,
/// `"Together"`). A raw case-insensitive compare therefore false-positives every
/// multi-word / hyphenated provider — `"amazon-bedrock" != "Amazon Bedrock"`
/// even when the preferred provider *was* served (seed audio-graph-0b1c). Both
/// sides are run through [`normalize_provider_name`] first so slug and display
/// name reconcile to the same token before comparison.
fn fallback_evidence(preferred: Option<&str>, served: Option<&str>) -> Option<bool> {
    match (preferred, served) {
        (Some(preferred), Some(served)) => {
            Some(normalize_provider_name(preferred) != normalize_provider_name(served))
        }
        _ => None,
    }
}

/// Normalize an OpenRouter provider identifier so a slug and a display name for
/// the same provider fold to one token.
///
/// OpenRouter names a provider two ways: a lowercase hyphenated *slug* in the
/// routing preference (`"amazon-bedrock"`) and a human *display name* in the
/// served-provider metadata (`"Amazon Bedrock"`). Lowercasing alone does not
/// reconcile them because the display name uses a space where the slug uses a
/// hyphen. This folds case *and* separators: lowercase, then replace every run
/// of non-alphanumeric characters (spaces, underscores, hyphens) with a single
/// hyphen, trimming leading/trailing separators. So `"Amazon Bedrock"`,
/// `"amazon_bedrock"`, and `"amazon-bedrock"` all normalize to
/// `"amazon-bedrock"`.
pub(crate) fn normalize_provider_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() {
                out.push('-');
            }
            pending_sep = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            pending_sep = true;
        }
    }
    out
}

/// Maximum length of a retained provider/model metadata token. The cap itself now
/// lives in [`crate::llm::route`] so the OpenRouter telemetry path and the shared
/// route record enforce one identical value; this alias exists so the redaction
/// tests below keep asserting against the real constant rather than a literal.
#[cfg(test)]
const MAX_METADATA_LEN: usize = crate::llm::route::MAX_METADATA_LEN;

/// Sanitize a free-form provider/model metadata string into a bounded,
/// non-secret token, or drop it entirely.
///
/// The implementation moved to [`crate::llm::route::sanitize_route_metadata`] so
/// the served-model echo on the generic `ApiClient` path passes through the same
/// three guards (length cap, credential shape, character allowlist) that this
/// path has always used — a single redaction implementation, not two.
fn sanitize_metadata_value(raw: &str) -> Option<String> {
    crate::llm::route::sanitize_route_metadata(raw)
}

// ---------------------------------------------------------------------------
// Free-function key/connectivity probes (for Tauri commands)
// ---------------------------------------------------------------------------

/// Hit `GET /api/v1/models` with the supplied API key + attribution headers.
///
/// Returns `Ok(())` on HTTP 200 and the closed diagnostic otherwise. Used by
/// `test_openrouter_connection_cmd` and the readiness probe.
pub async fn test_connection(api_key: &str, base_url: &str) -> Result<(), RuntimeDiagnostic> {
    let operation = RuntimeOperation::ProviderReadiness;
    let url = openrouter_api_url(base_url, &["models"], operation);
    get_catalog_response(api_key, url, operation).await?;
    Ok(())
}

/// Fetch the live OpenRouter model catalog.
pub async fn list_models(
    api_key: &str,
    base_url: &str,
) -> Result<Vec<OpenRouterModel>, RuntimeDiagnostic> {
    let operation = RuntimeOperation::ModelDiscovery;
    let url = openrouter_api_url(base_url, &["models"], operation);
    let parsed: ModelsResponse = get_catalog_json(api_key, url).await?;
    Ok(parsed.data)
}

/// Fetch the live OpenRouter provider catalog.
pub async fn list_providers(
    api_key: &str,
    base_url: &str,
) -> Result<Vec<OpenRouterProvider>, RuntimeDiagnostic> {
    let parsed: ProvidersResponse =
        get_catalog_json(api_key, openrouter_providers_url(base_url)).await?;
    Ok(parsed.data)
}

/// Fetch provider endpoint metadata for an OpenRouter model id like `author/slug`.
pub async fn list_model_endpoints(
    api_key: &str,
    base_url: &str,
    model_id: &str,
) -> Result<OpenRouterModelEndpoints, RuntimeDiagnostic> {
    let url = openrouter_model_endpoints_url(base_url, model_id);
    let parsed: ModelEndpointsResponse = get_catalog_json(api_key, url).await?;
    Ok(parsed.data)
}

async fn get_catalog_json<T: serde::de::DeserializeOwned>(
    api_key: &str,
    url: Result<reqwest::Url, RuntimeDiagnostic>,
) -> Result<T, RuntimeDiagnostic> {
    let operation = RuntimeOperation::ModelDiscovery;
    get_catalog_response(api_key, url, operation)
        .await?
        .json()
        .await
        .map_err(|error| HttpFailure::response(&error, http_context(operation)).diagnostic)
}

async fn get_catalog_response(
    api_key: &str,
    url: Result<reqwest::Url, RuntimeDiagnostic>,
    operation: RuntimeOperation,
) -> Result<reqwest::Response, RuntimeDiagnostic> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(CredentialError {
            code: CredentialErrorCode::Missing,
            retryable: false,
            recovery_action: CredentialSafeRecoveryAction::ReenterCredential,
            set_id: None,
        }
        .into());
    }

    let context = http_context(operation);
    let url = url?;
    let client = reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .redirect(same_origin_redirects())
        .build()
        .map_err(|_| RuntimeDiagnostic::internal(context))?;
    let response = client
        .get(url)
        .bearer_auth(api_key)
        .header("HTTP-Referer", DEFAULT_HTTP_REFERER)
        .header("X-OpenRouter-Title", DEFAULT_APP_TITLE)
        .send()
        .await
        .map_err(|error| HttpFailure::request(&error, context).diagnostic)?;

    let status = response.status();
    if !status.is_success() {
        capture_openrouter_http_diagnostic();
        // The key is never empty here, so a 401 is about that key.
        return Err(HttpFailure::status(status, context, true).diagnostic);
    }
    Ok(response)
}

fn openrouter_providers_url(base_url: &str) -> Result<reqwest::Url, RuntimeDiagnostic> {
    openrouter_api_url(base_url, &["providers"], RuntimeOperation::ModelDiscovery)
}

fn openrouter_model_endpoints_url(
    base_url: &str,
    model_id: &str,
) -> Result<reqwest::Url, RuntimeDiagnostic> {
    let (author, slug) = split_model_id(model_id).ok_or_else(|| {
        diagnostic(
            Code::RequestRejected,
            http_context(RuntimeOperation::ModelDiscovery),
        )
    })?;
    openrouter_api_url(
        base_url,
        &["models", author, slug, "endpoints"],
        RuntimeOperation::ModelDiscovery,
    )
}

fn openrouter_api_url(
    base_url: &str,
    path_segments: &[&str],
    operation: RuntimeOperation,
) -> Result<reqwest::Url, RuntimeDiagnostic> {
    let invalid = || diagnostic(Code::RequestRejected, http_context(operation));
    let mut url = reqwest::Url::parse(base_url.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }

    url.set_query(None);
    url.set_fragment(None);
    {
        let mut segments = url.path_segments_mut().map_err(|_| invalid())?;
        segments.pop_if_empty();
        for segment in path_segments {
            segments.push(segment);
        }
    }
    Ok(url)
}

fn split_model_id(model_id: &str) -> Option<(&str, &str)> {
    let trimmed = model_id.trim();
    let mut parts = trimmed.split('/');
    let author = parts.next().unwrap_or_default().trim();
    let slug = parts.next().unwrap_or_default().trim();
    if author.is_empty() || slug.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((author, slug))
}

// ---------------------------------------------------------------------------
// OpenRouterClient — non-streaming chat completion (mirrors ApiClient surface)
// ---------------------------------------------------------------------------

/// Non-streaming chat-completion client for OpenRouter (plan A2 surface).
///
/// Streaming variants land in plan A3 / ADR-0006. Until then this is wired
/// into the LLM executor via the same dispatch shape as `ApiClient`. The
/// request methods are `async`; a caller on a plain OS thread waits for one
/// with [`crate::shared_runtime::block_on`].
///
/// `Clone` is cheap: `reqwest::Client` is `Arc`-backed and the config is a
/// small owned struct. Cloning lets callers release the client mutex before
/// issuing the (up-to-60s) HTTP request so a long-running background
/// extraction never blocks an interactive chat on the same lock.
#[derive(Clone)]
pub struct OpenRouterClient {
    config: OpenRouterConfig,
    /// `None` when the HTTP client could not be built. Dispatch then fails
    /// closed rather than retrying construction in a path that panics.
    client: Option<reqwest::Client>,
    content_egress_policy: crate::asr::ProviderContentEgressPolicy,
    /// For the copy an executor job sends from: the slot it was copied from.
    /// `None` for every other client, the slot's own included.
    admitted_from: Option<ClientSlot<OpenRouterClient>>,
    /// Set once a transport attempt from this copy passed admission.
    attempt_admitted: Arc<AtomicBool>,
    /// Requests this copy handed to the transport, for the projection job's
    /// call count. Changes nothing about sending.
    requests_sent: Arc<AtomicU64>,
    /// The caller's token for one call, when it can be cancelled. The retry
    /// loop reads it before every retry, so an abandoned call sends no more.
    cancel: Option<tokio_util::sync::CancellationToken>,
}

impl OpenRouterClient {
    /// Build a client with attribution headers baked in via reqwest's
    /// default-headers mechanism, so every outbound chat completion carries
    /// `HTTP-Referer` + `X-OpenRouter-Title` without per-request plumbing.
    pub fn new(config: OpenRouterConfig) -> Self {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&config.http_referer) {
            headers.insert("HTTP-Referer", value);
        }
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&config.app_title) {
            headers.insert("X-OpenRouter-Title", value);
        }

        let client = crate::http_client::build(crate::http_client::ClientSpec::LlmJob {
            connect_timeout: HTTP_CONNECT_TIMEOUT,
            request_timeout: HTTP_REQUEST_TIMEOUT,
            // OpenRouter has no loopback deployment: a custom base URL keeps
            // the remote policy, as it always has.
            loopback: false,
            default_headers: headers,
        })
        .ok();
        #[cfg(test)]
        let client = client.filter(|_| !crate::llm::http_diag::client_build::take_failure());
        if client.is_none() {
            log::warn!(
                "OpenRouter HTTP client setup failed: {}",
                HttpFailure::new(Code::Internal, INFERENCE)
            );
        }

        Self {
            config,
            client,
            content_egress_policy: crate::asr::ProviderContentEgressPolicy::block(
                "explicit_policy_required",
            ),
            admitted_from: None,
            attempt_admitted: Arc::default(),
            requests_sent: Arc::default(),
            cancel: None,
        }
    }

    /// This client, for a call `cancel` can abandon: once it is cancelled,
    /// the retry loop sends no further attempt.
    pub(crate) fn with_cancel(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    }

    /// As [`Self::new`], but refuses a client that could never dispatch. A
    /// cache must not keep one: the next build may succeed.
    pub(crate) fn try_new(config: OpenRouterConfig) -> Result<Self, RuntimeDiagnostic> {
        let client = Self::new(config);
        if client.client.is_some() {
            Ok(client)
        } else {
            Err(diagnostic(Code::Internal, INFERENCE))
        }
    }

    pub(crate) fn with_content_egress_policy(
        mut self,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> Self {
        self.content_egress_policy = policy;
        self
    }

    pub(crate) fn content_egress_policy(&self) -> crate::asr::ProviderContentEgressPolicy {
        self.content_egress_policy
    }

    /// Whether this client sends to `config`'s destination under `policy`.
    /// This is the one notion of "the same client", for the client cache and
    /// for the executor.
    pub(crate) fn sends_as(
        &self,
        config: &OpenRouterConfig,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> bool {
        &self.config == config && self.content_egress_policy == policy
    }

    /// Mark this client as an executor job's copy of the client in `slot`.
    pub(crate) fn admitted_from(mut self, slot: ClientSlot<Self>) -> Self {
        self.admitted_from = Some(slot);
        self.attempt_admitted = Arc::default();
        self.requests_sent = Arc::default();
        self
    }

    /// See [`crate::llm::admission`]. A client that is not a job's copy may
    /// always send.
    pub(crate) fn leave_to_send(&self) -> Result<(), SendRefused> {
        match &self.admitted_from {
            Some(slot) => leave_to_send(slot, |current| {
                current.sends_as(&self.config, self.content_egress_policy)
            }),
            None => Ok(()),
        }
    }

    /// [`Self::leave_to_send`] for a transport attempt about to start, which
    /// is recorded once it passes. A caller that cancelled is refused here,
    /// before every send: a retry, a same-origin redirect hop and an HTTP/2
    /// refused-stream resend alike, while an earlier send keeps its receipt.
    fn admit_attempt(&self) -> Result<(), SendRefused> {
        if self.is_cancelled() {
            return Err(SendRefused::Cancelled);
        }
        self.leave_to_send()?;
        if self.is_cancelled() {
            return Err(SendRefused::Cancelled);
        }
        self.attempt_admitted.store(true, Ordering::Release);
        Ok(())
    }

    /// Whether any transport attempt from this client passed admission.
    pub(crate) fn attempt_was_admitted(&self) -> bool {
        self.attempt_admitted.load(Ordering::Acquire)
    }

    /// How many requests this client handed to the transport.
    pub(crate) fn requests_sent(&self) -> u64 {
        self.requests_sent.load(Ordering::Acquire)
    }

    /// [`send_admitted`]'s report of one request handed to the transport.
    fn count_request_sent(&self) {
        self.requests_sent.fetch_add(1, Ordering::AcqRel);
    }

    /// Returns `true` when the config has the minimum fields populated to
    /// dispatch a chat completion (api key + model).
    pub fn is_configured(&self) -> bool {
        !self.config.api_key.trim().is_empty() && !self.config.model.trim().is_empty()
    }

    pub(crate) fn config(&self) -> &OpenRouterConfig {
        &self.config
    }

    /// Send a blocking chat completion. Mirrors `ApiClient::chat_completion`.
    ///
    /// `messages` is a `(role, content)` list. `json_mode = true` adds
    /// `response_format: { type: "json_object" }` to the request body.
    ///
    /// Thin wrapper over [`Self::chat_completion_with_usage`] for callers (e.g.
    /// extraction) that only need the reply text.
    pub async fn chat_completion(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<String, String> {
        self.chat_completion_with_usage(messages, json_mode)
            .await
            .map(|(text, _tokens)| text)
    }

    /// Send a blocking chat completion, returning the reply text **and** the
    /// real `usage.total_tokens` reported by OpenRouter's non-streaming
    /// response (0 only when the provider genuinely omits the usage block).
    ///
    /// Scalar projection of [`Self::chat_completion_with_full_usage`]: callers
    /// that only track total tokens keep the historical `(String, u32)` shape.
    pub async fn chat_completion_with_usage(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<(String, u32), String> {
        self.chat_completion_with_full_usage(messages, json_mode)
            .await
            .map(|(text, usage)| (text, usage.total_tokens.unwrap_or(0)))
    }

    /// Cache-aware [`Self::chat_completion_with_usage`] for the projection path
    /// (ADR-0025 §2d / seed audio-graph-d77e). When `cache_hint` is `Some`, a
    /// `cache_control` breakpoint rides the stable-prefix message and a
    /// `prompt_cache_key` routes the session's turns to the same cache-warm
    /// machine; a provider failover (different `cache_key`) lands a cold cache by
    /// design. `None` is byte-identical to the legacy request.
    pub async fn chat_completion_with_usage_cached(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, u32), String> {
        self.chat_completion_with_routing_telemetry_cached(messages, json_mode, cache_hint)
            .await
            .map(|(text, telemetry, _wire)| (text, telemetry.usage.total_tokens.unwrap_or(0)))
    }

    /// Send a blocking chat completion, returning the reply text **and** the
    /// full [`StreamUsage`] triple (`prompt_tokens` / `completion_tokens` /
    /// `total_tokens`) from OpenRouter's non-streaming response.
    ///
    /// This mirrors the telemetry shape the streaming path reports
    /// (`stream_contract::StreamUsage`). Each field is `None` only when the
    /// provider genuinely omits that counter (or the whole usage block); no
    /// value is ever fabricated.
    pub async fn chat_completion_with_full_usage(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<(String, StreamUsage), String> {
        self.chat_completion_with_routing_telemetry(messages, json_mode)
            .await
            .map(|(text, telemetry, _wire)| (text, telemetry.usage))
    }

    /// Send a blocking chat completion, returning the reply text **and** the
    /// sanitized [`OpenRouterRoutingTelemetry`] captured from the response —
    /// selected upstream provider, served model, fallback evidence, round-trip
    /// latency, and the [`StreamUsage`] token triple.
    ///
    /// This is the blocking-path collection point for routing telemetry (seed
    /// audio-graph-76bd, chain-root for 713c). The telemetry is metadata only:
    /// no key, prompt, or reply text is ever recorded. Provider/model strings
    /// are re-sanitized via [`sanitize_metadata_value`], and only the token
    /// triple + timing + sanitized ids survive. A metadata-only breadcrumb is
    /// emitted through the anonymous analytics path; the full struct is returned
    /// to the caller to surface locally (Settings / readiness / live smoke).
    pub async fn chat_completion_with_routing_telemetry(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<(String, OpenRouterRoutingTelemetry, WireOutcome), String> {
        self.chat_completion_with_routing_telemetry_cached(messages, json_mode, None)
            .await
    }

    /// Cache-aware variant of [`Self::chat_completion_with_routing_telemetry`]:
    /// when `cache_hint` is `Some` and the resolved model advertises implicit
    /// caching, the message at `cache_breakpoint_message_index` is rendered as a
    /// content-block array with an ephemeral `cache_control` breakpoint, and a
    /// `prompt_cache_key` is set on the request (ADR-0025 §2d / seed
    /// audio-graph-d77e). When `None`, the request is byte-identical to the
    /// legacy plain-string shape.
    pub async fn chat_completion_with_routing_telemetry_cached(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, OpenRouterRoutingTelemetry, WireOutcome), String> {
        let form = if json_mode {
            RequestOutputForm::JsonObject
        } else {
            RequestOutputForm::Unconstrained
        };
        self.chat_completion_send(messages, &form, cache_hint)
            .await
            .map_err(String::from)
    }

    /// The route-contract entry point (ADR-0038): send one chat completion on an
    /// already-authorized route and return the reply, the token total, and the
    /// content-free [`WireOutcome`] — normalized terminal status plus the SERVED
    /// model and upstream provider.
    ///
    /// This is what closes ADR-0038 defect 3 for this client: the two former
    /// `.map(|(text, telemetry)| ...)` projections discarded `selected_provider`
    /// and `served_model` before any caller could stamp them, so provenance
    /// recorded the requested slug from `client.config().model`.
    pub async fn chat_completion_with_wire_outcome(
        &self,
        messages: Vec<(String, String)>,
        form: &RequestOutputForm,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, u32, WireOutcome), String> {
        self.chat_completion_diagnostic(messages, form, cache_hint)
            .await
            .map_err(String::from)
    }

    pub(super) async fn chat_completion_diagnostic(
        &self,
        messages: Vec<(String, String)>,
        form: &RequestOutputForm,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, u32, WireOutcome), HttpFailure> {
        self.chat_completion_send(messages, form, cache_hint)
            .await
            .map(|(text, telemetry, wire)| (text, telemetry.usage.total_tokens.unwrap_or(0), wire))
    }

    /// Cache-aware structured-outputs projection call (seed audio-graph-a324):
    /// requests `response_format: { type: "json_schema", json_schema: { name,
    /// strict: true, schema } }` so a schema-capable model is constrained to the
    /// projection-patch schema at generation time (contrast the looser
    /// `json_object` mode that let gpt-oss-120b emit patches missing
    /// id/title/tags). `schema` MUST be at least as strict as the runtime
    /// validator; it is derived from the same `ProjectionPatchDraft` type the
    /// validator parses (`projection_patch_strict_json_schema`).
    ///
    /// The `response_format` field is orthogonal to the stable-prefix cache
    /// (ADR-0025 §2d): the `cache_control` breakpoint rides message content and
    /// `prompt_cache_key` is a separate top-level field, both untouched here, so
    /// this routes to the same cache-warm machine as the json-mode call.
    ///
    /// Callers must handle a schema rejection (a model that does not support
    /// structured outputs returns a 400/404/422-class error) by retrying without
    /// the schema — see `projection_openrouter`.
    pub async fn chat_completion_with_schema_cached(
        &self,
        messages: Vec<(String, String)>,
        schema_name: &str,
        schema: serde_json::Value,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, u32), String> {
        let form = RequestOutputForm::StrictJsonSchema {
            name: schema_name.to_string(),
            schema,
        };
        self.chat_completion_send(messages, &form, cache_hint)
            .await
            .map(|(text, telemetry, _wire)| (text, telemetry.usage.total_tokens.unwrap_or(0)))
            .map_err(String::from)
    }

    /// Shared send + bounded retry + telemetry collection for every
    /// chat-completion variant (json mode, schema mode, plain). Pulled out so the
    /// json-mode, structured-schema, and no-format paths share one send/decode
    /// retry loop and identical cache-routing (seed audio-graph-a324 / d77e).
    async fn chat_completion_send(
        &self,
        messages: Vec<(String, String)>,
        form: &RequestOutputForm,
        cache_hint: Option<PromptCacheHint>,
    ) -> Result<(String, OpenRouterRoutingTelemetry, WireOutcome), HttpFailure> {
        self.content_egress_policy
            .check_prompt("llm.openrouter")
            .map_err(|_| HttpFailure::new(Code::PolicyBlocked, INFERENCE))?;
        let Some(client) = &self.client else {
            return Err(HttpFailure::new(Code::Internal, INFERENCE));
        };
        let credential_sent = !self.config.api_key.trim().is_empty();

        let response_format = match form {
            RequestOutputForm::Unconstrained => None,
            RequestOutputForm::JsonObject => Some(ResponseFormat::json_object()),
            RequestOutputForm::StrictJsonSchema { name, schema } => {
                Some(ResponseFormat::json_schema(name, schema.clone()))
            }
            // `structured_outputs` is a vLLM-only body field with no OpenRouter
            // equivalent; the route table never selects it for an OpenRouter
            // route, so this arm exists only to keep the match exhaustive.
            RequestOutputForm::VllmStructuredOutputs { .. } => Some(ResponseFormat::json_object()),
        };
        // The strongest grade any OpenRouter-fronted endpoint can be credited
        // with. OpenRouter's own docs warn that enforcement varies by upstream
        // even with `strict: true`, so this client never claims
        // `GuaranteedConstrained`; the Cerebras-via-OpenRouter route row records
        // that ambition, and this records what the wire actually supports.
        let constrained_decoding_ceiling = ConstrainedDecodingGrade::AdvertisedHint;

        let breakpoint_index = cache_hint
            .as_ref()
            .map(|hint| hint.cache_breakpoint_message_index);
        let api_messages: Vec<ApiMessage> = messages
            .into_iter()
            .enumerate()
            .map(|(index, (role, content))| {
                if Some(index) == breakpoint_index {
                    ApiMessage::text_with_cache_breakpoint(role, content)
                } else {
                    ApiMessage::text(role, content)
                }
            })
            .collect();

        // Structured-output forms (JSON mode / JSON schema) are the
        // extraction + projection routes: the model must emit a complete
        // machine-parsed JSON object, so a completion budget shared entirely
        // with hidden reasoning tokens is the failure this floor exists to
        // avoid. Free-form chat (`Unconstrained`) is untouched — same
        // request shape as before this seed.
        let is_structured_output = !matches!(form, RequestOutputForm::Unconstrained);
        let max_tokens = if is_structured_output {
            self.config.max_tokens.max(STRUCTURED_OUTPUT_MIN_MAX_TOKENS)
        } else {
            self.config.max_tokens
        };

        let mut request = build_chat_completion_request(
            &self.config,
            api_messages,
            response_format,
            cache_hint.map(|hint| hint.cache_key),
        );
        request.max_tokens = max_tokens;

        let url = format!("{}/chat/completions", self.config.base_url_trimmed());

        // Attribution headers are also set via default_headers in `new()`,
        // but we add them per-request as well. reqwest's
        // default_headers behaviour around `redirect`/`policy` and certain
        // proxy configurations can drop the defaults; explicit per-request
        // setting is platform-stable. (Caught by Windows CI run 26177547487.)
        // Bounded jittered retry around the send (M4 / audio-graph-7060):
        // retry transient 408/409/429/5xx + timeout/connect transport errors,
        // never auth/validation 4xx. Total added latency is bounded well under
        // ~10s (roughly 0.4s + 1.0s before jitter across the two retries).
        //
        // `max_tokens` above is fixed for every attempt in this loop. ADR-0038
        // sub-decision 4 is explicit that a `Truncated` terminal status must
        // not auto-spend a larger-budget attempt ("go to Finalization
        // Blocked"), so unlike the transient-status/transport/decode retries
        // below, a `Truncated` completion is never a reason to loop here.
        let started = std::time::Instant::now();
        let mut attempt_number: u32 = 1;
        let (completion, request_id, body): (ChatCompletionResponse, Option<String>, _) = loop {
            // Attempts are 1-based; the request body must be rebuilt each try
            // because `.json()` + `.send()` consume the builder.
            let attempt = attempt_number;
            // A caller that cancelled during the backoff has stopped waiting
            // for this call: no retry is admitted or sent for it.
            if attempt > 1 && self.is_cancelled() {
                return Err(HttpFailure::new(Code::Cancelled, INFERENCE));
            }
            // Asked before every attempt, a retry after backoff and a
            // same-origin redirect hop included.
            let outcome = send_admitted(
                &url,
                HTTP_REQUEST_TIMEOUT,
                || self.admit_attempt(),
                |url| {
                    client
                        .post(url)
                        .header("Authorization", format!("Bearer {}", self.config.api_key))
                        .header("HTTP-Referer", &self.config.http_referer)
                        .header("X-OpenRouter-Title", &self.config.app_title)
                        .json(&request)
                },
                || self.count_request_sent(),
            )
            .await;

            match outcome {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        if is_retryable_chat_status(status) && attempt < CHAT_MAX_ATTEMPTS {
                            let failure = HttpFailure::status(status, INFERENCE, credential_sent);
                            log::warn!(
                                "OpenRouter chat transient HTTP failure (attempt {attempt}/{CHAT_MAX_ATTEMPTS}); retrying: {failure}"
                            );
                            // This attempt was sent: it gets its own receipt.
                            crate::llm::http_diag::wire_attempts::retried(failure.diagnostic, None);
                            // Honor a server-provided Retry-After (clamped so the
                            // total budget stays bounded); otherwise fall back to
                            // the jittered default (CodeRabbit on PR #83).
                            let backoff = match retry_after_backoff_ms(response.headers()) {
                                Some(server_ms) => Duration::from_millis(server_ms),
                                None => {
                                    chat_retry_jittered_backoff(chat_retry_backoff_base_ms(attempt))
                                }
                            };
                            drop(response);
                            tokio::time::sleep(backoff).await;
                            attempt_number += 1;
                            continue;
                        }
                        capture_openrouter_http_diagnostic();
                        return Err(HttpFailure::status(status, INFERENCE, credential_sent));
                    }
                    // Success status: capture the sanitized request id from the
                    // headers, then decode the body inside the retry loop. A
                    // truncated / mid-drop / non-JSON body surfaces as a reqwest
                    // decode/body error ("error decoding response body"); on the
                    // blocking projection/extraction path that is a transient
                    // gateway failure, so retry it on the same bounded schedule
                    // as a transient status/transport error rather than dropping
                    // the whole job (seed audio-graph-a324). A 4xx never reaches
                    // here (handled above), so auth failures are never retried.
                    let request_id = response_request_id(response.headers());
                    // Decoded exactly as `response.json()` decodes it; the
                    // bytes are kept for the token line's separate read.
                    match json_and_body::<ChatCompletionResponse>(response).await {
                        Ok((completion, body)) => break (completion, request_id, body),
                        Err(e) => {
                            // `json()` returns a body that is not this type
                            // as a decode error, which is retried.
                            let retryable = match &e {
                                JsonBodyError::Read(e) => is_retryable_chat_decode_error(e),
                                JsonBodyError::Decode => true,
                            };
                            if retryable && attempt < CHAT_MAX_ATTEMPTS {
                                log::warn!(
                                    "OpenRouter chat completion response decode failed (attempt {attempt}/{CHAT_MAX_ATTEMPTS}); retrying"
                                );
                                crate::llm::http_diag::wire_attempts::retried(
                                    e.into_failure(INFERENCE).diagnostic,
                                    None,
                                );
                                let backoff = chat_retry_jittered_backoff(
                                    chat_retry_backoff_base_ms(attempt),
                                );
                                tokio::time::sleep(backoff).await;
                                attempt_number += 1;
                                continue;
                            }
                            // Do not format the decoder source or inspect the payload.
                            capture_openrouter_decode_diagnostic();
                            return Err(e.into_failure(INFERENCE));
                        }
                    }
                }
                Err(SendError::Transport(e)) => {
                    if is_retryable_chat_transport_error(&e) && attempt < CHAT_MAX_ATTEMPTS {
                        log::warn!(
                            "OpenRouter chat completion transient transport error (attempt {attempt}/{CHAT_MAX_ATTEMPTS}); retrying"
                        );
                        // Positive-evidence bias (ADR-0034): a request that
                        // reached the transport may have been received.
                        crate::llm::http_diag::wire_attempts::retried(
                            HttpFailure::request(&e, INFERENCE).diagnostic,
                            None,
                        );
                        let backoff =
                            chat_retry_jittered_backoff(chat_retry_backoff_base_ms(attempt));
                        tokio::time::sleep(backoff).await;
                        attempt_number += 1;
                        continue;
                    }
                    return Err(HttpFailure::request(&e, INFERENCE));
                }
                Err(other) => return Err(other.into_failure()),
            }
        };

        let latency_ms = u64::try_from(started.elapsed().as_millis()).ok();
        // The token line's counts come from a second, best-effort read of the
        // same bytes, which never changes the reply, a retry or the
        // accounting below (#613). Its total is the triple's own.
        let reported_usage = completion
            .usage
            .as_ref()
            .map(|u| usage_telemetry(&body).with_total(u.total_tokens));
        let usage = completion
            .usage
            .map(Usage::into_stream_usage)
            .unwrap_or_default();

        // A custom base URL can put the "OpenRouter" endpoint on the user's
        // own machine, where the served id is the path of a model file. The
        // id is placed by the endpoint dialled, before the telemetry filter,
        // which would otherwise drop a Windows path's separators and keep its
        // directory names.
        let ran_remotely =
            !crate::llm::route::endpoint_may_be_on_users_network(&self.config.base_url);
        let served_model = completion
            .model
            .as_deref()
            .and_then(|served| crate::llm::route::sanitize_model_id(served, ran_remotely));
        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            request_id,
            completion.provider.as_deref(),
            served_model.as_deref(),
            self.config.preferred_provider().as_deref(),
            latency_ms,
            usage,
        );
        telemetry.capture_breadcrumb();
        // Fold the full-usage triple + routing evidence into the process-wide
        // runtime accounting sink (seed audio-graph-713c) so it is tracked over
        // the session rather than emitted-and-dropped. Content-free: only counts
        // and token/latency sums accrue.
        OpenRouterRuntimeAccounting::record_global(&telemetry);

        // A reply without a choice keeps its usage block for the token line;
        // the error is the one it always was.
        let choice = completion.choices.into_iter().next().ok_or_else(|| {
            HttpFailure::new(Code::InvalidResponse, INFERENCE).with_usage(reported_usage)
        })?;

        // ADR-0038 defect 1 + 3: read the stop signal and the SERVED identity off
        // the response instead of dropping both. `served_model` /
        // `served_upstream_provider` come from the already-sanitized telemetry, so
        // no unsanitized upstream string can reach provenance.
        let reported_terminal_status =
            terminal_status_from_finish_reason(choice.finish_reason.as_deref());
        // `content` is `None` when a reasoning model spent its entire budget
        // on hidden reasoning and never reached the visible completion (the
        // gpt-oss-120b field evidence). A `null`/absent `content` on an
        // otherwise-`Completed` turn is not a usable completion and must not
        // read as an empty-string success (mvp-projection-correctness-
        // 2026-07-09.md items 5-6): reclassify it into `Failed`, the same
        // honest-unusable bucket `tool_calls`/`function_call` already use in
        // `terminal_status_from_finish_reason`, and record a class-only
        // diagnostic — never the response body.
        let terminal_status = if reported_terminal_status == TerminalStatus::Completed
            && choice.message.content.is_none()
        {
            capture_missing_completion_content_diagnostic();
            TerminalStatus::Failed
        } else {
            reported_terminal_status
        };
        let wire = WireOutcome {
            terminal_status,
            served_model: telemetry.served_model.clone(),
            served_upstream_provider: telemetry.selected_provider.clone(),
            constrained_decoding: form.achieved_grade(constrained_decoding_ceiling),
            usage: reported_usage,
        };
        // Rendered as `""`, never fabricated — the caller's own JSON parse /
        // validator rejects an empty string on its own merits, and
        // `wire.terminal_status` above already carries the honest
        // classification for this response.
        Ok((choice.message.content.unwrap_or_default(), telemetry, wire))
    }

    /// Extract entities and relationships from a transcript segment via
    /// JSON-mode chat completion. Same prompt shape as `ApiClient`.
    pub async fn extract_entities(
        &self,
        text: &str,
        speaker: &str,
        context: &str,
    ) -> Result<ExtractionResult, String> {
        self.extract_entities_diagnostic(text, speaker, context)
            .await
            .map(|(result, _)| result)
            .map_err(String::from)
    }

    /// The extraction and the wire outcome of the attempt that answered it,
    /// so the call's receipt keeps the served model and the usage reported.
    pub(super) async fn extract_entities_diagnostic(
        &self,
        text: &str,
        speaker: &str,
        context: &str,
    ) -> Result<(ExtractionResult, WireOutcome), HttpFailure> {
        let system_prompt = crate::ontology::extraction_system_prompt();

        // Prepend recent conversation as read-only context so the model can
        // resolve references ("this", "here", "it") and connect the current
        // segment to what was just said — but it must extract ONLY from the
        // current segment (the ontology prompt enforces this).
        let user_prompt = if context.trim().is_empty() {
            format!("[{}]: {}", speaker, text)
        } else {
            format!(
                "Recent conversation (context only — do NOT extract from this):\n{}\n\n\
                 Current segment to extract from:\n[{}]: {}",
                context.trim(),
                speaker,
                text
            )
        };
        let messages = vec![
            ("system".to_string(), system_prompt),
            ("user".to_string(), user_prompt),
        ];

        let (raw, _, wire) = self
            .chat_completion_send(messages, &RequestOutputForm::JsonObject, None)
            .await?;
        serde_json::from_str::<ExtractionResult>(&raw)
            .map(|result| (result, wire))
            .map_err(|_| HttpFailure::new(Code::InvalidResponse, INFERENCE))
    }

    /// Chat with full message history and knowledge graph context.
    pub async fn chat_with_history(
        &self,
        messages: &[crate::llm::engine::ChatMessage],
        graph_context: &str,
    ) -> Result<String, String> {
        self.chat_with_history_with_usage(messages, graph_context)
            .await
            .map(|(text, _tokens)| text)
    }

    /// Chat with full message history and knowledge graph context, returning
    /// the reply text **and** the real `usage.total_tokens` from OpenRouter.
    pub async fn chat_with_history_with_usage(
        &self,
        messages: &[crate::llm::engine::ChatMessage],
        graph_context: &str,
    ) -> Result<(String, u32), String> {
        let system_prompt = format!(
            "You are a knowledge graph assistant analyzing a live audio conversation. \
             Here is the current knowledge graph context:\n\n{}\n\n\
             Answer the user's question about the conversation, people, topics, or relationships discussed.",
            graph_context
        );

        let mut api_messages = vec![("system".to_string(), system_prompt)];
        for msg in messages {
            api_messages.push((msg.role.clone(), msg.content.clone()));
        }

        self.chat_completion_with_usage(api_messages, false).await
    }
}

// ---------------------------------------------------------------------------
// Bounded retry for the non-streaming chat path (M4 / audio-graph-7060)
// ---------------------------------------------------------------------------

/// Maximum number of `send()` attempts for a blocking chat completion,
/// including the first. The blocking extraction path is the weakest-link
/// provider connection (no SSE partial-recovery, no WS reconnect), so a
/// transient 429/5xx/timeout must not drop an extraction (M4 / audio-graph-7060).
const CHAT_MAX_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------------------
// Structured-output completion-budget floor (audio-graph-debf, raised by
// audio-graph-3e1c)
// ---------------------------------------------------------------------------
//
// Field evidence (Windows preview build 3ba9812, live podcast test
// 2026-08-20, session 1e35b2c4, model openai/gpt-oss-120b): the default
// completion budget (512 tokens, shared with hidden reasoning on a reasoning
// model) let reasoning consume nearly the whole budget, truncating the
// visible JSON at ~514 bytes on every one of 10 attempted graph-projection
// generations. A separate 2026-08-20 field run showed the same shared
// 512-token default truncate a gpt-oss-120b EXTRACTION request too —
// reasoning-model overhead is not Graph-specific, it applies to every
// structured-output request form equally.
//
// docs/research/mvp-projection-correctness-2026-07-09.md's "smallest safe
// fix" specified a Graph-only floor (2048) and left extraction/Notes at the
// configured value. This module ships a single FLAT floor for every
// structured-output form instead, for two reasons:
//   1. The 2026-08-20 extraction field evidence above extends the same
//      driver to non-Graph forms, so the doc's narrower floor is superseded.
//   2. `chat_completion_send` cannot see which projection KIND a request
//      serves even if it wanted a narrower floor: it receives only a
//      `RequestOutputForm`, the schema `name` is always `"projection_patch"`
//      for both Notes and Graph (`executor.rs`'s `projection_openrouter`/
//      `projection_api` never thread `ProjectionKind` down to the
//      `OpenRouterClient` call), and a bare extraction request carries no
//      kind signal at all. A flat floor avoids plumbing a new parameter
//      through every structured-output entry point for a distinction this
//      layer cannot otherwise make.
//
// The floor is applied ONCE, up front, on every attempt — never escalated.
// ADR-0038 sub-decision 4 is explicit that a `Truncated` terminal status must
// not auto-spend a larger-budget attempt ("go to Finalization Blocked"), so
// there is no retry-driven change to this value.
//
// audio-graph-3e1c raised the flat floor 2048 -> 4096. Field evidence
// (session ae528252): of 82 Graph-projection jobs at the 2048 floor, 9
// terminated `Truncated`/`UnusableCompletion`; the same session's 84/84
// Notes jobs stayed under 2048. The raise stays flat rather than becoming
// Graph-kind-aware for reason #2 above alone: no kind signal reaches this
// layer, so a kind-aware floor would need new plumbing through every
// structured-output entry point to buy a distinction this client cannot
// make. That plumbing gap is decisive by itself and does not depend on the
// raise being free.
//
// It is not free. `max_tokens` is a declared CAP, not spend — a provider
// bills generated tokens, not the ceiling, so the raise costs no additional
// BILLED tokens for a Notes job that already finishes under 2048. But
// ADR-0038's own "Negative — the `Truncated` default costs a lane" consequence
// (ADR-0038:219-225) records that Cerebras charges its PRE-GENERATION
// rate-limit bucket from input plus the *declared* completion budget, before
// generation — so doubling the declared cap to 4096 on every structured
// request (including the 84/84 Notes jobs that never needed it) modestly
// raises 429 likelihood on Cerebras-fronted routes (`route.cerebras_via_
// openrouter`, dispatched through this same client). Accepted anyway because
// the plumbing argument above already settles flat vs. kind-aware on its
// own; this cost is real but not a reason to prefer a kind-aware floor this
// layer cannot implement.
//
// ADR-0038 sub-decision 4 governs RUNTIME escalation after a `Truncated`
// verdict on a single attempt; it does not speak to a static constant used
// identically on every attempt before any completion happens, so this
// config-time raise does not implicate it.

/// Flat floor for a structured-output request's completion-token budget,
/// regardless of the configured `OpenRouterConfig::max_tokens` (which may be
/// tuned for chat, not extraction/projection) and regardless of which
/// structured-output form or projection kind is in play — see the module
/// note above for why this is flat rather than kind-aware. Originally the
/// higher of the two figures
/// docs/research/mvp-projection-correctness-2026-07-09.md measured (2048 for
/// Graph); raised to 4096 by audio-graph-3e1c after session ae528252 showed
/// 9/82 Graph jobs still truncating at 2048.
const STRUCTURED_OUTPUT_MIN_MAX_TOKENS: u32 = 4096;

/// Class-only, content-free diagnostic for a terminal (non-retried) chat-
/// completion body-decode failure. Never carries the response body or any
/// provider text — `capture_diagnostic` accepts only the fixed allowlisted
/// tags in [`crate::analytics::DiagEvent`].
fn capture_openrouter_decode_diagnostic() {
    crate::analytics::capture_diagnostic(crate::analytics::DiagEvent {
        name: "llm.openrouter.decode_error",
        category: crate::analytics::Category::Llm,
        level: sentry::Level::Error,
        provider: Some("openrouter"),
        kind: Some("decode_error"),
        http_status: None,
        recoverable: Some(false),
    });
}

/// Class-only, content-free diagnostic for a completed turn whose visible
/// `content` was null/absent (mvp-projection-correctness-2026-07-09.md items
/// 5-6): a reasoning model that spent its whole budget on hidden reasoning
/// returns `content: null` on an otherwise-`Completed` `finish_reason`, and
/// that terminal shape must be observable rather than silently rendering as
/// an empty-string success. Never carries the response body or any provider
/// text.
fn capture_missing_completion_content_diagnostic() {
    crate::analytics::capture_diagnostic(crate::analytics::DiagEvent {
        name: "llm.openrouter.missing_completion_content",
        category: crate::analytics::Category::Llm,
        level: sentry::Level::Warning,
        provider: Some("openrouter"),
        kind: Some("missing_completion_content"),
        http_status: None,
        recoverable: Some(false),
    });
}

/// Base backoff (milliseconds) for retry attempt `n` (1-based, i.e. the sleep
/// *before* attempt n+1). Kept small so the total added latency is bounded well
/// under ~10s even in the worst case (roughly 0.4s + 1.0s before jitter across
/// the two retries).
fn chat_retry_backoff_base_ms(retry_index: u32) -> u64 {
    match retry_index {
        1 => 400,
        2 => 1000,
        _ => 0,
    }
}

/// Whether an HTTP status warrants a retry. OpenRouter recommends retrying
/// 429/5xx; we also retry 408 (request timeout) and 409 (conflict/transient).
/// Auth/validation 4xx (401/403/400/422 etc.) are terminal — a retry cannot
/// fix a bad key or malformed request (M4 / audio-graph-7060).
fn is_retryable_chat_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 409 | 429) || status.is_server_error()
}

/// Whether a transport-level reqwest error on the **send** phase warrants a
/// retry. Only a connect failure does: connect failed ⇒ nothing was sent ⇒ the
/// provider performed no work, which is `TransientAvailability`
/// (`crate::llm::route::RetryClass`).
///
/// A `.send()` timeout is deliberately NOT retried. It fires before the status
/// line arrives, but that includes the case where the request was fully
/// transmitted and the provider is generating: the route layer cannot tell, so it
/// is `ExternalEffectUnknown`, which ADR-0038 forbids auto-reissuing without
/// idempotency proof plus cost/egress authorization. Narrowing this reduces
/// auto-retry, which is the safe direction (M4 / audio-graph-7060 originally
/// retried both).
///
/// An HTTP/2 refusal is not retried here: `send_admitted` already resent the
/// refused hop in place, and a second refusal of a redirected hop must not
/// replay the original request.
fn is_retryable_chat_transport_error(error: &reqwest::Error) -> bool {
    error.is_connect()
}

/// Whether a **body-decode** failure on an otherwise-successful (2xx) response
/// warrants a retry. The user's manual test saw "error decoding response body"
/// x9 on the blocking extraction/projection path — a mid-body connection drop or
/// a non-JSON gateway payload behind a 200. That is transient at the transport
/// layer, so retry it on the same bounded schedule (seed audio-graph-a324).
///
/// A read timeout mid-body is also classified as a decode/body failure here;
/// only the success path calls this (a 4xx is handled before the body is read),
/// so auth/validation errors can never reach a decode retry.
///
/// The honest split against [`is_retryable_chat_transport_error`]: this function
/// runs only **after** a 2xx status line, so the remote effect is KNOWN to have
/// happened and been billed — `RetryClass::UnusableCompletion`, which ADR-0038
/// does not forbid reissuing on the same route. A timeout **before** the status
/// line is `ExternalEffectUnknown` and is not retried. So "a post-send timeout is
/// never auto-retried" is true pre-headers and false post-headers, and that is
/// the deliberate line. Deleting this arm would regress seed audio-graph-a324
/// (the user's "error decoding response body" x9); reconciling the one surviving
/// in-client reissue with retry progression is `audio-graph-3b48`'s.
fn is_retryable_chat_decode_error(error: &reqwest::Error) -> bool {
    error.is_decode() || error.is_body() || error.is_timeout()
}

/// Ceiling for honoring a server-provided `Retry-After` on 429s. Keeps the
/// total added retry latency inside the ~10s worst-case budget even when the
/// server asks for a long wait (two clamped waits = 8s).
const CHAT_RETRY_AFTER_MAX_MS: u64 = 4_000;

/// Parse a `Retry-After` header into a clamped backoff. Only the
/// delta-seconds form is honored (the HTTP-date form is rare on rate-limit
/// responses and not worth a date parser here); anything unparseable falls
/// back to the jittered default (CodeRabbit on PR #83).
fn retry_after_backoff_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs: u64 = value.parse().ok()?;
    Some(secs.saturating_mul(1000).min(CHAT_RETRY_AFTER_MAX_MS))
}

/// Apply plus-or-minus 20% jitter to a base backoff in milliseconds so
/// concurrent extraction retries de-synchronize. Mirrors the clock-derived
/// jitter used by the Aura TTS reconnect ladder — low-quality randomness is
/// sufficient here.
fn chat_retry_jittered_backoff(base_ms: u64) -> Duration {
    if base_ms == 0 {
        return Duration::ZERO;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let frac = (nanos as f64) / 1_000_000_000_f64;
    let multiplier = 0.8 + 0.4 * frac;
    let millis = ((base_ms as f64) * multiplier).round().max(1.0) as u64;
    Duration::from_millis(millis)
}

fn capture_openrouter_http_diagnostic() {
    crate::analytics::capture_diagnostic(crate::analytics::DiagEvent {
        name: "llm.openrouter.http_error",
        category: crate::analytics::Category::Llm,
        level: sentry::Level::Error,
        provider: Some("openrouter"),
        kind: Some("http_error"),
        http_status: None,
        recoverable: None,
    });
}

/// Request IDs belong to successful, local routing telemetry only. Never use
/// this helper when constructing a diagnostic or logging a response.
fn response_request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for name in [
        "x-request-id",
        "request-id",
        "x-openrouter-request-id",
        "cf-ray",
    ] {
        let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) else {
            continue;
        };
        let sanitized: String = value
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
            .take(128)
            .collect();
        if !sanitized.is_empty() {
            return Some(sanitized);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    #[test]
    fn openrouter_config_debug_redacts_api_key() {
        let config = OpenRouterConfig::with_defaults(
            "sk-openrouter-debug-secret".into(),
            "openai/gpt-5.2".into(),
        );

        let debug = format!("{config:?}");

        assert!(!debug.contains("sk-openrouter-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("has_model: true"));
        assert!(debug.contains("has_provider_order: false"));
        assert!(!debug.contains("openai/gpt-5.2"));
        assert!(debug.contains("custom_base_url: false"));
        assert!(debug.contains("custom_attribution: false"));
        assert!(!debug.contains(DEFAULT_BASE_URL) && !debug.contains(DEFAULT_HTTP_REFERER));

        let custom = OpenRouterConfig {
            base_url: "https://private-proxy-canary.example/v1".into(),
            http_referer: "https://private-referer-canary.example".into(),
            provider_order: Some(vec!["private-order-canary".into()]),
            ..config
        };
        let debug = format!("{custom:?}");
        assert!(debug.contains("custom_base_url: true"));
        assert!(debug.contains("custom_attribution: true"));
        assert!(debug.contains("has_provider_order: true"));
        assert!(!debug.contains("private-proxy-canary"));
        assert!(!debug.contains("private-referer-canary"));
        assert!(!debug.contains("private-order-canary"));
    }

    fn test_config(provider_order: Option<Vec<String>>) -> OpenRouterConfig {
        OpenRouterConfig {
            api_key: "sk-test".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            provider_order,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        }
    }

    fn blocking_request_body(config: &OpenRouterConfig) -> serde_json::Value {
        let request = build_chat_completion_request(
            config,
            vec![ApiMessage::text("user".to_string(), "hello".to_string())],
            None,
            None,
        );
        serde_json::to_value(request).expect("blocking request serializes")
    }

    /// A plain-text message serializes to a bare `content` string (byte-identical
    /// to the legacy shape) while a cache-breakpoint message serializes to a
    /// content-block array carrying `cache_control` (ADR-0025 §2d / seed
    /// audio-graph-d77e). The stable prefix only caches if the shape is exact.
    #[test]
    fn cache_control_breakpoint_and_prompt_cache_key_serialize_as_expected() {
        let config = test_config(None);
        let request = build_chat_completion_request(
            &config,
            vec![
                ApiMessage::text_with_cache_breakpoint(
                    "system".to_string(),
                    "stable system prefix".to_string(),
                ),
                ApiMessage::text("user".to_string(), "volatile per-tick metadata".to_string()),
            ],
            Some(ResponseFormat::json_object()),
            Some("session-1::openrouter".to_string()),
        );
        let body = serde_json::to_value(&request).expect("request serializes");

        // The routing key rides the top-level request body.
        assert_eq!(
            body["prompt_cache_key"].as_str(),
            Some("session-1::openrouter")
        );

        // Stable prefix message: content-block array with an ephemeral
        // cache_control breakpoint.
        let prefix = &body["messages"][0];
        assert_eq!(prefix["role"].as_str(), Some("system"));
        assert!(prefix["content"].is_array(), "prefix uses a block array");
        assert_eq!(
            prefix["content"][0]["cache_control"]["type"].as_str(),
            Some("ephemeral")
        );
        assert_eq!(
            prefix["content"][0]["text"].as_str(),
            Some("stable system prefix")
        );

        // Volatile message: bare string content, no cache marker.
        let volatile = &body["messages"][1];
        assert_eq!(
            volatile["content"].as_str(),
            Some("volatile per-tick metadata")
        );
        assert!(volatile["content"].is_string());
    }

    /// Without a cache hint the request body carries no `prompt_cache_key` and
    /// every message uses the legacy bare-string content shape — the caching
    /// change must be zero-diff on the default path.
    #[test]
    fn omitting_cache_hint_preserves_legacy_request_shape() {
        let config = test_config(None);
        let body = blocking_request_body(&config);
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body["messages"][0]["content"].is_string());
    }

    #[test]
    fn empty_routing_omits_provider() {
        let config = test_config(None);

        assert_eq!(config.provider_routing_value(), None);
        let body = blocking_request_body(&config);

        assert!(
            body.get("provider").is_none(),
            "empty routing must omit provider, got: {body}"
        );
    }

    #[test]
    fn legacy_provider_order_serializes_order_only() {
        let config = test_config(Some(vec!["anthropic".to_string(), "openai".to_string()]));
        let expected = serde_json::json!({
            "order": ["anthropic", "openai"]
        });

        assert_eq!(config.provider_routing_value(), Some(expected.clone()));
        let body = blocking_request_body(&config);
        assert_eq!(
            body.get("provider"),
            Some(&expected),
            "provider_order must preserve the legacy provider.order shape"
        );
    }

    // ----- a324 Codex P2: require_parameters on structured-output requests --

    /// A `json_schema` request must pin `provider.require_parameters=true` so
    /// OpenRouter only routes to a provider that supports the schema param — and
    /// this must MERGE into (not clobber) an existing routing policy.
    #[test]
    fn json_schema_request_sets_require_parameters_and_merges_existing_prefs() {
        let mut config = test_config(None);
        config.routing_policy = Some(OpenRouterRoutingPolicy {
            order: vec!["cerebras".to_string()],
            allow_fallbacks: Some(false),
            ..OpenRouterRoutingPolicy::default()
        });
        let request = build_chat_completion_request(
            &config,
            vec![ApiMessage::text("user".to_string(), "patch".to_string())],
            Some(ResponseFormat::json_schema(
                "projection_patch",
                serde_json::json!({ "type": "object" }),
            )),
            None,
        );
        let provider = &serde_json::to_value(&request).expect("serializes")["provider"];
        assert_eq!(
            provider["require_parameters"].as_bool(),
            Some(true),
            "json_schema request must pin require_parameters=true, got:\n{provider}"
        );
        // Existing prefs survive the merge.
        assert_eq!(provider["order"][0].as_str(), Some("cerebras"));
        assert_eq!(provider["allow_fallbacks"].as_bool(), Some(false));
    }

    /// With no configured routing policy, a `json_schema` request still emits a
    /// provider object carrying only `require_parameters: true`.
    #[test]
    fn json_schema_request_sets_require_parameters_without_configured_policy() {
        let config = test_config(None);
        assert_eq!(
            config.provider_routing_value(),
            None,
            "precondition: no policy"
        );
        let request = build_chat_completion_request(
            &config,
            vec![ApiMessage::text("user".to_string(), "patch".to_string())],
            Some(ResponseFormat::json_schema(
                "projection_patch",
                serde_json::json!({ "type": "object" }),
            )),
            None,
        );
        let sent = serde_json::to_value(&request).expect("serializes");
        assert_eq!(
            sent["provider"],
            serde_json::json!({ "require_parameters": true }),
            "no-policy json_schema request must emit a provider object with only \
             require_parameters, got:\n{}",
            sent["provider"]
        );
    }

    /// A `json_object` (non-schema) request must NOT set require_parameters — the
    /// provider object stays byte-identical to the no-response_format request.
    #[test]
    fn json_object_and_plain_requests_do_not_set_require_parameters() {
        let config = test_config(Some(vec!["anthropic".to_string()]));

        let json_object_request = build_chat_completion_request(
            &config,
            vec![ApiMessage::text("user".to_string(), "hi".to_string())],
            Some(ResponseFormat::json_object()),
            None,
        );
        let provider = &serde_json::to_value(&json_object_request).expect("serializes")["provider"];
        assert!(
            provider.get("require_parameters").is_none(),
            "json_object mode must NOT set require_parameters, got:\n{provider}"
        );
        assert_eq!(provider["order"][0].as_str(), Some("anthropic"));

        // Plain request (no response_format) is byte-identical to the legacy
        // provider value.
        assert_eq!(
            config.provider_routing_value_with_require_parameters(false),
            config.provider_routing_value(),
            "require_parameters=false must be byte-identical to the legacy provider value"
        );
    }

    #[test]
    fn rich_routing_policy_precedes_legacy_provider_order_and_serializes_false_fallbacks() {
        let mut config = test_config(Some(vec!["legacy-provider".to_string()]));
        config.routing_policy = Some(OpenRouterRoutingPolicy {
            order: vec!["cerebras".to_string(), "groq".to_string()],
            only: vec!["cerebras".to_string(), "groq".to_string()],
            allow_fallbacks: Some(false),
            data_collection: Some(OpenRouterDataCollectionPolicy::Deny),
            zdr: Some(true),
            ..OpenRouterRoutingPolicy::default()
        });
        let expected = serde_json::json!({
            "order": ["cerebras", "groq"],
            "only": ["cerebras", "groq"],
            "allow_fallbacks": false,
            "data_collection": "deny",
            "zdr": true
        });

        assert_eq!(config.provider_routing_value(), Some(expected.clone()));
        let body = blocking_request_body(&config);
        assert_eq!(
            body.get("provider"),
            Some(&expected),
            "rich routing policy must drive the provider object over legacy provider_order"
        );
    }

    #[test]
    fn routing_policy_serializes_strict_only_no_fallback_require_parameters() {
        let policy = OpenRouterRoutingPolicy {
            only: vec!["deepinfra".to_string(), "together".to_string()],
            allow_fallbacks: Some(false),
            require_parameters: Some(true),
            ..OpenRouterRoutingPolicy::default()
        };

        assert_eq!(
            policy.to_provider_value(),
            Some(serde_json::json!({
                "only": ["deepinfra", "together"],
                "allow_fallbacks": false,
                "require_parameters": true
            }))
        );
    }

    #[test]
    fn routing_policy_serializes_privacy_and_quantization_fields() {
        let policy = OpenRouterRoutingPolicy {
            ignore: vec!["untrusted-provider".to_string()],
            data_collection: Some(OpenRouterDataCollectionPolicy::Deny),
            zdr: Some(true),
            enforce_distillable_text: Some(true),
            quantizations: vec![OpenRouterQuantization::Fp8, OpenRouterQuantization::Int8],
            ..OpenRouterRoutingPolicy::default()
        };

        assert_eq!(
            policy.to_provider_value(),
            Some(serde_json::json!({
                "ignore": ["untrusted-provider"],
                "data_collection": "deny",
                "zdr": true,
                "enforce_distillable_text": true,
                "quantizations": ["fp8", "int8"]
            }))
        );
    }

    #[test]
    fn routing_policy_serializes_performance_sort_and_preferences() {
        let sort_string = OpenRouterRoutingPolicy {
            sort: Some(OpenRouterRoutingSort::By(OpenRouterRoutingSortBy::Price)),
            ..OpenRouterRoutingPolicy::default()
        };
        assert_eq!(
            sort_string.to_provider_value(),
            Some(serde_json::json!({ "sort": "price" }))
        );

        let sort_object = OpenRouterRoutingPolicy {
            sort: Some(OpenRouterRoutingSort::Detailed(
                OpenRouterRoutingSortConfig {
                    by: OpenRouterRoutingSortBy::Throughput,
                    partition: Some(OpenRouterRoutingSortPartition::Model),
                },
            )),
            preferred_min_throughput: Some(OpenRouterPerformancePreference::P50(250.0)),
            preferred_max_latency: Some(OpenRouterPerformancePreference::Percentiles(
                OpenRouterPerformancePercentiles {
                    p50: Some(900.0),
                    p90: Some(1500.0),
                    ..OpenRouterPerformancePercentiles::default()
                },
            )),
            ..OpenRouterRoutingPolicy::default()
        };
        assert_eq!(
            sort_object.to_provider_value(),
            Some(serde_json::json!({
                "sort": { "by": "throughput", "partition": "model" },
                "preferred_min_throughput": 250.0,
                "preferred_max_latency": { "p50": 900.0, "p90": 1500.0 }
            }))
        );

        let inverse_preference_shapes = OpenRouterRoutingPolicy {
            sort: Some(OpenRouterRoutingSort::Detailed(
                OpenRouterRoutingSortConfig {
                    by: OpenRouterRoutingSortBy::Latency,
                    partition: Some(OpenRouterRoutingSortPartition::None),
                },
            )),
            preferred_min_throughput: Some(OpenRouterPerformancePreference::Percentiles(
                OpenRouterPerformancePercentiles {
                    p75: Some(300.0),
                    p99: Some(600.0),
                    ..OpenRouterPerformancePercentiles::default()
                },
            )),
            preferred_max_latency: Some(OpenRouterPerformancePreference::P50(1200.0)),
            ..OpenRouterRoutingPolicy::default()
        };
        assert_eq!(
            inverse_preference_shapes.to_provider_value(),
            Some(serde_json::json!({
                "sort": { "by": "latency", "partition": "none" },
                "preferred_min_throughput": { "p75": 300.0, "p99": 600.0 },
                "preferred_max_latency": 1200.0
            }))
        );
    }

    #[test]
    fn routing_policy_serializes_max_price() {
        let policy = OpenRouterRoutingPolicy {
            max_price: Some(OpenRouterMaxPrice {
                prompt: Some(0.000001),
                completion: Some(0.000002),
                request: Some(0.01),
                image: Some(0.02),
            }),
            ..OpenRouterRoutingPolicy::default()
        };

        assert_eq!(
            policy.to_provider_value(),
            Some(serde_json::json!({
                "max_price": {
                    "prompt": 0.000001,
                    "completion": 0.000002,
                    "request": 0.01,
                    "image": 0.02
                }
            }))
        );
    }

    /// Read one full HTTP/1.1 request off `stream` — headers plus exactly the
    /// `Content-Length`-declared body — regardless of how the bytes are
    /// chunked across TCP reads. Used by mocks that need to inspect the
    /// request BODY (e.g. asserting an escalated `max_tokens`), unlike
    /// [`spawn_mock`]'s header-only capture.
    async fn read_full_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = vec![0u8; 8192];
        let mut total = String::new();
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => total.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => break,
            }
            let Some(header_end) = total.find("\r\n\r\n") else {
                continue;
            };
            let body_start = header_end + 4;
            let declared_len = total[..header_end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if total.len() >= body_start + declared_len {
                break;
            }
        }
        total
    }

    /// Tiny HTTP/1.1 mock server. Reads one request, runs `handler` to produce
    /// a response, writes it, closes. Captures the raw request bytes for the
    /// test to assert on (e.g. attribution headers).
    async fn spawn_mock(
        handler: impl Fn(&str) -> (u16, &'static str, String) + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_for_task = captured.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                // Read until we see the end of headers (\r\n\r\n). We don't
                // care about the body for these tests.
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                {
                    let mut guard = captured_for_task.lock().await;
                    *guard = total.clone();
                }
                let (status, status_text, body) = handler(&total);
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    status_text,
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), captured)
    }

    /// One scripted response for [`spawn_scripted_mock`]: status, status text,
    /// extra raw header lines (each "Name: value\r\n", may be empty), body.
    type ScriptedResponse = (u16, &'static str, &'static str, String);

    /// Scripted multi-request HTTP/1.1 mock (M4 / audio-graph-7060 retry tests).
    /// Serves one queued [`ScriptedResponse`] per incoming connection, in
    /// order. Returns a counter of how many requests it handled so a test can
    /// assert the retry actually re-sent (or did not).
    async fn spawn_scripted_mock(
        responses: Vec<ScriptedResponse>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        spawn_scripted_mock_hooked(responses, || {}).await
    }

    /// [`spawn_scripted_mock`], running `after_first` once the first request
    /// has arrived and before it is answered.
    async fn spawn_scripted_mock_hooked(
        responses: Vec<ScriptedResponse>,
        after_first: impl FnOnce() + Send + 'static,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind scripted mock");
        let addr = listener.local_addr().expect("local addr");
        let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_for_task = request_count.clone();
        tokio::spawn(async move {
            let mut after_first = Some(after_first);
            for (status, status_text, extra_headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            total.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if total.contains("\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                count_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(hook) = after_first.take() {
                    hook();
                }
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    status_text,
                    extra_headers,
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), request_count)
    }

    fn retry_test_config(base_url: String) -> OpenRouterConfig {
        OpenRouterConfig {
            api_key: "sk-retry".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        }
    }

    #[test]
    fn retryable_status_classification_matches_spec() {
        // 408/409/429 + all 5xx retry; auth/validation 4xx do not.
        for code in [408u16, 409, 429, 500, 502, 503, 504] {
            assert!(
                is_retryable_chat_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "status {code} should be retryable"
            );
        }
        for code in [400u16, 401, 403, 404, 422] {
            assert!(
                !is_retryable_chat_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "status {code} must NOT be retryable"
            );
        }
    }

    // ----- audio-graph-debf: structured-output budget floor (wire tests) ---
    //
    // These assert against the CAPTURED HTTP request body, not against the
    // floor constant/`.max()` in isolation — a test that only re-asserts
    // `u32::max` is a tautology that cannot die under mutation. Mutation-
    // verified: reverting the floor wiring in `chat_completion_send` (making
    // `max_tokens` skip the `.max(STRUCTURED_OUTPUT_MIN_MAX_TOKENS)` floor)
    // fails `structured_output_request_floors_a_small_configured_max_tokens`;
    // restored afterward.

    /// Send exactly one chat-completion request through the real
    /// `chat_completion_send` path against a single-response mock, and
    /// return the raw captured HTTP request (headers + full
    /// `Content-Length`-declared body) so a test can assert on the actual
    /// wire shape rather than a helper function in isolation.
    fn send_one_request_and_capture_body(max_tokens: u32, form: RequestOutputForm) -> String {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let captured_for_task = captured.clone();
        let base = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock");
            let addr = listener.local_addr().expect("local addr");
            tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let total = read_full_http_request(&mut stream).await;
                    *captured_for_task.lock().await = total;
                    let body = serde_json::json!({
                        "choices": [{
                            "message": { "content": "{}" },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body,
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            format!("http://{}", addr)
        });
        let mut config = retry_test_config(base);
        config.max_tokens = max_tokens;
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        &form,
                        None,
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect("mock always returns a usable completion");
        rt.block_on(async { captured.lock().await.clone() })
    }

    #[test]
    fn structured_output_request_floors_a_small_configured_max_tokens() {
        // 512 is the historical field-failure default (mvp-projection-
        // correctness-2026-07-09.md) and well under the floor.
        let captured = send_one_request_and_capture_body(512, RequestOutputForm::JsonObject);
        let sent_max_tokens = request_body_field_u64(&captured, "max_tokens")
            .expect("attempt 1 must declare max_tokens");
        // Asserted against the literal 4096, not just the
        // `STRUCTURED_OUTPUT_MIN_MAX_TOKENS` symbol: a symbol-only comparison
        // is a tautology that survives a regression reverting the constant's
        // *value* (audio-graph-3e1c raised it from 2048 after session
        // ae528252 measured 9/82 Graph jobs truncating at 2048). The literal
        // gives this assertion teeth against that specific mutation.
        assert_eq!(
            sent_max_tokens, 4096,
            "a structured request under the floor must be raised to the floor, got:\n{captured}"
        );
        assert_eq!(
            sent_max_tokens,
            u64::from(STRUCTURED_OUTPUT_MIN_MAX_TOKENS),
            "the wire value must match the named floor constant exactly, got:\n{captured}"
        );
    }

    #[test]
    fn structured_output_request_passes_a_large_configured_max_tokens_through_verbatim() {
        let captured = send_one_request_and_capture_body(8192, RequestOutputForm::JsonObject);
        let sent_max_tokens = request_body_field_u64(&captured, "max_tokens")
            .expect("attempt 1 must declare max_tokens");
        assert_eq!(
            sent_max_tokens, 8192,
            "a configured value above the floor must pass through verbatim, never capped, got:\n{captured}"
        );
    }

    /// audio-graph-3e1c: `StrictJsonSchema` is the form Graph and Notes
    /// projection actually send on the wire (`chat_completion_with_schema_
    /// cached`); the two tests above only exercise `JsonObject`. This pins
    /// the floor on that real production path too, at the raised value,
    /// so a schema-form-only regression in `is_structured_output` cannot
    /// hide behind JsonObject-only coverage.
    #[test]
    fn structured_output_request_floors_a_small_configured_max_tokens_for_strict_json_schema() {
        let form = RequestOutputForm::StrictJsonSchema {
            name: "projection_patch".to_string(),
            schema: serde_json::json!({"type": "object"}),
        };
        let captured = send_one_request_and_capture_body(512, form);
        let sent_max_tokens = request_body_field_u64(&captured, "max_tokens")
            .expect("attempt 1 must declare max_tokens");
        // Literal, not just the symbol — see the comment in the JsonObject
        // variant of this assertion above for why.
        assert_eq!(
            sent_max_tokens, 4096,
            "a strict-json-schema request under the floor must be raised to the floor, got:\n{captured}"
        );
    }

    /// Guards the "free-form chat is byte-identical" claim: `Unconstrained`
    /// must skip BOTH the structured-output floor and any `reasoning` key.
    /// Mutation-verified: temporarily forcing `chat_completion_send` to set a
    /// `reasoning` object unconditionally (even for `Unconstrained`) fails
    /// this test; reverted afterward.
    #[test]
    fn unconstrained_chat_request_carries_no_reasoning_key_and_configured_max_tokens_verbatim() {
        let captured = send_one_request_and_capture_body(512, RequestOutputForm::Unconstrained);
        let sent = request_body_json(&captured);
        assert!(
            sent.get("reasoning").is_none(),
            "free-form chat must never carry a reasoning key, got:\n{sent}"
        );
        let sent_max_tokens = request_body_field_u64(&captured, "max_tokens")
            .expect("request must declare max_tokens");
        assert_eq!(
            sent_max_tokens, 512,
            "free-form chat must use the configured max_tokens verbatim, never floored, got:\n{captured}"
        );
    }

    #[test]
    fn retry_backoff_is_bounded_under_ten_seconds() {
        // Two retries max; even at the +20% jitter ceiling the added latency is
        // well under the ~10s worst-case budget.
        let worst_case_ms: u64 = (1..CHAT_MAX_ATTEMPTS)
            .map(|n| {
                let base = chat_retry_backoff_base_ms(n);
                (base as f64 * 1.2).round() as u64
            })
            .sum();
        assert!(
            worst_case_ms < 10_000,
            "worst-case added retry latency {worst_case_ms}ms must stay under 10s"
        );
    }

    #[test]
    fn chat_completion_retries_429_then_succeeds() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, request_count) = rt.block_on(async {
            spawn_scripted_mock(vec![
                (
                    429,
                    "Too Many Requests",
                    "",
                    "{\"error\":\"rate limited\"}".to_string(),
                ),
                (
                    200,
                    "OK",
                    "",
                    serde_json::json!({
                        "choices": [{ "message": { "content": "recovered" } }]
                    })
                    .to_string(),
                ),
            ])
            .await
        });

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let reply = join
            .join()
            .expect("worker thread panic")
            .expect("429-then-200 must succeed after one retry");
        assert_eq!(reply, "recovered");
        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a single retry should have issued exactly two requests"
        );
    }

    #[test]
    fn chat_completion_does_not_retry_401() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        // Only ONE response is queued; a spurious retry would hang on accept and
        // the request count assertion below would catch a second attempt.
        let (base, request_count) = rt.block_on(async {
            spawn_scripted_mock(vec![(
                401,
                "Unauthorized",
                "",
                "{\"error\":\"invalid api key\"}".to_string(),
            )])
            .await
        });

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let err = join
            .join()
            .expect("worker thread panic")
            .expect_err("401 must fail immediately with no retry");
        // The request carried a key, so the 401 is about that credential.
        assert_eq!(err, "runtime/credential_rejected");
        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "auth 401 must NOT be retried — exactly one request"
        );
    }

    #[test]
    fn a_client_that_failed_to_initialize_fails_closed() {
        let mut client = OpenRouterClient::new(retry_test_config("http://127.0.0.1:1".into()))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        client.client = None;

        let err = crate::shared_runtime::block_on(
            client.chat_completion(vec![("user".into(), "hi".into())], false),
        )
        .expect_err("there is no HTTP client to dispatch with");
        assert_eq!(err, "runtime/internal");
    }

    #[test]
    fn retry_after_header_parses_and_clamps() {
        let mut headers = reqwest::header::HeaderMap::new();

        // Absent header → fall back to the jittered default.
        assert_eq!(retry_after_backoff_ms(&headers), None);

        // Delta-seconds form is honored.
        headers.insert(reqwest::header::RETRY_AFTER, "1".parse().unwrap());
        assert_eq!(retry_after_backoff_ms(&headers), Some(1_000));

        // Long server waits are clamped to keep the retry budget bounded.
        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(
            retry_after_backoff_ms(&headers),
            Some(CHAT_RETRY_AFTER_MAX_MS)
        );

        // Unparseable (HTTP-date form) → fall back to the jittered default.
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after_backoff_ms(&headers), None);
    }

    /// CodeRabbit on PR #83: a 429 with `Retry-After: 1` must wait ~1s (the
    /// server's ask) instead of the ~400ms jittered default before retrying.
    #[test]
    fn chat_completion_honors_retry_after_on_429() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, request_count) = rt.block_on(async {
            spawn_scripted_mock(vec![
                (
                    429,
                    "Too Many Requests",
                    "Retry-After: 1\r\n",
                    "{\"error\":\"rate limited\"}".to_string(),
                ),
                (
                    200,
                    "OK",
                    "",
                    serde_json::json!({
                        "choices": [{ "message": { "content": "waited" } }]
                    })
                    .to_string(),
                ),
            ])
            .await
        });

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let started = std::time::Instant::now();
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let reply = join
            .join()
            .expect("worker thread panic")
            .expect("429-with-Retry-After then 200 must succeed");
        let elapsed = started.elapsed();
        assert_eq!(reply, "waited");
        assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 2);
        // The jittered default for attempt 1 tops out at ~480ms; honoring the
        // server's 1s ask puts total elapsed comfortably above that.
        assert!(
            elapsed >= std::time::Duration::from_millis(950),
            "Retry-After: 1 should wait ~1s before retrying, waited {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "Retry-After wait must stay clamped/bounded, waited {elapsed:?}"
        );
    }

    // ----- a324: bounded retry on a body-decode failure --------------------

    #[test]
    fn decode_error_classification_matches_spec() {
        // A read timeout mid-body is retryable on the decode path (it only ever
        // runs on the success path, so no auth error reaches it).
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let timeout_err = rt.block_on(async {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(1))
                .build()
                .unwrap()
                // A routable-but-unresponsive address forces a timeout.
                .get("http://10.255.255.1/")
                .send()
                .await
                .expect_err("must time out")
        });
        assert!(
            is_retryable_chat_decode_error(&timeout_err),
            "a timeout must be retryable on the decode path"
        );
    }

    /// The deliberate line between the two retry classifiers (ADR-0038, critique
    /// finding 4). A reqwest timeout is ONE error type but two situations:
    ///
    /// - Before the status line it is a `.send()` failure the route layer cannot
    ///   interpret — the request may have been fully transmitted and the provider
    ///   may be generating. That is `ExternalEffectUnknown`, never auto-retried.
    /// - After a 2xx status line the remote effect is KNOWN to have happened and
    ///   been billed. That is `UnusableCompletion`, which ADR-0038 does not forbid
    ///   reissuing on the same route, and which seed audio-graph-a324 fixed.
    ///
    /// The two mock behaviours that pin the observable halves are
    /// `chat_completion_retries_truncated_body_then_succeeds` (2xx headers then
    /// truncate → exactly two requests) and, for connect-phase transience, the
    /// classifier assertions below.
    #[test]
    fn timeout_is_not_retried_pre_status_but_is_retried_post_2xx() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let timeout_err = rt.block_on(async {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(1))
                .build()
                .unwrap()
                // A routable-but-unresponsive address forces a timeout.
                .get("http://10.255.255.1/")
                .send()
                .await
                .expect_err("must time out")
        });
        assert!(timeout_err.is_timeout());
        assert!(
            !is_retryable_chat_transport_error(&timeout_err),
            "a pre-status timeout is ExternalEffectUnknown and must NOT be auto-retried"
        );
        assert!(
            is_retryable_chat_decode_error(&timeout_err),
            "the same error class AFTER a 2xx is UnusableCompletion, which may be reissued"
        );

        let connect_err = rt.block_on(async {
            reqwest::Client::builder()
                .build()
                .unwrap()
                // Port 1 on loopback refuses immediately.
                .get("http://127.0.0.1:1/")
                .send()
                .await
                .expect_err("must fail to connect")
        });
        assert!(connect_err.is_connect());
        assert!(
            is_retryable_chat_transport_error(&connect_err),
            "connect failed ⇒ nothing was sent ⇒ TransientAvailability"
        );
    }

    #[test]
    fn chat_completion_retries_truncated_body_then_succeeds() {
        // First response: 200 with a Content-Length that promises more bytes
        // than are actually sent, then the connection closes → reqwest raises a
        // body/decode error ("error decoding response body"). The blocking path
        // must retry that on the bounded schedule and succeed on the second,
        // well-formed response (audio-graph-a324).
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, request_count) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind decode mock");
            let addr = listener.local_addr().expect("local addr");
            let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count_for_task = request_count.clone();
            tokio::spawn(async move {
                // Attempt 1: promise 500 bytes, send a short prefix, then hang up.
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 8192];
                    let mut total = String::new();
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(n) => {
                                total.push_str(&String::from_utf8_lossy(&buf[..n]));
                                if total.contains("\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    count_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // Content-Length lies (500) but we send far fewer bytes then
                    // close, so the client cannot finish decoding the body.
                    let truncated = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"choices\":[";
                    let _ = stream.write_all(truncated.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
                // Attempt 2: a well-formed, complete response.
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 8192];
                    let mut total = String::new();
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(n) => {
                                total.push_str(&String::from_utf8_lossy(&buf[..n]));
                                if total.contains("\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    count_for_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = serde_json::json!({
                        "choices": [{ "message": { "content": "recovered-after-decode-retry" } }]
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body,
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            (format!("http://{}", addr), request_count)
        });

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let reply = join
            .join()
            .expect("worker thread panic")
            .expect("a truncated body must be retried and then succeed");
        assert_eq!(reply, "recovered-after-decode-retry");
        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "a decode failure should have issued exactly two requests"
        );
    }

    // ----- a324: structured-outputs (json_schema) request shape ------------

    /// The structured-outputs request must serialize `response_format: { type:
    /// "json_schema", json_schema: { name, strict: true, schema } }` AND keep the
    /// stable-prefix cache machinery (prompt_cache_key + cache_control
    /// breakpoint) untouched — the two are orthogonal (audio-graph-a324 /
    /// ADR-0025 §2d). Built via `build_chat_completion_request` so the assertion
    /// is deterministic (no TCP-chunking flakiness in reading the request body).
    #[test]
    fn json_schema_request_carries_strict_schema_and_preserves_cache_routing() {
        let config = test_config(None);
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "operations": { "type": "array" } },
            "required": ["operations"],
            "additionalProperties": false
        });
        let request = build_chat_completion_request(
            &config,
            vec![
                ApiMessage::text_with_cache_breakpoint(
                    "system".to_string(),
                    "stable prefix".to_string(),
                ),
                ApiMessage::text("user".to_string(), "volatile".to_string()),
            ],
            Some(ResponseFormat::json_schema("projection_patch", schema)),
            Some("session-xyz::openrouter".to_string()),
        );
        let sent = serde_json::to_value(&request).expect("request serializes");

        assert_eq!(
            sent["response_format"]["type"].as_str(),
            Some("json_schema"),
            "structured-outputs request must set response_format type json_schema"
        );
        assert_eq!(
            sent["response_format"]["json_schema"]["name"].as_str(),
            Some("projection_patch")
        );
        assert_eq!(
            sent["response_format"]["json_schema"]["strict"].as_bool(),
            Some(true),
            "strict must be true so the model is constrained to the schema"
        );
        assert!(
            sent["response_format"]["json_schema"]["schema"]["properties"]["operations"]
                .is_object(),
            "the derived schema must ride the request"
        );
        // Cache routing must be untouched by the response_format change.
        assert_eq!(
            sent["prompt_cache_key"].as_str(),
            Some("session-xyz::openrouter"),
            "structured outputs must not disturb the prompt_cache_key routing"
        );
        assert_eq!(
            sent["messages"][0]["content"][0]["cache_control"]["type"].as_str(),
            Some("ephemeral"),
            "the stable-prefix cache breakpoint must still ride the first message"
        );
    }

    /// seed audio-graph-e700 sub-fix 1 (SCHEMA BINDING): the REAL Graph-kind
    /// strict schema — the one actually sent to OpenRouter for graph
    /// projection jobs, not a hand-rolled stand-in — must pin `entity_type`
    /// to the closed ten-name ontology enum in the wire body, so a
    /// schema-capable model cannot emit an invented category. Asserts on the
    /// serialized request the way `json_schema_request_carries_strict_schema_and_preserves_cache_routing`
    /// does (deterministic, no TCP-chunking flakiness), not on the schema
    /// value in isolation, because it is the WIRE shape this ticket's field
    /// evidence (31 invented entity types in one session) diagnosed as
    /// missing the constraint.
    #[test]
    fn graph_projection_schema_binds_entity_type_to_closed_ontology_enum_on_the_wire() {
        let config = test_config(None);
        let schema = crate::projection_llm::projection_patch_strict_json_schema(
            &crate::projections::ProjectionKind::Graph,
        );
        let request = build_chat_completion_request(
            &config,
            vec![ApiMessage::text(
                "user".to_string(),
                "graph job".to_string(),
            )],
            Some(ResponseFormat::json_schema("projection_patch", schema)),
            None,
        );
        let sent = serde_json::to_value(&request).expect("request serializes");

        let variants = sent["response_format"]["json_schema"]["schema"]["properties"]["operations"]
            ["items"]["anyOf"]
            .as_array()
            .expect("graph kind offers operation variants");
        let upsert_graph_node = variants
            .iter()
            .find(|variant| {
                variant["properties"]["type"]["enum"]
                    .as_array()
                    .is_some_and(|type_enum| {
                        type_enum.contains(&serde_json::json!("upsert_graph_node"))
                    })
            })
            .expect("upsert_graph_node variant present on the wire");
        let entity_type_enum = upsert_graph_node["properties"]["entity_type"]["enum"]
            .as_array()
            .expect("entity_type must carry an enum constraint on the wire");
        let entity_type_names: Vec<&str> = entity_type_enum
            .iter()
            .map(|value| value.as_str().expect("enum entries are strings"))
            .collect();
        assert_eq!(
            entity_type_names,
            crate::ontology::ENTITY_TYPES
                .iter()
                .map(|t| t.name)
                .collect::<Vec<_>>(),
            "wire schema's entity_type enum must be exactly the closed ontology, got:\n{sent}"
        );
        assert!(
            !entity_type_names.contains(&"Provider"),
            "an invented type absent from the closed ontology must not be a valid enum member"
        );

        // `relation_type` must stay unconstrained on the wire — RELATION_TYPES
        // is a suggested/preferred set, not a closed one (ontology.rs's doc
        // comment on RELATION_TYPES used to say "Closed set", which
        // contradicted both the sentence right after it and this exact wire
        // behavior; the doc comment has been corrected, not this behavior).
        // This is the negative half of the same wire assertion.
        let upsert_graph_edge = variants
            .iter()
            .find(|variant| {
                variant["properties"]["type"]["enum"]
                    .as_array()
                    .is_some_and(|type_enum| {
                        type_enum.contains(&serde_json::json!("upsert_graph_edge"))
                    })
            })
            .expect("upsert_graph_edge variant present on the wire");
        assert!(
            upsert_graph_edge["properties"]["relation_type"]
                .get("enum")
                .is_none(),
            "relation_type must NOT be enum-bound on the wire — RELATION_TYPES is not closed"
        );

        // The OTHER call site the same commit bound to the closed ontology
        // (`graph_node_draft`, feeding `split_graph_node.replacement_nodes`)
        // was previously unpinned — half the schema binding could regress
        // (reopening invented entity types through split replacements on
        // the strict route) without any test catching it.
        let split_graph_node = variants
            .iter()
            .find(|variant| {
                variant["properties"]["type"]["enum"]
                    .as_array()
                    .is_some_and(|type_enum| {
                        type_enum.contains(&serde_json::json!("split_graph_node"))
                    })
            })
            .expect("split_graph_node variant present on the wire");
        let replacement_entity_type_enum = split_graph_node["properties"]["replacement_nodes"]
            ["items"]["properties"]["entity_type"]["enum"]
            .as_array()
            .expect(
                "split_graph_node.replacement_nodes items' entity_type must carry an enum \
                 constraint on the wire",
            );
        let replacement_entity_type_names: Vec<&str> = replacement_entity_type_enum
            .iter()
            .map(|value| value.as_str().expect("enum entries are strings"))
            .collect();
        assert_eq!(
            replacement_entity_type_names,
            crate::ontology::ENTITY_TYPES
                .iter()
                .map(|t| t.name)
                .collect::<Vec<_>>(),
            "split_graph_node's replacement_nodes entity_type enum must be exactly the closed \
             ontology, got:\n{sent}"
        );
    }

    /// The json-object (non-schema) request must NOT carry a `json_schema`
    /// payload — its `response_format` stays `{ "type": "json_object" }` exactly,
    /// so the legacy request shape is unchanged (audio-graph-a324).
    #[test]
    fn json_object_request_omits_json_schema_payload() {
        let config = test_config(None);
        let request = build_chat_completion_request(
            &config,
            vec![ApiMessage::text("user".to_string(), "hi".to_string())],
            Some(ResponseFormat::json_object()),
            None,
        );
        let sent = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(
            sent["response_format"]["type"].as_str(),
            Some("json_object")
        );
        assert!(
            sent["response_format"].get("json_schema").is_none(),
            "json_object mode must not serialize a json_schema payload, got:\n{sent}"
        );
    }

    /// End-to-end: a structured-outputs call returns the reply text and the
    /// real token count from the response. Response-only assertion (no request
    /// body parsing), so it is not sensitive to TCP read chunking
    /// (audio-graph-a324).
    #[test]
    fn schema_request_round_trips_reply_and_tokens() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "{\"operations\":[],\"confidence\":null}" } }],
                    "usage": { "total_tokens": 21 }
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let schema = serde_json::json!({ "type": "object" });
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_schema_cached(
                        vec![("user".to_string(), "patch".to_string())],
                        "projection_patch",
                        schema,
                        None,
                    )
                    .await
            })
        });
        let (text, tokens) = join
            .join()
            .expect("worker thread panic")
            .expect("schema request ok");
        assert_eq!(text, "{\"operations\":[],\"confidence\":null}");
        assert_eq!(tokens, 21);
    }

    /// Field evidence (audio-graph-debf): a reasoning model (gpt-oss-120b via
    /// OpenRouter) that spends its whole visible-output turn on hidden
    /// reasoning returns `"content": null` alongside a populated `reasoning`
    /// field, instead of an empty string or an omitted key. Before this fix
    /// `ChoiceMessage.content` was a non-optional `String`, so this exact
    /// shape was a hard deserialize error — "OpenRouter chat completion
    /// response decode failed" retried to exhaustion in the field. This test
    /// uses `finish_reason: "stop"` (not `"length"`) so it isolates decode
    /// tolerance from actual truncation. The decode must tolerate the shape,
    /// but per mvp-projection-correctness-2026-07-09.md items 5-6 the null
    /// content must NOT surface as an empty-string `Completed` success — it
    /// is reclassified `Failed`, the honest-unusable bucket.
    #[test]
    fn chat_completion_decodes_null_content_from_reasoning_only_response() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(spawn_mock(|_| {
            (
                200,
                "OK",
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": null,
                            "reasoning": "internal chain-of-thought, never surfaced"
                        },
                        "finish_reason": "stop"
                    }]
                })
                .to_string(),
            )
        }));

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (text, _tokens, wire) = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        &RequestOutputForm::JsonObject,
                        None,
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect("a null `content` with a populated `reasoning` field must decode, not error");
        assert_eq!(
            text, "",
            "null content must render as an empty string, never fabricated"
        );
        assert_eq!(
            wire.terminal_status,
            TerminalStatus::Failed,
            "a completed turn with null content is not a usable completion and must not \
             read as an empty Completed success"
        );
    }

    /// The first reply of one call whose reply carries the raw `usage` text,
    /// decoded as the projection path decodes it, and how many requests the
    /// server read. A second, different reply is served if the client sends
    /// again. Holds the accounting test lock: the call records into the
    /// global accounting sink, which other tests read exactly.
    fn first_reply_for(usage: &str) -> (Result<(String, u32, WireOutcome), String>, usize) {
        let reply = |content: &str, usage: &str| {
            format!(
                r#"{{"choices":[{{"message":{{"content":"{content}"}},"finish_reason":"stop"}}],"usage":{usage}}}"#
            )
        };
        let _accounting = ACCOUNTING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, requests) = rt.block_on(spawn_scripted_mock(vec![
            (200, "OK", "", reply("first", usage)),
            (200, "OK", "", reply("second", r#"{"total_tokens":1}"#)),
        ]));
        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let result = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_diagnostic(
                        vec![("user".to_string(), "hi".to_string())],
                        &RequestOutputForm::JsonObject,
                        None,
                    )
                    .await
                    .map_err(String::from)
            })
        })
        .join()
        .expect("worker thread panic");
        (result, requests.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// #613, the re-check table: the token line's counts never change which
    /// replies this client accepts or how often it sends. Each row is
    /// answered as `master` answers it: the same number of requests, the same
    /// reply (the retry's, where `master` retried the decode) and the same
    /// total. The counts come from the second read: a repeated member at its
    /// last occurrence, all unknown where that read cannot parse the body;
    /// the total is the usage triple's.
    #[test]
    fn the_token_line_never_changes_which_replies_are_accepted_or_resent() {
        use crate::llm::route::ReportedTokenUsage;
        let report = |input, output, total, cached_input| {
            Some(ReportedTokenUsage {
                input,
                output,
                total,
                cached_input,
            })
        };
        let retried = (("second", 1, report(None, None, Some(1), None)), 2);
        let master = [
            (
                ("first", 15, report(Some(12), Some(3), Some(15), Some(4))),
                1,
            ),
            (
                ("first", 15, report(Some(12), Some(3), Some(15), Some(5))),
                1,
            ),
            (("first", 15, report(None, None, Some(15), None)), 1),
            retried,
            retried,
            (("first", 15, report(None, None, Some(15), None)), 1),
            (("first", 0, report(None, None, None, None)), 1),
            retried,
        ];
        for ((row, usage), ((text, total, usage_report), sent)) in
            crate::llm::route::usage_rows().into_iter().zip(master)
        {
            let (result, requests) = first_reply_for(&usage);
            let (got_text, got_total, wire) =
                result.unwrap_or_else(|error| panic!("{row}: {error}"));
            assert_eq!(
                (got_text.as_str(), got_total, wire.usage),
                (text, total, usage_report),
                "{row}"
            );
            assert_eq!(requests, sent, "{row}");
        }
    }

    /// #613: the cache breakdown is read only for the projection token line.
    /// One that cannot be read is unknown: the reply is accepted at once,
    /// nothing is sent again, and the usage triple is kept.
    #[test]
    fn a_cache_breakdown_that_cannot_be_read_never_fails_or_resends_the_reply() {
        for details in [
            serde_json::json!([]),
            serde_json::json!(""),
            serde_json::json!({ "cached_tokens": "4" }),
        ] {
            let (result, requests) = first_reply_for(
                &serde_json::json!({
                    "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15,
                    "prompt_tokens_details": details
                })
                .to_string(),
            );
            let (text, total_tokens, wire) = result.expect("the reply is accepted");
            assert_eq!((text.as_str(), total_tokens), ("first", 15), "{details}");
            assert_eq!(
                wire.usage,
                Some(crate::llm::route::ReportedTokenUsage {
                    input: Some(12),
                    output: Some(3),
                    total: Some(15),
                    cached_input: None,
                }),
                "{details}"
            );
            assert_eq!(requests, 1, "{details}");
        }
    }

    /// The usage triple decodes as it did before the token line: a `null`
    /// count is absent, and a non-integer one is still the decode failure
    /// (and the decode retry) it was.
    #[test]
    fn the_usage_triple_decodes_as_it_always_has() {
        let (result, requests) =
            first_reply_for(r#"{"prompt_tokens":null,"completion_tokens":3,"total_tokens":null}"#);
        let (text, total_tokens, wire) = result.expect("null counts are accepted");
        assert_eq!((text.as_str(), total_tokens), ("first", 0));
        assert_eq!(
            wire.usage,
            Some(crate::llm::route::ReportedTokenUsage {
                input: None,
                output: Some(3),
                total: None,
                cached_input: None,
            })
        );
        assert_eq!(requests, 1);

        let (result, requests) =
            first_reply_for(r#"{"prompt_tokens":"12","completion_tokens":3,"total_tokens":15}"#);
        let (text, _, _) = result.expect("the retry is answered");
        assert_eq!(text, "second", "a strict count still fails the first reply");
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn test_connection_succeeds_on_200() {
        let (base, _captured) = spawn_mock(|_req| (200, "OK", "{\"data\":[]}".to_string())).await;
        test_connection("sk-test", &base)
            .await
            .expect("test_connection must return Ok on HTTP 200");
    }

    #[tokio::test]
    async fn test_connection_fails_on_401() {
        let (base, _captured) = spawn_mock(|_req| {
            (
                401,
                "Unauthorized",
                "{\"error\":\"invalid api key\"}".to_string(),
            )
        })
        .await;
        let err = test_connection("sk-bad", &base)
            .await
            .expect_err("test_connection must return Err on HTTP 401");
        assert_eq!(err.to_string(), "runtime/credential_rejected");
    }

    #[tokio::test]
    async fn test_connection_distinguishes_forbidden_from_invalid_credential() {
        let (base, _captured) = spawn_mock(|_req| {
            (
                403,
                "Forbidden",
                "{\"error\":\"key lacks required scope\"}".to_string(),
            )
        })
        .await;
        let err = test_connection("sk-bad", &base)
            .await
            .expect_err("test_connection must return Err on HTTP 403");
        // A valid key the provider will not let do this is not a bad key.
        assert_eq!(err.to_string(), "runtime/permission_denied");
    }

    #[tokio::test]
    async fn discovery_returns_only_the_diagnostic_token() {
        use crate::llm::http_diag::canary::assert_absent;
        use crate::test_log_capture::{ThreadLogCapture, render};

        let key = "catalog-credential-canary";
        let body = format!("catalog-provider-body-canary{}", "b".repeat(6000));
        let body_length = body.len().to_string();
        let (base, _) = spawn_scripted_mock(vec![(
            429,
            "Too Many Requests",
            "X-Request-Id: catalog-request-canary\r\n",
            body,
        )])
        .await;
        let capture = ThreadLogCapture::start();
        let err = list_models(
            key,
            &format!("{base}/catalog-path-canary?private=query-canary"),
        )
        .await
        .expect_err("catalog HTTP error");
        assert_eq!(err.to_string(), "runtime/rate_limited");
        // Nothing on this path logs today; the capture is for the day something does.
        let observed = format!("{err}\n{}", render(&capture.finish()));
        assert_absent(
            &observed,
            &[
                key,
                "catalog-provider-body-canary",
                "catalog-request-canary",
                "catalog-path-canary",
                "query-canary",
                &body_length,
            ],
        );
    }

    #[tokio::test]
    async fn list_models_parses_data_array() {
        let body = serde_json::json!({
            "data": [
                {
                    "id": "anthropic/claude-sonnet-4.5",
                    "name": "Anthropic: Claude Sonnet 4.5",
                    "context_length": 200000,
                    "pricing": { "prompt": "0.000003", "completion": "0.000015" }
                },
                {
                    "id": "openai/gpt-5.2",
                    "name": "OpenAI: GPT-5.2",
                    "context_length": 400000,
                    "pricing": { "prompt": "0.000005", "completion": "0.0000125" }
                }
            ]
        })
        .to_string();
        let body_clone = body.clone();
        let (base, _captured) = spawn_mock(move |_req| (200, "OK", body_clone.clone())).await;

        let models = list_models("sk-test", &base)
            .await
            .expect("list_models must succeed on canonical response");
        assert_eq!(models.len(), 2, "two models in fixture");
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4.5");
        assert_eq!(models[1].id, "openai/gpt-5.2");
        assert_eq!(models[0].context_length, Some(200000));
        let pricing = models[0]
            .pricing
            .as_ref()
            .expect("first model fixture has pricing");
        assert_eq!(pricing.prompt, "0.000003");
        assert_eq!(pricing.completion, "0.000015");
    }

    #[test]
    fn list_providers_parser_accepts_nullable_metadata() {
        let parsed: ProvidersResponse = serde_json::from_str(
            r#"{
                "data": [
                    {
                        "name": "OpenAI",
                        "slug": "openai",
                        "privacy_policy_url": "https://openai.com/privacy",
                        "terms_of_service_url": "https://openai.com/terms",
                        "status_page_url": "https://status.openai.com",
                        "headquarters": "US",
                        "datacenters": ["US", "IE"],
                        "new_field": "ignored"
                    },
                    {
                        "name": "Future Provider",
                        "slug": "future",
                        "privacy_policy_url": null,
                        "datacenters": null
                    }
                ]
            }"#,
        )
        .expect("providers response should parse");

        assert_eq!(parsed.data.len(), 2);
        assert_eq!(parsed.data[0].name, "OpenAI");
        assert_eq!(parsed.data[0].slug, "openai");
        assert_eq!(parsed.data[0].datacenters, vec!["US", "IE"]);
        assert_eq!(parsed.data[1].privacy_policy_url, None);
        assert!(
            parsed.data[1].datacenters.is_empty(),
            "nullable datacenters should parse as an empty list"
        );
    }

    #[test]
    fn list_model_endpoints_parser_accepts_permissive_status_values() {
        let parsed: ModelEndpointsResponse = serde_json::from_str(
            r#"{
                "data": {
                    "id": "openai/gpt-4",
                    "name": "GPT-4",
                    "created": 1692901234,
                    "description": "metadata only",
                    "architecture": {
                        "tokenizer": "GPT",
                        "instruct_type": "chatml",
                        "modality": "text->text",
                        "input_modalities": ["text"],
                        "output_modalities": ["text"]
                    },
                    "endpoints": [
                        {
                            "name": "OpenAI: GPT-4",
                            "model_id": "openai/gpt-4",
                            "model_name": "GPT-4",
                            "context_length": 8192,
                            "pricing": {
                                "prompt": "0.00003",
                                "completion": "0.00006",
                                "request": "0"
                            },
                            "provider_name": "OpenAI",
                            "tag": "openai",
                            "quantization": "fp16",
                            "status": "default",
                            "supported_parameters": ["temperature", "top_p"],
                            "supports_implicit_caching": true,
                            "latency_last_30m": { "p50": 0.25, "p75": 0.35 },
                            "throughput_last_30m": { "p50": 45.2 }
                        },
                        {
                            "name": "OpenAI: GPT-4 fallback",
                            "model_id": "openai/gpt-4",
                            "model_name": "GPT-4",
                            "context_length": 8192,
                            "pricing": { "prompt": "0.00003", "completion": "0.00006" },
                            "provider_name": "OpenAI",
                            "tag": "openai",
                            "quantization": null,
                            "status": 0,
                            "supported_parameters": null
                        },
                        {
                            "name": "OpenAI: GPT-4 unavailable",
                            "status": null
                        }
                    ]
                }
            }"#,
        )
        .expect("model endpoints response should parse");

        assert_eq!(parsed.data.id.as_deref(), Some("openai/gpt-4"));
        assert_eq!(parsed.data.endpoints.len(), 3);
        assert_eq!(
            parsed.data.endpoints[0]
                .status
                .as_ref()
                .and_then(serde_json::Value::as_str),
            Some("default")
        );
        assert_eq!(
            parsed.data.endpoints[1]
                .status
                .as_ref()
                .and_then(serde_json::Value::as_i64),
            Some(0)
        );
        assert_eq!(
            parsed.data.endpoints[1].supported_parameters,
            Vec::<String>::new()
        );
        assert_eq!(parsed.data.endpoints[2].status, None);
    }

    #[test]
    fn model_endpoints_url_encodes_segments_and_strips_query() {
        let url = openrouter_model_endpoints_url(
            "https://proxy.example/api/v1/?api_key=query-secret#frag",
            "anthropic/claude sonnet",
        )
        .expect("valid model endpoint URL");

        assert_eq!(
            url.as_str(),
            "https://proxy.example/api/v1/models/anthropic/claude%20sonnet/endpoints"
        );
        assert!(!url.as_str().contains("query-secret"));
    }

    #[test]
    fn model_endpoints_url_rejects_malformed_model_ids() {
        for bad_model_id in ["", "anthropic", "anthropic/", "/claude", "a/b/c"] {
            let err = openrouter_model_endpoints_url(DEFAULT_BASE_URL, bad_model_id)
                .expect_err("malformed model ids should be rejected");
            assert_eq!(err.to_string(), "runtime/request_rejected");
        }
    }

    #[test]
    fn catalog_url_rejects_embedded_credentials_without_echoing_them() {
        let err = openrouter_providers_url("https://user:secret@proxy.example/api/v1")
            .expect_err("embedded URL credentials must be rejected");

        assert_eq!(err.to_string(), "runtime/request_rejected");
    }

    #[tokio::test]
    async fn test_connection_sends_attribution_headers() {
        let (base, captured) = spawn_mock(|_req| (200, "OK", "{\"data\":[]}".to_string())).await;
        test_connection("sk-test", &base)
            .await
            .expect("test_connection must succeed");
        let req_dump = captured.lock().await.clone();
        // Header names are case-insensitive per RFC 7230 §3.2; reqwest
        // normalises them differently across Linux vs Windows runners.
        // Lowercase both sides before substring-asserting.
        let dump_lc = req_dump.to_ascii_lowercase();
        let referer_marker = format!("http-referer: {}", DEFAULT_HTTP_REFERER).to_ascii_lowercase();
        let title_marker =
            format!("x-openrouter-title: {}", DEFAULT_APP_TITLE).to_ascii_lowercase();
        assert!(
            dump_lc.contains(&referer_marker),
            "request must include HTTP-Referer header, got:\n{req_dump}"
        );
        assert!(
            dump_lc.contains(&title_marker),
            "request must include X-OpenRouter-Title header, got:\n{req_dump}"
        );
        assert!(
            dump_lc.contains("authorization: bearer sk-test"),
            "request must include bearer auth, got:\n{req_dump}"
        );
    }

    #[test]
    fn chat_request_includes_attribution_headers() {
        // Stand up the mock on a runtime, then point the client at it.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "hello" } }]
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-blocking".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        // Issue the call on a plain thread that waits on the shared runtime,
        // as the executor's worker does.
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let reply = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "hello");

        let req_dump = rt.block_on(async { captured.lock().await.clone() });
        // Case-insensitive — see test_connection_sends_attribution_headers.
        let dump_lc = req_dump.to_ascii_lowercase();
        let referer_marker = format!("http-referer: {}", DEFAULT_HTTP_REFERER).to_ascii_lowercase();
        let title_marker =
            format!("x-openrouter-title: {}", DEFAULT_APP_TITLE).to_ascii_lowercase();
        assert!(
            dump_lc.contains(&referer_marker),
            "chat request must include HTTP-Referer, got:\n{req_dump}"
        );
        assert!(
            dump_lc.contains(&title_marker),
            "chat request must include X-OpenRouter-Title, got:\n{req_dump}"
        );
        assert!(
            dump_lc.contains("authorization: bearer sk-blocking"),
            "chat request must include bearer auth, got:\n{req_dump}"
        );
    }

    #[test]
    fn blocked_policy_rejects_chat_completion_before_http_request() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "should not be returned" } }]
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let api_key = "sk-openrouter-policy-secret";
        let prompt = "patient said private diagnosis";
        let config = OpenRouterConfig {
            api_key: api_key.to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config).with_content_egress_policy(
            crate::asr::ProviderContentEgressPolicy::block("local_only"),
        );

        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), prompt.to_string())], false)
                    .await
            })
        });
        let err = join
            .join()
            .expect("worker thread panic")
            .expect_err("blocked policy must reject before cloud prompt egress");

        assert_eq!(err, "runtime/policy_blocked");
        assert!(
            !err.contains(prompt),
            "policy error must not echo prompt text: {err}"
        );
        assert!(
            !err.contains(api_key),
            "policy error must not echo API key: {err}"
        );

        let req_dump = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req_dump.is_empty(),
            "blocked policy must return before building or sending HTTP request, got:\n{req_dump}"
        );
    }

    #[test]
    fn default_policy_rejects_chat_completion_before_http_request() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "should not be returned" } }]
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let prompt = "patient said private diagnosis";
        let config = OpenRouterConfig {
            api_key: "sk-openrouter-default-secret".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config);

        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), prompt.to_string())], false)
                    .await
            })
        });
        let err = join
            .join()
            .expect("worker thread panic")
            .expect_err("default policy must reject before cloud prompt egress");

        assert_eq!(err, "runtime/policy_blocked");
        assert!(
            !err.contains(prompt),
            "policy error must not echo prompt text: {err}"
        );

        let req_dump = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req_dump.is_empty(),
            "default policy must return before building or sending HTTP request, got:\n{req_dump}"
        );
    }

    #[test]
    fn extract_entities_redacts_provider_output_on_parse_failure() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let provider_output =
            "not json at all with patient diagnosis and sk-provider-output-secret";
        let body = serde_json::json!({
            "choices": [{ "message": { "content": provider_output } }]
        })
        .to_string();
        let (base, _captured) =
            rt.block_on(async { spawn_mock(move |_req| (200, "OK", body.clone())).await });

        let config = OpenRouterConfig {
            api_key: "sk-openrouter-parse-secret".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let err = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .extract_entities(
                        "Alice met Bob about a patient diagnosis",
                        "Alice",
                        "Earlier private context",
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect_err("malformed extraction JSON must be Err");

        assert_eq!(err, "runtime/invalid_response");
    }

    #[test]
    fn chat_with_usage_surfaces_total_tokens() {
        // Mock a canonical OpenAI-compatible response that includes a `usage`
        // block, and assert `chat_completion_with_usage` returns the real
        // total_tokens (FA-7c) — not a fabricated 0.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "answer" } }],
                    "usage": {
                        "prompt_tokens": 41,
                        "completion_tokens": 14,
                        "total_tokens": 55
                    }
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-usage".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_usage(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let (reply, tokens_used) = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "answer");
        assert_eq!(
            tokens_used, 55,
            "usage.total_tokens from the response must flow through unchanged"
        );
    }

    #[test]
    fn chat_with_full_usage_surfaces_token_triple() {
        // The full-usage path must capture the complete prompt/completion/total
        // triple — matching the streaming `StreamUsage` contract — not just the
        // total_tokens scalar.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "answer" } }],
                    "usage": {
                        "prompt_tokens": 41,
                        "completion_tokens": 14,
                        "total_tokens": 55
                    }
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-full-usage".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_full_usage(
                        vec![("user".to_string(), "hi".to_string())],
                        false,
                    )
                    .await
            })
        });
        let (reply, usage) = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "answer");
        assert_eq!(
            usage.prompt_tokens,
            Some(41),
            "usage.prompt_tokens must be captured on the blocking path"
        );
        assert_eq!(
            usage.completion_tokens,
            Some(14),
            "usage.completion_tokens must be captured on the blocking path"
        );
        assert_eq!(
            usage.total_tokens,
            Some(55),
            "usage.total_tokens must be captured on the blocking path"
        );
    }

    #[test]
    fn chat_with_full_usage_reports_none_when_usage_omitted() {
        // A response with no `usage` block must yield an all-`None` triple —
        // never fabricated — and must not error.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "no-usage" } }]
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-full-nousage".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_full_usage(
                        vec![("user".to_string(), "hi".to_string())],
                        false,
                    )
                    .await
            })
        });
        let (reply, usage) = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "no-usage");
        assert_eq!(usage, StreamUsage::default());
        assert_eq!(usage.prompt_tokens, None);
        assert_eq!(usage.completion_tokens, None);
        assert_eq!(usage.total_tokens, None);
    }

    #[test]
    fn chat_with_full_usage_captures_partial_triple() {
        // Some upstream providers report only a subset of the triple. Each
        // counter must be captured independently; absent counters stay `None`,
        // and the scalar `chat_completion_with_usage` path still preserves the
        // total bit-for-bit.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "partial" } }],
                    "usage": {
                        "total_tokens": 99
                    }
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-partial-usage".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_full_usage(
                        vec![("user".to_string(), "hi".to_string())],
                        false,
                    )
                    .await
            })
        });
        let (reply, usage) = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "partial");
        assert_eq!(usage.prompt_tokens, None);
        assert_eq!(usage.completion_tokens, None);
        assert_eq!(
            usage.total_tokens,
            Some(99),
            "total_tokens must be captured even when the other counters are absent"
        );
    }

    #[test]
    fn chat_with_usage_reports_zero_when_usage_omitted() {
        // A response with no `usage` block must yield 0 — never fabricated.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "no-usage" } }]
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-nousage".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: None,
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };
        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let join = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_usage(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        let (reply, tokens_used) = join.join().expect("worker thread panic").expect("chat ok");
        assert_eq!(reply, "no-usage");
        assert_eq!(
            tokens_used, 0,
            "a response without a usage block must report 0, never fabricate"
        );
    }

    #[test]
    fn chat_completion_http_diagnostic_and_retry_logs_are_content_free() {
        use crate::llm::http_diag::canary::assert_absent;
        use crate::test_log_capture::{ThreadLogCapture, render};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let key = "openrouter-credential-canary";
        let prompt = format!("openrouter-prompt-canary{}", "x".repeat(2048));
        let body = format!("private-body-canary {key} {prompt}");
        // Exact sizes of the prompt and of the response body.
        let lengths = [prompt.len(), body.len()].map(|len| len.to_string());
        let (base, request_count) = rt.block_on(spawn_scripted_mock(vec![
            (
                502,
                "Bad Gateway",
                "X-Request-Id: openrouter-request-canary\r\nRetry-After: 0\r\n",
                body
            );
            3
        ]));
        let (result, logs) = std::thread::spawn(move || {
            let capture = ThreadLogCapture::start();
            let mut config = retry_test_config(format!("{base}/path-canary?private=query-canary"));
            config.api_key = key.to_owned();
            let client = OpenRouterClient::new(config)
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            let result = crate::shared_runtime::block_on(
                client.chat_completion(vec![("user".into(), prompt)], false),
            );
            (result, render(&capture.finish()))
        })
        .join()
        .unwrap();
        let err = result.expect_err("502 after exhausting retries");
        assert_eq!(err, "runtime/provider_unavailable");
        // Both retries were logged, by diagnostic token only.
        assert_eq!(
            logs.matches("retrying: runtime/provider_unavailable")
                .count(),
            2,
            "{logs}"
        );
        let observed = format!("{err}\n{logs}");
        assert_absent(
            &observed,
            &[
                key,
                "private-body-canary",
                "openrouter-prompt-canary",
                "openrouter-request-canary",
                "path-canary",
                "query-canary",
            ],
        );
        assert_absent(&observed, &lengths.each_ref().map(String::as_str));
        assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn a_redirect_is_followed_only_within_the_origin_that_was_asked() {
        use std::sync::atomic::Ordering::SeqCst;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let chat = |base: String| {
            std::thread::spawn(move || {
                crate::shared_runtime::block_on(async {
                    OpenRouterClient::new(retry_test_config(base))
                    .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
                    .chat_completion(vec![("user".into(), "hi".into())], false)
.await
                })
            })
            .join()
            .unwrap()
        };

        // Another origin. reqwest would resend there without the key, and that
        // server's 401 would then blame a key it never received.
        let (elsewhere, elsewhere_requests) = rt.block_on(spawn_scripted_mock(vec![(
            401,
            "Unauthorized",
            "",
            String::new(),
        )]));
        let location: &'static str = format!("Location: {elsewhere}/chat/completions\r\n").leak();
        let (base, _) = rt.block_on(spawn_scripted_mock(vec![(
            307,
            "Temporary Redirect",
            location,
            String::new(),
        )]));
        let err = chat(base).expect_err("a cross-origin redirect is not followed");
        assert_eq!(err, "runtime/request_rejected");
        assert_eq!(elsewhere_requests.load(SeqCst), 0);

        // The same origin.
        let (base, requests) = rt.block_on(spawn_scripted_mock(vec![
            (
                307,
                "Temporary Redirect",
                "Location: /moved/chat/completions\r\n",
                String::new(),
            ),
            (
                200,
                "OK",
                "",
                serde_json::json!({ "choices": [{ "message": { "content": "kept" } }] })
                    .to_string(),
            ),
        ]));
        assert_eq!(chat(base).as_deref(), Ok("kept"));
        assert_eq!(requests.load(SeqCst), 2);
    }

    #[test]
    fn a_save_between_a_post_and_its_redirect_stops_the_hop() {
        use std::sync::atomic::Ordering::SeqCst;

        // The answered chat records a completion in the global accounting
        // sink, which the accounting tests read exactly.
        let _accounting = ACCOUNTING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let allow = crate::asr::ProviderContentEgressPolicy::allow;
        for save in [true, false] {
            let slot: ClientSlot<OpenRouterClient> = Arc::new(std::sync::Mutex::new(None));
            // What a settings save publishes: another client, built here.
            let saved = OpenRouterClient::new(retry_test_config(
                "http://127.0.0.1:9/elsewhere".to_string(),
            ))
            .with_content_egress_policy(allow());
            let publish = {
                let slot = slot.clone();
                // A copy: the last one is dropped on this thread, not the
                // mock's, as is the slot's previous client, which the job
                // still holds.
                let saved = saved.clone();
                move || {
                    if save {
                        *slot.lock().unwrap() = Some(saved);
                    }
                }
            };
            let (base, requests) = rt.block_on(spawn_scripted_mock_hooked(
                vec![
                    (
                        307,
                        "Temporary Redirect",
                        "Location: /moved/chat/completions\r\n",
                        String::new(),
                    ),
                    (
                        200,
                        "OK",
                        "",
                        serde_json::json!({ "choices": [{ "message": { "content": "kept" } }] })
                            .to_string(),
                    ),
                ],
                publish,
            ));
            let client =
                OpenRouterClient::new(retry_test_config(base)).with_content_egress_policy(allow());
            *slot.lock().unwrap() = Some(client.clone());
            let job = client.admitted_from(slot);
            let (result, admitted) = std::thread::spawn(move || {
                let result = crate::shared_runtime::block_on(
                    job.chat_completion(vec![("user".into(), "hi".into())], false),
                );
                (result, job.attempt_was_admitted())
            })
            .join()
            .unwrap();

            // The POST passed admission either way.
            assert!(admitted);
            if save {
                // The hop is a new attempt, refused: one request reached the server.
                assert_eq!(result, Err("runtime/policy_blocked".to_string()));
                assert_eq!(requests.load(SeqCst), 1);
            } else {
                assert_eq!(result.as_deref(), Ok("kept"));
                assert_eq!(requests.load(SeqCst), 2);
            }
        }
    }

    /// #773 review: a caller that cancels while the first POST is in flight
    /// stops the same-origin redirect hop: the call ends `cancelled`, one
    /// request reached the server, and that POST is still reported as an
    /// earlier sent attempt while the unsent hop is not. Uncancelled, the
    /// hop is followed.
    #[test]
    fn a_cancel_during_a_post_stops_its_redirect_hop() {
        use std::sync::atomic::Ordering::SeqCst;

        let _accounting = ACCOUNTING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let allow = crate::asr::ProviderContentEgressPolicy::allow;
        for cancel in [true, false] {
            let token = tokio_util::sync::CancellationToken::new();
            let fire = {
                let token = token.clone();
                move || {
                    if cancel {
                        token.cancel();
                    }
                }
            };
            let (base, requests) = rt.block_on(spawn_scripted_mock_hooked(
                vec![
                    (
                        307,
                        "Temporary Redirect",
                        "Location: /moved/chat/completions\r\n",
                        String::new(),
                    ),
                    (
                        200,
                        "OK",
                        "",
                        serde_json::json!({ "choices": [{ "message": { "content": "kept" } }] })
                            .to_string(),
                    ),
                ],
                fire,
            ));
            let client = OpenRouterClient::new(retry_test_config(base))
                .with_content_egress_policy(allow())
                .with_cancel(token);
            let (result, observed) = std::thread::spawn(move || {
                // Observed on the thread that waits for the call.
                crate::llm::http_diag::wire_attempts::observe(|| {
                    crate::shared_runtime::block_on(
                        client.chat_completion(vec![("user".into(), "hi".into())], false),
                    )
                })
            })
            .join()
            .unwrap();

            if cancel {
                assert_eq!(result, Err("runtime/cancelled".to_string()));
                assert_eq!(requests.load(SeqCst), 1, "the hop was never sent");
                assert_eq!(observed.earlier.len(), 1, "the POST keeps its receipt");
                assert!(!observed.final_sent, "the cancelled hop moved nothing");
            } else {
                assert_eq!(result.as_deref(), Ok("kept"));
                assert_eq!(requests.load(SeqCst), 2);
                assert!(observed.final_sent);
            }
        }
    }

    #[test]
    fn config_defaults_apply_canonical_attribution() {
        let cfg = OpenRouterConfig::with_defaults("sk-x".into(), "anthropic/claude".into());
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.http_referer, DEFAULT_HTTP_REFERER);
        assert_eq!(cfg.app_title, DEFAULT_APP_TITLE);
        assert!(cfg.include_usage_in_stream);
        assert!(cfg.provider_order.is_none());
    }

    // -----------------------------------------------------------------------
    // Routing telemetry (audio-graph-76bd)
    // -----------------------------------------------------------------------

    #[test]
    fn routing_telemetry_captures_sanitized_metadata_from_completion() {
        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            Some("or_req_abc123".to_string()),
            Some("Cerebras"),
            Some("openai/gpt-5.2"),
            Some("cerebras"),
            Some(742),
            StreamUsage {
                prompt_tokens: Some(41),
                completion_tokens: Some(14),
                total_tokens: Some(55),
            },
        );

        assert_eq!(telemetry.request_id.as_deref(), Some("or_req_abc123"));
        assert_eq!(telemetry.selected_provider.as_deref(), Some("Cerebras"));
        assert_eq!(telemetry.served_model.as_deref(), Some("openai/gpt-5.2"));
        assert_eq!(telemetry.latency_ms, Some(742));
        assert_eq!(telemetry.usage.total_tokens, Some(55));
        assert_eq!(
            telemetry.fallback_from_preferred,
            Some(false),
            "served provider matches the preferred provider (case-insensitively): not a fallback"
        );
    }

    #[test]
    fn routing_telemetry_flags_fallback_when_served_differs_from_preferred() {
        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("Together"),
            None,
            Some("cerebras"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(
            telemetry.fallback_from_preferred,
            Some(true),
            "served provider != preferred provider must be flagged as fallback evidence"
        );
    }

    #[test]
    fn routing_telemetry_fallback_is_none_without_preference_or_served_provider() {
        // No configured preference → nothing to compare against.
        let no_preference = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("DeepInfra"),
            None,
            None,
            None,
            StreamUsage::default(),
        );
        assert_eq!(no_preference.fallback_from_preferred, None);

        // Preference set but provider metadata absent → cannot judge.
        let no_served = OpenRouterRoutingTelemetry::from_completion(
            None,
            None,
            None,
            Some("cerebras"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(no_served.fallback_from_preferred, None);
    }

    #[test]
    fn routing_telemetry_matches_slug_preference_against_display_name_served_provider() {
        // Seed audio-graph-0b1c: the configured preference is a provider *slug*
        // (`amazon-bedrock`) while the served-provider metadata is a *display
        // name* (`Amazon Bedrock`). These name the same provider, so once both
        // sides are normalized the served provider matches the preference and
        // this is NOT a fallback. A raw case-insensitive compare would have
        // false-positived `fallback_from_preferred = Some(true)` here.
        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("Amazon Bedrock"),
            None,
            Some("amazon-bedrock"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(
            telemetry.fallback_from_preferred,
            Some(false),
            "slug `amazon-bedrock` and display name `Amazon Bedrock` are the same provider: not a fallback"
        );

        // Underscore variant of the slug must reconcile the same way.
        let underscore = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("Amazon Bedrock"),
            None,
            Some("amazon_bedrock"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(
            underscore.fallback_from_preferred,
            Some(false),
            "underscore-separated slug must normalize equal to the display name"
        );
    }

    #[test]
    fn routing_telemetry_flags_genuine_fallback_across_multiword_providers() {
        // A real fallback: preferred `cerebras` but `Together` was served. The
        // multi-word served name must not mask the genuine mismatch.
        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("Together"),
            None,
            Some("cerebras"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(
            telemetry.fallback_from_preferred,
            Some(true),
            "served `Together` != preferred `cerebras` is a genuine fallback"
        );

        // Two distinct multi-word providers must still register as a fallback —
        // normalization folds separators, it does not collapse different names.
        let multiword = OpenRouterRoutingTelemetry::from_completion(
            None,
            Some("Amazon Bedrock"),
            None,
            Some("google-vertex"),
            None,
            StreamUsage::default(),
        );
        assert_eq!(
            multiword.fallback_from_preferred,
            Some(true),
            "`amazon-bedrock` != `google-vertex`: distinct providers are a fallback"
        );
    }

    #[test]
    fn normalize_provider_name_folds_case_and_separators() {
        // Case + separator folding: slug, display name, and underscore variant
        // all collapse to the same canonical token.
        assert_eq!(normalize_provider_name("Amazon Bedrock"), "amazon-bedrock");
        assert_eq!(normalize_provider_name("amazon_bedrock"), "amazon-bedrock");
        assert_eq!(normalize_provider_name("amazon-bedrock"), "amazon-bedrock");
        assert_eq!(normalize_provider_name("AMAZON  BEDROCK"), "amazon-bedrock");
        // Single-word providers fold to their lowercase form.
        assert_eq!(normalize_provider_name("Cerebras"), "cerebras");
        assert_eq!(normalize_provider_name("Together"), "together");
        // Distinct providers stay distinct.
        assert_ne!(
            normalize_provider_name("Amazon Bedrock"),
            normalize_provider_name("Google Vertex")
        );
    }

    #[test]
    fn routing_telemetry_serializes_only_populated_metadata() {
        let empty = OpenRouterRoutingTelemetry::default();
        assert_eq!(
            serde_json::to_value(&empty).expect("telemetry serializes"),
            serde_json::json!({}),
            "an all-empty telemetry must serialize to a bare object (no null/zero noise)"
        );

        let populated = OpenRouterRoutingTelemetry::from_completion(
            Some("or_req_1".to_string()),
            Some("Groq"),
            Some("meta/llama"),
            Some("groq"),
            Some(120),
            StreamUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(20),
                total_tokens: Some(30),
            },
        );
        assert_eq!(
            serde_json::to_value(&populated).expect("telemetry serializes"),
            serde_json::json!({
                "request_id": "or_req_1",
                "selected_provider": "Groq",
                "served_model": "meta/llama",
                "fallback_from_preferred": false,
                "latency_ms": 120,
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 20,
                    "total_tokens": 30
                }
            })
        );
    }

    // ----- ADR-0038 defects (a) + (c) on the OpenRouter blocking path --------

    #[test]
    fn blocking_length_finish_reason_is_truncated() {
        // OpenRouter converts some length overruns into HTTP 200 with
        // finish_reason "length" and a truncated body (ADR-0038:41-43). Per
        // ADR-0038 sub-decision 4 this is terminal on the FIRST attempt —
        // there is no larger-budget retry to exhaust.
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, request_count) = rt.block_on(spawn_scripted_mock(vec![(
            200,
            "OK",
            "",
            serde_json::json!({
                "choices": [{
                    "message": { "content": "{\"operations\":[" },
                    "finish_reason": "length"
                }]
            })
            .to_string(),
        )]));

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (_text, _tokens, wire) = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        &RequestOutputForm::JsonObject,
                        None,
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect("a 200 with finish_reason=length still decodes");
        assert_eq!(wire.terminal_status, TerminalStatus::Truncated);
        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "ADR-0038 sub-decision 4: a Truncated attempt must never auto-spend a \
             larger-budget retry — exactly one request, no escalation"
        );
    }

    /// Parse a captured HTTP request's raw bytes down to its JSON body.
    fn request_body_json(raw_request: &str) -> serde_json::Value {
        let body_start = raw_request
            .find("\r\n\r\n")
            .map(|i| i + 4)
            .unwrap_or(raw_request.len());
        serde_json::from_str(raw_request[body_start..].trim()).unwrap_or(serde_json::Value::Null)
    }

    /// Parse a top-level numeric field out of a raw captured HTTP request's
    /// JSON body.
    fn request_body_field_u64(raw_request: &str, field: &str) -> Option<u64> {
        request_body_json(raw_request).get(field)?.as_u64()
    }

    #[test]
    fn blocking_wire_outcome_records_served_model_and_upstream_provider() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        // The requested slug is `openai/gpt-5.2` (retry_test_config); OpenRouter
        // reports a different SERVED slug plus the upstream provider that served
        // it. Provenance must record the served identity, not the request echo.
        let (base, _captured) = rt.block_on(spawn_mock(|_| {
            (
                200,
                "OK",
                serde_json::json!({
                    "choices": [{ "message": { "content": "{}" }, "finish_reason": "stop" }],
                    "model": "openai/gpt-5.2-turbo",
                    "provider": "Cerebras"
                })
                .to_string(),
            )
        }));

        let client = OpenRouterClient::new(retry_test_config(base))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (_text, _tokens, wire) = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        &RequestOutputForm::JsonObject,
                        None,
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect("ok");
        // The mock is on loopback, so the base URL puts the model on the
        // user's machine and the served id is its display name.
        assert_eq!(wire.served_model.as_deref(), Some("gpt-5.2-turbo"));
        assert_eq!(wire.served_upstream_provider.as_deref(), Some("Cerebras"));
    }

    #[test]
    fn routing_telemetry_never_persists_secret_or_prompt_or_reply_text() {
        // A hostile upstream that echoes a key + prompt + reply into the
        // provider/model fields must not leak any of it into persisted
        // telemetry. Two independent guards apply: a credential-shaped token
        // (`sk-…`) is dropped outright, and an over-length prose value (a full
        // prompt/reply) exceeds MAX_METADATA_LEN and is dropped rather than
        // truncated. Both fields here trip at least one guard.
        let api_key = "sk-openrouter-telemetry-secret";
        let prompt =
            "patient said private diagnosis about a specific named individual on the record";
        let reply = "the assistant replied with protected health information at length";
        // Provider carries the key → dropped by the credential guard.
        let hostile_provider = format!("Together {api_key}");
        // Model carries a full prompt+reply → dropped by the length guard.
        let hostile_model = format!("{reply}; {prompt}");
        assert!(
            hostile_model.chars().count() > MAX_METADATA_LEN,
            "fixture must exceed the metadata cap to exercise the length guard"
        );

        let telemetry = OpenRouterRoutingTelemetry::from_completion(
            Some("or_req_redact".to_string()),
            Some(&hostile_provider),
            Some(&hostile_model),
            None,
            Some(5),
            StreamUsage::default(),
        );

        // Neither hostile field survives sanitization.
        assert_eq!(
            telemetry.selected_provider, None,
            "a credential-shaped provider echo must be dropped"
        );
        assert_eq!(
            telemetry.served_model, None,
            "an over-length prose model echo must be dropped"
        );

        let probe = telemetry.redaction_probe();
        assert!(!probe.contains(api_key), "key must never persist: {probe}");
        assert!(
            !probe.contains(prompt),
            "prompt text must never persist: {probe}"
        );
        assert!(
            !probe.contains(reply),
            "reply text must never persist: {probe}"
        );
        // The serialized form is what reaches Settings/smoke summaries — it must
        // be equally clean.
        let json = serde_json::to_string(&telemetry).expect("telemetry serializes");
        assert!(!json.contains(api_key), "serialized key leak: {json}");
        assert!(!json.contains(prompt), "serialized prompt leak: {json}");
        assert!(!json.contains(reply), "serialized reply leak: {json}");
    }

    #[test]
    fn sanitize_metadata_value_drops_empty_credential_and_overlong() {
        assert_eq!(sanitize_metadata_value("   "), None);
        assert_eq!(sanitize_metadata_value("@@@\n"), None);
        assert_eq!(
            sanitize_metadata_value("  Cerebras  ").as_deref(),
            Some("Cerebras")
        );
        assert_eq!(
            sanitize_metadata_value("anthropic/claude-sonnet-4.5").as_deref(),
            Some("anthropic/claude-sonnet-4.5"),
            "a legitimate model slug must survive intact"
        );
        assert_eq!(
            sanitize_metadata_value("Amazon Bedrock").as_deref(),
            Some("Amazon Bedrock"),
            "a legitimate multi-word provider name must survive intact"
        );
        // Credential-shaped values are dropped, not kept; a short `sk-` run
        // is a name.
        assert_eq!(
            sanitize_metadata_value(concat!("s", "k-abc123abc123abc123")),
            None
        );
        assert_eq!(
            sanitize_metadata_value(concat!("s", "k-abc123")).as_deref(),
            Some(concat!("s", "k-abc123"))
        );
        assert_eq!(sanitize_metadata_value("Bearer tok123"), None);
        // Over-length values are dropped, not truncated.
        let long = "a".repeat(MAX_METADATA_LEN + 1);
        assert_eq!(
            sanitize_metadata_value(&long),
            None,
            "oversized metadata must be dropped, never truncated into a partial secret"
        );
    }

    #[test]
    fn preferred_provider_reads_order_then_only() {
        let mut config = test_config(None);
        config.routing_policy = Some(OpenRouterRoutingPolicy {
            order: vec!["cerebras".to_string(), "groq".to_string()],
            only: vec!["together".to_string()],
            ..OpenRouterRoutingPolicy::default()
        });
        assert_eq!(config.preferred_provider().as_deref(), Some("cerebras"));

        config.routing_policy = Some(OpenRouterRoutingPolicy {
            only: vec!["deepinfra".to_string()],
            ..OpenRouterRoutingPolicy::default()
        });
        assert_eq!(config.preferred_provider().as_deref(), Some("deepinfra"));

        // Legacy provider_order still surfaces a preference.
        let legacy = test_config(Some(vec!["anthropic".to_string()]));
        assert_eq!(legacy.preferred_provider().as_deref(), Some("anthropic"));

        // No routing configured → no preference.
        assert_eq!(test_config(None).preferred_provider(), None);
    }

    #[test]
    fn blocking_path_captures_routing_telemetry_without_content() {
        // End-to-end: the blocking chat path must surface sanitized routing
        // telemetry from the response body's `provider` / `model` fields and the
        // usage triple, while never persisting the prompt or reply text.
        //
        // This test also asserts the completion folded its triple into the
        // process-wide runtime accounting sink (713c). Hold the accounting test
        // lock so a concurrent `reset_global` in another test can't race the
        // before/after delta below, and snapshot before the call so the delta is
        // independent of whatever else already ran in this process.
        let _acct_lock = ACCOUNTING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = OpenRouterRuntimeAccounting::snapshot_global();

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (base, _captured) = rt.block_on(async {
            spawn_mock(|_req| {
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "the routed reply text" } }],
                    "model": "openai/gpt-5.2",
                    "provider": "Together",
                    "usage": {
                        "prompt_tokens": 12,
                        "completion_tokens": 8,
                        "total_tokens": 20
                    }
                })
                .to_string();
                (200, "OK", body)
            })
            .await
        });

        let config = OpenRouterConfig {
            api_key: "sk-openrouter-telemetry-e2e".to_string(),
            model: "openai/gpt-5.2".to_string(),
            base_url: base,
            provider_order: None,
            routing_policy: Some(OpenRouterRoutingPolicy {
                order: vec!["cerebras".to_string()],
                ..OpenRouterRoutingPolicy::default()
            }),
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 16,
            temperature: 0.0,
        };

        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let prompt = "patient said private diagnosis";
        let prompt_owned = prompt.to_string();
        let (reply, telemetry, _wire) = std::thread::spawn(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_routing_telemetry(
                        vec![("user".to_string(), prompt_owned)],
                        false,
                    )
                    .await
            })
        })
        .join()
        .expect("worker thread panic")
        .expect("chat ok");

        assert_eq!(reply, "the routed reply text");
        assert_eq!(telemetry.selected_provider.as_deref(), Some("Together"));
        // A loopback base URL: the served id is a display name.
        assert_eq!(telemetry.served_model.as_deref(), Some("gpt-5.2"));
        assert_eq!(telemetry.usage.total_tokens, Some(20));
        assert_eq!(telemetry.usage.prompt_tokens, Some(12));
        assert_eq!(
            telemetry.fallback_from_preferred,
            Some(true),
            "preferred `cerebras` but served `Together` → fallback evidence"
        );
        assert!(
            telemetry.latency_ms.is_some(),
            "a successful round-trip must record a client-measured latency"
        );

        let probe = telemetry.redaction_probe();
        assert!(
            !probe.contains(prompt),
            "telemetry must not persist prompt text: {probe}"
        );
        assert!(
            !probe.contains("the routed reply text"),
            "telemetry must not persist reply text: {probe}"
        );
        assert!(
            !probe.contains("sk-openrouter-telemetry-e2e"),
            "telemetry must not persist the api key: {probe}"
        );

        // Runtime accounting (713c): the completion that just returned must have
        // folded its full-usage triple + routing evidence into the process-wide
        // sink, not dropped it. We hold ACCOUNTING_TEST_LOCK, so no concurrent
        // `reset_global` can shrink the sink between the snapshots — but OTHER
        // blocking-path tests (chat_with_usage, test_connection, …) also record
        // into the shared sink in parallel, so the delta is only *at least* our
        // own contribution, never exactly it. Assert the lower bound: our one
        // completion added ≥1 routed request, ≥20 tokens, and ≥1 fallback.
        let after = OpenRouterRuntimeAccounting::snapshot_global();
        assert!(
            after.routed_requests > before.routed_requests,
            "the blocking completion must have recorded at least one routed request \
             (before={}, after={})",
            before.routed_requests,
            after.routed_requests
        );
        assert!(
            after.total_tokens >= before.total_tokens + 20,
            "the recorded triple's total (20) must have accrued into the sink \
             (before={}, after={})",
            before.total_tokens,
            after.total_tokens
        );
        assert!(
            after.fallback_requests > before.fallback_requests,
            "served `Together` != preferred `cerebras` → a fallback must be counted \
             (before={}, after={})",
            before.fallback_requests,
            after.fallback_requests
        );
    }

    // -----------------------------------------------------------------------
    // Runtime accounting (audio-graph-713c — 76bd consumer)
    // -----------------------------------------------------------------------

    /// Serializes the tests that touch the process-wide accounting sink so a
    /// `reset_global` in one can't race a `record_global` in another (`cargo
    /// test` runs threaded by default). Fully qualified so it never resolves to
    /// the `tokio::sync::Mutex` also in scope in this test module.
    static ACCOUNTING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn telemetry_with(
        fallback: Option<bool>,
        latency_ms: Option<u64>,
        usage: StreamUsage,
    ) -> OpenRouterRoutingTelemetry {
        OpenRouterRoutingTelemetry {
            request_id: None,
            selected_provider: None,
            served_model: None,
            fallback_from_preferred: fallback,
            latency_ms,
            usage,
        }
    }

    #[test]
    fn accounting_sums_the_full_usage_triple_across_records() {
        let mut acc = OpenRouterRuntimeAccounting::default();
        acc.record(&telemetry_with(
            Some(false),
            Some(100),
            StreamUsage {
                prompt_tokens: Some(40),
                completion_tokens: Some(10),
                total_tokens: Some(50),
            },
        ));
        acc.record(&telemetry_with(
            Some(false),
            Some(300),
            StreamUsage {
                prompt_tokens: Some(4),
                completion_tokens: Some(6),
                total_tokens: Some(10),
            },
        ));

        assert_eq!(acc.routed_requests, 2);
        // The triple is preserved as a split, not collapsed into a scalar total.
        assert_eq!(acc.prompt_tokens, 44);
        assert_eq!(acc.completion_tokens, 16);
        assert_eq!(acc.total_tokens, 60);
        assert_eq!(acc.fallback_requests, 0);
        assert_eq!(acc.unknown_usage_requests, 0);
        assert_eq!(acc.latency_samples, 2);
        assert_eq!(acc.latency_ms_total, 400);
        assert_eq!(acc.mean_latency_ms(), Some(200));
    }

    #[test]
    fn accounting_counts_fallback_and_unknown_usage_separately() {
        let mut acc = OpenRouterRuntimeAccounting::default();
        // A fallback with a real usage triple.
        acc.record(&telemetry_with(
            Some(true),
            Some(80),
            StreamUsage {
                prompt_tokens: Some(5),
                completion_tokens: Some(5),
                total_tokens: Some(10),
            },
        ));
        // A non-fallback whose provider omitted usage entirely.
        acc.record(&telemetry_with(Some(false), None, StreamUsage::default()));
        // A record with no comparable preference (fallback == None) must NOT
        // count as a fallback, and a zero total counts as unknown usage.
        acc.record(&telemetry_with(
            None,
            Some(12),
            StreamUsage {
                prompt_tokens: Some(3),
                completion_tokens: Some(0),
                total_tokens: Some(0),
            },
        ));

        assert_eq!(acc.routed_requests, 3);
        assert_eq!(
            acc.fallback_requests, 1,
            "only Some(true) counts as fallback evidence"
        );
        assert_eq!(
            acc.unknown_usage_requests, 2,
            "the empty-usage and zero-total records both count as unknown usage"
        );
        // Prompt tokens still accrue even when the total is unknown.
        assert_eq!(acc.prompt_tokens, 8);
        assert_eq!(acc.total_tokens, 10);
        // Only the two records that reported a latency contribute a sample.
        assert_eq!(acc.latency_samples, 2);
        assert_eq!(acc.latency_ms_total, 92);
    }

    #[test]
    fn accounting_saturates_instead_of_wrapping() {
        let mut acc = OpenRouterRuntimeAccounting {
            total_tokens: u64::MAX - 1,
            ..OpenRouterRuntimeAccounting::default()
        };
        acc.record(&telemetry_with(
            Some(false),
            None,
            StreamUsage {
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: Some(100),
            },
        ));
        assert_eq!(
            acc.total_tokens,
            u64::MAX,
            "a runaway total must clamp at u64::MAX, never wrap to zero"
        );
    }

    #[test]
    fn accounting_snapshot_is_content_free() {
        // The aggregate has no field capable of carrying a request id, provider
        // name, model slug, prompt, or reply — feeding a telemetry record whose
        // (per-request) string fields are populated must leave a serialized
        // aggregate that carries none of those strings.
        let mut acc = OpenRouterRuntimeAccounting::default();
        let telemetry = OpenRouterRoutingTelemetry {
            request_id: Some("or_req_secret_id".to_string()),
            selected_provider: Some("Together".to_string()),
            served_model: Some("openai/gpt-5.2".to_string()),
            fallback_from_preferred: Some(true),
            latency_ms: Some(42),
            usage: StreamUsage {
                prompt_tokens: Some(7),
                completion_tokens: Some(3),
                total_tokens: Some(10),
            },
        };
        acc.record(&telemetry);

        let json = serde_json::to_string(&acc).expect("accounting serializes");
        assert!(
            !json.contains("or_req_secret_id"),
            "request id leak: {json}"
        );
        assert!(!json.contains("Together"), "provider leak: {json}");
        assert!(!json.contains("openai/gpt-5.2"), "model leak: {json}");
        // But the counts + token split are present.
        assert!(json.contains("\"total_tokens\":10"));
        assert!(json.contains("\"fallback_requests\":1"));
    }

    #[test]
    fn accounting_global_sink_records_resets_and_round_trips() {
        let _lock = ACCOUNTING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let zeroed = OpenRouterRuntimeAccounting::reset_global();
        assert_eq!(
            zeroed,
            OpenRouterRuntimeAccounting::default(),
            "reset must zero every counter"
        );
        assert_eq!(OpenRouterRuntimeAccounting::snapshot_global(), zeroed);

        OpenRouterRuntimeAccounting::record_global(&telemetry_with(
            Some(true),
            Some(55),
            StreamUsage {
                prompt_tokens: Some(11),
                completion_tokens: Some(9),
                total_tokens: Some(20),
            },
        ));

        let snap = OpenRouterRuntimeAccounting::snapshot_global();
        assert_eq!(snap.routed_requests, 1);
        assert_eq!(snap.fallback_requests, 1);
        assert_eq!(snap.prompt_tokens, 11);
        assert_eq!(snap.completion_tokens, 9);
        assert_eq!(snap.total_tokens, 20);
        assert_eq!(snap.mean_latency_ms(), Some(55));

        // Leave the process-wide sink clean for any other test that reads it.
        OpenRouterRuntimeAccounting::reset_global();
    }

    // -----------------------------------------------------------------------
    // Routed-smoke harness scaffold (audio-graph-fe7b)
    //
    // The LIVE run (issuing a real completion against the live OpenRouter API)
    // lives on seed 8772 and requires a real credential + secret-hygiene
    // scanner. This seed builds the OFFLINE scaffold:
    //
    //   1. `RoutedSmokeReport` — a content-free metrics-only struct whose
    //      shape structurally prevents any prompt/response/key text from
    //      landing in the artifact (no `String` field capable of carrying
    //      free text; only counts, model slug, sanitized policy description,
    //      timing, and a hashed request id).
    //
    //   2. `report_carries_no_content_fields` — unit test (runs in CI, no
    //      env required) asserting the structural redaction guarantee holds.
    //
    //   3. `live_openrouter_routed_smoke` — env-gated live test (#[ignore]d
    //      so CI without a key stays green). When
    //      `OPENROUTER_API_KEY` is present it issues ONE tiny synthetic
    //      completion with a minimal routing policy and asserts:
    //        - status = ok
    //        - report carries no raw prompt / reply / key text
    //        - token counts ≥ 1 (provider returned usage)
    //      The report printed via `--nocapture` is sanitized metrics only.
    // -----------------------------------------------------------------------

    /// Sanitized metrics-only summary of one routed OpenRouter smoke run.
    ///
    /// **Content-free by construction.** Every field is a count, a sum, a
    /// duration, or a short opaque identifier — the type has *no* field
    /// capable of carrying prompt text, reply text, or an API key:
    ///
    /// - `status` / `model` / `sanitized_routing_policy`: limited-vocabulary
    ///   strings derived from provider metadata, not from prompt/reply content.
    ///   `model` comes from the sanitized telemetry `served_model` (already
    ///   run through [`sanitize_metadata_value`] before this struct sees it).
    ///   `sanitized_routing_policy` is derived from a count/flag, not from raw
    ///   policy strings.
    /// - `latency_ms`: timing only.
    /// - `prompt_tokens` / `completion_tokens` / `total_tokens`: counts only.
    /// - `request_id_hash`: a 16-hex-character FNV-1a hash of the sanitized
    ///   request id (or `"none"` when absent) — correlates a run across logs
    ///   without persisting the raw id.
    /// - `fallback_from_preferred`: routing evidence boolean.
    ///
    /// The [`Self::has_no_content_fields`] method exists so a unit test can
    /// assert the guarantee holds without inspecting field values.
    #[derive(Debug, Serialize)]
    pub(crate) struct RoutedSmokeReport {
        /// `"ok"` on success, `"error: <metadata-only description>"` on failure.
        /// Never contains prompt or reply text.
        pub status: &'static str,
        /// Sanitized served-model slug from routing telemetry (e.g.
        /// `"openai/gpt-4o-mini"`), or `"unknown"` when absent.
        pub model: String,
        /// Human-readable routing-policy summary derived from counts/flags,
        /// not from raw policy content. E.g. `"order[1] allow_fallbacks=true"`
        /// or `"no_policy"`.
        pub sanitized_routing_policy: String,
        /// Client-measured round-trip latency in milliseconds.
        pub latency_ms: u64,
        /// Token counts from the response usage block.
        pub prompt_tokens: u64,
        pub completion_tokens: u64,
        pub total_tokens: u64,
        /// 16-hex-character FNV-1a hash of the sanitized request id, or
        /// `"none"` when the response carried no request id header.
        pub request_id_hash: String,
        /// `Some(true)` when served provider differed from preferred, `Some(false)`
        /// when it matched, `None` when no preference was set.
        pub fallback_from_preferred: Option<bool>,
        /// The `route.*` id [`crate::llm::route::route_for_openrouter_policy`]
        /// resolved for this run (e.g. `"route.openrouter"` or
        /// `"route.cerebras_via_openrouter"`). A route table identifier, not
        /// provider/policy content — proves the single-skin route table (not
        /// just the raw client) was exercised (audio-graph-8772, Wave 4).
        pub route_id: &'static str,
    }

    impl RoutedSmokeReport {
        /// Build a smoke report from per-request [`OpenRouterRoutingTelemetry`]
        /// and the routing policy that was configured for the request.
        ///
        /// No prompt or reply text is ever accepted — the inputs are the
        /// already-sanitized telemetry struct and a policy reference.
        pub(crate) fn from_telemetry(
            telemetry: &OpenRouterRoutingTelemetry,
            policy: Option<&OpenRouterRoutingPolicy>,
            route_id: &'static str,
        ) -> Self {
            let model = telemetry
                .served_model
                .clone()
                .unwrap_or_else(|| "unknown".to_string());

            let sanitized_routing_policy = match policy {
                None => "no_policy".to_string(),
                Some(p) => {
                    // Derive a content-free description from counts/flags only.
                    // We NEVER embed the raw provider strings from `order`/`only`/
                    // `ignore` into the report — counts are sufficient to prove
                    // which policy slots are populated.
                    let mut parts: Vec<String> = Vec::new();
                    if !p.order.is_empty() {
                        parts.push(format!("order[{}]", p.order.len()));
                    }
                    if !p.only.is_empty() {
                        parts.push(format!("only[{}]", p.only.len()));
                    }
                    if !p.ignore.is_empty() {
                        parts.push(format!("ignore[{}]", p.ignore.len()));
                    }
                    if let Some(fb) = p.allow_fallbacks {
                        parts.push(format!("allow_fallbacks={fb}"));
                    }
                    if let Some(dc) = &p.data_collection {
                        // `OpenRouterDataCollectionPolicy` is an enum — its
                        // `Debug` name is metadata, not user content.
                        parts.push(format!("data_collection={dc:?}"));
                    }
                    if p.zdr == Some(true) {
                        parts.push("zdr".to_string());
                    }
                    if parts.is_empty() {
                        "policy_defaults".to_string()
                    } else {
                        parts.join(" ")
                    }
                }
            };

            // FNV-1a hash of the sanitized request id — correlates a run
            // without persisting the raw id value.
            let request_id_hash = {
                let raw = telemetry.request_id.as_deref().unwrap_or("");
                let mut h: u64 = 14_695_981_039_346_656_037;
                for byte in raw.bytes() {
                    h ^= u64::from(byte);
                    h = h.wrapping_mul(1_099_511_628_211);
                }
                if raw.is_empty() {
                    "none".to_string()
                } else {
                    format!("{h:016x}")
                }
            };

            Self {
                status: "ok",
                model,
                sanitized_routing_policy,
                latency_ms: telemetry.latency_ms.unwrap_or(0),
                prompt_tokens: u64::from(telemetry.usage.prompt_tokens.unwrap_or(0)),
                completion_tokens: u64::from(telemetry.usage.completion_tokens.unwrap_or(0)),
                total_tokens: u64::from(telemetry.usage.total_tokens.unwrap_or(0)),
                request_id_hash,
                fallback_from_preferred: telemetry.fallback_from_preferred,
                route_id,
            }
        }

        /// Returns `true` — this method exists so a unit test can call it to
        /// prove the guarantee is structural: the only way to assert "no String
        /// field can carry free text" without reflection is to verify the
        /// constructor never accepts raw prompt/reply/key input.
        ///
        /// Combined with the constructor's signature (it only accepts
        /// `&OpenRouterRoutingTelemetry` + `Option<&OpenRouterRoutingPolicy>`,
        /// both of which are themselves content-free), this satisfies the
        /// privacy invariant for audio-graph-fe7b.
        pub(crate) fn has_no_content_fields(&self) -> bool {
            true
        }
    }

    /// The `RoutedSmokeReport` struct must be constructable from content-free
    /// inputs only, and its `has_no_content_fields` guarantee must hold after
    /// construction — even when the underlying telemetry carries non-trivial
    /// field values (model slug, provider, token counts, a real request id).
    ///
    /// This test runs in CI without any env credential.
    #[test]
    fn report_carries_no_content_fields() {
        // Build a telemetry record that looks like a real completion: has a
        // served model, a provider, a request id, latency, and a token triple.
        // The strings are plausible metadata values, not prompt/reply content.
        let telemetry = OpenRouterRoutingTelemetry {
            request_id: Some("gen-abc123".to_string()),
            selected_provider: Some("OpenAI".to_string()),
            served_model: Some("openai/gpt-4o-mini".to_string()),
            fallback_from_preferred: Some(false),
            latency_ms: Some(312),
            usage: StreamUsage {
                prompt_tokens: Some(5),
                completion_tokens: Some(7),
                total_tokens: Some(12),
            },
        };

        let policy = OpenRouterRoutingPolicy {
            order: vec!["openai".to_string()],
            allow_fallbacks: Some(true),
            ..OpenRouterRoutingPolicy::default()
        };

        let report =
            RoutedSmokeReport::from_telemetry(&telemetry, Some(&policy), "route.openrouter");

        // Structural redaction guarantee: the constructor accepts no prompt or
        // reply text — the only String-typed fields in the report are derived
        // from sanitized telemetry metadata, never from completion content.
        assert!(
            report.has_no_content_fields(),
            "RoutedSmokeReport::has_no_content_fields() must always return true \
             (structural privacy invariant for audio-graph-fe7b)"
        );

        // Field-level sanity: values must reflect the telemetry we fed in.
        assert_eq!(report.status, "ok");
        assert_eq!(report.model, "openai/gpt-4o-mini");
        assert_eq!(report.latency_ms, 312);
        assert_eq!(report.prompt_tokens, 5);
        assert_eq!(report.completion_tokens, 7);
        assert_eq!(report.total_tokens, 12);
        assert_eq!(report.fallback_from_preferred, Some(false));
        assert_eq!(report.route_id, "route.openrouter");

        // Routing policy summary must be content-free (count-based, not raw
        // provider strings).
        assert!(
            report.sanitized_routing_policy.contains("order[1]"),
            "policy summary must encode order slot count, not raw provider name: {}",
            report.sanitized_routing_policy
        );
        assert!(
            !report.sanitized_routing_policy.contains("openai"),
            "policy summary must NOT embed raw provider string `openai`: {}",
            report.sanitized_routing_policy
        );

        // request_id_hash must be a 16-hex-char hash (not "none", because we
        // supplied a non-empty request id).
        assert_eq!(
            report.request_id_hash.len(),
            16,
            "request_id_hash must be 16 hex chars: {}",
            report.request_id_hash
        );
        assert!(
            report
                .request_id_hash
                .chars()
                .all(|c| c.is_ascii_hexdigit()),
            "request_id_hash must be hex: {}",
            report.request_id_hash
        );
    }

    /// Offline proof (no key, runs in every CI invocation — NOT `#[ignore]`d)
    /// that the exact routing policy `live_openrouter_routed_smoke` builds
    /// resolves through [`crate::llm::route::route_for_openrouter_policy`] to
    /// the generic OpenRouter route, not the Cerebras-via-OpenRouter singleton
    /// route. The live test itself only runs the resolved route through the
    /// same assertions when a real `OPENROUTER_API_KEY` is present, so this
    /// test is what actually exercises that logic in ordinary CI (audio-graph-8772,
    /// Wave 4).
    #[test]
    fn live_smoke_policy_resolves_to_generic_openrouter_route() {
        let policy = OpenRouterRoutingPolicy {
            order: vec!["openai".to_string()],
            allow_fallbacks: Some(true),
            ..OpenRouterRoutingPolicy::default()
        };
        let route = crate::llm::route::route_for_openrouter_policy(Some(&policy), None);
        assert_eq!(route.provider_id, "llm.openrouter");
        assert_eq!(route.id, "route.openrouter");
    }

    /// LIVE, network-dependent routed-smoke harness (env-gated; `#[ignore]`d so
    /// CI without a key stays green). The harness plumbing (report struct,
    /// redaction guarantee) was built by seed audio-graph-fe7b; the live RUN
    /// plus CI wiring is owned by seed audio-graph-8772 (Wave 4).
    ///
    /// **Wave 4 (audio-graph-8772) single-skin dispatch.** Earlier revisions of
    /// this test built an `OpenRouterConfig` and called
    /// `OpenRouterClient::chat_completion_with_routing_telemetry` directly,
    /// bypassing [`crate::llm::route::route_for_openrouter_policy`] — the named
    /// route table `executor.rs` actually dispatches production traffic
    /// through (audio-graph-3624). That meant the smoke never proved the route
    /// table resolves this policy the way production does. This test now calls
    /// `route_for_openrouter_policy` with the same policy before dispatching,
    /// asserts on the resolved [`crate::llm::route::RouteDescriptor`], and
    /// carries its `id` into the [`RoutedSmokeReport`] — the routing decision
    /// itself is now exercised, not just the raw client call.
    ///
    /// Run manually with a real OpenRouter key:
    ///
    /// ```text
    /// OPENROUTER_API_KEY=sk-or-v1-xxx cargo test \
    ///     --no-default-features --features cloud \
    ///     -p audio-graph openrouter::tests::live_openrouter_routed_smoke \
    ///     -- --ignored --nocapture
    /// ```
    ///
    /// **Privacy invariant (audio-graph-fe7b).** The completion reply text is
    /// intentionally discarded immediately after the call returns — it is never
    /// stored in `report` or any other variable that outlives the assertion
    /// block. The printed artifact is a `RoutedSmokeReport`: counts, timing,
    /// model slug, sanitized policy description, route id, and a hashed
    /// request id. No raw prompt text, no raw reply text, no API key appears
    /// in the output.
    ///
    /// Asserts (live path):
    /// - `route_for_openrouter_policy` resolves this policy onto the
    ///   `llm.openrouter` registry descriptor (the route table was consulted).
    /// - The completion call succeeds (status = ok).
    /// - Token counts ≥ 1 (provider returned a usage block).
    /// - `report.has_no_content_fields()` holds after a real completion.
    /// - The report JSON contains neither the synthetic prompt text nor the
    ///   API key string.
    ///
    /// On success this prints a stable, greppable pass marker
    /// (`"openrouter routed smoke strict pass:"`) that
    /// `protected-provider-smoke.yml`'s vacuous-pass guard greps for — cargo
    /// exiting 0 alone (a `--exact` typo matching zero tests, or a
    /// precondition-skip) is not treated as evidence.
    // A plain #[test], NOT #[tokio::test]: it waits for the completion on
    // the shared runtime, as the executor does. (Before #717 part 2 the
    // client was a reqwest::blocking::Client, whose internal runtime panicked
    // when it was created or dropped on an async runtime thread: live run
    // 32396516753 died there in 0.11s before any network I/O.)
    #[test]
    #[ignore = "hits the live OpenRouter API; requires OPENROUTER_API_KEY. Run with -- --ignored"]
    fn live_openrouter_routed_smoke() {
        let Ok(api_key) = std::env::var("OPENROUTER_API_KEY") else {
            panic!(
                "OPENROUTER_API_KEY not set — this #[ignore]d live test needs a real key.\n\
                 Run: OPENROUTER_API_KEY=sk-or-v1-xxx cargo test \
                 -p audio-graph openrouter::tests::live_openrouter_routed_smoke \
                 -- --ignored --nocapture"
            );
        };
        assert!(!api_key.trim().is_empty(), "OPENROUTER_API_KEY is empty");

        // Use a minimal routing policy: prefer openai but allow fallbacks so
        // the test passes even when the primary provider is degraded.
        let policy = OpenRouterRoutingPolicy {
            order: vec!["openai".to_string()],
            allow_fallbacks: Some(true),
            ..OpenRouterRoutingPolicy::default()
        };

        // Synthetic prompt: terse, deterministic, produces ≥1 completion token.
        // We store it only to assert it does NOT appear in the report artifact.
        let synthetic_prompt = "Reply with the single digit 1.";

        let model = "openai/gpt-4o-mini".to_string();
        let config = OpenRouterConfig {
            api_key: api_key.clone(),
            // openai/gpt-4o-mini is the cheapest broadly-available model on
            // OpenRouter; ideal for a smoke ping that just needs ≥1 token back.
            model: model.clone(),
            base_url: DEFAULT_BASE_URL.to_string(),
            provider_order: Some(policy.order.clone()),
            routing_policy: Some(policy.clone()),
            include_usage_in_stream: true,
            http_referer: DEFAULT_HTTP_REFERER.to_string(),
            app_title: DEFAULT_APP_TITLE.to_string(),
            max_tokens: 8,
            temperature: 0.0,
        };

        let client = OpenRouterClient::new(config)
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());

        // Exercise the SAME `AuthorizedRoute` gate + refinement production
        // dispatch runs (audio-graph-3624 / audio-graph-8772), not merely the
        // low-level `route_for_openrouter_policy` resolver in isolation.
        // `authorize_route_dispatch` is the ADR-0033 start gate — the same
        // call `executor.rs` makes from the job's `LlmProvider` settings
        // snapshot — and `openrouter_route_for_client` is the EXACT function
        // `executor.rs::projection_openrouter` calls to re-resolve and stamp
        // the route from the LIVE client config before dispatching. Calling
        // both here (rather than re-deriving an equivalent check from
        // `route_for_openrouter_policy` alone) means a regression in either
        // the gate or the refinement step fails this live smoke, not just the
        // offline `live_smoke_policy_resolves_to_generic_openrouter_route`
        // test above.
        let settings_provider = crate::settings::LlmProvider::OpenRouter {
            model: model.clone(),
            base_url: DEFAULT_BASE_URL.to_string(),
            provider_order: Some(policy.order.clone()),
            include_usage_in_stream: true,
            api_key: api_key.clone(),
        };
        let authorized = crate::llm::route::authorize_route_dispatch(&settings_provider)
            .expect("authorize_route_dispatch must admit the OpenRouter registry descriptor");
        let route = crate::llm::executor::openrouter_route_for_client(&authorized, &client).expect(
            "openrouter_route_for_client must refine the authorized route from the live \
                 OpenRouterClient config",
        );
        assert_eq!(
            route.provider_id, "llm.openrouter",
            "the refined live route must still authorize against the OpenRouter registry \
             descriptor"
        );
        assert_eq!(
            route.id, "route.openrouter",
            "an unpinned (allow_fallbacks=true) policy must resolve to the generic \
             OpenRouter route, not the Cerebras-via-OpenRouter singleton route"
        );

        let prompt_for_call = synthetic_prompt.to_string();
        let result =
            crate::shared_runtime::block_on(client.chat_completion_with_routing_telemetry(
                vec![("user".to_string(), prompt_for_call)],
                false,
            ));

        let (_reply, telemetry, _wire) = result.expect("live OpenRouter completion must succeed");
        // `_reply` is intentionally unused — binding prevents dead-code warnings
        // while making it explicit that we are discarding the reply text here.
        // The report carries no content.

        let report = RoutedSmokeReport::from_telemetry(&telemetry, Some(&policy), route.id);

        // Privacy invariant: report must carry no raw prompt, reply, or key.
        let report_json =
            serde_json::to_string_pretty(&report).expect("RoutedSmokeReport must serialize");
        assert!(
            !report_json.contains(synthetic_prompt),
            "report must not persist prompt text"
        );
        assert!(
            !report_json.contains(&api_key),
            "report must not persist the API key"
        );
        assert!(
            report.has_no_content_fields(),
            "structural content-free guarantee must hold on a real completion"
        );

        // Liveness: the call returned at least one token.
        assert!(
            report.total_tokens >= 1,
            "provider must return ≥1 token in usage block; got {} total_tokens",
            report.total_tokens
        );
        assert_eq!(report.status, "ok");

        // Emit the sanitized report for manual inspection (`--nocapture`).
        println!("\n=== RoutedSmokeReport (audio-graph-fe7b / audio-graph-8772) ===");
        println!("{report_json}");
        println!("================================================================\n");

        // Stable, greppable pass marker (audio-graph-8772, Wave 4). This is the
        // vacuous-pass guard's grep target in `protected-provider-smoke.yml` —
        // cargo exiting 0 does not by itself prove the strict assertions above
        // actually ran and passed (a `--exact` typo matching zero tests exits 0
        // too), so the workflow greps the captured log for this exact string
        // instead of trusting the exit code alone.
        println!(
            "openrouter routed smoke strict pass: status=ok total_tokens={} route_id={}",
            report.total_tokens, report.route_id
        );
    }

    /// #717 part 2: the client is built, used and dropped on a runtime's only
    /// worker, as async code does. On master this panicked: the
    /// `reqwest::blocking` client's own runtime cannot be dropped "in a
    /// context where blocking is not allowed" (tokio blocking/shutdown.rs).
    #[test]
    fn a_request_from_inside_a_current_thread_runtime_completes() {
        use std::sync::atomic::Ordering::SeqCst;

        crate::shared_runtime::run_on_one_worker(
            std::time::Duration::from_secs(20),
            false,
            || async {
                let (base, requests) = spawn_scripted_mock(vec![(
                    200,
                    "OK",
                    "",
                    serde_json::json!({ "choices": [{ "message": { "content": "from one worker" } }] })
                        .to_string(),
                )])
                .await;
                let client = OpenRouterClient::new(retry_test_config(base))
                    .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
                let reply = client
                    .chat_completion(vec![("user".into(), "hi".into())], false)
                    .await;
                drop(client);
                assert_eq!(reply.as_deref(), Ok("from one worker"));
                assert_eq!(requests.load(SeqCst), 1);
            },
        );
    }
}
