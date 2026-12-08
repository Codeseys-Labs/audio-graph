//! Route-resolved LLM providers (issue #698, ADR-0038).
//!
//! Each named route in [`crate::llm::route::LLM_ROUTES`] is served by one
//! adapter here, and every adapter implements the provider contract
//! [`audio_graph_provider_contract::llm::LlmProvider`]: blocking completion and
//! token streaming behind one async trait.
//!
//! - [`LocalLlamaLlm`]: the in-process llama.cpp actor (`llm-llama`). In a
//!   cloud-only build the engine slot can never hold an engine, so every call
//!   reports the engine's closed `unsupported` / not-loaded diagnostic.
//! - [`OpenAiCompatLlm`]: loopback Ollama / LM Studio / vLLM and remote OpenAI,
//!   Cerebras or SambaNova, all on the one admitted Chat Completions skin.
//! - [`OpenRouterLlm`]: OpenRouter, Chat Completions skin.
//! - [`BedrockLlm`]: AWS Bedrock `ConverseStream`. It reports
//!   `supports_blocking: false` and refuses a blocking call as `unsupported`.
//! - [`RetiredMistralRsLlm`]: the retired mistral.rs slot (#695), kept only so a
//!   persisted selection still resolves to a route that fails closed.
//!
//! Callers resolve ONE adapter for a route ([`resolve_stream_provider`] for a
//! streaming request, the executor's `SharedBackends::admit` for a job) and
//! call it. There is no list of adapters and no second attempt: a failed route
//! ends the call.
//!
//! Every content-bearing call mints a sealed `AuthorizedDispatch` from the
//! client's own content policy before anything is sent, so a blocked policy
//! fails closed before an HTTP connection is opened, and every call ends with
//! a `DataMovementReceipt`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use audio_graph_ipc_contract::model_id::ModelPlacement;
use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode as Code};
use audio_graph_provider_contract::llm::{
    LlmCallError, LlmCapabilities, LlmCompletion, LlmConstrainedDecoding, LlmEventStream,
    LlmFinishReason, LlmMessage, LlmOutputForm, LlmPrompt, LlmPromptCacheHint, LlmProvider,
    LlmReceiptTemplate, LlmRequest, LlmRole, LlmSamplingParams, LlmStreamEnd, LlmStreamItem,
    LlmTerminalStatus, cancelled_diagnostic, unsupported_diagnostic,
};
use audio_graph_provider_contract::{
    AuthorizedDispatch, DataClass, DataMovementReceipt, DispatchAdmission, EgressBoundary,
    PrivacyMode as ContractPrivacyMode, ProviderContentEgressPolicy as ContractPolicy, ProviderId,
    RouteId, RuntimeTransport, UsageReport, authorize_dispatch,
};
use futures_util::Stream;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::admission::{ClientSlot, SendRefused};
use crate::llm::engine::{
    ChatMessage, ChatOutcome, LlmChatParams, engine_failure, engine_not_loaded,
};
use crate::llm::http_diag::wire_attempts::AttemptHandoff;
use crate::llm::http_diag::{HttpFailure, INFERENCE, diagnostic};
use crate::llm::openrouter::{OpenRouterConfig, PromptCacheHint};
use crate::llm::route::{
    ConstrainedDecodingGrade, ReportedTokenUsage, RequestOutputForm, RouteDescriptor,
    TerminalStatus, WireOutcome, owned_model_id_for_place, resolve_route, route_for_api_endpoint,
    route_for_openrouter_policy,
};
use crate::llm::stream_contract::{
    FinishReason, StreamChatRequest, StreamContextMetadata, StreamParams, StreamUsage,
};
use crate::llm::streaming::{StreamRequest, TokenDelta};
use crate::llm::{ApiClient, ApiConfig, LlmEngine, LlmSlot, MistralRsEngine, OpenRouterClient};
use crate::settings::{AwsCredentialSource, LlmProvider as LlmSettings};

/// The data classes a knowledge-graph chat turn carries.
pub(crate) const CHAT_DATA_CLASSES: [DataClass; 2] = [DataClass::Prompts, DataClass::GraphContext];
/// The data classes an extraction call, or a projection with no notes
/// snapshot, carries.
pub(crate) const TRANSCRIPT_DATA_CLASSES: [DataClass; 2] =
    [DataClass::Prompts, DataClass::TranscriptText];

/// The data classes a projection call carries: the transcript, and `Notes`
/// when its prompt renders the live notes outline.
pub(crate) fn projection_data_classes(carries_notes: bool) -> Vec<DataClass> {
    let mut classes = TRANSCRIPT_DATA_CLASSES.to_vec();
    if carries_notes {
        classes.push(DataClass::Notes);
    }
    classes
}

/// The model id a local llama.cpp call records: the loaded file IS the
/// requested model, and the in-process engine has no wire to echo it.
pub(crate) const LOCAL_LLAMA_MODEL: &str = "loaded_local_llama";
pub(crate) const MISTRALRS_MODEL: &str = "loaded_mistralrs";

const IN_PROCESS: &str = "in_process";
const LOOPBACK_HTTP: &str = "loopback_http";
const CLOUD_HTTP: &str = "cloud_http";
const CLOUD_SDK: &str = "cloud_sdk";

// ---------------------------------------------------------------------------
// The app-side provider surface
// ---------------------------------------------------------------------------

/// What the app needs of a route's provider beyond the contract.
pub(crate) trait RoutedLlm: LlmProvider {
    /// The live route this adapter sends on, refined from its client config.
    fn route(&self) -> &'static RouteDescriptor;

    /// Mint the sealed proof for one content-bearing call on this adapter's
    /// live route, from the adapter's own content policy. A blocked policy
    /// fails here, before any request exists.
    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic>;

    /// Whether this adapter streams over OpenAI-compatible SSE.
    fn speaks_sse(&self) -> bool {
        false
    }

    /// The SSE request this adapter would send for `request`. `None` for an
    /// adapter that does not speak SSE.
    fn sse_request(
        &self,
        _request: &LlmRequest,
    ) -> Option<Result<StreamRequest, RuntimeDiagnostic>> {
        None
    }

    /// A knowledge-graph chat turn on this route.
    fn chat_request(
        &self,
        history: &[ChatMessage],
        graph_context: &str,
        sampling: LlmSamplingParams,
    ) -> Result<LlmRequest, RuntimeDiagnostic> {
        let auth = self.mint(&CHAT_DATA_CLASSES)?;
        Ok(LlmRequest::new(
            auth,
            LlmPrompt::GroundedChat {
                context: graph_context.to_string(),
                history: history.iter().map(llm_message).collect(),
            },
        )
        .with_sampling(sampling))
    }
}

// ---------------------------------------------------------------------------
// Admitted clients (snapshot isolation)
// ---------------------------------------------------------------------------

/// One HTTP client as it was when a job entered the executor.
pub(crate) enum AdmittedClient<T> {
    /// The job's copy. It remembers the slot it came from and asks it for
    /// leave before every transport attempt.
    Present(T),
    /// Not configured, or not the client this job's route sends through.
    Absent,
    /// A panic unwound through the shared slot's lock, leaving the client in a
    /// state nobody inspected.
    Poisoned,
}

/// What the executor needs of an HTTP client a job sends from.
pub(crate) trait JobClient: Clone {
    type Config;
    fn sends_as(
        &self,
        config: &Self::Config,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> bool;
    fn admitted_from(self, slot: ClientSlot<Self>) -> Self;
    fn leave_to_send(&self) -> Result<(), SendRefused>;
}

impl JobClient for ApiClient {
    type Config = ApiConfig;

    fn sends_as(
        &self,
        config: &ApiConfig,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> bool {
        ApiClient::sends_as(self, config, policy)
    }

    fn admitted_from(self, slot: ClientSlot<Self>) -> Self {
        ApiClient::admitted_from(self, slot)
    }

    fn leave_to_send(&self) -> Result<(), SendRefused> {
        ApiClient::leave_to_send(self)
    }
}

impl JobClient for OpenRouterClient {
    type Config = OpenRouterConfig;

    fn sends_as(
        &self,
        config: &OpenRouterConfig,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> bool {
        OpenRouterClient::sends_as(self, config, policy)
    }

    fn admitted_from(self, slot: ClientSlot<Self>) -> Self {
        OpenRouterClient::admitted_from(self, slot)
    }

    fn leave_to_send(&self) -> Result<(), SendRefused> {
        OpenRouterClient::leave_to_send(self)
    }
}

/// The client a caller's own gate approved: its config and content policy.
pub(crate) type ApprovedClient<T> = Option<(
    <T as JobClient>::Config,
    crate::asr::ProviderContentEgressPolicy,
)>;

impl<T: JobClient> AdmittedClient<T> {
    pub(crate) fn copy_of(slot: &ClientSlot<T>) -> Self {
        match slot.lock() {
            Ok(guard) => guard.as_ref().map_or(Self::Absent, |client| {
                Self::Present(client.clone().admitted_from(slot.clone()))
            }),
            Err(_) => Self::Poisoned,
        }
    }

    /// The job's copy, whether or not it may still send.
    pub(crate) fn copy(&self) -> Option<&T> {
        match self {
            Self::Present(client) => Some(client),
            Self::Absent | Self::Poisoned => None,
        }
    }

    /// The client the job entered with, while the app's slot still holds one
    /// that sends as it does.
    ///
    /// The job never sends from the slot's client. The slot is read to refuse:
    /// a save that tightened the routing or content policy while the job
    /// waited stops it here, as it did when the worker read the slot at
    /// dispatch. Asked here before a dial's route is stamped, and again by the
    /// client before each transport attempt of that dial.
    pub(crate) fn get(&self) -> Result<Option<&T>, SendRefused> {
        match self {
            Self::Present(client) => client.leave_to_send().map(|()| Some(client)),
            Self::Absent => Ok(None),
            Self::Poisoned => Err(SendRefused::Poisoned),
        }
    }

    /// Whether this copy is the client `approved` describes: an equal client,
    /// or none on both sides.
    pub(crate) fn is_approved(&self, approved: &ApprovedClient<T>) -> Result<(), SendRefused> {
        match (self, approved) {
            (Self::Poisoned, _) => Err(SendRefused::Poisoned),
            (Self::Present(client), Some((config, policy))) if client.sends_as(config, *policy) => {
                Ok(())
            }
            (Self::Absent, None) => Ok(()),
            _ => Err(SendRefused::Replaced),
        }
    }
}

/// The HTTP clients a caller's own gate approved: what the client cache would
/// hold for the settings that gate read, built by the function the cache is
/// synced with.
#[derive(Default)]
pub struct AdmittedClients {
    pub api: Option<(ApiConfig, crate::asr::ProviderContentEgressPolicy)>,
    pub openrouter: Option<(OpenRouterConfig, crate::asr::ProviderContentEgressPolicy)>,
}

/// Where an HTTP adapter's requests go.
pub(crate) enum HttpTarget<T: JobClient> {
    /// An executor job's admitted copy of the app's client.
    Admitted(AdmittedClient<T>),
    /// A streaming request's own settings snapshot. A blocking call on it
    /// builds its client on the blocking thread that sends.
    Request {
        config: T::Config,
        policy: crate::asr::ProviderContentEgressPolicy,
    },
}

/// The admitted client a blocking call sends from, or the closed reason it
/// may not: replaced by a save (`policy_blocked`), poisoned (`internal`), or
/// absent (`invalid_configuration`).
fn admitted_or_refused<T: JobClient>(client: &AdmittedClient<T>) -> Result<&T, RuntimeDiagnostic> {
    client
        .get()
        .map_err(|refused| executor_diagnostic(refused.report()))?
        .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))
}

/// A closed diagnostic for a failure detected outside any backend call.
pub(crate) fn executor_diagnostic(code: Code) -> RuntimeDiagnostic {
    diagnostic(
        code,
        audio_graph_ipc_contract::runtime_diagnostic::RuntimeDiagnosticContext::new(
            audio_graph_ipc_contract::runtime_diagnostic::RuntimeOperation::LanguageModelInference,
        ),
    )
}

fn is_policy_blocked(diagnostic: &RuntimeDiagnostic) -> bool {
    matches!(diagnostic, RuntimeDiagnostic::Runtime(d) if d.code == Code::PolicyBlocked)
}

// ---------------------------------------------------------------------------
// Minting
// ---------------------------------------------------------------------------

/// The contract privacy mode behind an app content policy. An allowing policy
/// is the BYOK-cloud mode by construction (`ProviderContentEgressPolicy::allow`).
///
/// The embedding routes read the mode of a dispatch through this too, so one
/// label means one mode in every modality.
pub(crate) fn contract_privacy_mode(policy: ContractPolicy) -> ContractPrivacyMode {
    match policy.privacy_mode() {
        "byok_cloud" => ContractPrivacyMode::ByokCloud,
        "cloud_disabled_readiness_only" => ContractPrivacyMode::CloudDisabledReadinessOnly,
        "org_promotion" | "org_sync" => ContractPrivacyMode::OrgSync,
        _ => ContractPrivacyMode::LocalOnly,
    }
}

/// Mint one dispatch proof for `route`.
///
/// `route_enabled` is `true` because every caller reached this behind the
/// ADR-0033 start gate: an executor job through
/// [`crate::llm::route::authorize_route_dispatch`], a streaming request through
/// `commands::enforce_chat_provider_start`. The proof adds the egress and
/// privacy checks at the write boundary on top of that gate, not instead of it.
fn mint_for(
    route: &'static RouteDescriptor,
    egress: EgressBoundary,
    transport: RuntimeTransport,
    policy: ContractPolicy,
    data_classes: &[DataClass],
) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
    authorize_dispatch(DispatchAdmission {
        route_id: RouteId(route.id),
        provider_id: ProviderId(route.provider_id),
        egress,
        route_enabled: true,
        privacy_mode: contract_privacy_mode(policy),
        egress_policy: policy,
        operation: audio_graph_provider_contract::llm::LLM_OPERATION,
        transport,
        data_classes: data_classes.to_vec(),
    })
}

/// In-process inference moves nothing off the process, so its proof carries
/// an allowing policy whatever the session's cloud-transfer mode is.
fn in_process_policy() -> ContractPolicy {
    ContractPolicy::allow("local_in_process")
}

/// Egress boundary of an OpenAI-compatible endpoint.
///
/// `LoopbackEndpoint` is minted only for an IP-literal loopback host: nothing
/// is resolved, and the loopback clients send with no proxy and follow no
/// redirect ([`crate::llm::http_diag::loopback_async_builder`]). A hostname,
/// `localhost` included, is `Cloud`: it stays behind the cloud content policy
/// and fails closed as `policy_blocked` where that policy blocks.
fn http_egress(endpoint: &str) -> EgressBoundary {
    if crate::settings::endpoint_is_ip_loopback(endpoint) {
        EgressBoundary::LoopbackEndpoint
    } else {
        EgressBoundary::Cloud
    }
}

fn endpoint_class(egress: EgressBoundary) -> &'static str {
    match egress {
        EgressBoundary::LocalInProcess => IN_PROCESS,
        EgressBoundary::LoopbackEndpoint => LOOPBACK_HTTP,
        EgressBoundary::Cloud => CLOUD_HTTP,
    }
}

fn grade(grade: ConstrainedDecodingGrade) -> LlmConstrainedDecoding {
    match grade {
        ConstrainedDecodingGrade::GuaranteedConstrained => {
            LlmConstrainedDecoding::GuaranteedConstrained
        }
        ConstrainedDecodingGrade::AdvertisedHint => LlmConstrainedDecoding::AdvertisedHint,
        ConstrainedDecodingGrade::Unconstrained => LlmConstrainedDecoding::Unconstrained,
    }
}

