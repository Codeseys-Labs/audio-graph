//! OpenAI-compatible API client for LLM inference.
//!
//! Calls any OpenAI-compatible chat completions endpoint (OpenAI, Ollama,
//! LM Studio, vLLM, OpenRouter, Anthropic via proxy, etc.).
//! Used as an alternative to the native llama-cpp-2 engine.

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::graph::entities::ExtractionResult;
use crate::llm::admission::{ClientSlot, SendRefused, leave_to_send};
use crate::llm::http_diag::{
    HttpFailure, INFERENCE, SchemaRejection, json_and_body, send_admitted_with,
};
use crate::llm::route::{
    RequestOutputForm, WireOutcome, route_for_api_endpoint, sanitize_model_id,
    terminal_status_from_finish_reason, usage_telemetry,
};

const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configuration for an OpenAI-compatible API endpoint.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiConfig {
    /// Base URL, e.g. `"https://api.openai.com/v1"` or `"http://localhost:11434/v1"`.
    pub endpoint: String,
    /// Bearer token.  `None` for local servers (Ollama, LM Studio).
    pub api_key: Option<String>,
    /// Model identifier, e.g. `"gpt-4o-mini"`, `"llama3.2"`, `"qwen2.5:3b"`.
    pub model: String,
    /// Maximum tokens to generate (default 512).
    pub max_tokens: u32,
    /// Sampling temperature (default 0.1 for extraction, 0.7 for chat).
    pub temperature: f32,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiConfig")
            // Presence only: an endpoint can embed a host, path, or credential.
            .field("has_endpoint", &!self.endpoint.is_empty())
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(self.api_key.as_deref()),
            )
            // A local server's model id can be a file path.
            .field("has_model", &!self.model.is_empty())
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Request / Response types (OpenAI Chat Completions)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ApiMessage>,
    /// Legacy token cap. Accepted by Ollama / vLLM / LM Studio / OpenRouter and
    /// classic OpenAI chat models (gpt-4o etc.), but **rejected** by OpenAI
    /// reasoning / o-series models. Sent only when `max_completion_tokens` is
    /// not. See `token_limit_field` + the provider-API audit
    /// (`/tmp/provider-audit/llm_openai_compat.md` §3b).
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    /// Current OpenAI token cap. **Required** by o-series / reasoning models,
    /// which hard-reject `max_tokens` with HTTP 400. Sent only for those model
    /// families so generic OpenAI-compatible servers keep receiving `max_tokens`.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_outputs: Option<StructuredOutputs>,
}

/// Which token-cap field a given model id expects in the chat/completions body.
///
/// Provider-API audit (`/tmp/provider-audit/llm_openai_compat.md` §3b): OpenAI
/// deprecated `max_tokens` in favor of `max_completion_tokens`, and its
/// **reasoning / o-series** models (`o1`, `o3`, `o4-mini`, GPT-5 reasoning
/// tiers) **hard-reject** `max_tokens` with HTTP 400. Every other documented
/// target — Ollama, vLLM, LM Studio, OpenRouter, and classic OpenAI chat models
/// (gpt-4o / gpt-4 / gpt-3.5) — accepts `max_tokens` and may not understand
/// `max_completion_tokens`. So the correct compatibility rule is a per-model
/// switch keyed off the model id, NOT a blanket swap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TokenLimitField {
    /// Legacy `max_tokens` — the default for all non-reasoning endpoints.
    MaxTokens,
    /// `max_completion_tokens` — OpenAI reasoning / o-series models only.
    MaxCompletionTokens,
}

/// Decide the token-cap field from the model id.
///
/// Matches OpenAI reasoning-family id shapes only (`o1`, `o3`, `o4…`, `gpt-5…`),
/// which are the ids that reject `max_tokens`. Any other id — `llama3.2`,
/// `qwen2.5:3b`, `zai-glm-4.7`, `gpt-4o`, … — keeps `max_tokens`, so
/// Ollama / vLLM / OpenRouter / classic OpenAI are unaffected. Case-insensitive.
fn token_limit_field(model: &str) -> TokenLimitField {
    let id = model.trim().to_ascii_lowercase();

    // OpenAI reasoning / o-series: `o1`, `o1-mini`, `o3`, `o3-mini`, `o4-mini`,
    // etc. Match a leading `o` followed by a single digit so we don't snag
    // unrelated ids that merely start with "o" (e.g. "openchat", "olmo").
    let is_o_series = {
        let mut chars = id.chars();
        matches!(chars.next(), Some('o')) && matches!(chars.next(), Some(d) if d.is_ascii_digit())
    };

    // GPT-5 family reasoning tiers also require `max_completion_tokens`.
    let is_gpt5 = id.starts_with("gpt-5");

    if is_o_series || is_gpt5 {
        TokenLimitField::MaxCompletionTokens
    } else {
        TokenLimitField::MaxTokens
    }
}

#[derive(Serialize)]
struct ApiMessage {
    role: String,
    content: String,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    /// Present only for `type: "json_schema"` structured outputs. Omitted for
    /// `json_object` mode so that request stays byte-identical to the legacy
    /// shape.
    ///
    /// Before ADR-0038 this struct carried only `format_type`, so direct Cerebras
    /// — the one endpoint in the table that DOCUMENTS schema-constrained
    /// generation — literally could not express its own guarantee (ADR-0038
    /// defect 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    json_schema: Option<JsonSchemaSpec>,
}

/// The `json_schema` payload of an OpenAI-shape structured-outputs request.
/// Mirrors `openrouter::JsonSchemaSpec` field for field so both wire layers send
/// one identical body shape.
#[derive(Serialize)]
struct JsonSchemaSpec {
    name: String,
    strict: bool,
    schema: serde_json::Value,
}

impl ResponseFormat {
    /// `{ "type": "json_object" }` — generic JSON mode, no schema constraint.
    fn json_object() -> Self {
        Self {
            format_type: "json_object".to_string(),
            json_schema: None,
        }
    }