fn terminal_status(status: TerminalStatus) -> LlmTerminalStatus {
    match status {
        TerminalStatus::Completed => LlmTerminalStatus::Completed,
        TerminalStatus::Truncated => LlmTerminalStatus::Truncated,
        TerminalStatus::Refused => LlmTerminalStatus::Refused,
        TerminalStatus::Failed => LlmTerminalStatus::Failed,
        TerminalStatus::TransportLost => LlmTerminalStatus::TransportLost,
    }
}

pub(crate) fn finish_reason(reason: FinishReason) -> LlmFinishReason {
    match reason {
        FinishReason::Stop => LlmFinishReason::Stop,
        FinishReason::Length => LlmFinishReason::Length,
        FinishReason::ContentFilter => LlmFinishReason::ContentFilter,
        FinishReason::ToolCalls => LlmFinishReason::ToolCalls,
        FinishReason::Error => LlmFinishReason::Error,
        FinishReason::Unknown => LlmFinishReason::Unknown,
    }
}

fn capabilities_for(
    route: &'static RouteDescriptor,
    egress: EgressBoundary,
    supports_blocking: bool,
    accepts_caller_messages: bool,
) -> LlmCapabilities {
    LlmCapabilities {
        route_id: RouteId(route.id),
        provider_id: ProviderId(route.provider_id),
        egress,
        supports_blocking,
        supports_streaming: true,
        supports_cancellation: true,
        accepts_caller_messages,
        constrained_decoding: grade(route.capability.constrained_decoding),
        max_context_tokens: route.capability.max_context_tokens,
        max_completion_tokens: route.capability.max_completion_tokens,
    }
}

// ---------------------------------------------------------------------------
// Usage and receipts
// ---------------------------------------------------------------------------

/// A wire usage block as a contract usage report. OpenAI-compatible replies
/// report cache reads as `prompt_tokens_details.cached_tokens`; none of the
/// admitted wire skins reports cache writes, so that stays unknown.
pub(crate) fn usage_from_wire(usage: Option<ReportedTokenUsage>) -> UsageReport {
    let Some(usage) = usage else {
        return UsageReport::default();
    };
    UsageReport {
        input_tokens: usage.input.map(u64::from),
        output_tokens: usage.output.map(u64::from),
        total_tokens: usage.total.map(u64::from),
        cache_read_tokens: usage.cached_input.map(u64::from),
        ..UsageReport::default()
    }
}

pub(crate) fn usage_from_stream(usage: &StreamUsage) -> UsageReport {
    UsageReport {
        input_tokens: usage.prompt_tokens.map(u64::from),
        output_tokens: usage.completion_tokens.map(u64::from),
        total_tokens: usage.total_tokens.map(u64::from),
        ..UsageReport::default()
    }
}

pub(crate) fn stream_usage_from_report(usage: &UsageReport) -> StreamUsage {
    let narrow = |count: Option<u64>| count.and_then(|count| u32::try_from(count).ok());
    StreamUsage {
        prompt_tokens: narrow(usage.input_tokens),
        completion_tokens: narrow(usage.output_tokens),
        total_tokens: narrow(usage.total_tokens),
    }
}

fn local_usage(total_tokens: u32) -> UsageReport {
    UsageReport {
        total_tokens: Some(u64::from(total_tokens)),
        ..UsageReport::default()
    }
}

/// The receipt of a call refused before any proof was minted for it (a
/// blocked content policy, a refused route): nothing was sent, and no data
/// class was authorized to move.
pub(crate) fn unminted_receipt(
    capabilities: &LlmCapabilities,
    diagnostic: RuntimeDiagnostic,
) -> DataMovementReceipt {
    let placement = match capabilities.egress {
        EgressBoundary::LocalInProcess | EgressBoundary::LoopbackEndpoint => ModelPlacement::Local,
        EgressBoundary::Cloud => ModelPlacement::Remote,
    };
    LlmReceiptTemplate::unminted(
        capabilities.route_id,
        capabilities.provider_id,
        endpoint_class(capabilities.egress),
        capabilities.egress,
        None,
        placement,
    )
    .not_sent(diagnostic)
}

/// Emit one call's receipt. Content-free: identifiers, the egress boundary,
/// counts and a closed diagnostic code. Model names stay out of the log.
pub(crate) fn record_receipt(receipt: &DataMovementReceipt) {
    log::debug!(
        "llm receipt route={} provider={} endpoint={} egress={:?} identity={:?} placement={:?} \
         classes={} input={:?} output={:?} total={:?} cache_read={:?} cache_write={:?} terminal={}",
        receipt.route_id,
        receipt.provider_id,
        receipt.endpoint_class,
        receipt.egress,
        receipt.model_identity_source,
        receipt.model_placement,
        receipt.data_classes.len(),
        receipt.usage.input_tokens,
        receipt.usage.output_tokens,
        receipt.usage.total_tokens,
        receipt.usage.cache_read_tokens,
        receipt.usage.cache_write_tokens,
        receipt
            .terminal_diagnostic
            .as_ref()
            .map_or_else(|| "none".to_string(), ToString::to_string),
    );
    #[cfg(test)]
    probe_record(receipt);
}

/// Run one HTTP call and build its receipt. The call is counted as sent when
/// the client handed at least one request to the transport during it, which
/// is the client's own report; a call refused or failed before that moved
/// nothing.
///
/// A call can hold more than one wire attempt: an OpenRouter transient retry,
/// a vLLM structured-output request resent in JSON mode, a same-origin
/// redirect hop, or a resend of a request an HTTP/2 server refused. Each
/// earlier attempt the client reports through
/// [`crate::llm::http_diag::wire_attempts`] is recorded here as its own sent
/// receipt, with its closed diagnostic; the returned receipt is the final
/// attempt's, for the caller to record, and the final attempt counts as sent
/// only on its own evidence: an earlier attempt's send does not carry over
/// to a retry that was refused before it reached the transport.
pub(super) fn metered<T>(
    template: &LlmReceiptTemplate,
    requests_sent: &dyn Fn() -> u64,
    call: impl FnOnce() -> Result<T, HttpFailure>,
    evidence: impl Fn(&T) -> (Option<String>, UsageReport),
) -> (Result<T, HttpFailure>, DataMovementReceipt) {
    let before = requests_sent();
    let (result, observed) = crate::llm::http_diag::wire_attempts::observe_with(None, call);
    finish_metering(
        template,
        result,
        observed,
        requests_sent() > before,
        evidence,
    )
}

fn finish_metering<T>(
    template: &LlmReceiptTemplate,
    result: Result<T, HttpFailure>,
    observed: crate::llm::http_diag::wire_attempts::Observed,
    counter_advanced: bool,
    evidence: impl Fn(&T) -> (Option<String>, UsageReport),
) -> (Result<T, HttpFailure>, DataMovementReceipt) {
    let single_attempt = observed.earlier.is_empty();
    for (diagnostic, usage) in observed.earlier {
        record_receipt(&template.sent(None, usage_from_wire(usage), diagnostic));
    }
    // The client's own counter still backs a single-attempt call, so a send
    // reported only there is never lost.
    let sent = observed.final_sent || (single_attempt && counter_advanced);
    let receipt = match &result {
        Ok(value) => {
            let (served_model, usage) = evidence(value);
            template.sent(served_model, usage, None)
        }
        Err(failure) if sent => template.sent(
            None,
            usage_from_wire(failure.usage),
            Some(failure.diagnostic.clone()),
        ),
        Err(failure) => template.not_sent(failure.diagnostic.clone()),
    };
    (result, receipt)
}

/// The evidence a wire outcome carries for a receipt.
pub(crate) fn wire_evidence(
    (_, _, wire): &(String, u32, WireOutcome),
) -> (Option<String>, UsageReport) {
    (wire.served_model.clone(), usage_from_wire(wire.usage))
}

/// `total` is the client's typed `usage.total_tokens` (0 when the reply
/// omitted it). The wire usage is a separate best-effort read that can fail
/// on an unrelated malformed member; when it lost the total, the completion
/// still reports the typed one. The receipt keeps the best-effort read as is.
fn completion_from_wire(
    (text, total, wire): (String, u32, WireOutcome),
    receipt: DataMovementReceipt,
) -> LlmCompletion {
    let mut usage = usage_from_wire(wire.usage);
    if usage.total_tokens.is_none() && total > 0 {
        usage.total_tokens = Some(u64::from(total));
    }
    LlmCompletion {
        text,
        terminal_status: terminal_status(wire.terminal_status),
        // Blocking clients normalize the provider's reason into the terminal
        // status; the raw token is not kept.
        finish_reason: None,
        constrained_decoding: grade(wire.constrained_decoding),
        served_upstream_provider: wire.served_upstream_provider,
        usage,
        receipt,
    }
}

fn refusal(template: &LlmReceiptTemplate, diagnostic: RuntimeDiagnostic) -> LlmCallError {
    LlmCallError {
        receipt: Box::new(template.not_sent(diagnostic.clone())),
        diagnostic,
    }
}

// ---------------------------------------------------------------------------
// Prompt rendering
// ---------------------------------------------------------------------------

fn llm_role(role: &str) -> LlmRole {
    match role {
        "system" => LlmRole::System,
        "assistant" => LlmRole::Assistant,
        _ => LlmRole::User,
    }
}

pub(crate) fn llm_message(message: &ChatMessage) -> LlmMessage {
    LlmMessage {
        role: llm_role(&message.role),
        content: message.content.clone(),
    }
}

fn chat_message(message: &LlmMessage) -> ChatMessage {
    ChatMessage {
        role: message.role.as_str().to_string(),
        content: message.content.clone(),
    }
}

fn chat_messages(messages: &[LlmMessage]) -> Vec<ChatMessage> {
    messages.iter().map(chat_message).collect()
}

/// The system prompt an OpenAI-compatible adapter renders a grounded chat
/// turn's context into. The blocking clients and the SSE request builder
/// share it, so blocking and streaming replies stay comparable.
pub(crate) fn knowledge_graph_system_prompt(graph_context: &str) -> String {
    format!(
        "You are a knowledge graph assistant analyzing a live audio conversation. \
         Here is the current knowledge graph context:\n\n{}\n\n\
         Answer the user's question about the conversation, people, topics, or relationships discussed.",
        graph_context
    )
}

/// `(role, content)` pairs for an OpenAI-compatible wire request.
fn http_tuples(prompt: &LlmPrompt) -> Vec<(String, String)> {
    match prompt {
        LlmPrompt::Messages(messages) => messages
            .iter()
            .map(|m| (m.role.as_str().to_string(), m.content.clone()))
            .collect(),
        LlmPrompt::GroundedChat { context, history } => {
            let mut tuples = vec![("system".to_string(), knowledge_graph_system_prompt(context))];
            tuples.extend(
                history
                    .iter()
                    .map(|m| (m.role.as_str().to_string(), m.content.clone())),
            );
            tuples
        }
    }
}

/// The JSON `messages` array of an SSE request.
fn http_messages_json(prompt: &LlmPrompt) -> Vec<serde_json::Value> {
    match prompt {
        LlmPrompt::GroundedChat { context, history } => {
            crate::llm::streaming::build_messages(&chat_messages(history), context)
        }
        LlmPrompt::Messages(messages) => messages
            .iter()
            .map(|m| serde_json::json!({ "role": m.role.as_str(), "content": m.content }))
            .collect(),
    }
}

/// The wire request form for a contract output form. A schema that is not
/// JSON is the caller's configuration fault and fails closed.
fn request_output_form(form: &LlmOutputForm) -> Result<RequestOutputForm, RuntimeDiagnostic> {
    let parse = |schema: &str| {
        serde_json::from_str(schema).map_err(|_| executor_diagnostic(Code::InvalidConfiguration))
    };
    Ok(match form {
        LlmOutputForm::Unconstrained => RequestOutputForm::Unconstrained,
        LlmOutputForm::JsonObject => RequestOutputForm::JsonObject,
        LlmOutputForm::StrictJsonSchema { name, schema_json } => {
            RequestOutputForm::StrictJsonSchema {
                name: name.clone(),
                schema: parse(schema_json)?,
            }
        }
        LlmOutputForm::VllmStructuredOutputs { schema_json } => {
            RequestOutputForm::VllmStructuredOutputs {
                schema: parse(schema_json)?,
            }
        }
    })
}

fn cache_hint(hint: &Option<LlmPromptCacheHint>) -> Option<PromptCacheHint> {
    hint.as_ref().map(|hint| PromptCacheHint {
        cache_breakpoint_message_index: hint.cache_breakpoint_message_index,
        cache_key: hint.cache_key.clone(),
    })
}

/// A request asking for sampling other than the sending client's own, which a
/// snapshot-isolated client cannot honour (its config is what was admitted).
fn sampling_conflicts(sampling: LlmSamplingParams, max_tokens: u32, temperature: f32) -> bool {
    sampling
        .max_tokens
        .is_some_and(|requested| requested != max_tokens)
        || sampling
            .temperature
            .is_some_and(|requested| requested != temperature)
}

// ---------------------------------------------------------------------------
// Blocking work on an async surface
// ---------------------------------------------------------------------------

/// Why a blocking call produced no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockingAbandoned {
    /// The caller's token was cancelled. `started` is whether the work had
    /// begun on its thread, and so may have sent a request; work cancelled
    /// while it still waited for a thread never ran and sent nothing.
    Cancelled { started: bool },
    /// The blocking task panicked; its payload is not kept.
    Panicked,
}

/// The work has not begun on a blocking thread.
const WORK_QUEUED: u8 = 0;
/// The work began, and nothing can stop it from sending.
const WORK_STARTED: u8 = 1;
/// The work was abandoned before it began; it never will.
const WORK_ABANDONED: u8 = 2;

/// Settle whether work started before the caller stopped waiting, for both a
/// blocking inference worker and an independently running HTTP task.
#[derive(Clone)]
struct WorkPermit {
    cancel: CancellationToken,
    state: Arc<AtomicU8>,
}

impl WorkPermit {
    fn new(cancel: &CancellationToken) -> Self {
        Self {
            cancel: cancel.clone(),
            state: Arc::new(AtomicU8::new(WORK_QUEUED)),
        }
    }

    fn begin(&self) -> bool {
        !self.cancel.is_cancelled()
            && self
                .state
                .compare_exchange(
                    WORK_QUEUED,
                    WORK_STARTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
    }

    async fn wait<T: Send + 'static>(
        &self,
        task: &mut crate::worker_group::OwnedTask<Option<T>>,
    ) -> Result<T, BlockingAbandoned> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                let started = self.state
                    .compare_exchange(WORK_QUEUED, WORK_ABANDONED, Ordering::AcqRel, Ordering::Acquire)
                    .is_err_and(|now| now == WORK_STARTED);
                Err(BlockingAbandoned::Cancelled { started })
            }
            joined = task => match joined {
                Ok(Some(value)) => Ok(value),
                Ok(None) => Err(BlockingAbandoned::Cancelled { started: false }),
                Err(_) => Err(BlockingAbandoned::Panicked),
            },
        }
    }
}

/// Run blocking work for an async caller.
///
/// Inside a tokio runtime the work moves to the blocking pool and the caller
/// stops waiting when `cancel` fires: the in-flight request is abandoned and
/// its result discarded. Outside one (the executor's own worker thread) the
/// work runs inline, where nothing could interrupt it anyway.
///
/// The token is read again on the blocking thread, as the first thing the
/// closure does: a cancel that lands while the work waits for a pool thread
/// stops it before it builds a client, sends a request or runs inference.
/// The worker and the caller settle once, through one atomic state, whether
/// the work started, so a cancelled call reports `started` truthfully.
pub(crate) async fn run_blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, BlockingAbandoned> {
    let not_started = BlockingAbandoned::Cancelled { started: false };
    if cancel.is_cancelled() {
        return Err(not_started);
    }
    let permit = WorkPermit::new(cancel);
    let worker = permit.clone();
    let guarded = move || worker.begin().then(work);
    match tokio::runtime::Handle::try_current() {
        Ok(_) => {
            permit
                .wait(&mut crate::worker_group::OwnedTask::spawn_blocking(guarded))
                .await
        }
        Err(_) => guarded().ok_or(not_started),
    }
}

#[derive(Clone, Copy)]
enum HttpCaller {
    Executor,
    Task,
}

/// Keep in-flight HTTP independent of caller cancellation. Only the synchronous
/// executor waits on its OS thread. Tokio callers leave its blocking pool
/// available for DNS while the HTTP task awaits the network.
async fn run_http<F: Future<Output = HttpReply> + Send + 'static>(
    cancel: &CancellationToken,
    template: &LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    work: impl FnOnce(HttpCaller, Arc<AttemptHandoff>) -> F + Send + 'static,
) -> Result<LlmCompletion, LlmCallError> {
    let permit = WorkPermit::new(cancel);
    let handoff = Arc::new(AttemptHandoff::default());
    // Keep a ready result alive until finish_blocking settles a simultaneous
    // token cancellation. Dropping the entire future instead releases the
    // result receiver, so the uncollected receipt can record the wire outcome.
    let mut task;
    let outcome = match tokio::runtime::Handle::try_current() {
        Ok(_) => {
            let worker = permit.clone();
            let attempts = handoff.clone();
            task = crate::worker_group::OwnedTask::spawn(async move {
                if worker.begin() {
                    Some(work(HttpCaller::Task, attempts).await)
                } else {
                    None
                }
            });
            permit.wait(&mut task).await
        }
        Err(_) if permit.begin() => Ok(crate::shared_runtime::block_on(work(
            HttpCaller::Executor,
            handoff.clone(),
        ))),
        Err(_) => Err(BlockingAbandoned::Cancelled { started: false }),
    };
    finish_blocking(template, auth, &handoff, outcome)
}

/// Drive a future to completion on the current (non-async) thread.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(std::thread::Thread);
    impl std::task::Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Arc::new(ThreadWaker(std::thread::current())).into();
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        std::thread::park();
    }
}

/// A sent receipt travels with the worker's result until the waiting caller
/// takes it. Dropping the receiver before or after delivery runs the same
/// fallback, including when a completed result was never polled.
struct HttpReceipt {
    receipt: Option<DataMovementReceipt>,
    sent_attempt: Option<Arc<AttemptHandoff>>,
}

impl HttpReceipt {
    fn take(mut self) -> DataMovementReceipt {
        self.receipt.take().expect("HTTP receipt collected once")
    }
}

impl Drop for HttpReceipt {
    fn drop(&mut self) {
        if let (Some(receipt), Some(attempt)) = (&self.receipt, &self.sent_attempt)
            && !attempt.final_claimed()
        {
            record_receipt(receipt);
        }
    }
}

type HttpReply = (Result<(String, u32, WireOutcome), HttpFailure>, HttpReceipt);

async fn metered_http(
    caller: HttpCaller,
    template: &LlmReceiptTemplate,
    handoff: &Arc<AttemptHandoff>,
    call: impl Future<Output = Result<(String, u32, WireOutcome), HttpFailure>>,
) -> HttpReply {
    let (result, observed) =
        crate::llm::http_diag::wire_attempts::observe_async(handoff.clone(), call).await;
    let result = match (result, caller) {
        (Ok(result), _) => result,
        (Err(payload), HttpCaller::Executor) => {
            crate::llm::http_diag::wire_attempts::resume_unwind(observed, payload)
        }
        (Err(_), HttpCaller::Task) => Err(HttpFailure::new(Code::Internal, INFERENCE)),
    };
    // Each send and retry reports into this task's observation. A shared
    // client's counter can advance for a concurrent call on the same client.
    let sent_attempt = observed.final_sent.then(|| handoff.clone());
    let (result, receipt) = finish_metering(template, result, observed, false, wire_evidence);
    (
        result,
        HttpReceipt {
            receipt: Some(receipt),
            sent_attempt,
        },
    )
}