    /// `{ "type": "json_schema", "json_schema": { name, strict: true, schema } }`.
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

#[derive(Serialize)]
struct StructuredOutputs {
    json: serde_json::Value,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<Choice>,
    /// OpenAI/OpenRouter/Bedrock(-proxy) carry a `usage` block on non-streaming
    /// responses. Optional so a provider that omits it deserializes cleanly.
    #[serde(default)]
    usage: Option<Usage>,
    /// Top-level `model` echo naming the model that actually served the request.
    /// Sanitized before it is recorded anywhere; can differ from the requested id.
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChoiceMessage,
    /// OpenAI-compatible stop signal. Dropping this field made a truncated
    /// response indistinguishable from a clean stop (ADR-0038 defect 1).
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ChoiceMessage {
    content: String,
}

/// Token-usage block from an OpenAI-compatible chat completion response.
///
/// `total_tokens` is serde-`default` so a provider omitting it yields 0 rather
/// than a deserialization error — a missing count is reported as 0, never
/// fabricated.
#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    total_tokens: u32,
}

// ---------------------------------------------------------------------------
// ApiClient
// ---------------------------------------------------------------------------

/// OpenAI-compatible API client.
///
/// Thread-safe: `reqwest::Client` is `Send + Sync`. The request methods are
/// `async`; a caller on a plain OS thread waits for one with
/// [`crate::shared_runtime::block_on`].
///
/// `Clone` is cheap (`reqwest::Client` is `Arc`-backed) and lets callers
/// release the client mutex before the HTTP request.
#[derive(Clone)]
pub struct ApiClient {
    config: ApiConfig,
    /// `None` when the HTTP client could not be built. Dispatch then fails
    /// closed rather than retrying construction in a path that panics.
    client: Option<reqwest::Client>,
    content_egress_policy: crate::asr::ProviderContentEgressPolicy,
    /// For the copy an executor job sends from: the slot it was copied from.
    /// `None` for every other client, the slot's own included.
    admitted_from: Option<ClientSlot<ApiClient>>,
    /// Set once a transport attempt from this copy passed admission.
    attempt_admitted: Arc<AtomicBool>,
    /// Requests this copy handed to the transport, for the projection job's
    /// call count. Changes nothing about sending.
    requests_sent: Arc<AtomicU64>,
}

impl ApiClient {
    /// Create a new API client with the given configuration.
    pub fn new(config: ApiConfig) -> Self {
        let client = crate::http_client::build(crate::http_client::ClientSpec::LlmJob {
            connect_timeout: API_CONNECT_TIMEOUT,
            request_timeout: API_REQUEST_TIMEOUT,
            // A loopback endpoint (#698): no proxy, no redirect.
            loopback: crate::settings::endpoint_is_ip_loopback(&config.endpoint),
            default_headers: reqwest::header::HeaderMap::new(),
        })
        .ok();
        #[cfg(test)]
        let client = client.filter(|_| !crate::llm::http_diag::client_build::take_failure());
        if client.is_none() {
            log::warn!(
                "API HTTP client setup failed: {}",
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
        }
    }

    /// As [`Self::new`], but refuses a client that could never dispatch. A
    /// cache must not keep one: the next build may succeed.
    pub(crate) fn try_new(config: ApiConfig) -> Result<Self, RuntimeDiagnostic> {
        let client = Self::new(config);
        if client.client.is_some() {
            Ok(client)
        } else {
            Err(HttpFailure::new(Code::Internal, INFERENCE).diagnostic)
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
        config: &ApiConfig,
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
    /// is recorded once it passes.
    fn admit_attempt(&self) -> Result<(), SendRefused> {
        self.leave_to_send()?;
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

    /// Returns `true` if the client has a non-empty endpoint and model.
    pub fn is_configured(&self) -> bool {
        !self.config.endpoint.is_empty() && !self.config.model.is_empty()
    }

    pub(crate) fn config(&self) -> &ApiConfig {
        &self.config
    }

    /// The `(budget, clamped)` completion cap this client will actually
    /// declare on the wire: `config.max_tokens` clamped to the endpoint this
    /// client's `endpoint` resolves to via [`crate::llm::route::route_for_api_endpoint`]
    /// (ADR-0038). Exposed as its own pure step — not just inlined into the
    /// request builder — so it is unit-testable without a live HTTP mock: the
    /// one endpoint with a documented completion ceiling
    /// (`route.cerebras_direct`, 40,960) is matched by exact host
    /// (`CEREBRAS_BASE_URL`), which a local mock server cannot impersonate.
    pub(crate) fn effective_completion_budget(&self) -> (u32, bool) {
        crate::llm::route::route_for_api_endpoint(&self.config.endpoint)
            .clamp_completion_budget(self.config.max_tokens)
    }

    // ------------------------------------------------------------------
    // Low-level chat completion
    // ------------------------------------------------------------------

    /// Send a chat completion request and return the assistant's reply.
    ///
    /// `messages` is a list of `(role, content)` tuples.
    /// When `json_mode` is true, the request includes `response_format: { type: "json_object" }`.
    ///
    /// Discards the token count; use [`chat_completion_with_usage`](Self::chat_completion_with_usage)
    /// when the caller needs `total_tokens`.
    pub async fn chat_completion(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<String, String> {
        self.chat_completion_with_usage(messages, json_mode)
            .await
            .map(|(text, _tokens)| text)
    }

    /// Like [`chat_completion`](Self::chat_completion) but also returns the
    /// backend-reported `total_tokens` (0 when the provider omits a `usage`
    /// block — reported, never fabricated).
    pub async fn chat_completion_with_usage(
        &self,
        messages: Vec<(String, String)>,
        json_mode: bool,
    ) -> Result<(String, u32), String> {
        let form = if json_mode {
            RequestOutputForm::JsonObject
        } else {
            RequestOutputForm::Unconstrained
        };
        self.chat_completion_with_wire_outcome(messages, form)
            .await
            .map(|(text, tokens, _wire)| (text, tokens))
            .map_err(String::from)
    }

    /// The route-contract entry point (ADR-0038): send one chat completion in the
    /// request form the resolved route selected, and return the reply, the token
    /// total, and the content-free [`WireOutcome`].
    ///
    /// The request form is chosen from the route's
    /// [`ConstrainedDecodingGrade`](crate::llm::route::ConstrainedDecodingGrade),
    /// not from a host substring — that is what lets direct Cerebras request its
    /// documented strict-decoding guarantee (ADR-0038 defect 2).
    pub(super) async fn chat_completion_with_wire_outcome(
        &self,
        messages: Vec<(String, String)>,
        form: RequestOutputForm,
    ) -> Result<(String, u32, WireOutcome), HttpFailure> {
        self.content_egress_policy
            .check_prompt("llm.api")
            .map_err(|_| HttpFailure::new(Code::PolicyBlocked, INFERENCE))?;
        let Some(client) = &self.client else {
            return Err(HttpFailure::new(Code::Internal, INFERENCE));
        };

        let api_messages: Vec<ApiMessage> = messages
            .into_iter()
            .map(|(role, content)| ApiMessage { role, content })
            .collect();

        let (response_format, structured_outputs) = match &form {
            RequestOutputForm::Unconstrained => (None, None),
            RequestOutputForm::JsonObject => (Some(ResponseFormat::json_object()), None),
            RequestOutputForm::StrictJsonSchema { name, schema } => (
                Some(ResponseFormat::json_schema(name, schema.clone())),
                None,
            ),
            RequestOutputForm::VllmStructuredOutputs { schema } => (None, Some(schema.clone())),
        };

        // The per-endpoint-clamped completion budget (ADR-0038): a request can
        // never declare more completion tokens than the endpoint documents
        // (e.g. Cerebras's 40,960), regardless of what `llm_api_config.max_tokens`
        // a config file requests.
        let (clamped_budget, _clamped) = self.effective_completion_budget();

        // Route the token cap to the field this model family accepts: OpenAI
        // reasoning / o-series models require `max_completion_tokens` and reject
        // the legacy `max_tokens`; everything else keeps `max_tokens`. See
        // `token_limit_field` + the provider-API audit (§3b).
        let (max_tokens, max_completion_tokens) = match token_limit_field(&self.config.model) {
            TokenLimitField::MaxTokens => (Some(clamped_budget), None),
            TokenLimitField::MaxCompletionTokens => (None, Some(clamped_budget)),
        };

        let request = ChatCompletionRequest {
            model: self.config.model.clone(),
            messages: api_messages,
            max_tokens,
            max_completion_tokens,
            temperature: self.config.temperature,
            response_format,
            structured_outputs: structured_outputs.map(|json| StructuredOutputs { json }),
        };

        let url = format!(
            "{}/chat/completions",
            self.config.endpoint.trim_end_matches('/')
        );
        // The strongest grade this endpoint can be credited with, read from the
        // route table rather than assumed: only the direct-Cerebras row declares
        // `GuaranteedConstrained`.
        let route = route_for_api_endpoint(&self.config.endpoint);
        let constrained_decoding_ceiling = route.capability.constrained_decoding;
        // Where this client's model runs: whether its endpoint could be on
        // the user's own machine or network. Not the egress classification,
        // which calls a LAN server remote.
        let ran_remotely =
            !crate::llm::route::endpoint_may_be_on_users_network(&self.config.endpoint);

        // Trim before deciding: a whitespace-only key ("   ") is effectively
        // unset, and sending it as a bearer token turns "no key" into a hard auth
        // failure (CodeRabbit api_client.rs:187).
        let key = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty());

        // Leave is asked last before every attempt, a same-origin redirect
        // hop included, so only the send itself follows the answer. A
        // loopback endpoint follows no redirect at all (#698).
        let response = send_admitted_with(
            &url,
            API_REQUEST_TIMEOUT,
            !crate::settings::endpoint_is_ip_loopback(&self.config.endpoint),
            || self.admit_attempt(),
            |url| {
                let builder = client.post(url).json(&request);
                match key {
                    Some(key) => builder.header("Authorization", format!("Bearer {key}")),
                    None => builder,
                }
            },
            || self.count_request_sent(),
        )
        .await
        .map_err(crate::llm::http_diag::SendError::into_failure)?;

        let status = response.status();
        if !status.is_success() {
            return Err(HttpFailure::status(status, INFERENCE, key.is_some()));
        }

        // Decoded exactly as `response.json()` decodes it; the bytes are kept
        // for the token line's separate read below.
        let (completion, body): (ChatCompletionResponse, _) = json_and_body(response)
            .await
            .map_err(|error| error.into_failure(INFERENCE))?;

        // The token line's counts come from a second, best-effort read of the
        // same bytes, which never changes the reply (#613). Its total is this
        // client's own, written only when the block is seen to carry it.
        let usage = completion.usage.as_ref().map(|u| {
            let counts = usage_telemetry(&body);
            counts.with_total(counts.total_present.then_some(u.total_tokens))
        });
        // A missing `usage` block (or a provider that omits `total_tokens`)
        // reports 0 — never fabricated.
        let total_tokens = completion.usage.map(|u| u.total_tokens).unwrap_or(0);
        // A local model's id is cut to its display name; either way the id is
        // sanitized through the same three guards the OpenRouter telemetry
        // path uses. Neither a local server's model path nor a key a hostile
        // upstream echoes into `model` can reach persisted provenance.
        let served_model = completion
            .model
            .as_deref()
            .and_then(|served| sanitize_model_id(served, ran_remotely));

        // A reply without a choice keeps its usage block for the token line;
        // the error is the one it always was.
        let choice =
            completion.choices.into_iter().next().ok_or_else(|| {
                HttpFailure::new(Code::InvalidResponse, INFERENCE).with_usage(usage)
            })?;

        let wire = WireOutcome {
            terminal_status: terminal_status_from_finish_reason(choice.finish_reason.as_deref()),
            served_model,
            // Only OpenRouter reports an upstream provider; a direct endpoint IS
            // the upstream.
            served_upstream_provider: None,
            constrained_decoding: form.achieved_grade(constrained_decoding_ceiling),
            usage,
        };
        Ok((choice.message.content, total_tokens, wire))
    }

    // ------------------------------------------------------------------
    // Entity extraction (JSON mode)
    // ------------------------------------------------------------------

    /// Extract entities and relationships from a transcript segment.
    ///
    /// Uses JSON mode to request structured output matching [`ExtractionResult`].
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

        // See OpenRouterClient::extract_entities: recent context for reference
        // resolution; extract only from the current segment.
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

        let (raw, _, wire) = if self.prefers_vllm_structured_outputs() {
            let schema = Self::extraction_json_schema()?;
            match self
                .chat_completion_with_wire_outcome(
                    messages.clone(),
                    RequestOutputForm::VllmStructuredOutputs { schema },
                )
                .await
            {
                Ok(answer) => answer,
                // A mode downgrade answers a refused request and nothing else.
                // Resending after any other failure would repeat a timeout's
                // unknown remote effect, bury a rate limit under the retry, or
                // ask a missing model twice.
                //
                // The evidence is the status alone, so a 400 or 422 for an
                // unrelated parameter also resends once. Reading the body to
                // tell them apart was rejected: only its message prose differs,
                // and nothing here classifies on prose. The resend goes to the
                // origin that already received this prompt.
                Err(error) if error.schema_rejection == Some(SchemaRejection::Request) => {
                    log::warn!("vLLM structured output failed; falling back to JSON mode: {error}");
                    // The refused attempt was sent: it gets its own receipt.
                    crate::llm::http_diag::wire_attempts::retried(error.diagnostic, error.usage);
                    self.chat_completion_with_wire_outcome(messages, RequestOutputForm::JsonObject)
                        .await?
                }
                Err(error) => return Err(error),
            }
        } else {
            self.chat_completion_with_wire_outcome(messages, RequestOutputForm::JsonObject)
                .await?
        };

        serde_json::from_str::<ExtractionResult>(&raw)
            .map(|result| (result, wire))
            .map_err(|_| HttpFailure::new(Code::InvalidResponse, INFERENCE))
    }

    fn extraction_json_schema() -> Result<serde_json::Value, HttpFailure> {
        serde_json::to_value(schemars::schema_for!(ExtractionResult))
            .map_err(|_| HttpFailure::new(Code::Internal, INFERENCE))
    }

    pub(crate) fn prefers_vllm_structured_outputs(&self) -> bool {
        let endpoint = self.config.endpoint.to_lowercase();
        endpoint.contains("localhost:8000")
            || endpoint.contains("127.0.0.1:8000")
            || endpoint.contains("0.0.0.0:8000")
            || endpoint.contains("vllm")
    }

    // ------------------------------------------------------------------
    // Chat with knowledge graph context
    // ------------------------------------------------------------------

    /// Chat with the knowledge graph context, using the OpenAI-compatible API.
    pub async fn chat(&self, user_message: &str, graph_context: &str) -> Result<String, String> {
        let system_prompt = format!(
            "You are a knowledge graph assistant analyzing a live audio conversation. \
             Here is the current knowledge graph context:\n\n{}\n\n\
             Answer the user's question about the conversation, people, topics, or relationships discussed.",
            graph_context
        );

        // Use a higher temperature for chat
        let messages = vec![
            ("system".to_string(), system_prompt),
            ("user".to_string(), user_message.to_string()),
        ];

        self.chat_completion(messages, false).await
    }

    /// Chat with full message history and knowledge graph context.
    ///
    /// Discards the token count; use
    /// [`chat_with_history_with_usage`](Self::chat_with_history_with_usage) when
    /// the caller needs `total_tokens`.
    pub async fn chat_with_history(
        &self,
        messages: &[crate::llm::engine::ChatMessage],
        graph_context: &str,
    ) -> Result<String, String> {
        self.chat_completion(self.history_messages(messages, graph_context), false)
            .await
    }

    /// Like [`chat_with_history`](Self::chat_with_history) but also returns the
    /// backend-reported `total_tokens`. `0` when the provider omits a `usage`
    /// block (reported, never fabricated). The executor's chat goes through
    /// the provider contract instead (`crate::llm::provider`).
    pub async fn chat_with_history_with_usage(
        &self,
        messages: &[crate::llm::engine::ChatMessage],
        graph_context: &str,
    ) -> Result<(String, u32), String> {
        self.chat_completion_with_usage(self.history_messages(messages, graph_context), false)
            .await
    }

    /// Build the `(role, content)` message list for the history chat paths:
    /// a knowledge-graph system prompt followed by the conversation messages.
    fn history_messages(
        &self,
        messages: &[crate::llm::engine::ChatMessage],
        graph_context: &str,
    ) -> Vec<(String, String)> {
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
        api_messages
    }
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
    use tokio::sync::Mutex as TokioMutex;

    fn config(endpoint: &str, api_key: Option<&str>) -> ApiConfig {
        ApiConfig {
            endpoint: endpoint.to_string(),
            api_key: api_key.map(|k| k.to_string()),
            model: "test-model".to_string(),
            max_tokens: 64,
            temperature: 0.1,
        }
    }

    #[test]
    fn api_config_debug_redacts_api_key() {
        let config = config("https://api.openai.com/v1", Some("sk-api-debug-secret"));

        let debug = format!("{config:?}");

        assert!(!debug.contains("sk-api-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("has_endpoint: true"));
        assert!(!debug.contains("api.openai.com"));
        assert!(debug.contains("has_model: true"));
        assert!(!debug.contains("test-model"));
    }

    /// Tiny HTTP/1.1 mock that reads one full request (headers + body),
    /// captures the raw bytes, and returns a canned response. Mirrors the
    /// `spawn_mock` idiom in `openrouter.rs` but reads the body too so we can
    /// assert request-shape JSON.
    async fn spawn_mock(
        status: u16,
        status_text: &'static str,
        body: String,
    ) -> (String, Arc<TokioMutex<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(TokioMutex::new(String::new()));
        let captured_for_task = captured.clone();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                let mut content_len: Option<usize> = None;
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    total.push_str(&String::from_utf8_lossy(&buf[..n]));
                    // Once headers are in, figure out the declared body length
                    // and keep reading until we have all of it.
                    if content_len.is_none()
                        && let Some(hdr_end) = total.find("\r\n\r\n")
                    {
                        let headers = total[..hdr_end].to_ascii_lowercase();
                        content_len = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok());
                    }
                    if let Some(cl) = content_len {
                        if let Some(hdr_end) = total.find("\r\n\r\n") {
                            let body_so_far = total.len() - (hdr_end + 4);
                            if body_so_far >= cl {
                                break;
                            }
                        }
                    } else if total.contains("\r\n\r\n") {
                        break;
                    }
                }
                {
                    let mut guard = captured_for_task.lock().await;
                    *guard = total.clone();
                }
                let response = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nX-Request-Id: api-request-canary\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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

    // ----- pure logic -------------------------------------------------------

    #[test]
    fn prefers_vllm_structured_outputs_truth_table() {
        for ep in [
            "http://localhost:8000/v1",
            "http://127.0.0.1:8000/v1",
            "http://0.0.0.0:8000/v1",
            "http://my-vllm-host:9000/v1",
            "https://VLLM.example.com/v1", // case-insensitive
        ] {
            assert!(
                ApiClient::new(config(ep, None)).prefers_vllm_structured_outputs(),
                "{ep} should prefer vLLM structured outputs"
            );
        }
        for ep in [
            "https://api.openai.com/v1",
            "http://localhost:11434/v1", // Ollama, different port
            "https://openrouter.ai/api/v1",
        ] {
            assert!(
                !ApiClient::new(config(ep, None)).prefers_vllm_structured_outputs(),
                "{ep} should NOT prefer vLLM structured outputs"
            );
        }
    }

    #[test]
    fn token_limit_field_selects_completion_tokens_for_reasoning_models() {
        // OpenAI reasoning / o-series + GPT-5 tiers require max_completion_tokens.
        for model in [
            "o1",
            "o1-mini",
            "o1-preview",
            "o3",
            "o3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5-mini",
            "O3-MINI", // case-insensitive
            "  o1  ",  // trimmed
        ] {
            assert_eq!(
                token_limit_field(model),
                TokenLimitField::MaxCompletionTokens,
                "{model} is a reasoning model and must use max_completion_tokens"
            );
        }

        // Generic OpenAI-compatible targets (Ollama/vLLM/OpenRouter) and classic
        // OpenAI chat models must keep the legacy max_tokens field.
        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4",
            "gpt-3.5-turbo",
            "llama3.2",
            "qwen2.5:3b",
            "zai-glm-4.7",
            "gpt-oss-120b",
            "mistral-small",
            "openchat", // starts with 'o' but not o-series
            "olmo-2",   // starts with 'o' but not o<digit>
        ] {
            assert_eq!(
                token_limit_field(model),
                TokenLimitField::MaxTokens,
                "{model} must keep the legacy max_tokens field"
            );
        }
    }

    #[test]
    fn request_uses_max_tokens_for_generic_openai_compatible_model() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "ok" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        // Default `config` uses model "test-model" — a generic (non-reasoning) id.
        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.contains("\"max_tokens\":64"),
            "generic model must send legacy max_tokens, got:\n{req}"
        );
        assert!(
            !req.contains("max_completion_tokens"),
            "generic model must NOT send max_completion_tokens, got:\n{req}"
        );
    }

    #[test]
    fn request_uses_max_completion_tokens_for_reasoning_model() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "ok" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(ApiConfig {
            model: "o3-mini".to_string(),
            ..config(&base, Some("sk-test"))
        })
        .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.contains("\"max_completion_tokens\":64"),
            "reasoning model must send max_completion_tokens, got:\n{req}"
        );
        // The bare `"max_tokens"` key must be absent (guard against matching the
        // `max_completion_tokens` substring by requiring the exact key form).
        assert!(
            !req.contains("\"max_tokens\":"),
            "reasoning model must NOT send legacy max_tokens (rejected by o-series), got:\n{req}"
        );
    }