/// Finish a blocking call's result into the contract's shape. `handoff` is
/// the one the call's worker metered its attempts through.
fn finish_blocking(
    template: &LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    handoff: &AttemptHandoff,
    outcome: Result<HttpReply, BlockingAbandoned>,
) -> Result<LlmCompletion, LlmCallError> {
    match outcome {
        Ok((Ok(wire), receipt)) => Ok(completion_from_wire(wire, receipt.take())),
        Ok((Err(failure), receipt)) => Err(LlmCallError {
            diagnostic: failure.diagnostic,
            receipt: Box::new(receipt.take()),
        }),
        // An attempt in flight may already have put the request on the
        // wire; positive-evidence bias (ADR-0034) records it as sent, here,
        // and the worker records it no more. Work cancelled while it waited
        // for a thread never ran, and a cancel between attempts (in a retry's
        // backoff, say) stops one not yet sent: nothing moved for it, and
        // each earlier attempt keeps the one receipt the worker records.
        Err(BlockingAbandoned::Cancelled { started }) => {
            let diagnostic = cancelled_diagnostic(auth);
            let claimed = handoff.abandon();
            let receipt = if started && claimed {
                template.sent(None, UsageReport::default(), Some(diagnostic.clone()))
            } else {
                template.not_sent(diagnostic.clone())
            };
            Err(LlmCallError {
                receipt: Box::new(receipt),
                diagnostic,
            })
        }
        Err(BlockingAbandoned::Panicked) => {
            let diagnostic = executor_diagnostic(Code::Internal);
            Err(LlmCallError {
                receipt: Box::new(template.sent(
                    None,
                    UsageReport::default(),
                    Some(diagnostic.clone()),
                )),
                diagnostic,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Streams
// ---------------------------------------------------------------------------

/// A token stream driven by its producer future inside `poll_next`.
///
/// The producer writes the legacy [`TokenDelta`] frames each provider path
/// already emits; this maps them to contract items and finishes the terminal
/// with the call's receipt. The producer runs only while the stream is
/// polled, so dropping the stream drops the in-flight request with it.
///
/// A stream its consumer drops before the terminal still ends with exactly
/// one receipt: [`Drop`] records it as cancelled, sent once the work is under
/// way (positive-evidence bias, ADR-0034), not sent when it never was. Work
/// is under way once the producer has been polled, or from the start for a
/// stream whose work an engine accepted before the stream was returned. An
/// SSE producer reports its own evidence instead: its work is under way once
/// it entered its send, so a cancel before that moved nothing.
struct ProducerStream {
    producer: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    frames: mpsc::Receiver<TokenDelta>,
    template: LlmReceiptTemplate,
    /// The closed diagnostic a cancelled end records on its receipt.
    cancelled: RuntimeDiagnostic,
    forwarded: String,
    /// Whether the call's work may be under way: the producer has been
    /// polled, so a request may have left, or an engine already accepted it.
    moving: bool,
    /// For a producer that reports it, whether it entered its send. That,
    /// and not a poll, is then the evidence a request may have left.
    entered_send: Option<Arc<std::sync::atomic::AtomicBool>>,
    finished: bool,
}

/// A stream whose work starts when it is first polled.
fn producer_stream(
    template: LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    producer: impl FnOnce(mpsc::Sender<TokenDelta>) -> Pin<Box<dyn Future<Output = ()> + Send>>,
) -> LlmEventStream {
    producer_stream_from(template, auth, false, producer)
}

fn producer_stream_from(
    template: LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    already_moving: bool,
    producer: impl FnOnce(mpsc::Sender<TokenDelta>) -> Pin<Box<dyn Future<Output = ()> + Send>>,
) -> LlmEventStream {
    producer_stream_with(template, auth, already_moving, None, producer)
}

/// An SSE stream: its request may have left once its producer entered the
/// send, and not before (#773 review). A stream cancelled before that moved
/// nothing, however often it was polled.
fn sse_stream(
    template: LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    request: StreamRequest,
    cancel: CancellationToken,
) -> LlmEventStream {
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let producer_entered = entered.clone();
    producer_stream_with(template, auth, false, Some(entered), move |tx| {
        Box::pin(crate::llm::streaming::run_sse_stream(
            request,
            tx,
            cancel,
            StreamContextMetadata::default(),
            producer_entered,
        ))
    })
}

fn producer_stream_with(
    template: LlmReceiptTemplate,
    auth: &AuthorizedDispatch,
    already_moving: bool,
    entered_send: Option<Arc<std::sync::atomic::AtomicBool>>,
    producer: impl FnOnce(mpsc::Sender<TokenDelta>) -> Pin<Box<dyn Future<Output = ()> + Send>>,
) -> LlmEventStream {
    let (tx, frames) = mpsc::channel(64);
    Box::pin(ProducerStream {
        producer: Some(producer(tx)),
        frames,
        template,
        cancelled: cancelled_diagnostic(auth),
        forwarded: String::new(),
        moving: already_moving,
        entered_send,
        finished: false,
    })
}

impl Drop for ProducerStream {
    fn drop(&mut self) {
        if self.finished {
            // The terminal carried this call's receipt to the consumer.
            return;
        }
        let receipt = if self.may_have_moved() {
            self.template
                .sent(None, UsageReport::default(), Some(self.cancelled.clone()))
        } else {
            self.template.not_sent(self.cancelled.clone())
        };
        record_receipt(&receipt);
    }
}

impl ProducerStream {
    /// Whether the call's work may be under way: by the producer's own
    /// report of its send where it gives one, else by a poll or an engine's
    /// acceptance.
    fn may_have_moved(&self) -> bool {
        match &self.entered_send {
            Some(entered) => entered.load(std::sync::atomic::Ordering::Acquire),
            None => self.moving,
        }
    }

    fn terminal(
        &mut self,
        end: LlmStreamEnd,
        full_text: String,
        usage: Option<StreamUsage>,
    ) -> LlmStreamItem {
        self.finished = true;
        self.producer = None;
        let usage = usage.as_ref().map(usage_from_stream);
        let terminal_diagnostic = match &end {
            LlmStreamEnd::Failed(diagnostic) => Some(diagnostic.clone()),
            // The same closed code a cancelled blocking call records.
            LlmStreamEnd::Cancelled => Some(self.cancelled.clone()),
            LlmStreamEnd::Done { .. } => None,
        };
        // A content-policy refusal is only ever raised by a producer's gate
        // before it builds a request, so a stream that ends on one with no
        // output moved nothing. Any other end may follow a send:
        // positive-evidence bias (ADR-0034) records it as sent.
        // A producer that reports its send and never entered it moved
        // nothing either, whatever ended it: a cancel before the send.
        let receipt = match terminal_diagnostic {
            Some(diagnostic)
                if !self.may_have_moved()
                    || (is_policy_blocked(&diagnostic)
                        && full_text.is_empty()
                        && self.forwarded.is_empty()) =>
            {
                self.template.not_sent(diagnostic)
            }
            terminal_diagnostic => {
                self.template
                    .sent(None, usage.clone().unwrap_or_default(), terminal_diagnostic)
            }
        };
        LlmStreamItem::Terminal {
            end,
            full_text,
            usage,
            receipt: Box::new(receipt),
        }
    }

    fn item(&mut self, frame: TokenDelta) -> LlmStreamItem {
        match frame {
            TokenDelta::Delta {
                content,
                finish_reason: reason,
            } => {
                self.forwarded.push_str(&content);
                LlmStreamItem::Delta {
                    content,
                    finish_reason: reason
                        .as_deref()
                        .map(|reason| finish_reason(FinishReason::from_provider(reason))),
                }
            }
            TokenDelta::Done {
                full_text,
                usage,
                finish_reason: reason,
            } => self.terminal(
                LlmStreamEnd::Done {
                    finish_reason: finish_reason(FinishReason::from_provider(&reason)),
                },
                full_text,
                usage,
            ),
            TokenDelta::Error {
                diagnostic,
                full_text,
            } => self.terminal(LlmStreamEnd::Failed(diagnostic), full_text, None),
            TokenDelta::Cancelled { full_text } => {
                self.terminal(LlmStreamEnd::Cancelled, full_text, None)
            }
        }
    }
}

impl Stream for ProducerStream {
    type Item = LlmStreamItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<LlmStreamItem>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        if let Some(producer) = this.producer.as_mut() {
            this.moving = true;
            if producer.as_mut().poll(cx).is_ready() {
                this.producer = None;
            }
        }
        match this.frames.poll_recv(cx) {
            Poll::Ready(Some(frame)) => Poll::Ready(Some(this.item(frame))),
            // Every producer sends a terminal; one that ended without it is
            // reported as an internal failure rather than a silent end.
            Poll::Ready(None) => {
                let forwarded = std::mem::take(&mut this.forwarded);
                Poll::Ready(Some(this.terminal(
                    LlmStreamEnd::Failed(engine_failure(Code::Internal)),
                    forwarded,
                    None,
                )))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

fn stream_params(sampling: LlmSamplingParams, fallback: StreamParams) -> StreamParams {
    StreamParams {
        max_tokens: sampling.max_tokens.unwrap_or(fallback.max_tokens),
        temperature: sampling.temperature.unwrap_or(fallback.temperature),
    }
}

// ---------------------------------------------------------------------------
// Local llama.cpp
// ---------------------------------------------------------------------------

/// The in-process llama.cpp route (`route.local_llama`).
pub(crate) struct LocalLlamaLlm {
    /// `None` when the caller passed no engine handle with a stream request.
    pub(crate) engine: Option<Arc<Mutex<LlmSlot>>>,
}

impl LocalLlamaLlm {
    pub(crate) fn new(engine: Arc<Mutex<LlmSlot>>) -> Self {
        Self {
            engine: Some(engine),
        }
    }

    fn template(auth: &AuthorizedDispatch) -> LlmReceiptTemplate {
        LlmReceiptTemplate::from_dispatch(
            auth,
            IN_PROCESS,
            Some(LOCAL_LLAMA_MODEL.to_string()),
            Some(ModelPlacement::Local),
        )
    }

    /// The loaded engine, or the closed reason there is none.
    async fn loaded(
        &self,
        cancel: &CancellationToken,
        auth: &AuthorizedDispatch,
    ) -> Result<LlmEngine, RuntimeDiagnostic> {
        if cancel.is_cancelled() {
            return Err(cancelled_diagnostic(auth));
        }
        let Some(slot) = &self.engine else {
            return Err(engine_failure(Code::Internal));
        };
        #[cfg(feature = "llm-llama")]
        {
            if let Ok(guard) = slot.try_lock()
                && let Some(engine) = guard.resident.as_ref()
                && let Ok(engine) = engine.pinned()
            {
                return Ok(engine);
            }
            let slot = slot.clone();
            let checked = cancel.clone();
            let cancelled = cancelled_diagnostic(auth);
            run_blocking(cancel, move || {
                let mut slot = slot.lock().map_err(|_| engine_failure(Code::Internal))?;
                if checked.is_cancelled() {
                    return Err(cancelled);
                }
                slot.load(None, false)
            })
            .await
            .map_err(|why| match why {
                BlockingAbandoned::Cancelled { .. } => cancelled_diagnostic(auth),
                BlockingAbandoned::Panicked => engine_failure(Code::Internal),
            })?
        }
        #[cfg(not(feature = "llm-llama"))]
        match slot.lock() {
            Ok(guard) => guard
                .resident
                .as_ref()
                .filter(|engine| engine.is_loaded())
                .cloned()
                .ok_or_else(engine_not_loaded),
            Err(_) => Err(engine_failure(Code::Internal)),
        }
    }
}

/// The grounded chat turn an in-process engine renders into its own chat
/// template, or `None` for caller-rendered messages: the engine adds its own
/// system preamble and would drop a caller's `System` message, so it reports
/// `accepts_caller_messages: false` and refuses them as `unsupported`.
fn grounded_turn(prompt: LlmPrompt) -> Option<(Vec<ChatMessage>, String)> {
    match prompt {
        LlmPrompt::GroundedChat { context, history } => Some((chat_messages(&history), context)),
        LlmPrompt::Messages(_) => None,
    }
}

#[async_trait]
impl LlmProvider for LocalLlamaLlm {
    fn capabilities(&self) -> LlmCapabilities {
        capabilities_for(self.route(), EgressBoundary::LocalInProcess, true, false)
    }

    async fn complete(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError> {
        let template = Self::template(&request.auth);
        if cancel.is_cancelled() {
            return Err(refusal(&template, cancelled_diagnostic(&request.auth)));
        }
        let Some((history, context)) = grounded_turn(request.prompt) else {
            return Err(refusal(&template, unsupported_diagnostic(&request.auth)));
        };
        let engine = self
            .loaded(&cancel, &request.auth)
            .await
            .map_err(|d| refusal(&template, d))?;
        // The request's sampling, as `stream` honours it.
        let params = stream_params(request.sampling, local_default_params());
        let params = LlmChatParams {
            max_tokens: params.max_tokens,
            temperature: params.temperature,
        };
        let outcome = run_blocking(&cancel, move || {
            engine.chat_with_params(&history, &context, params)
        })
        .await;
        match outcome {
            Ok(Ok(ChatOutcome { text, tokens_used })) => {
                let usage = local_usage(tokens_used);
                Ok(LlmCompletion {
                    text,
                    terminal_status: LlmTerminalStatus::Completed,
                    finish_reason: None,
                    constrained_decoding: LlmConstrainedDecoding::Unconstrained,
                    served_upstream_provider: None,
                    receipt: template.sent(None, usage.clone(), None),
                    usage,
                })
            }
            Ok(Err(diagnostic)) => Err(LlmCallError {
                receipt: Box::new(template.sent(
                    None,
                    UsageReport::default(),
                    Some(diagnostic.clone()),
                )),
                diagnostic,
            }),
            Err(BlockingAbandoned::Cancelled { started: false }) => {
                Err(refusal(&template, cancelled_diagnostic(&request.auth)))
            }
            Err(BlockingAbandoned::Cancelled { started: true }) => {
                let diagnostic = cancelled_diagnostic(&request.auth);
                Err(LlmCallError {
                    receipt: Box::new(template.sent(
                        None,
                        UsageReport::default(),
                        Some(diagnostic.clone()),
                    )),
                    diagnostic,
                })
            }
            Err(BlockingAbandoned::Panicked) => {
                let diagnostic = engine_failure(Code::Internal);
                Err(LlmCallError {
                    receipt: Box::new(template.sent(
                        None,
                        UsageReport::default(),
                        Some(diagnostic.clone()),
                    )),
                    diagnostic,
                })
            }
        }
    }

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError> {
        let template = Self::template(&request.auth);
        let params = stream_params(request.sampling, local_default_params());
        let Some((history, context)) = grounded_turn(request.prompt) else {
            return Err(refusal(&template, unsupported_diagnostic(&request.auth)));
        };
        let engine = self
            .loaded(&cancel, &request.auth)
            .await
            .map_err(|d| refusal(&template, d))?;
        if cancel.is_cancelled() {
            return Err(refusal(&template, cancelled_diagnostic(&request.auth)));
        }
        let (event_tx, event_rx) = mpsc::channel(64);
        engine
            .stream_chat(
                history,
                context,
                LlmChatParams {
                    max_tokens: params.max_tokens,
                    temperature: params.temperature,
                },
                cancel,
                event_tx,
            )
            .map_err(|d| refusal(&template, d))?;
        // The actor accepted the prompt and may generate before the stream
        // is first polled: the work is already under way.
        Ok(producer_stream_from(template, &request.auth, true, |tx| {
            Box::pin(async move {
                crate::llm::streaming::drain_engine_stream_events(
                    event_rx,
                    &tx,
                    StreamContextMetadata::default(),
                )
                .await;
            })
        }))
    }
}

fn local_default_params() -> StreamParams {
    let LlmChatParams {
        max_tokens,
        temperature,
    } = LlmChatParams::default();
    StreamParams {
        max_tokens,
        temperature,
    }
}

impl RoutedLlm for LocalLlamaLlm {
    fn route(&self) -> &'static RouteDescriptor {
        resolve_route(&LlmSettings::LocalLlama)
    }

    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        mint_for(
            self.route(),
            EgressBoundary::LocalInProcess,
            RuntimeTransport::Native,
            in_process_policy(),
            data_classes,
        )
    }
}

// ---------------------------------------------------------------------------
// Retired mistral.rs
// ---------------------------------------------------------------------------

/// The retired mistral.rs route (#695). No build can load the engine, so its
/// calls end with the engine's closed not-loaded diagnostic.
pub(crate) struct RetiredMistralRsLlm {
    pub(crate) engine: Option<Arc<Mutex<Option<MistralRsEngine>>>>,
}

impl RetiredMistralRsLlm {
    fn template(auth: &AuthorizedDispatch) -> LlmReceiptTemplate {
        LlmReceiptTemplate::from_dispatch(
            auth,
            IN_PROCESS,
            Some(MISTRALRS_MODEL.to_string()),
            Some(ModelPlacement::Local),
        )
    }
}

#[async_trait]
impl LlmProvider for RetiredMistralRsLlm {
    fn capabilities(&self) -> LlmCapabilities {
        capabilities_for(self.route(), EgressBoundary::LocalInProcess, true, false)
    }

    async fn complete(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError> {
        let template = Self::template(&request.auth);
        if cancel.is_cancelled() {
            return Err(refusal(&template, cancelled_diagnostic(&request.auth)));
        }
        let Some(slot) = self.engine.clone() else {
            return Err(refusal(&template, engine_failure(Code::Internal)));
        };
        let Some((history, context)) = grounded_turn(request.prompt) else {
            return Err(refusal(&template, unsupported_diagnostic(&request.auth)));
        };
        let outcome = run_blocking(&cancel, move || {
            let guard = MistralRsEngine::lock_for_inference(&slot);
            let engine = guard.as_ref().ok_or_else(engine_not_loaded)?;
            engine.chat_with_history_usage(&history, &context)
        })
        .await;
        match outcome {
            Ok(Ok((text, tokens_used))) => {
                let usage = local_usage(tokens_used);
                Ok(LlmCompletion {
                    text,
                    terminal_status: LlmTerminalStatus::Completed,
                    finish_reason: None,
                    constrained_decoding: LlmConstrainedDecoding::Unconstrained,
                    served_upstream_provider: None,
                    receipt: template.sent(None, usage.clone(), None),
                    usage,
                })
            }
            Ok(Err(diagnostic)) => Err(refusal(&template, diagnostic)),
            Err(BlockingAbandoned::Cancelled { .. }) => {
                Err(refusal(&template, cancelled_diagnostic(&request.auth)))
            }
            Err(BlockingAbandoned::Panicked) => {
                Err(refusal(&template, engine_failure(Code::Internal)))
            }
        }
    }

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError> {
        let template = Self::template(&request.auth);
        let Some(slot) = self.engine.clone() else {
            return Err(refusal(&template, engine_failure(Code::Internal)));
        };
        let params = stream_params(request.sampling, local_default_params());
        let Some((history, context)) = grounded_turn(request.prompt) else {
            return Err(refusal(&template, unsupported_diagnostic(&request.auth)));
        };
        Ok(producer_stream(template, &request.auth, |tx| {
            Box::pin(crate::llm::streaming::mistralrs_stream_producer(
                slot,
                history,
                context,
                LlmChatParams {
                    max_tokens: params.max_tokens,
                    temperature: params.temperature,
                },
                cancel,
                tx,
            ))
        }))
    }
}

impl RoutedLlm for RetiredMistralRsLlm {
    fn route(&self) -> &'static RouteDescriptor {
        resolve_route(&LlmSettings::MistralRs {
            model_id: String::new(),
        })
    }

    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        mint_for(
            self.route(),
            EgressBoundary::LocalInProcess,
            RuntimeTransport::Native,
            in_process_policy(),
            data_classes,
        )
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible
// ---------------------------------------------------------------------------

/// Loopback Ollama / LM Studio / vLLM and remote OpenAI, Cerebras and
/// SambaNova on the Chat Completions skin (`route.openai_compatible`,
/// `route.cerebras_direct`, `route.sambanova_direct`).
pub(crate) struct OpenAiCompatLlm {
    pub(crate) target: HttpTarget<ApiClient>,
}

impl OpenAiCompatLlm {
    pub(crate) fn admitted(client: AdmittedClient<ApiClient>) -> Self {
        Self {
            target: HttpTarget::Admitted(client),
        }
    }

    fn config(&self) -> Option<&ApiConfig> {
        match &self.target {
            HttpTarget::Admitted(client) => client.copy().map(ApiClient::config),
            HttpTarget::Request { config, .. } => Some(config),
        }
    }

    fn policy(&self) -> Option<crate::asr::ProviderContentEgressPolicy> {
        match &self.target {
            HttpTarget::Admitted(client) => client.copy().map(ApiClient::content_egress_policy),
            HttpTarget::Request { policy, .. } => Some(*policy),
        }
    }

    fn egress(&self) -> EgressBoundary {
        self.config().map_or(EgressBoundary::Cloud, |config| {
            http_egress(&config.endpoint)
        })
    }

    /// The receipt template for a call on this adapter. The requested model
    /// is redacted for where it runs, as provenance redacts it.
    pub(crate) fn template(&self, auth: &AuthorizedDispatch) -> LlmReceiptTemplate {
        let (model, placement) = match self.config() {
            Some(config) => {
                let placement = ModelPlacement::at(&config.endpoint);
                (
                    Some(owned_model_id_for_place(
                        config.model.clone(),
                        placement.ran_remotely(),
                    )),
                    placement,
                )
            }
            None => (None, ModelPlacement::Remote),
        };
        LlmReceiptTemplate::from_dispatch(
            auth,
            endpoint_class(auth.egress()),
            model,
            Some(placement),
        )
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatLlm {
    fn capabilities(&self) -> LlmCapabilities {
        capabilities_for(self.route(), self.egress(), true, true)
    }

    async fn complete(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError> {
        let template = self.template(&request.auth);
        request
            .check_egress()
            .map_err(|_| refusal(&template, diagnostic(Code::PolicyBlocked, INFERENCE)))?;
        if cancel.is_cancelled() {
            return Err(refusal(&template, cancelled_diagnostic(&request.auth)));
        }
        let form = request_output_form(&request.output_form).map_err(|d| refusal(&template, d))?;
        let tuples = http_tuples(&request.prompt);
        let client = match &self.target {
            HttpTarget::Admitted(client) => {
                let client = admitted_or_refused(client).map_err(|d| refusal(&template, d))?;
                let config = client.config();
                if sampling_conflicts(request.sampling, config.max_tokens, config.temperature) {
                    return Err(refusal(
                        &template,
                        executor_diagnostic(Code::InvalidConfiguration),
                    ));
                }
                Some(client.clone())
            }
            HttpTarget::Request { .. } => None,
        };
        let built = match &self.target {
            HttpTarget::Request { config, policy } => {
                let mut config = config.clone();
                config.max_tokens = request.sampling.max_tokens.unwrap_or(config.max_tokens);
                config.temperature = request.sampling.temperature.unwrap_or(config.temperature);
                Some((config, *policy))
            }
            HttpTarget::Admitted(_) => None,
        };
        let call_template = template.clone();
        run_http(
            &cancel,
            &template,
            &request.auth,
            move |caller, call_handoff| async move {
                let client = client.unwrap_or_else(|| {
                    let (config, policy) = built.expect("a request target carries its config");
                    ApiClient::new(config).with_content_egress_policy(policy)
                });
                metered_http(
                    caller,
                    &call_template,
                    &call_handoff,
                    client.chat_completion_with_wire_outcome(tuples, form),
                )
                .await
            },
        )
        .await
    }

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError> {
        let template = self.template(&request.auth);
        let stream_request = self
            .sse_request(&request)
            .expect("the OpenAI-compatible adapter speaks SSE")
            .map_err(|d| refusal(&template, d))?;
        Ok(sse_stream(template, &request.auth, stream_request, cancel))
    }
}

impl RoutedLlm for OpenAiCompatLlm {
    fn speaks_sse(&self) -> bool {
        true
    }

    fn route(&self) -> &'static RouteDescriptor {
        // An absent client has no endpoint; the generic row names the route
        // the call would have taken, and the call fails before any send.
        self.config().map_or_else(
            || {
                resolve_route(&LlmSettings::Api {
                    endpoint: String::new(),
                    api_key: String::new(),
                    model: String::new(),
                })
            },
            |config| route_for_api_endpoint(&config.endpoint),
        )
    }

    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        let policy = self
            .policy()
            .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
        mint_for(
            self.route(),
            self.egress(),
            RuntimeTransport::Http,
            policy.contract(),
            data_classes,
        )
        // The same closed value the client's own gate reports.
        .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))
    }

    fn sse_request(
        &self,
        request: &LlmRequest,
    ) -> Option<Result<StreamRequest, RuntimeDiagnostic>> {
        Some((|| {
            let policy = self
                .policy()
                .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
            let config = self
                .config()
                .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
            // Both gates, the app policy's and the sealed proof's, before the
            // request exists.
            policy
                .check_prompt("llm.api")
                .and_then(|()| policy.check_json("llm.api"))
                .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))?;
            request
                .check_egress()
                .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))?;
            let params = stream_params(
                request.sampling,
                StreamParams {
                    max_tokens: config.max_tokens,
                    temperature: config.temperature,
                },
            );
            Ok(crate::llm::streaming::build_api_request_with_messages(
                &config.endpoint,
                config.api_key.as_deref().unwrap_or(""),
                &config.model,
                http_messages_json(&request.prompt),
                params.max_tokens,
                params.temperature,
            ))
        })())
    }
}

// ---------------------------------------------------------------------------
// OpenRouter
// ---------------------------------------------------------------------------

/// OpenRouter on the Chat Completions skin (`route.openrouter`, sharpened to
/// `route.cerebras_via_openrouter` by a singleton Cerebras pin).
pub(crate) struct OpenRouterLlm {
    pub(crate) target: HttpTarget<OpenRouterClient>,
}

impl OpenRouterLlm {
    pub(crate) fn admitted(client: AdmittedClient<OpenRouterClient>) -> Self {
        Self {
            target: HttpTarget::Admitted(client),
        }
    }

    fn config(&self) -> Option<&OpenRouterConfig> {
        match &self.target {
            HttpTarget::Admitted(client) => client.copy().map(OpenRouterClient::config),
            HttpTarget::Request { config, .. } => Some(config),
        }
    }

    fn policy(&self) -> Option<crate::asr::ProviderContentEgressPolicy> {
        match &self.target {
            HttpTarget::Admitted(client) => {
                client.copy().map(OpenRouterClient::content_egress_policy)
            }
            HttpTarget::Request { policy, .. } => Some(*policy),
        }
    }

    pub(crate) fn template(&self, auth: &AuthorizedDispatch) -> LlmReceiptTemplate {
        let (model, placement) = match self.config() {
            Some(config) => {
                let placement = ModelPlacement::at(&config.base_url);
                (
                    Some(owned_model_id_for_place(
                        config.model.clone(),
                        placement.ran_remotely(),
                    )),
                    placement,
                )
            }
            None => (None, ModelPlacement::Remote),
        };
        LlmReceiptTemplate::from_dispatch(auth, CLOUD_HTTP, model, Some(placement))
    }
}

#[async_trait]
impl LlmProvider for OpenRouterLlm {
    fn capabilities(&self) -> LlmCapabilities {
        capabilities_for(self.route(), EgressBoundary::Cloud, true, true)
    }

    async fn complete(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError> {
        let template = self.template(&request.auth);
        request
            .check_egress()
            .map_err(|_| refusal(&template, diagnostic(Code::PolicyBlocked, INFERENCE)))?;
        if cancel.is_cancelled() {
            return Err(refusal(&template, cancelled_diagnostic(&request.auth)));
        }
        let form = request_output_form(&request.output_form).map_err(|d| refusal(&template, d))?;
        let tuples = http_tuples(&request.prompt);
        let hint = cache_hint(&request.cache_hint);
        let client = match &self.target {
            HttpTarget::Admitted(client) => {
                let client = admitted_or_refused(client).map_err(|d| refusal(&template, d))?;
                let config = client.config();
                if sampling_conflicts(request.sampling, config.max_tokens, config.temperature) {
                    return Err(refusal(
                        &template,
                        executor_diagnostic(Code::InvalidConfiguration),
                    ));
                }
                Some(client.clone())
            }
            HttpTarget::Request { .. } => None,
        };
        let built = match &self.target {
            HttpTarget::Request { config, policy } => {
                let mut config = config.clone();
                config.max_tokens = request.sampling.max_tokens.unwrap_or(config.max_tokens);
                config.temperature = request.sampling.temperature.unwrap_or(config.temperature);
                Some((config, *policy))
            }
            HttpTarget::Admitted(_) => None,
        };
        let call_template = template.clone();
        // The retry loop reads the token too: `run_http` stops waiting
        // on a cancel, but only the loop can stop a retry being sent.
        let call_cancel = cancel.clone();
        run_http(
            &cancel,
            &template,
            &request.auth,
            move |caller, call_handoff| async move {
                let client = client
                    .unwrap_or_else(|| {
                        let (config, policy) = built.expect("a request target carries its config");
                        OpenRouterClient::new(config).with_content_egress_policy(policy)
                    })
                    .with_cancel(call_cancel);
                metered_http(
                    caller,
                    &call_template,
                    &call_handoff,
                    client.chat_completion_diagnostic(tuples, &form, hint),
                )
                .await
            },
        )
        .await
    }

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError> {
        let template = self.template(&request.auth);
        let stream_request = self
            .sse_request(&request)
            .expect("the OpenRouter adapter speaks SSE")
            .map_err(|d| refusal(&template, d))?;
        Ok(sse_stream(template, &request.auth, stream_request, cancel))
    }
}

impl RoutedLlm for OpenRouterLlm {
    fn speaks_sse(&self) -> bool {
        true
    }

    fn route(&self) -> &'static RouteDescriptor {
        match self.config() {
            Some(config) => route_for_openrouter_policy(
                config.routing_policy.as_ref(),
                config.provider_order.as_deref(),
            ),
            None => route_for_openrouter_policy(None, None),
        }
    }

    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        let policy = self
            .policy()
            .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
        mint_for(
            self.route(),
            EgressBoundary::Cloud,
            RuntimeTransport::Http,
            policy.contract(),
            data_classes,
        )
        .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))
    }

    fn sse_request(
        &self,
        request: &LlmRequest,
    ) -> Option<Result<StreamRequest, RuntimeDiagnostic>> {
        Some((|| {
            let policy = self
                .policy()
                .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
            let config = self
                .config()
                .ok_or_else(|| executor_diagnostic(Code::InvalidConfiguration))?;
            policy
                .check_prompt("llm.openrouter")
                .and_then(|()| policy.check_json("llm.openrouter"))
                .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))?;
            request
                .check_egress()
                .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))?;
            let mut config = config.clone();
            config.max_tokens = request.sampling.max_tokens.unwrap_or(config.max_tokens);
            config.temperature = request.sampling.temperature.unwrap_or(config.temperature);
            Ok(
                crate::llm::streaming::build_openrouter_request_with_messages(
                    &config,
                    http_messages_json(&request.prompt),
                ),
            )
        })())
    }
}

// ---------------------------------------------------------------------------
// AWS Bedrock
// ---------------------------------------------------------------------------

/// AWS Bedrock `ConverseStream` (`route.aws_bedrock`). Streaming only: the
/// route has no blocking client, so `complete` is refused as `unsupported`
/// and [`LlmCapabilities::supports_blocking`] says so.
pub(crate) struct BedrockLlm {
    #[cfg(feature = "provider-aws")]
    pub(crate) region: String,
    pub(crate) model_id: String,
    #[cfg(feature = "provider-aws")]
    pub(crate) credential_source: AwsCredentialSource,
    pub(crate) policy: crate::asr::ProviderContentEgressPolicy,
}

impl BedrockLlm {
    pub(crate) fn new(
        region: String,
        model_id: String,
        credential_source: AwsCredentialSource,
        policy: crate::asr::ProviderContentEgressPolicy,
    ) -> Self {
        #[cfg(not(feature = "provider-aws"))]
        let _ = (region, credential_source);
        Self {
            #[cfg(feature = "provider-aws")]
            region,
            model_id,
            #[cfg(feature = "provider-aws")]
            credential_source,
            policy,
        }
    }

    fn template(&self, auth: &AuthorizedDispatch) -> LlmReceiptTemplate {
        LlmReceiptTemplate::from_dispatch(
            auth,
            CLOUD_SDK,
            Some(owned_model_id_for_place(self.model_id.clone(), true)),
            Some(ModelPlacement::Remote),
        )
    }
}

#[async_trait]
impl LlmProvider for BedrockLlm {
    fn capabilities(&self) -> LlmCapabilities {
        LlmCapabilities {
            supports_streaming: cfg!(feature = "provider-aws"),
            supports_cancellation: cfg!(feature = "provider-aws"),
            ..capabilities_for(self.route(), EgressBoundary::Cloud, false, false)
        }
    }

    async fn complete(
        &self,
        request: LlmRequest,
        _cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError> {
        let template = self.template(&request.auth);
        Err(refusal(&template, unsupported_diagnostic(&request.auth)))
    }

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError> {
        let template = self.template(&request.auth);
        request
            .check_egress()
            .map_err(|_| refusal(&template, diagnostic(Code::PolicyBlocked, INFERENCE)))?;
        #[cfg(not(feature = "provider-aws"))]
        {
            let _ = cancel;
            Err(refusal(&template, unsupported_diagnostic(&request.auth)))
        }
        #[cfg(feature = "provider-aws")]
        {
            let LlmPrompt::GroundedChat { context, history } = request.prompt else {
                return Err(refusal(&template, unsupported_diagnostic(&request.auth)));
            };
            let params = stream_params(request.sampling, StreamParams::default());
            let adapter = crate::llm::bedrock::BedrockConverseStreamAdapter::new(
                self.region.clone(),
                self.model_id.clone(),
                self.credential_source.clone(),
                chat_messages(&history),
                context,
                params.max_tokens,
                params.temperature,
            )
            // Defense in depth: the adapter checks the same policy again before
            // it builds an SDK client.
            .with_content_egress_policy(self.policy);
            Ok(producer_stream(template, &request.auth, |tx| {
                Box::pin(adapter.run(tx, cancel, StreamContextMetadata::default()))
            }))
        }
    }
}

impl RoutedLlm for BedrockLlm {
    fn route(&self) -> &'static RouteDescriptor {
        resolve_route(&LlmSettings::AwsBedrock {
            region: String::new(),
            model_id: String::new(),
            credential_source: AwsCredentialSource::default(),
        })
    }

    fn mint(&self, data_classes: &[DataClass]) -> Result<AuthorizedDispatch, RuntimeDiagnostic> {
        self.policy
            .check_prompt("llm.aws_bedrock")
            .and_then(|()| self.policy.check_json("llm.aws_bedrock"))
            .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))?;
        mint_for(
            self.route(),
            EgressBoundary::Cloud,
            RuntimeTransport::Sdk,
            self.policy.contract(),
            data_classes,
        )
        .map_err(|_| diagnostic(Code::PolicyBlocked, INFERENCE))
    }
}

// ---------------------------------------------------------------------------
// Route resolution for a streaming request
// ---------------------------------------------------------------------------

/// The one provider a streaming chat request's settings snapshot routes to.
///
/// This is the only place a streaming request's settings variant is read to
/// choose a provider. Everything after it calls the trait object.
pub(crate) fn resolve_stream_provider(request: &StreamChatRequest) -> Arc<dyn RoutedLlm> {
    let policy = request.content_egress_policy;
    match &request.provider {
        LlmSettings::LocalLlama => Arc::new(LocalLlamaLlm {
            engine: request.backend_handles.local_llama.clone(),
        }),
        LlmSettings::MistralRs { .. } => Arc::new(RetiredMistralRsLlm {
            engine: request.backend_handles.mistralrs_engine.clone(),
        }),
        LlmSettings::Api {
            endpoint,
            api_key,
            model,
        } => Arc::new(OpenAiCompatLlm {
            target: HttpTarget::Request {
                config: ApiConfig {
                    endpoint: endpoint.clone(),
                    api_key: Some(api_key.clone()),
                    model: model.clone(),
                    max_tokens: request.params.max_tokens,
                    temperature: request.params.temperature,
                },
                policy,
            },
        }),
        LlmSettings::OpenRouter {
            api_key,
            model,
            base_url,
            provider_order,
            include_usage_in_stream,
        } => Arc::new(OpenRouterLlm {
            target: HttpTarget::Request {
                config: OpenRouterConfig {
                    api_key: api_key.clone(),
                    model: model.clone(),
                    base_url: base_url.clone(),
                    provider_order: provider_order.clone(),
                    // From the request, never the shared client cache: the
                    // cache follows the live settings, and by the time this
                    // runs it can be empty or hold another configuration.
                    routing_policy: request.openrouter_routing_policy.clone(),
                    include_usage_in_stream: *include_usage_in_stream,
                    http_referer: crate::llm::openrouter::DEFAULT_HTTP_REFERER.to_string(),
                    app_title: crate::llm::openrouter::DEFAULT_APP_TITLE.to_string(),
                    max_tokens: request.params.max_tokens,
                    temperature: request.params.temperature,
                },
                policy,
            },
        }),
        LlmSettings::AwsBedrock {
            region,
            model_id,
            credential_source,
        } => Arc::new(BedrockLlm::new(
            region.clone(),
            model_id.clone(),
            credential_source.clone(),
            policy,
        )),
    }
}

/// The sampling a streaming request asks for.
pub(crate) fn stream_sampling(params: StreamParams) -> LlmSamplingParams {
    LlmSamplingParams {
        max_tokens: Some(params.max_tokens),
        temperature: Some(params.temperature),
    }
}

/// Test-only: every receipt recorded in this process.
#[cfg(test)]
static RECORDED_RECEIPTS: Mutex<Vec<DataMovementReceipt>> = Mutex::new(Vec::new());

#[cfg(test)]
fn probe_record(receipt: &DataMovementReceipt) {
    RECORDED_RECEIPTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(receipt.clone());
    CAPTURED_RECEIPTS.with(|captured| {
        if let Some(captured) = captured.borrow_mut().as_mut() {
            captured.push(receipt.clone());
        }
    });
}