    #[test]
    fn is_configured_requires_endpoint_and_model() {
        assert!(ApiClient::new(config("https://api.openai.com/v1", None)).is_configured());

        let no_endpoint = ApiClient::new(ApiConfig {
            endpoint: String::new(),
            ..config("x", None)
        });
        assert!(!no_endpoint.is_configured());

        let no_model = ApiClient::new(ApiConfig {
            model: String::new(),
            ..config("https://api.openai.com/v1", None)
        });
        assert!(!no_model.is_configured());
    }

    #[test]
    fn blocked_policy_rejects_chat_completion_before_http_request() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "should not be returned" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let api_key = "sk-api-policy-secret";
        let prompt = "patient said private diagnosis";
        let client = ApiClient::new(config(&base, Some(api_key))).with_content_egress_policy(
            crate::asr::ProviderContentEgressPolicy::block("local_only"),
        );

        let err = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), prompt.to_string())], false)
                    .await
            })
        })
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

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.is_empty(),
            "blocked policy must return before building or sending HTTP request, got:\n{req}"
        );
    }

    #[test]
    fn default_policy_rejects_chat_completion_before_http_request() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "should not be returned" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let prompt = "patient said private diagnosis";
        let client = ApiClient::new(config(&base, Some("sk-api-default-secret")));

        let err = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), prompt.to_string())], false)
                    .await
            })
        })
        .expect_err("default policy must reject before cloud prompt egress");

        assert_eq!(err, "runtime/policy_blocked");
        assert!(
            !err.contains(prompt),
            "policy error must not echo prompt text: {err}"
        );

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.is_empty(),
            "default policy must return before building or sending HTTP request, got:\n{req}"
        );
    }

    // ----- request shape via the client + mock -----------------------------

    fn run_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        // The call waits on the shared runtime from a plain thread, as the
        // executor's worker does.
        std::thread::spawn(f).join().expect("worker thread panic")
    }

    #[test]
    fn chat_completion_success_parses_content() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "hi there" } }]
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let reply = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });
        assert_eq!(reply.expect("ok"), "hi there");
    }

    #[test]
    fn chat_completion_with_usage_surfaces_total_tokens() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // Canned response WITH an OpenAI-style usage block (FA-7c).
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "hi there" } }],
            "usage": { "prompt_tokens": 11, "completion_tokens": 6, "total_tokens": 17 }
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (text, tokens) = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_usage(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        })
        .expect("ok");
        assert_eq!(text, "hi there");
        assert_eq!(
            tokens, 17,
            "usage.total_tokens from the response must flow through to the caller"
        );
    }

    #[test]
    fn chat_completion_with_usage_defaults_to_zero_when_block_absent() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // No `usage` block at all — must parse cleanly and report 0, not error.
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "no usage here" } }]
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (text, tokens) = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_usage(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        })
        .expect("missing usage block must not be a parse error");
        assert_eq!(text, "no usage here");
        assert_eq!(
            tokens, 0,
            "a provider that omits the usage block reports 0, never fabricated"
        );
    }

    #[test]
    fn chat_completion_json_mode_sets_response_format_and_auth() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "{}" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-secret")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], true)
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        let lc = req.to_ascii_lowercase();
        assert!(
            req.contains("\"response_format\":{\"type\":\"json_object\"}"),
            "json_mode must add response_format, got:\n{req}"
        );
        assert!(
            lc.contains("authorization: bearer sk-secret"),
            "non-empty api_key must produce bearer auth, got:\n{req}"
        );
        assert!(
            req.contains("/chat/completions"),
            "URL path must be /chat/completions, got:\n{req}"
        );
    }

    #[test]
    fn structured_outputs_request_carries_schema_and_usage() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "{\"operations\":[]}" } }],
            "usage": { "total_tokens": 19 }
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-secret")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (text, tokens, _) = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "patch".to_string())],
                        RequestOutputForm::VllmStructuredOutputs {
                            schema: serde_json::json!({
                                "type": "object",
                                "properties": {
                                    "operations": { "type": "array" }
                                }
                            }),
                        },
                    )
                    .await
            })
        })
        .expect("structured output response");

        assert_eq!(text, "{\"operations\":[]}");
        assert_eq!(tokens, 19);

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.contains("\"structured_outputs\":{\"json\":"),
            "structured output request must carry schema metadata, got:\n{req}"
        );
        assert!(
            !req.contains("\"response_format\""),
            "schema-constrained requests must not also set json_object response_format, got:\n{req}"
        );
    }

    #[test]
    fn chat_completion_no_response_format_when_not_json_mode_and_no_auth_when_key_empty() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "ok" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        // Empty-string key → no Authorization header (None-or-empty guard).
        let client = ApiClient::new(config(&base, Some("")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        let lc = req.to_ascii_lowercase();
        assert!(
            !req.contains("response_format"),
            "non-json mode must omit response_format, got:\n{req}"
        );
        assert!(
            !lc.contains("authorization:"),
            "empty api_key must omit the Authorization header, got:\n{req}"
        );
    }

    #[test]
    fn chat_completion_non_2xx_returns_only_the_diagnostic_token() {
        use crate::llm::http_diag::canary::assert_absent;
        use crate::test_log_capture::{ThreadLogCapture, render};

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let key = "api-credential-canary";
        let body = format!("provider-private-body-canary{}", "b".repeat(5000));
        let path = "private-endpoint-canary";
        let prompt = format!("api-prompt-canary{}", "x".repeat(2048));
        // Exact sizes of the prompt and of the response body.
        let lengths = [prompt.len(), body.len()].map(|len| len.to_string());
        let (base, _) = rt.block_on(spawn_mock(429, "Too Many Requests", body));
        let endpoint = format!("{base}/{path}?private=query-canary");
        let (result, logs) = run_blocking(move || {
            let capture = ThreadLogCapture::start();
            let client = ApiClient::new(config(&endpoint, Some(key)))
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            let result = crate::shared_runtime::block_on(
                client.chat_completion(vec![("user".into(), prompt)], false),
            );
            (result, render(&capture.finish()))
        });
        let err = result.expect_err("provider rejected the request");
        assert_eq!(err, "runtime/rate_limited");
        // Nothing on this path logs today; the capture is for the day something does.
        let observed = format!("{err}\n{logs}");
        assert_absent(
            &observed,
            &[
                key,
                "provider-private-body-canary",
                path,
                "query-canary",
                "api-request-canary",
                "api-prompt-canary",
            ],
        );
        assert_absent(&observed, &lengths.each_ref().map(String::as_str));
    }

    #[test]
    fn a_rejected_key_is_a_credential_failure_only_when_a_key_was_sent() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        for (key, expected) in [
            (Some("sk-test"), "runtime/credential_rejected"),
            (None, "runtime/request_rejected"),
        ] {
            let (base, _) = rt.block_on(spawn_mock(401, "Unauthorized", String::new()));
            let err = run_blocking(move || {
                crate::shared_runtime::block_on(async {
                    ApiClient::new(config(&base, key))
                    .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow())
                    .chat_completion(vec![("user".into(), "hi".into())], false)
.await
                })
            })
            .expect_err("the provider answered 401");
            assert_eq!(err, expected, "key sent: {}", key.is_some());
        }
    }

    #[test]
    fn vllm_extraction_resends_only_after_a_rejected_request() {
        // The mock answers one request. A JSON-mode resend would fail some
        // other way and replace the status the caller needs to see.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        for (status, expected) in [
            (429, "runtime/rate_limited"),
            (404, "runtime/request_rejected"),
        ] {
            let (base, _) = rt.block_on(spawn_mock(status, "Refused", String::new()));
            let client = ApiClient::new(config(&format!("{base}/vllm/v1"), None))
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            assert!(client.prefers_vllm_structured_outputs());

            let err = run_blocking(move || {
                crate::shared_runtime::block_on(client.extract_entities(
                    "Alice met Bob",
                    "Alice",
                    "",
                ))
            })
            .expect_err("the endpoint refused the request");
            assert_eq!(err, expected, "status {status}");
        }
    }

    #[test]
    fn a_client_that_failed_to_initialize_fails_closed() {
        let mut client = ApiClient::new(config("http://127.0.0.1:1/v1", None))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        client.client = None;

        let err = crate::shared_runtime::block_on(
            client.chat_completion(vec![("user".into(), "hi".into())], false),
        )
        .expect_err("there is no HTTP client to dispatch with");
        assert_eq!(err, "runtime/internal");
    }

    /// Serves `replies` in order, one per connection, and counts the
    /// requests it read.
    async fn spawn_counting_replies(
        replies: Vec<String>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = count.clone();
        tokio::spawn(async move {
            for body in replies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => total.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                    let Some(end) = total.find("\r\n\r\n") else {
                        continue;
                    };
                    let declared = total[..end]
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if total.len() >= end + 4 + declared {
                        break;
                    }
                }
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body,
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}"), count)
    }

    fn reply_with_usage(content: &str, usage: &str) -> String {
        format!(
            r#"{{"choices":[{{"message":{{"content":"{content}"}},"finish_reason":"stop"}}],"usage":{usage}}}"#
        )
    }

    /// The reply, the legacy total and the usage report of one call whose
    /// reply carries the raw `usage` text, and how many requests the server
    /// read. A second, different reply is served if the client sends again.
    fn first_reply_for(usage: &str) -> (Result<(String, u32, WireOutcome), String>, usize) {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, count) = rt.block_on(spawn_counting_replies(vec![
            reply_with_usage("first", usage),
            reply_with_usage("second", r#"{"total_tokens":1}"#),
        ]));
        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let result = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        RequestOutputForm::JsonObject,
                    )
                    .await
                    .map_err(String::from)
            })
        });
        (result, count.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// #613, the re-check table: the token line's counts never change which
    /// replies this client accepts. Each row is answered as `master` answers
    /// it (one request, the same reply or error, the same total); the counts
    /// come from the second read: a repeated member at its last occurrence,
    /// all unknown where that read cannot parse the body.
    #[test]
    fn the_token_line_never_changes_which_replies_are_accepted() {
        use crate::llm::route::ReportedTokenUsage;
        let report = |input, output, total, cached_input| {
            Some(ReportedTokenUsage {
                input,
                output,
                total,
                cached_input,
            })
        };
        let unread = report(None, None, None, None);
        type Answer = Result<(&'static str, u32, Option<ReportedTokenUsage>), &'static str>;
        let master: [Answer; 8] = [
            Ok(("first", 15, report(Some(12), Some(3), Some(15), Some(4)))),
            Ok(("first", 15, report(Some(12), Some(3), Some(15), Some(5)))),
            Ok(("first", 15, unread)),
            Ok(("first", 15, report(Some(13), Some(3), Some(15), None))),
            Ok(("first", 15, unread)),
            Ok(("first", 15, unread)),
            Err("runtime/invalid_response"),
            Err("runtime/invalid_response"),
        ];
        for ((row, usage), expected) in crate::llm::route::usage_rows().into_iter().zip(master) {
            let (result, requests) = first_reply_for(&usage);
            let result = result.map(|(text, total, wire)| (text, total, wire.usage));
            let expected = expected
                .map(|(text, total, usage)| (text.to_string(), total, usage))
                .map_err(str::to_string);
            assert_eq!(result, expected, "{row}");
            assert_eq!(requests, 1, "{row}");
        }
    }

    /// #613: a usage count read only for the projection token line never
    /// decides whether a reply is accepted. A count that cannot be read is
    /// unknown; the reply, the legacy total and the other counts are kept.
    #[test]
    fn a_token_line_count_that_cannot_be_read_is_unknown_and_never_fails_the_reply() {
        use crate::llm::route::ReportedTokenUsage;
        let usage = |input, output, cached_input| ReportedTokenUsage {
            input,
            output,
            total: Some(15),
            cached_input,
        };
        for (block, expected) in [
            (
                serde_json::json!({
                    "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15,
                    "prompt_tokens_details": []
                }),
                usage(Some(12), Some(3), None),
            ),
            (
                serde_json::json!({
                    "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15,
                    "prompt_tokens_details": ""
                }),
                usage(Some(12), Some(3), None),
            ),
            (
                serde_json::json!({
                    "prompt_tokens": "12", "completion_tokens": 3.5, "total_tokens": 15,
                    "prompt_tokens_details": { "cached_tokens": 4 }
                }),
                usage(None, None, Some(4)),
            ),
            (
                serde_json::json!({
                    "prompt_tokens": -1, "completion_tokens": 3, "total_tokens": 15,
                    "prompt_tokens_details": { "cached_tokens": 5_000_000_000_u64 }
                }),
                usage(None, Some(3), None),
            ),
        ] {
            let (result, requests) = first_reply_for(&block.to_string());
            let (text, total_tokens, wire) = result.expect("the reply is accepted");
            assert_eq!(text, "first", "{block}");
            assert_eq!(total_tokens, 15, "{block}");
            assert_eq!(wire.usage, Some(expected), "{block}");
            assert_eq!(requests, 1, "{block}");
        }
    }

    /// `total_tokens` decodes as it did before the token line: absent is the
    /// legacy 0 (and unknown to the token line), and `null` is still the
    /// decode failure it was.
    #[test]
    fn total_tokens_decodes_as_it_always_has() {
        let (result, requests) = first_reply_for(r#"{"prompt_tokens":12}"#);
        let (text, total_tokens, wire) = result.expect("an absent total is accepted");
        assert_eq!((text.as_str(), total_tokens), ("first", 0));
        assert_eq!(wire.usage.and_then(|usage| usage.total), None);
        assert_eq!(requests, 1);

        let (result, requests) = first_reply_for(r#"{"total_tokens":null}"#);
        assert_eq!(
            result.expect_err("a null total is a decode failure, as before"),
            "runtime/invalid_response"
        );
        assert_eq!(requests, 1);
    }

    #[test]
    fn chat_completion_empty_choices_reports_no_choices() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({ "choices": [] }).to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let err = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion(vec![("user".to_string(), "hi".to_string())], false)
                    .await
            })
        })
        .expect_err("empty choices must be Err");
        assert_eq!(err, "runtime/invalid_response");
    }

    // ----- ADR-0038 defect (a): finish_reason on the generic blocking path ---

    #[test]
    fn chat_completion_maps_length_finish_reason_to_truncated() {
        use crate::llm::route::TerminalStatus;
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // OpenAI-compatible servers (and OpenRouter) turn some length overruns
        // into HTTP 200 + finish_reason "length" with a truncated body.
        let body = serde_json::json!({
            "choices": [{
                "message": { "content": "{\"operations\":[" },
                "finish_reason": "length"
            }]
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (_text, _tokens, wire) = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        RequestOutputForm::JsonObject,
                    )
                    .await
            })
        })
        .expect("a 200 with finish_reason=length still decodes");
        assert_eq!(wire.terminal_status, TerminalStatus::Truncated);
    }

    #[test]
    fn chat_completion_absent_finish_reason_is_completed() {
        use crate::llm::route::TerminalStatus;
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "{}" } }]
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let (_text, _tokens, wire) = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "hi".to_string())],
                        RequestOutputForm::JsonObject,
                    )
                    .await
            })
        })
        .expect("ok");
        assert_eq!(wire.terminal_status, TerminalStatus::Completed);
    }

    // ----- completion-budget clamp is actually wired into the wire request --

    #[test]
    fn effective_completion_budget_clamps_direct_cerebras_but_not_a_generic_endpoint() {
        // The one endpoint in the route table with a documented completion
        // ceiling: a config file requesting far more than 40,960 must be
        // clamped BEFORE it reaches `chat_completion_with_wire_outcome`'s
        // request builder — this is the wiring finding 1/4 required.
        let mut cerebras_config = config(crate::settings::CEREBRAS_BASE_URL, Some("sk-test"));
        cerebras_config.max_tokens = 262_144;
        let cerebras_client = ApiClient::new(cerebras_config);
        assert_eq!(
            cerebras_client.effective_completion_budget(),
            (40_960, true),
            "a config requesting more than Cerebras's documented 40,960 must be clamped"
        );

        // The shipped defaults (2048 / 512) stay far under the ceiling, so the
        // clamp is structural, not load-bearing, for those.
        let mut under_budget = config(crate::settings::CEREBRAS_BASE_URL, Some("sk-test"));
        under_budget.max_tokens = 2_048;
        assert_eq!(
            ApiClient::new(under_budget).effective_completion_budget(),
            (2_048, false)
        );

        // A generic OpenAI-compatible endpoint has no documented ceiling in
        // this table, so the same oversized request passes through unclamped
        // — a fabricated cap would be worse than an absent one.
        let mut generic_config = config("https://api.openai.com/v1", Some("sk-test"));
        generic_config.max_tokens = 262_144;
        assert_eq!(
            ApiClient::new(generic_config).effective_completion_budget(),
            (262_144, false)
        );
    }

    // ----- ADR-0038 defect (b): direct Cerebras requests strict decoding -----

    #[test]
    fn cerebras_route_sends_strict_json_schema_response_format() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "{\"operations\":[]}" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "patch".to_string())],
                        RequestOutputForm::StrictJsonSchema {
                            name: "projection_patch".to_string(),
                            schema: serde_json::json!({
                                "type": "object",
                                "properties": { "operations": { "type": "array" } }
                            }),
                        },
                    )
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.contains("\"response_format\":{\"type\":\"json_schema\""),
            "a GuaranteedConstrained route must request json_schema, got:\n{req}"
        );
        assert!(
            req.contains("\"strict\":true"),
            "the strict flag is the documented decoding guarantee, got:\n{req}"
        );
        assert!(
            !req.contains("\"structured_outputs\""),
            "structured_outputs is the vLLM-only field, got:\n{req}"
        );
    }

    #[test]
    fn vllm_form_still_sends_structured_outputs_not_json_schema() {
        // The vLLM body field is a separate, non-standard extension: an endpoint
        // selected by `prefers_vllm_structured_outputs()` must keep receiving it,
        // and must NOT be handed a `response_format` at the same time.
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "{\"operations\":[]}" } }]
        })
        .to_string();
        let (base, captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let _ = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "patch".to_string())],
                        RequestOutputForm::VllmStructuredOutputs {
                            schema: serde_json::json!({ "type": "object" }),
                        },
                    )
                    .await
            })
        });

        let req = rt.block_on(async { captured.lock().await.clone() });
        assert!(
            req.contains("\"structured_outputs\":{\"json\":"),
            "the vLLM form must carry structured_outputs, got:\n{req}"
        );
        assert!(
            !req.contains("\"response_format\""),
            "the vLLM form must not also set response_format, got:\n{req}"
        );
    }

    #[test]
    fn strict_schema_rejection_preserves_private_downgrade_evidence() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, _captured) = rt.block_on(spawn_mock(
            400,
            "Bad Request",
            "schema unsupported".to_string(),
        ));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let err = run_blocking(move || {
            crate::shared_runtime::block_on(async {
                client
                    .chat_completion_with_wire_outcome(
                        vec![("user".to_string(), "patch".to_string())],
                        RequestOutputForm::StrictJsonSchema {
                            name: "projection_patch".to_string(),
                            schema: serde_json::json!({ "type": "object" }),
                        },
                    )
                    .await
            })
        })
        .expect_err("a 400 is an error");
        assert_eq!(
            err.schema_rejection,
            Some(crate::llm::http_diag::SchemaRejection::Request)
        );
        assert_eq!(err.to_string(), "runtime/request_rejected");
    }

    #[test]
    fn json_object_mode_records_unconstrained_even_on_a_guaranteed_endpoint() {
        // ADR-0038 sub-decision 5's honesty requirement: the recorded grade is what
        // the request form ACHIEVED, not the route's declared ambition. A JSON-mode
        // call is `Unconstrained` regardless of what the endpoint could have done.
        use crate::llm::route::ConstrainedDecodingGrade;
        assert_eq!(
            RequestOutputForm::JsonObject
                .achieved_grade(ConstrainedDecodingGrade::GuaranteedConstrained),
            ConstrainedDecodingGrade::Unconstrained
        );
        assert_eq!(
            RequestOutputForm::StrictJsonSchema {
                name: "n".to_string(),
                schema: serde_json::json!({})
            }
            .achieved_grade(ConstrainedDecodingGrade::GuaranteedConstrained),
            ConstrainedDecodingGrade::GuaranteedConstrained
        );
    }

    #[test]
    fn extract_entities_redacts_provider_output_on_parse_failure() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        // Valid chat response, but the content is not valid ExtractionResult JSON.
        let provider_output =
            "not json at all with patient diagnosis and sk-provider-output-secret";
        let body = serde_json::json!({
            "choices": [{ "message": { "content": provider_output } }]
        })
        .to_string();
        let (base, _captured) = rt.block_on(spawn_mock(200, "OK", body));

        let client = ApiClient::new(config(&base, Some("sk-test")))
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
        let err = run_blocking(move || {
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
        .expect_err("malformed extraction JSON must be Err");
        assert_eq!(err, "runtime/invalid_response");
    }

    // ----- #717 part 2: the async client ----------------------------------

    /// Serves one canned raw reply per connection, in order, and records
    /// each request it read (head and body, as text).
    async fn spawn_recording(replies: Vec<String>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        tokio::spawn(async move {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let mut total = String::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => total.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                    let Some(end) = total.find("\r\n\r\n") else {
                        continue;
                    };
                    let declared = total[..end]
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if total.len() >= end + 4 + declared {
                        break;
                    }
                }
                recorded.lock().unwrap().push(total);
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), requests)
    }

    fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn completion_reply(content: &str) -> String {
        let body =
            serde_json::json!({ "choices": [{ "message": { "content": content } }] }).to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn chat_once(base: String) -> Result<String, String> {
        run_blocking(move || {
            let client = ApiClient::new(config(&base, Some("sk-test")))
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            crate::shared_runtime::block_on(
                client.chat_completion(vec![("user".into(), "hi".into())], false),
            )
        })
    }

    /// #717 part 2: the client is built, used and dropped on a runtime's only
    /// worker, as async code does. On master this panicked: the
    /// `reqwest::blocking` client's own runtime cannot be dropped "in a
    /// context where blocking is not allowed" (tokio blocking/shutdown.rs).
    #[test]
    fn a_request_from_inside_a_current_thread_runtime_completes() {
        crate::shared_runtime::run_on_one_worker(Duration::from_secs(20), false, || async {
            let (base, requests) = spawn_recording(vec![completion_reply("from one worker")]).await;
            let client = ApiClient::new(config(&base, Some("sk-test")))
                .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            let reply = client
                .chat_completion(vec![("user".into(), "hi".into())], false)
                .await;
            drop(client);
            assert_eq!(reply.as_deref(), Ok("from one worker"));
            assert_eq!(requests.lock().unwrap().len(), 1);
        });
    }

    /// #717 part 2: a loopback endpoint follows no redirect (#698), to
    /// another origin or its own; the 307 is the reply, and the other origin
    /// sees nothing.
    #[test]
    fn a_loopback_endpoint_follows_no_redirect() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (elsewhere, elsewhere_requests) =
            rt.block_on(spawn_recording(vec![completion_reply("elsewhere")]));
        let expected =
            HttpFailure::status(reqwest::StatusCode::TEMPORARY_REDIRECT, INFERENCE, true)
                .to_string();

        let (base, requests) = rt.block_on(spawn_recording(vec![redirect_to(&format!(
            "{elsewhere}/chat/completions"
        ))]));
        assert_eq!(chat_once(base), Err(expected.clone()));
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(elsewhere_requests.lock().unwrap().is_empty());

        let (base, requests) = rt.block_on(spawn_recording(vec![
            redirect_to("/moved/chat/completions"),
            completion_reply("moved"),
        ]));
        assert_eq!(chat_once(base), Err(expected));
        assert_eq!(requests.lock().unwrap().len(), 1);

        // Control: the other origin answers when it is asked.
        assert_eq!(chat_once(elsewhere).as_deref(), Ok("elsewhere"));
    }

    /// #717 part 2: a named endpoint (here `localhost`, which is not an IP
    /// loopback address) follows a redirect only within its own origin. The
    /// hop to another origin is refused before anything is sent, so the key
    /// never reaches it.
    ///
    /// Control: the same-origin hop is followed and carries the key, so the
    /// recorder would have seen it.
    #[test]
    fn a_named_endpoint_keeps_its_key_within_its_origin() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (elsewhere, elsewhere_requests) =
            rt.block_on(spawn_recording(vec![completion_reply("elsewhere")]));

        let (base, requests) = rt.block_on(spawn_recording(vec![redirect_to(&format!(
            "{elsewhere}/chat/completions"
        ))]));
        let named = base.replace("127.0.0.1", "localhost");
        assert_eq!(
            chat_once(named),
            Err(
                HttpFailure::status(reqwest::StatusCode::TEMPORARY_REDIRECT, INFERENCE, true,)
                    .to_string()
            )
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(elsewhere_requests.lock().unwrap().is_empty());

        let (base, requests) = rt.block_on(spawn_recording(vec![
            redirect_to("/moved/chat/completions"),
            completion_reply("moved"),
        ]));
        let named = base.replace("127.0.0.1", "localhost");
        assert_eq!(chat_once(named).as_deref(), Ok("moved"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].starts_with("POST /moved/chat/completions "),
            "{}",
            requests[1]
        );
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("\r\nauthorization: bearer sk-test\r\n"),
            "{}",
            requests[1]
        );
    }
}