#[cfg(test)]
thread_local! {
    /// The receipts recorded on this thread while a [`ReceiptCapture`] is open.
    static CAPTURED_RECEIPTS: std::cell::RefCell<Option<Vec<DataMovementReceipt>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only: captures the receipts this thread records from `start` until
/// `finish`, so a test asserts on its own call's receipts and no other
/// test's. A current-thread runtime records its tasks' receipts here too.
#[cfg(test)]
pub(crate) struct ReceiptCapture(());

#[cfg(test)]
impl ReceiptCapture {
    pub(crate) fn start() -> Self {
        CAPTURED_RECEIPTS.with(|captured| *captured.borrow_mut() = Some(Vec::new()));
        Self(())
    }

    /// How many receipts this thread has recorded since `start`.
    pub(crate) fn count(&self) -> usize {
        CAPTURED_RECEIPTS.with(|captured| captured.borrow().as_ref().map_or(0, Vec::len))
    }

    pub(crate) fn finish(self) -> Vec<DataMovementReceipt> {
        CAPTURED_RECEIPTS.with(|captured| captured.borrow_mut().take().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for ReceiptCapture {
    fn drop(&mut self) {
        CAPTURED_RECEIPTS.with(|captured| *captured.borrow_mut() = None);
    }
}

/// The receipts recorded so far that `keep` selects. Tests share the process,
/// so each selects its own by a value only it uses.
#[cfg(test)]
pub(crate) fn recorded_receipts(
    keep: impl Fn(&DataMovementReceipt) -> bool,
) -> Vec<DataMovementReceipt> {
    RECORDED_RECEIPTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|receipt| keep(receipt))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    mod waiter_drop;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use audio_graph_provider_contract::llm::{
        LlmStreamEnd, cancelled_diagnostic, dispatch_completion, dispatch_stream,
    };
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::asr::ProviderContentEgressPolicy as AppPolicy;
    use audio_graph_provider_contract::ModelIdentitySource;

    fn history() -> Vec<ChatMessage> {
        vec![ChatMessage {
            role: "user".to_string(),
            content: "private heron question".to_string(),
        }]
    }

    fn api_config(endpoint: &str, model: &str) -> ApiConfig {
        ApiConfig {
            endpoint: endpoint.to_string(),
            api_key: Some("sk-contract-probe".to_string()),
            model: model.to_string(),
            max_tokens: 64,
            temperature: 0.1,
        }
    }

    fn openrouter_config(base_url: &str) -> OpenRouterConfig {
        OpenRouterConfig {
            base_url: base_url.to_string(),
            ..OpenRouterConfig::with_defaults(
                "sk-or-contract-probe".to_string(),
                "openrouter/contract-probe".to_string(),
            )
        }
    }

    fn api_request_adapter(endpoint: &str, policy: AppPolicy) -> OpenAiCompatLlm {
        OpenAiCompatLlm {
            target: HttpTarget::Request {
                config: api_config(endpoint, "contract-probe"),
                policy,
            },
        }
    }

    fn openrouter_request_adapter(base_url: &str, policy: AppPolicy) -> OpenRouterLlm {
        OpenRouterLlm {
            target: HttpTarget::Request {
                config: openrouter_config(base_url),
                policy,
            },
        }
    }

    fn bedrock_adapter(policy: AppPolicy) -> BedrockLlm {
        BedrockLlm::new(
            "us-east-1".into(),
            "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
            AwsCredentialSource::default(),
            policy,
        )
    }

    /// A job's copy of `client`, admitted from a slot that still holds it.
    fn present<T: JobClient>(client: T) -> AdmittedClient<T> {
        let slot = Arc::new(Mutex::new(Some(client.clone())));
        AdmittedClient::Present(client.admitted_from(slot))
    }

    /// A loopback listener that counts every connection made to it, holds
    /// each one open for `hold` without answering, then closes it.
    async fn silent_listener(hold: Duration) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let count = Arc::new(AtomicUsize::new(0));
        let counted = count.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    tokio::time::sleep(hold).await;
                    drop(stream);
                });
            }
        });
        (format!("http://{addr}/v1"), count)
    }

    /// A loopback server that answers every request with `body` as JSON.
    async fn json_server(body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let mut seen = String::new();
                    let mut expected: Option<usize> = None;
                    loop {
                        let n = match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if let Some(end) = seen.find("\r\n\r\n") {
                            let length = *expected.get_or_insert_with(|| {
                                seen[..end]
                                    .to_ascii_lowercase()
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse().ok())
                                    .unwrap_or(0)
                            });
                            if seen.len() - (end + 4) >= length {
                                break;
                            }
                        }
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    fn code_of(diagnostic: &RuntimeDiagnostic) -> Option<Code> {
        match diagnostic {
            RuntimeDiagnostic::Runtime(d) => Some(d.code),
            RuntimeDiagnostic::Credential(_) => None,
        }
    }

    async fn terminal_of(mut stream: LlmEventStream) -> (LlmStreamEnd, DataMovementReceipt) {
        while let Some(item) = stream.next().await {
            if let LlmStreamItem::Terminal { end, receipt, .. } = item {
                assert!(stream.next().await.is_none(), "one terminal, then the end");
                return (end, *receipt);
            }
        }
        panic!("the stream ended without a terminal");
    }

    // ----- fail-closed egress -------------------------------------------------

    /// A blocked content policy cannot even mint the proof a request needs,
    /// on every adapter that would leave the machine.
    #[test]
    fn a_blocked_policy_cannot_mint_a_request_on_any_cloud_adapter() {
        let blocked = AppPolicy::block("local_only");
        let adapters: [Arc<dyn RoutedLlm>; 3] = [
            Arc::new(api_request_adapter(
                "https://api.contract-probe.invalid/v1",
                blocked,
            )),
            Arc::new(openrouter_request_adapter(
                "https://openrouter.contract-probe.invalid/api/v1",
                blocked,
            )),
            Arc::new(bedrock_adapter(blocked)),
        ];
        for adapter in adapters {
            let capabilities = adapter.capabilities();
            assert_eq!(capabilities.egress, EgressBoundary::Cloud);
            let refused = adapter
                .chat_request(&history(), "private graph", LlmSamplingParams::default())
                .expect_err("a blocked policy mints nothing");
            assert_eq!(
                code_of(&refused),
                Some(Code::PolicyBlocked),
                "{:?}: {refused:?}",
                capabilities.route_id
            );
        }
    }

    /// The adapter's own client policy is the second gate: a request minted
    /// under another policy is still refused by a blocked client, blocking and
    /// streaming alike, before any connection opens, and its receipt records
    /// that nothing moved.
    ///
    /// Blocking calls run on a plain thread, as on the executor's worker,
    /// which waits for them on the shared runtime.
    #[test]
    fn a_blocked_client_refuses_a_foreign_request_before_connecting() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let blocked = AppPolicy::block("local_only");
        let allow = AppPolicy::allow();
        let (endpoint, connections) = rt.block_on(silent_listener(Duration::from_secs(1)));

        // OpenAI-compatible: blocking on the admitted client, streaming on the
        // request snapshot.
        let twin = api_request_adapter(&endpoint, allow);
        let blocked_job = OpenAiCompatLlm::admitted(present(
            ApiClient::new(api_config(&endpoint, "contract-probe"))
                .with_content_egress_policy(blocked),
        ));
        let request = twin
            .chat_request(&history(), "private graph", LlmSamplingParams::default())
            .expect("the twin mints");
        let refused = block_on(dispatch_completion(
            &blocked_job,
            request,
            CancellationToken::new(),
        ))
        .expect_err("the blocked client refuses");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(refused.receipt.data_classes.is_empty(), "nothing moved");

        let request = twin
            .chat_request(&history(), "private graph", LlmSamplingParams::default())
            .expect("the twin mints");
        let refused = rt
            .block_on(dispatch_stream(
                &api_request_adapter(&endpoint, blocked),
                request,
                CancellationToken::new(),
            ))
            .err()
            .expect("the blocked stream refuses");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(refused.receipt.data_classes.is_empty(), "nothing moved");

        // OpenRouter, the same two ways.
        let twin = openrouter_request_adapter(&endpoint, allow);
        let blocked_job = OpenRouterLlm::admitted(present(
            OpenRouterClient::new(openrouter_config(&endpoint)).with_content_egress_policy(blocked),
        ));
        let request = twin
            .chat_request(&history(), "private graph", LlmSamplingParams::default())
            .expect("the twin mints");
        let refused = block_on(dispatch_completion(
            &blocked_job,
            request,
            CancellationToken::new(),
        ))
        .expect_err("the blocked client refuses");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(refused.receipt.data_classes.is_empty(), "nothing moved");

        let request = twin
            .chat_request(&history(), "private graph", LlmSamplingParams::default())
            .expect("the twin mints");
        let refused = rt
            .block_on(dispatch_stream(
                &openrouter_request_adapter(&endpoint, blocked),
                request,
                CancellationToken::new(),
            ))
            .err()
            .expect("the blocked stream refuses");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(refused.receipt.data_classes.is_empty(), "nothing moved");

        // Bedrock streams only. Its adapter refuses before building the SDK
        // client, so no AWS endpoint is resolved or dialled.
        #[cfg(feature = "provider-aws")]
        {
            let request = bedrock_adapter(allow)
                .chat_request(&history(), "private graph", LlmSamplingParams::default())
                .expect("the twin mints");
            let (end, receipt) = rt.block_on(async {
                let stream =
                    dispatch_stream(&bedrock_adapter(blocked), request, CancellationToken::new())
                        .await
                        .expect("the adapter's own gate ends the stream");
                terminal_of(stream).await
            });
            assert!(
                matches!(&end, LlmStreamEnd::Failed(d) if code_of(d) == Some(Code::PolicyBlocked)),
                "{end:?}"
            );
            assert!(receipt.data_classes.is_empty(), "nothing moved");
        }
        #[cfg(not(feature = "provider-aws"))]
        {
            let provider = bedrock_adapter(allow);
            let request = provider
                .chat_request(&history(), "private graph", LlmSamplingParams::default())
                .unwrap();
            let refused = rt
                .block_on(dispatch_stream(
                    &provider,
                    request,
                    CancellationToken::new(),
                ))
                .err()
                .expect("no SDK in this build");
            assert_eq!(code_of(&refused.diagnostic), Some(Code::Unsupported));
            assert!(refused.receipt.data_classes.is_empty());
        }

        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            connections.load(Ordering::SeqCst),
            0,
            "no connection opened"
        );
    }

    // ----- cancellation ---------------------------------------------------------

    /// #773 review: an SSE stream cancelled after it was opened but before
    /// its producer entered the send moved nothing, though the terminal was
    /// polled for. One cancelled while its send is in flight is sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_sse_stream_cancelled_before_its_send_records_nothing_moved() {
        let (endpoint, connections) = silent_listener(Duration::from_secs(2)).await;
        let adapter = api_request_adapter(&endpoint, AppPolicy::allow());
        let expected =
            cancelled_diagnostic(&adapter.mint(&CHAT_DATA_CLASSES).expect("the adapter mints"));

        let cancel = CancellationToken::new();
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let stream = dispatch_stream(&adapter, request, cancel.clone())
            .await
            .unwrap_or_else(|_| panic!("the stream opens"));
        cancel.cancel();
        let (end, receipt) = terminal_of(stream).await;
        assert!(matches!(end, LlmStreamEnd::Cancelled), "{end:?}");
        assert_eq!(receipt.terminal_diagnostic, Some(expected.clone()));
        assert!(
            receipt.data_classes.is_empty(),
            "the send was never entered"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 0);

        let cancel = CancellationToken::new();
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let mut stream = dispatch_stream(&adapter, request, cancel.clone())
            .await
            .unwrap_or_else(|_| panic!("the stream opens"));
        // Polled until the request reached the listener: its send is in flight.
        let first = tokio::time::timeout(Duration::from_millis(300), stream.next()).await;
        assert!(first.is_err(), "the silent server sent nothing yet");
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        cancel.cancel();
        let (end, receipt) = terminal_of(stream).await;
        assert!(matches!(end, LlmStreamEnd::Cancelled), "{end:?}");
        assert_eq!(receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_token_stops_blocking_and_streaming_calls_before_they_connect() {
        let (endpoint, connections) = silent_listener(Duration::from_secs(1)).await;
        let adapter = api_request_adapter(&endpoint, AppPolicy::allow());
        let expected =
            cancelled_diagnostic(&adapter.mint(&CHAT_DATA_CLASSES).expect("the adapter mints"));
        let cancel = CancellationToken::new();
        cancel.cancel();

        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let refused = dispatch_completion(&adapter, request, cancel.clone())
            .await
            .expect_err("cancelled");
        assert_eq!(refused.diagnostic, expected);

        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let refused = dispatch_stream(&adapter, request, cancel)
            .await
            .err()
            .expect("cancelled");
        assert_eq!(refused.diagnostic, expected);

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    /// A blocking call whose server never answers returns as soon as its
    /// token is cancelled, not when the transport gives up. Its receipt
    /// records the request as sent: it was on the wire.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_blocking_call_in_flight_returns_promptly() {
        let (endpoint, connections) = silent_listener(Duration::from_secs(3)).await;
        let adapter = Arc::new(api_request_adapter(&endpoint, AppPolicy::allow()));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let cancel = CancellationToken::new();
        let call = {
            let adapter = adapter.clone();
            let cancel = cancel.clone();
            tokio::spawn(
                async move { dispatch_completion(adapter.as_ref(), request, cancel).await },
            )
        };
        let connected = async {
            while connections.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), connected)
            .await
            .expect("the request reaches the server");
        let cancelled_at = std::time::Instant::now();
        cancel.cancel();
        let refused = tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .expect("the call returns before the server lets go")
            .expect("the task ends")
            .expect_err("cancelled");
        assert!(cancelled_at.elapsed() < Duration::from_secs(2));
        assert_eq!(code_of(&refused.diagnostic), Some(Code::Cancelled));
        assert_eq!(refused.receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
    }

    // ----- receipts and usage ---------------------------------------------------

    #[test]
    fn http_completions_leave_the_blocking_slot_available_for_dns() {
        const CHILD: &str = "AG_TEST_HTTP_COMPLETION_RUNTIME";
        if std::env::var_os(CHILD).is_none() {
            // Tauri's process-wide handle and the test client's proxy environment
            // must stay private to this one-slot runtime.
            let test = std::thread::current();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.name().unwrap()])
                .env(CHILD, "1")
                .env("NO_PROXY", "localhost")
                .env("no_proxy", "localhost")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        tauri::async_runtime::set(rt.handle().clone());
        let result = rt.block_on(async {
            let body = serde_json::json!({
                "model": "fixture",
                "choices": [{ "message": { "content": "fixture reply" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3 }
            });
            let endpoint = json_server(body.to_string())
                .await
                .replace("127.0.0.1", "localhost");
            let api = api_request_adapter(&endpoint, AppPolicy::allow());
            let router = openrouter_request_adapter(&endpoint, AppPolicy::allow());
            for adapter in [&api as &dyn RoutedLlm, &router] {
                let request = adapter
                    .chat_request(&history(), "graph", LlmSamplingParams::default())
                    .unwrap();
                let completion = tokio::time::timeout(
                    Duration::from_secs(5),
                    dispatch_completion(adapter, request, CancellationToken::new()),
                )
                .await?;
                assert_eq!(completion.unwrap().text, "fixture reply");
            }
            Ok::<(), tokio::time::error::Elapsed>(())
        });
        rt.shutdown_background();
        result.expect("hostname resolution must run with just one blocking slot");
    }

    #[test]
    fn a_blocking_completion_reports_its_usage_and_cache_reads_on_its_receipt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let body = serde_json::json!({
            "model": "contract-probe-served",
            "choices": [{ "message": { "content": "heron reply" }, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 30,
                "total_tokens": 150,
                "prompt_tokens_details": { "cached_tokens": 64 }
            }
        })
        .to_string();
        let endpoint = rt.block_on(json_server(body));
        let adapter = OpenAiCompatLlm::admitted(present(
            ApiClient::new(api_config(&endpoint, "contract-probe"))
                .with_content_egress_policy(AppPolicy::allow()),
        ));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let completion = block_on(dispatch_completion(
            &adapter,
            request,
            CancellationToken::new(),
        ))
        .expect("completed");

        assert_eq!(completion.text, "heron reply");
        assert_eq!(completion.terminal_status, LlmTerminalStatus::Completed);
        // The blocking clients fold the raw reason into the terminal status
        // and keep no token: unknown, not invented.
        assert_eq!(completion.finish_reason, None);
        let usage = &completion.usage;
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.total_tokens, Some(150));
        assert_eq!(usage.cache_read_tokens, Some(64));
        assert_eq!(
            usage.cache_write_tokens, None,
            "never reported, never invented"
        );

        let receipt = &completion.receipt;
        assert_eq!(receipt.route_id, "route.openai_compatible");
        assert_eq!(receipt.provider_id, "llm.api");
        assert_eq!(receipt.egress, EgressBoundary::LoopbackEndpoint);
        assert_eq!(receipt.endpoint_class, LOOPBACK_HTTP);
        assert_eq!(receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
        assert_eq!(receipt.usage, completion.usage);
        assert_eq!(receipt.model_identity_source, ModelIdentitySource::Served);
        assert!(receipt.served_model.is_some());
        assert_eq!(receipt.terminal_diagnostic, None);
    }

    // ----- route resolution -----------------------------------------------------

    /// Each streaming settings variant resolves to its own route's provider,
    /// and only that one.
    #[test]
    fn a_stream_request_resolves_to_its_own_route_and_no_other() {
        let request = |provider: LlmSettings| {
            crate::llm::streaming::StreamChatRequest::new(
                provider,
                None,
                history(),
                String::new(),
                crate::llm::stream_contract::StreamParams::default(),
            )
        };
        let cases = [
            (LlmSettings::LocalLlama, "route.local_llama", false),
            (
                LlmSettings::Api {
                    endpoint: "http://127.0.0.1:11434/v1".to_string(),
                    api_key: String::new(),
                    model: "llama3.2".to_string(),
                },
                "route.openai_compatible",
                true,
            ),
            (
                LlmSettings::OpenRouter {
                    model: "openai/gpt-5.2".to_string(),
                    base_url: crate::llm::openrouter::DEFAULT_BASE_URL.to_string(),
                    provider_order: None,
                    include_usage_in_stream: true,
                    api_key: "sk-or".to_string(),
                },
                "route.openrouter",
                true,
            ),
            (
                LlmSettings::AwsBedrock {
                    region: "us-east-1".to_string(),
                    model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0".to_string(),
                    credential_source: AwsCredentialSource::default(),
                },
                "route.aws_bedrock",
                false,
            ),
        ];
        for (settings, route_id, speaks_sse) in cases {
            let provider = resolve_stream_provider(&request(settings));
            assert_eq!(provider.capabilities().route_id.0, route_id);
            assert_eq!(provider.route().id, route_id);
            assert_eq!(provider.speaks_sse(), speaks_sse, "{route_id}");
        }
    }

    /// The contract refuses a request minted for another route before the
    /// adapter runs: a provider never serves another route's request.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_adapter_refuses_a_request_minted_for_another_route() {
        let (endpoint, connections) = silent_listener(Duration::from_secs(1)).await;
        let openrouter = openrouter_request_adapter(&endpoint, AppPolicy::allow());
        let request = openrouter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let api = api_request_adapter(&endpoint, AppPolicy::allow());
        let refused = dispatch_completion(&api, request, CancellationToken::new())
            .await
            .expect_err("another route's proof");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(refused.receipt.data_classes.is_empty());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    // ----- #698 review: loopback is an IP literal -----------------------------

    /// A loopback listener that answers each request with what `answer`
    /// returns for (connection index, request head).
    async fn scripted_server(
        answer: impl Fn(usize, &str) -> String + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let answer = Arc::new(answer);
        let index = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let answer = answer.clone();
                let n = index.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let mut seen = String::new();
                    let mut expected: Option<usize> = None;
                    loop {
                        let read = match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => read,
                        };
                        seen.push_str(&String::from_utf8_lossy(&buf[..read]));
                        if let Some(end) = seen.find("\r\n\r\n") {
                            let length = *expected.get_or_insert_with(|| {
                                seen[..end]
                                    .to_ascii_lowercase()
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse().ok())
                                    .unwrap_or(0)
                            });
                            if seen.len() - (end + 4) >= length {
                                break;
                            }
                        }
                    }
                    let response = answer(n, &seen);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// A loopback server that redirects every request with a 307 to its own
    /// `/moved`, and counts the requests that arrive there.
    async fn redirecting_server() -> (String, Arc<AtomicUsize>) {
        let moved = Arc::new(AtomicUsize::new(0));
        let counted = moved.clone();
        let base = scripted_server(move |_, head| {
            let target = head.split_whitespace().nth(1).unwrap_or_default();
            if target.starts_with("/moved") {
                counted.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
        })
        .await;
        (base, moved)
    }

    /// Only an IP-literal loopback host is minted as `LoopbackEndpoint`. A
    /// hostname, `localhost` included, is resolved by the system, so it stays
    /// behind the cloud content policy and fails closed where that blocks.
    #[test]
    fn localhost_is_not_minted_as_a_loopback_endpoint() {
        for endpoint in ["http://127.0.0.1:11434/v1", "http://[::1]:11434/v1"] {
            let adapter = api_request_adapter(endpoint, AppPolicy::allow());
            assert_eq!(
                adapter.capabilities().egress,
                EgressBoundary::LoopbackEndpoint,
                "{endpoint}"
            );
            let auth = adapter
                .mint(&CHAT_DATA_CLASSES)
                .expect("a loopback literal mints");
            assert_eq!(auth.egress(), EgressBoundary::LoopbackEndpoint);
            assert!(
                !LlmSettings::Api {
                    endpoint: endpoint.to_string(),
                    api_key: String::new(),
                    model: "m".to_string(),
                }
                .requires_cloud_content_transfer()
            );
        }
        for endpoint in [
            "http://localhost:11434/v1",
            "http://LOCALHOST:8000/v1",
            "http://localhost.:11434/v1",
            "http://app.localhost:11434/v1",
        ] {
            assert!(
                LlmSettings::Api {
                    endpoint: endpoint.to_string(),
                    api_key: String::new(),
                    model: "m".to_string(),
                }
                .requires_cloud_content_transfer(),
                "{endpoint} needs the cloud content policy"
            );
            let allowed = api_request_adapter(endpoint, AppPolicy::allow());
            assert_eq!(
                allowed.capabilities().egress,
                EgressBoundary::Cloud,
                "{endpoint}"
            );
            let auth = allowed.mint(&CHAT_DATA_CLASSES).expect("BYOK cloud mints");
            assert_eq!(auth.egress(), EgressBoundary::Cloud, "{endpoint}");

            let blocked = api_request_adapter(endpoint, AppPolicy::block("local_only"));
            let refused = blocked
                .mint(&CHAT_DATA_CLASSES)
                .expect_err("local-only refuses a hostname endpoint");
            assert_eq!(code_of(&refused), Some(Code::PolicyBlocked), "{endpoint}");
        }
    }

    /// The loopback clients (SSE and the job client included) connect
    /// directly whatever proxy the builder was given, and hand a redirect
    /// back instead of following it. The control shows the proxy is real.
    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_clients_bypass_proxies_and_follow_no_redirect() {
        let (proxy, proxied) = silent_listener(Duration::from_millis(200)).await;
        let proxy = proxy.trim_end_matches("/v1").to_string();
        let (base, moved) = redirecting_server().await;
        let target = format!("{base}/v1/chat/completions");
        let proxied_builder = || {
            reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(&proxy).expect("proxy url"))
                .timeout(Duration::from_secs(2))
        };

        // Control: the same builder, unhardened, goes through the proxy.
        let control = proxied_builder().build().expect("control client");
        let _ = control.get(&target).send().await;
        assert_eq!(proxied.load(Ordering::SeqCst), 1, "the control is proxied");

        let hardened = [
            crate::llm::http_diag::loopback_async_builder(proxied_builder())
                .build()
                .expect("loopback client"),
            crate::llm::streaming::sse_client_builder(&target, proxied_builder())
                .build()
                .expect("sse client"),
            // What `http_client::build` makes for a loopback `ApiClient`.
            crate::llm::http_diag::loopback_async_builder(
                crate::llm::http_diag::job_client_builder()
                    .proxy(reqwest::Proxy::all(&proxy).expect("proxy url"))
                    .timeout(Duration::from_secs(2)),
            )
            .build()
            .expect("job loopback client"),
        ];
        for client in hardened {
            let response = client.get(&target).send().await.expect("a direct reply");
            assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        }

        assert_eq!(
            proxied.load(Ordering::SeqCst),
            1,
            "only the control was proxied"
        );
        assert_eq!(moved.load(Ordering::SeqCst), 0, "no redirect was followed");
    }

    /// The admitted OpenAI-compatible client on a loopback literal does not
    /// follow even a same-origin redirect.
    #[test]
    fn a_loopback_chat_does_not_follow_a_redirect() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (base, moved) = rt.block_on(redirecting_server());
        let endpoint = format!("{base}/v1");
        let adapter = OpenAiCompatLlm::admitted(present(
            ApiClient::new(api_config(&endpoint, "contract-probe"))
                .with_content_egress_policy(AppPolicy::allow()),
        ));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let refused = block_on(dispatch_completion(
            &adapter,
            request,
            CancellationToken::new(),
        ))
        .expect_err("a redirect is a failure here");
        assert_ne!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert_eq!(
            moved.load(Ordering::SeqCst),
            0,
            "the redirect was not followed"
        );
    }

    // ----- #698 review: stream terminals and abandonment ----------------------

    fn local_auth() -> AuthorizedDispatch {
        LocalLlamaLlm { engine: None }
            .mint(&CHAT_DATA_CLASSES)
            .expect("in-process mints")
    }

    #[test]
    fn a_cancelled_stream_records_the_closed_cancelled_diagnostic() {
        let auth = local_auth();
        let stream = producer_stream(LocalLlamaLlm::template(&auth), &auth, |tx| {
            Box::pin(async move {
                let _ = tx
                    .send(TokenDelta::Cancelled {
                        full_text: String::new(),
                    })
                    .await;
            })
        });
        let (end, receipt) = block_on(terminal_of(stream));
        assert!(matches!(end, LlmStreamEnd::Cancelled), "{end:?}");
        assert_eq!(
            receipt.terminal_diagnostic,
            Some(cancelled_diagnostic(&auth))
        );
        assert_eq!(receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
    }

    /// A stream its consumer drops before the terminal still leaves exactly
    /// one cancelled receipt: not sent if its producer never ran, sent once
    /// it has.
    #[test]
    fn a_stream_dropped_before_its_terminal_records_one_cancelled_receipt() {
        let auth = local_auth();
        let expected = cancelled_diagnostic(&auth);

        let capture = ReceiptCapture::start();
        drop(producer_stream(
            LocalLlamaLlm::template(&auth),
            &auth,
            |_tx| Box::pin(std::future::pending::<()>()),
        ));
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert!(
            receipts[0].data_classes.is_empty(),
            "never polled, nothing left"
        );
        assert_eq!(receipts[0].terminal_diagnostic, Some(expected.clone()));

        let capture = ReceiptCapture::start();
        let mut stream = producer_stream(LocalLlamaLlm::template(&auth), &auth, |tx| {
            Box::pin(async move {
                let _ = tx
                    .send(TokenDelta::Delta {
                        content: "he".to_string(),
                        finish_reason: None,
                    })
                    .await;
                std::future::pending::<()>().await;
            })
        });
        let first = block_on(stream.next());
        assert!(
            matches!(first, Some(LlmStreamItem::Delta { .. })),
            "{first:?}"
        );
        drop(stream);
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts[0].data_classes, CHAT_DATA_CLASSES.to_vec());
        assert_eq!(receipts[0].terminal_diagnostic, Some(expected));

        // A stream that reached its terminal records nothing more on drop.
        let capture = ReceiptCapture::start();
        let stream = producer_stream(LocalLlamaLlm::template(&auth), &auth, |tx| {
            Box::pin(async move {
                let _ = tx
                    .send(TokenDelta::Cancelled {
                        full_text: String::new(),
                    })
                    .await;
            })
        });
        let _ = block_on(terminal_of(stream));
        assert!(capture.finish().is_empty());
    }

    // ----- #698 review: in-process engines -----------------------------------

    /// The in-process engines render grounded chat into their own template;
    /// they do not advertise caller-rendered messages and refuse them.
    #[test]
    fn in_process_engines_refuse_caller_rendered_messages() {
        let local = LocalLlamaLlm { engine: None };
        let retired = RetiredMistralRsLlm { engine: None };
        assert!(!local.capabilities().accepts_caller_messages);
        assert!(!retired.capabilities().accepts_caller_messages);

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let providers: [&dyn RoutedLlm; 2] = [&local, &retired];
        for provider in providers {
            let messages = || LlmRequest {
                auth: provider.mint(&CHAT_DATA_CLASSES).expect("mint"),
                prompt: LlmPrompt::Messages(vec![llm_message(&history()[0])]),
                sampling: LlmSamplingParams::default(),
                output_form: LlmOutputForm::Unconstrained,
                cache_hint: None,
            };
            let refused = block_on(dispatch_completion(
                provider,
                messages(),
                CancellationToken::new(),
            ))
            .expect_err("messages are refused");
            assert_eq!(code_of(&refused.diagnostic), Some(Code::Unsupported));
            let refused = rt
                .block_on(dispatch_stream(
                    provider,
                    messages(),
                    CancellationToken::new(),
                ))
                .err()
                .expect("messages are refused");
            assert_eq!(code_of(&refused.diagnostic), Some(Code::Unsupported));
        }
    }

    #[cfg(feature = "llm-llama")]
    #[test]
    fn evicted_llama_completes_on_an_executor_thread_without_tokio() {
        std::thread::spawn(|| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let (slot, spec) = crate::llm::engine::scheduled_test_slot();
            let scheduler = spec.scheduler.clone();
            drop(LlmEngine::load_slot(&slot, Some(spec), false).unwrap());
            let stt = scheduler
                .admit(crate::settings::compute::model_request(
                    audio_graph_local_compute::WorkloadKind::SttLive,
                    100,
                    false,
                ))
                .unwrap();
            assert!(!slot.lock().unwrap().resident.as_ref().unwrap().is_loaded());
            drop(stt);

            let local = LocalLlamaLlm::new(Arc::new(slot));
            let request = local
                .chat_request(&history(), "graph", Default::default())
                .unwrap();
            let answer = block_on(local.complete(request, CancellationToken::new())).unwrap();
            assert_eq!(answer.text, "reloaded");
        })
        .join()
        .unwrap();
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn pre_cancelled_local_calls_leave_an_evicted_model_unloaded() {
        let (slot, spec) = crate::llm::engine::scheduled_test_slot();
        let scheduler = spec.scheduler.clone();
        drop(LlmEngine::load_slot(&slot, Some(spec), false).unwrap());
        let stt = scheduler
            .admit(crate::settings::compute::model_request(
                audio_graph_local_compute::WorkloadKind::SttLive,
                100,
                false,
            ))
            .unwrap();
        drop(stt);
        let local = LocalLlamaLlm::new(Arc::new(slot));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let request = || {
            local
                .chat_request(&history(), "graph", Default::default())
                .unwrap()
        };
        let error = local.complete(request(), cancel.clone()).await.unwrap_err();
        assert_eq!(code_of(&error.diagnostic), Some(Code::Cancelled));
        let error = local.stream(request(), cancel).await.err().unwrap();
        assert_eq!(code_of(&error.diagnostic), Some(Code::Cancelled));
        assert_eq!(scheduler.try_snapshot().unwrap().reserved_threads, 0);
    }

    #[cfg(feature = "llm-llama")]
    #[tokio::test]
    async fn cancellation_releases_a_caller_waiting_for_the_load_slot() {
        let (slot, spec) = crate::llm::engine::scheduled_test_slot();
        let slot = Arc::new(slot);
        let local = LocalLlamaLlm::new(slot.clone());
        let cancel = CancellationToken::new();
        let (release, wait) = std::sync::mpsc::channel();
        let (locked, ready) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let _guard = slot.lock().unwrap();
            locked.send(()).unwrap();
            wait.recv().unwrap();
        });
        ready.await.unwrap();
        let request = local
            .chat_request(&history(), "graph", Default::default())
            .unwrap();
        let mut call = std::pin::pin!(local.complete(request, cancel.clone()));
        assert!(
            std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        cancel.cancel();
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("cancellation must return while the slot is still locked")
            .unwrap_err();
        assert_eq!(code_of(&error.diagnostic), Some(Code::Cancelled));
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(
            LlmEngine::load_slot(local.engine.as_ref().unwrap(), Some(spec), false)
                .unwrap()
                .is_loaded()
        );
    }

    /// `complete` honours the request's sampling, as `stream` does.
    #[cfg(feature = "llm-llama")]
    #[test]
    fn the_local_engine_honours_the_request_sampling() {
        let (engine, seen) = LlmEngine::test_recording_chat_params("heron reply");
        let local = LocalLlamaLlm::new(Arc::new(Mutex::new(engine.into())));
        let sampling = LlmSamplingParams {
            max_tokens: Some(77),
            temperature: Some(0.25),
        };
        let request = local
            .chat_request(&history(), "graph", sampling)
            .expect("mint");
        let completion = block_on(dispatch_completion(
            &local,
            request,
            CancellationToken::new(),
        ))
        .expect("completed");
        assert_eq!(completion.text, "heron reply");

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let request = local
            .chat_request(&history(), "graph", sampling)
            .expect("mint");
        let _ = rt.block_on(async {
            let stream = dispatch_stream(&local, request, CancellationToken::new())
                .await
                .expect("stream");
            terminal_of(stream).await
        });

        let expected = LlmChatParams {
            max_tokens: 77,
            temperature: 0.25,
        };
        assert_eq!(*seen.lock().expect("seen"), vec![expected, expected]);
    }

    // ----- #698 review: one receipt per wire attempt --------------------------

    /// A transient failure OpenRouter retries leaves its own receipt; the
    /// completion carries the final attempt's.
    #[test]
    fn each_openrouter_retry_records_its_own_receipt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let reply = serde_json::json!({
            "model": "openrouter/served",
            "choices": [{ "message": { "content": "after the retry" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
        })
        .to_string();
        let base = rt.block_on(scripted_server(move |n, _| {
            if n == 0 {
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\n\
                 Connection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
            }
        }));
        let adapter = OpenRouterLlm::admitted(present(
            OpenRouterClient::new(openrouter_config(&format!("{base}/api/v1")))
                .with_content_egress_policy(AppPolicy::allow()),
        ));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let capture = ReceiptCapture::start();
        let completion = block_on(dispatch_completion(
            &adapter,
            request,
            CancellationToken::new(),
        ))
        .expect("completed after one retry");
        let retried = capture.finish();

        assert_eq!(completion.text, "after the retry");
        assert_eq!(completion.receipt.terminal_diagnostic, None);
        assert_eq!(completion.receipt.usage.total_tokens, Some(7));
        assert_eq!(
            retried.len(),
            1,
            "one receipt for the retried attempt: {retried:?}"
        );
        assert_eq!(retried[0].data_classes, CHAT_DATA_CLASSES.to_vec());
        assert!(retried[0].terminal_diagnostic.is_some());
    }

    // ----- #698 review: the cancel token inside run_blocking ------------------

    fn abandon_load_result(completed: bool) {
        crate::user_data::in_private_test_process(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let cancel = CancellationToken::new();
            let (loaded, loading) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let value = Arc::new(());
            let observer = Arc::downgrade(&value);
            #[cfg(feature = "llm-llama")]
            let (slot, spec) = crate::llm::engine::scheduled_test_slot();
            #[cfg(feature = "llm-llama")]
            let slot = Arc::new(slot);
            #[cfg(feature = "llm-llama")]
            let loading_slot = slot.clone();
            rt.block_on(async {
                let mut call = Box::pin(run_blocking(&cancel, move || {
                    #[cfg(feature = "llm-llama")]
                    let value = (
                        value,
                        LlmEngine::load_slot(&loading_slot, Some(spec), false).unwrap(),
                    );
                    loaded.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(10)).unwrap();
                    value
                }));
                assert!(futures_util::poll!(&mut call).is_pending());
                loading.await.unwrap();
                if completed {
                    release.send(()).unwrap();
                    // The original job finished on this one-thread pool. Its caller
                    // has not resumed to receive the loaded engine.
                    tokio::task::spawn_blocking(|| ()).await.unwrap();
                }
                cancel.cancel();
                assert!(matches!(
                    call.await,
                    Err(BlockingAbandoned::Cancelled { started: true })
                ));
                if !completed {
                    assert!(observer.upgrade().is_some(), "worker still owns its result");
                    assert!(
                        !crate::worker_group::process_workers()
                            .drain_on_exit(std::time::Instant::now())
                    );
                    release.send(()).unwrap();
                    tokio::task::spawn_blocking(|| ()).await.unwrap();
                }
            });
            // No group operation after completion may be necessary to free the result.
            #[cfg(feature = "llm-llama")]
            assert!(LlmEngine::load_slot(&slot, None, true).unwrap().is_loaded());
            assert!(
                observer.upgrade().is_none(),
                "abandoned output still retained"
            );
        });
    }

    #[test]
    fn lifetime_regression_cancel_drops_completed_load() {
        abandon_load_result(true);
    }

    #[test]
    fn lifetime_regression_abandoned_worker_drops_load_at_completion() {
        abandon_load_result(false);
    }

    /// Work queued for a blocking thread checks the token again when it
    /// starts: a cancel that lands while it waits stops it from running.
    #[test]
    fn blocking_work_cancelled_while_queued_never_runs() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("rt");
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let occupant = rt.spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx.recv().expect("the only blocking thread is busy");

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let outcome = {
            let ran = ran.clone();
            rt.block_on(async {
                let mut call = std::pin::pin!(
                    run_blocking(&cancel, move || ran.store(true, Ordering::SeqCst))
                );
                // One poll runs `run_blocking` up to its wait: the work has
                // been handed to the pool, where it queues behind the
                // occupant of the only blocking thread.
                let first = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
                assert!(first.is_pending(), "the work is queued, not run");
                cancel.cancel();
                call.await
            })
        };
        assert_eq!(
            outcome.err(),
            Some(BlockingAbandoned::Cancelled { started: false }),
            "work cancelled in the queue never started"
        );

        release_tx.send(()).expect("release");
        rt.block_on(occupant).expect("occupant");
        // The pool runs queued work in order: once this sentinel has run,
        // the abandoned closure has had its turn.
        rt.block_on(rt.spawn_blocking(|| ())).expect("sentinel");
        assert!(!ran.load(Ordering::SeqCst), "the cancelled work never ran");
    }

    // ----- #773 review: send state per attempt and per abandonment -----------

    /// A blocking call cancelled while its work was still queued moved
    /// nothing; one cancelled while an attempt was in flight is recorded as
    /// sent.
    #[test]
    fn a_cancelled_blocking_call_is_sent_only_if_an_attempt_was_in_flight() {
        use crate::llm::http_diag::wire_attempts;

        let adapter = api_request_adapter("http://127.0.0.1:9/v1", AppPolicy::allow());
        let auth = adapter.mint(&CHAT_DATA_CLASSES).expect("mint");
        let template = adapter.template(&auth);
        let queued = finish_blocking(
            &template,
            &auth,
            &AttemptHandoff::default(),
            Err(BlockingAbandoned::Cancelled { started: false }),
        )
        .expect_err("cancelled");
        assert_eq!(queued.diagnostic, cancelled_diagnostic(&auth));
        assert!(queued.receipt.data_classes.is_empty(), "nothing moved");

        let handoff = Arc::new(AttemptHandoff::default());
        let ((), _) = wire_attempts::observe_with(Some(handoff.clone()), wire_attempts::sending);
        let started = finish_blocking(
            &template,
            &auth,
            &handoff,
            Err(BlockingAbandoned::Cancelled { started: true }),
        )
        .expect_err("cancelled");
        assert_eq!(started.diagnostic, cancelled_diagnostic(&auth));
        assert_eq!(started.receipt.data_classes, CHAT_DATA_CLASSES.to_vec());
    }

    /// #773 review: the caller and the worker of a blocking call record each
    /// attempt once between them. A cancel in a retry's backoff leaves the
    /// 503 the worker's sent receipt and the caller's cancellation not sent;
    /// a cancel while an attempt is in flight leaves that attempt the
    /// caller's sent receipt and nothing more from the worker; an attempt the
    /// worker sends after the caller left is the worker's to record.
    #[test]
    fn a_blocking_call_and_its_caller_record_each_attempt_once() {
        use crate::llm::http_diag::wire_attempts;

        #[derive(Clone, Copy, Debug)]
        enum Cancel {
            InBackoff,
            InFlightRetried,
            InFlightFinal,
            BeforeSend,
        }
        let adapter = api_request_adapter("http://127.0.0.1:9/v1", AppPolicy::allow());
        let auth = adapter.mint(&CHAT_DATA_CLASSES).expect("mint");
        let template = adapter.template(&auth);
        let unavailable = diagnostic(Code::ProviderUnavailable, INFERENCE);
        for cancel in [
            Cancel::InBackoff,
            Cancel::InFlightRetried,
            Cancel::InFlightFinal,
            Cancel::BeforeSend,
        ] {
            let handoff = Arc::new(AttemptHandoff::default());
            let capture = ReceiptCapture::start();
            let mut caller = None;
            let mut cancel_now = || {
                caller = Some(
                    finish_blocking(
                        &template,
                        &auth,
                        &handoff,
                        Err(BlockingAbandoned::Cancelled { started: true }),
                    )
                    .expect_err("cancelled")
                    .receipt,
                );
            };
            let completed = || {
                Ok((
                    String::new(),
                    0,
                    WireOutcome::plain(
                        TerminalStatus::Completed,
                        ConstrainedDecodingGrade::Unconstrained,
                    ),
                ))
            };
            let _ = block_on(metered_http(HttpCaller::Task, &template, &handoff, async {
                match cancel {
                    Cancel::InBackoff => {
                        wire_attempts::sending();
                        wire_attempts::sent();
                        wire_attempts::retried(unavailable.clone(), None);
                        cancel_now();
                        // The retry loop sees the token: no retry is sent.
                        Err(HttpFailure::new(Code::Cancelled, INFERENCE))
                    }
                    Cancel::InFlightRetried => {
                        wire_attempts::sending();
                        cancel_now();
                        wire_attempts::sent();
                        wire_attempts::retried(unavailable.clone(), None);
                        Err(HttpFailure::new(Code::Cancelled, INFERENCE))
                    }
                    Cancel::InFlightFinal => {
                        wire_attempts::sending();
                        cancel_now();
                        wire_attempts::sent();
                        completed()
                    }
                    Cancel::BeforeSend => {
                        cancel_now();
                        wire_attempts::sending();
                        wire_attempts::sent();
                        completed()
                    }
                }
            }));
            let worker = capture.finish();
            let caller = caller.expect("the caller cancelled");
            let sent = |receipt: &DataMovementReceipt| !receipt.data_classes.is_empty();
            match cancel {
                Cancel::InBackoff => {
                    assert!(!sent(&caller), "{cancel:?}: the retry was never sent");
                    assert_eq!(worker.len(), 1, "{cancel:?}: {worker:?}");
                    assert!(sent(&worker[0]));
                    assert_eq!(worker[0].terminal_diagnostic, Some(unavailable.clone()));
                }
                Cancel::InFlightRetried | Cancel::InFlightFinal => {
                    assert!(sent(&caller), "{cancel:?}: the caller claimed it");
                    assert!(worker.is_empty(), "{cancel:?}: {worker:?}");
                }
                Cancel::BeforeSend => {
                    assert!(!sent(&caller), "{cancel:?}");
                    assert_eq!(worker.len(), 1, "{cancel:?}: {worker:?}");
                    assert!(sent(&worker[0]));
                }
            }
        }
    }

    /// A stream whose work an engine accepted before the stream was returned
    /// is already moving: dropped unpolled, it is recorded as sent. A stream
    /// whose producer never ran still records nothing moved.
    #[test]
    fn an_accepted_stream_dropped_unpolled_records_its_movement() {
        let auth = local_auth();
        let expected = cancelled_diagnostic(&auth);

        let capture = ReceiptCapture::start();
        drop(producer_stream_from(
            LocalLlamaLlm::template(&auth),
            &auth,
            true,
            |_tx| Box::pin(std::future::pending::<()>()),
        ));
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts[0].data_classes, CHAT_DATA_CLASSES.to_vec());
        assert_eq!(receipts[0].terminal_diagnostic, Some(expected.clone()));

        let capture = ReceiptCapture::start();
        drop(producer_stream(
            LocalLlamaLlm::template(&auth),
            &auth,
            |_tx| Box::pin(std::future::pending::<()>()),
        ));
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert!(receipts[0].data_classes.is_empty(), "never polled");
    }

    /// The native engine accepts a streamed prompt before `stream` returns,
    /// so a stream dropped before its first poll still records the prompt as
    /// moved.
    #[cfg(feature = "llm-llama")]
    #[test]
    fn a_native_stream_dropped_before_its_first_poll_records_its_movement() {
        let (engine, _seen) = LlmEngine::test_recording_chat_params("heron reply");
        let local = LocalLlamaLlm::new(Arc::new(Mutex::new(engine.into())));
        let request = local
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let capture = ReceiptCapture::start();
        let stream = rt
            .block_on(dispatch_stream(&local, request, CancellationToken::new()))
            .expect("the actor accepts the prompt");
        drop(stream);
        let receipts = capture.finish();
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        assert_eq!(receipts[0].data_classes, CHAT_DATA_CLASSES.to_vec());
    }

    /// A same-origin 307 the client follows is its own sent attempt: it
    /// leaves a receipt, and the completion carries the final attempt's,
    /// with the served model and usage.
    #[test]
    fn a_followed_redirect_records_its_own_receipt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let reply = serde_json::json!({
            "model": "openrouter/served",
            "choices": [{ "message": { "content": "after the hop" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
        })
        .to_string();
        let base = rt.block_on(scripted_server(move |n, _| {
            if n == 0 {
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /moved/chat/completions\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
            }
        }));
        let adapter = OpenRouterLlm::admitted(present(
            OpenRouterClient::new(openrouter_config(&format!("{base}/api/v1")))
                .with_content_egress_policy(AppPolicy::allow()),
        ));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let capture = ReceiptCapture::start();
        let completion = block_on(dispatch_completion(
            &adapter,
            request,
            CancellationToken::new(),
        ))
        .expect("completed after the hop");
        let hops = capture.finish();

        assert_eq!(completion.text, "after the hop");
        assert_eq!(completion.receipt.usage.total_tokens, Some(7));
        assert!(completion.receipt.served_model.is_some());
        assert_eq!(
            hops.len(),
            1,
            "one receipt for the redirected send: {hops:?}"
        );
        assert_eq!(hops[0].data_classes, CHAT_DATA_CLASSES.to_vec());
        assert_eq!(hops[0].usage, UsageReport::default());
    }

    /// A 503 OpenRouter retries was sent; a retry a settings save refuses at
    /// admission during the backoff was not. Each attempt is classified by
    /// its own send.
    #[test]
    fn a_retry_refused_after_a_sent_attempt_records_no_movement() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        let base = rt.block_on(scripted_server(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
                .to_string()
        }));
        let config = openrouter_config(&format!("{base}/api/v1"));
        let client =
            OpenRouterClient::new(config.clone()).with_content_egress_policy(AppPolicy::allow());
        let slot: ClientSlot<OpenRouterClient> = Arc::new(Mutex::new(Some(client.clone())));
        let adapter =
            OpenRouterLlm::admitted(AdmittedClient::Present(client.admitted_from(slot.clone())));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        // The second ask for leave comes after the 503's backoff: a save
        // has replaced the slot's client by then.
        let asked = std::cell::Cell::new(0);
        crate::llm::http_diag::before_leave::set(move || {
            asked.set(asked.get() + 1);
            if asked.get() == 2 {
                let mut replaced = config.clone();
                replaced.model = "openrouter/another-model".to_string();
                *slot.lock().expect("slot") = Some(
                    OpenRouterClient::new(replaced).with_content_egress_policy(AppPolicy::allow()),
                );
            }
        });
        let capture = ReceiptCapture::start();
        let refused = block_on(dispatch_completion(
            &adapter,
            request,
            CancellationToken::new(),
        ))
        .expect_err("the retry is refused");
        let earlier = capture.finish();
        crate::llm::http_diag::before_leave::set(|| {});

        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "only the 503 was sent"
        );
        assert_eq!(earlier.len(), 1, "{earlier:?}");
        assert_eq!(earlier[0].data_classes, CHAT_DATA_CLASSES.to_vec());
        assert_eq!(code_of(&refused.diagnostic), Some(Code::PolicyBlocked));
        assert!(
            refused.receipt.data_classes.is_empty(),
            "the refused retry moved nothing"
        );
    }

    /// A caller that cancels during an OpenRouter backoff stops the retry:
    /// the abandoned blocking work sends no further attempt.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_during_an_openrouter_backoff_sends_no_retry() {
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = connections.clone();
        let base = scripted_server(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
                .to_string()
        })
        .await;
        let adapter = Arc::new(openrouter_request_adapter(
            &format!("{base}/api/v1"),
            AppPolicy::allow(),
        ));
        let request = adapter
            .chat_request(&history(), "graph", LlmSamplingParams::default())
            .expect("mint");
        let cancel = CancellationToken::new();
        let call = {
            let adapter = adapter.clone();
            let cancel = cancel.clone();
            tokio::spawn(
                async move { dispatch_completion(adapter.as_ref(), request, cancel).await },
            )
        };
        let first = async {
            while connections.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the first attempt reaches the server");
        cancel.cancel();
        let refused = call.await.expect("the task ends").expect_err("cancelled");
        assert_eq!(code_of(&refused.diagnostic), Some(Code::Cancelled));
        // Past the one-second backoff, with time for a retry to land.
        tokio::time::sleep(Duration::from_millis(1800)).await;
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "no retry was sent after the cancel"
        );
    }
}
