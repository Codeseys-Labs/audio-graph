//! The LLM provider contract (issue #698, ADR-0038).
//!
//! One async trait covers blocking completion and token streaming for every
//! LLM backend. It carries no transport: adapters live in the app crate and
//! wrap their own clients. What this module fixes is the shape every adapter
//! shares and the rules every dispatch obeys:
//!
//! - A request carries a sealed [`AuthorizedDispatch`] minted for exactly one
//!   route. [`dispatch_completion`] and [`dispatch_stream`] refuse a request
//!   whose proof names another route, provider or egress boundary than the
//!   provider it is handed to. There is no list of providers anywhere in this
//!   module, so there is nothing to walk: a failed route ends the call
//!   (ADR-0038, no fallback walker).
//! - The egress policy is checked before the provider is called, so a blocked
//!   policy fails closed before any adapter can open a connection.
//! - Every call ends with a [`DataMovementReceipt`]: on success, on failure
//!   and on cancellation. A call refused before anything left the process
//!   records no data classes.

use std::pin::Pin;

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::core::{
    AuthorizedDispatch, CancellationToken, DataClass, DataMovementReceipt, EgressBoundary,
    ModelIdentitySource, ModelPlacement, ProviderId, RouteId, RuntimeDiagnostic,
    RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic, RuntimeOperation,
    RuntimeSafeRecoveryAction, UsageReport,
};

// ---------------------------------------------------------------------------
// Request
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmRole {
    System,
    User,
    Assistant,
}

impl LlmRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct LlmMessage {
    pub role: LlmRole,
    pub content: String,
}

impl std::fmt::Debug for LlmMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Content never reaches a log through a debug print.
        f.debug_struct("LlmMessage")
            .field("role", &self.role)
            .field("content_chars", &self.content.chars().count())
            .finish()
    }
}

/// What the model is asked.
#[derive(Clone, PartialEq, Eq)]
pub enum LlmPrompt {
    /// Messages the caller rendered completely, sent as they are.
    Messages(Vec<LlmMessage>),
    /// A chat turn grounded in `context`. The provider renders `context` into
    /// its own system preamble: an in-process engine applies its chat template,
    /// an HTTP adapter its system message. `history` carries user and assistant
    /// turns only.
    GroundedChat {
        context: String,
        history: Vec<LlmMessage>,
    },
}

impl std::fmt::Debug for LlmPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Messages(messages) => f
                .debug_struct("Messages")
                .field("count", &messages.len())
                .finish(),
            Self::GroundedChat { history, .. } => f
                .debug_struct("GroundedChat")
                .field("history", &history.len())
                .finish_non_exhaustive(),
        }
    }
}

/// Sampling for one request. `None` means the provider's configured value:
/// an adapter that sends from a client admitted with its own sampling refuses
/// a request asking for different values rather than ignoring them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LlmSamplingParams {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

/// The output form requested. On a blocking call it is graded, never a
/// dispatch gate (ADR-0038 sub-decision 5): the caller's validator stays the
/// admission authority. No streaming wire skin carries a constraint, so
/// [`dispatch_stream`] refuses any form but `Unconstrained` as `unsupported`
/// rather than send it unconstrained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmOutputForm {
    Unconstrained,
    JsonObject,
    /// `schema_json` is the JSON Schema document as text.
    StrictJsonSchema {
        name: String,
        schema_json: String,
    },
    /// vLLM's `structured_outputs` body field.
    VllmStructuredOutputs {
        schema_json: String,
    },
}

/// Stable-prefix prompt cache hint (ADR-0025 §2d). Providers without a prompt
/// cache ignore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmPromptCacheHint {
    pub cache_breakpoint_message_index: usize,
    pub cache_key: String,
}

/// One content-bearing LLM request, authorized for exactly one route.
pub struct LlmRequest {
    pub auth: AuthorizedDispatch,
    pub prompt: LlmPrompt,
    pub sampling: LlmSamplingParams,
    pub output_form: LlmOutputForm,
    pub cache_hint: Option<LlmPromptCacheHint>,
}

impl std::fmt::Debug for LlmRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmRequest")
            .field("route_id", &self.auth.route_id())
            .field("provider_id", &self.auth.provider_id())
            .field("prompt", &self.prompt)
            .field("output_form", &self.output_form)
            .finish_non_exhaustive()
    }
}

impl LlmRequest {
    pub fn new(auth: AuthorizedDispatch, prompt: LlmPrompt) -> Self {
        Self {
            auth,
            prompt,
            sampling: LlmSamplingParams::default(),
            output_form: LlmOutputForm::Unconstrained,
            cache_hint: None,
        }
    }

    pub fn with_sampling(mut self, sampling: LlmSamplingParams) -> Self {
        self.sampling = sampling;
        self
    }

    pub fn with_output_form(mut self, output_form: LlmOutputForm) -> Self {
        self.output_form = output_form;
        self
    }

    pub fn with_cache_hint(mut self, cache_hint: Option<LlmPromptCacheHint>) -> Self {
        self.cache_hint = cache_hint;
        self
    }

    /// The data classes this request's content carries, whatever the proof
    /// was minted for: every prompt is [`DataClass::Prompts`], and a grounded
    /// chat with non-empty context also carries [`DataClass::GraphContext`].
    pub fn carried_data_classes(&self) -> Vec<DataClass> {
        let mut classes = vec![DataClass::Prompts];
        if matches!(&self.prompt, LlmPrompt::GroundedChat { context, .. } if !context.is_empty()) {
            classes.push(DataClass::GraphContext);
        }
        classes
    }

    /// Recheck every admitted data class, and every class the prompt itself
    /// carries, against the sealed policy. A carried class the proof was not
    /// minted for fails closed, so a receipt built from the proof always
    /// names every class that moved. Adapters call this as the last step
    /// before content can leave the process.
    pub fn check_egress(&self) -> Result<(), RuntimeDiagnostic> {
        for &data_class in self.auth.data_classes() {
            self.auth.check(data_class)?;
        }
        for data_class in self.carried_data_classes() {
            self.auth.check(data_class)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

/// The normalized terminal status of one call (ADR-0038).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmTerminalStatus {
    Completed,
    Truncated,
    Refused,
    Failed,
    TransportLost,
}

/// A provider finish reason, normalized once at the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmFinishReason {
    Stop,
    Length,
    ContentFilter,
    ToolCalls,
    Error,
    Unknown,
}

impl LlmFinishReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::ToolCalls => "tool_calls",
            Self::Error => "error",
            Self::Unknown => "unknown",
        }
    }
}

/// How strongly the request form that was sent constrained generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmConstrainedDecoding {
    GuaranteedConstrained,
    AdvertisedHint,
    Unconstrained,
}

/// A finished blocking completion.
#[derive(Clone, PartialEq, Eq)]
pub struct LlmCompletion {
    pub text: String,
    pub terminal_status: LlmTerminalStatus,
    pub finish_reason: Option<LlmFinishReason>,
    pub constrained_decoding: LlmConstrainedDecoding,
    /// OpenRouter's upstream provider, sanitized. `None` elsewhere.
    pub served_upstream_provider: Option<String>,
    pub usage: UsageReport,
    pub receipt: DataMovementReceipt,
}

impl std::fmt::Debug for LlmCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmCompletion")
            .field("text_chars", &self.text.chars().count())
            .field("terminal_status", &self.terminal_status)
            .field("usage", &self.usage)
            .field("receipt", &self.receipt)
            .finish_non_exhaustive()
    }
}

/// A call that ended without a completion. The receipt records what moved
/// before it ended: none of its data classes when nothing left the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmCallError {
    pub diagnostic: RuntimeDiagnostic,
    /// Boxed: a receipt is large, and an error travels by value.
    pub receipt: Box<DataMovementReceipt>,
}

/// How a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmStreamEnd {
    Done { finish_reason: LlmFinishReason },
    Failed(RuntimeDiagnostic),
    Cancelled,
}

/// One item of a token stream. A stream yields any number of deltas, then
/// exactly one terminal, then ends.
#[derive(Clone, PartialEq, Eq)]
pub enum LlmStreamItem {
    Delta {
        content: String,
        finish_reason: Option<LlmFinishReason>,
    },
    Terminal {
        end: LlmStreamEnd,
        /// Everything generated, for a partial reply on failure or cancel.
        full_text: String,
        usage: Option<UsageReport>,
        /// Boxed so a delta stays small.
        receipt: Box<DataMovementReceipt>,
    },
}

impl std::fmt::Debug for LlmStreamItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Delta { finish_reason, .. } => f
                .debug_struct("Delta")
                .field("finish_reason", finish_reason)
                .finish_non_exhaustive(),
            Self::Terminal {
                end,
                usage,
                receipt,
                ..
            } => f
                .debug_struct("Terminal")
                .field("end", end)
                .field("usage", usage)
                .field("receipt", receipt)
                .finish_non_exhaustive(),
        }
    }
}

pub type LlmEventStream = Pin<Box<dyn Stream<Item = LlmStreamItem> + Send>>;

/// What one route's provider can do. Static per route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmCapabilities {
    pub route_id: RouteId,
    pub provider_id: ProviderId,
    pub egress: EgressBoundary,
    pub supports_blocking: bool,
    pub supports_streaming: bool,
    pub supports_cancellation: bool,
    /// Whether [`LlmPrompt::Messages`] is accepted. A provider that renders
    /// only grounded chat into its own template reports `false`.
    pub accepts_caller_messages: bool,
    /// The strongest grade the route's endpoint can be credited with.
    pub constrained_decoding: LlmConstrainedDecoding,
    /// Per-endpoint facts, `None` when undocumented (never an aggregate).
    pub max_context_tokens: Option<u32>,
    pub max_completion_tokens: Option<u32>,
}

/// One route's LLM provider: blocking completion and token streaming.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn capabilities(&self) -> LlmCapabilities;

    async fn complete(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmCompletion, LlmCallError>;

    async fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> Result<LlmEventStream, LlmCallError>;
}

// ---------------------------------------------------------------------------
// Dispatch: one provider, one route, no walker
// ---------------------------------------------------------------------------

/// Refuse a proof minted for another route, provider or egress boundary than
/// `capabilities` describes. This is the whole of route selection at dispatch:
/// one provider is checked against one proof, and a mismatch ends the call.
pub fn ensure_dispatch_matches(
    capabilities: &LlmCapabilities,
    auth: &AuthorizedDispatch,
) -> Result<(), RuntimeDiagnostic> {
    if capabilities.route_id == auth.route_id()
        && capabilities.provider_id == auth.provider_id()
        && capabilities.egress == auth.egress()
    {
        Ok(())
    } else {
        Err(llm_diagnostic(
            RuntimeErrorCode::PolicyBlocked,
            RuntimeSafeRecoveryAction::ReviewPolicy,
            auth,
        ))
    }
}

/// The gate both dispatch entry points run before the provider is called.
fn admit(
    capabilities: &LlmCapabilities,
    request: &LlmRequest,
    cancel: &CancellationToken,
    streaming: bool,
) -> Result<(), LlmCallError> {
    let template = LlmReceiptTemplate::from_dispatch(&request.auth, "unsent", None, None);
    let refuse = |diagnostic: RuntimeDiagnostic| LlmCallError {
        receipt: Box::new(template.not_sent(diagnostic.clone())),
        diagnostic,
    };
    ensure_dispatch_matches(capabilities, &request.auth).map_err(refuse)?;
    request.check_egress().map_err(refuse)?;
    let supported = if streaming {
        capabilities.supports_streaming
    } else {
        capabilities.supports_blocking
    };
    let prompt_supported =
        capabilities.accepts_caller_messages || !matches!(request.prompt, LlmPrompt::Messages(_));
    // No streaming wire skin carries an output constraint, so a constrained
    // stream would quietly come back unconstrained. It is refused before the
    // provider can send anything.
    let form_supported = !streaming || matches!(request.output_form, LlmOutputForm::Unconstrained);
    if !supported || !prompt_supported || !form_supported {
        return Err(refuse(llm_diagnostic(
            RuntimeErrorCode::Unsupported,
            RuntimeSafeRecoveryAction::ChooseSupportedProvider,
            &request.auth,
        )));
    }
    if cancel.is_cancelled() {
        return Err(refuse(cancelled_diagnostic(&request.auth)));
    }
    Ok(())
}

/// Run one blocking completion on the one provider the request was authorized
/// for. A refusal here happens before the provider is called.
pub async fn dispatch_completion(
    provider: &dyn LlmProvider,
    request: LlmRequest,
    cancel: CancellationToken,
) -> Result<LlmCompletion, LlmCallError> {
    admit(&provider.capabilities(), &request, &cancel, false)?;
    provider.complete(request, cancel).await
}

/// Open one token stream on the one provider the request was authorized for.
/// A request with an output form other than `Unconstrained` is refused as
/// `unsupported` here, before the provider is called.
pub async fn dispatch_stream(
    provider: &dyn LlmProvider,
    request: LlmRequest,
    cancel: CancellationToken,
) -> Result<LlmEventStream, LlmCallError> {
    admit(&provider.capabilities(), &request, &cancel, true)?;
    provider.stream(request, cancel).await
}

// ---------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------

/// The parts of a call's receipt known before the call. Adapters build one
/// from the request's proof, then finish it as the call ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmReceiptTemplate {
    route_id: RouteId,
    provider_id: ProviderId,
    endpoint_class: &'static str,
    egress: EgressBoundary,
    requested_model: Option<String>,
    model_placement: ModelPlacement,
    data_classes: Vec<crate::core::DataClass>,
}

impl LlmReceiptTemplate {
    /// A template for a call refused before a proof could be minted (a
    /// blocked policy, say): it records the route the call was aimed at.
    pub fn unminted(
        route_id: RouteId,
        provider_id: ProviderId,
        endpoint_class: &'static str,
        egress: EgressBoundary,
        requested_model: Option<String>,
        model_placement: ModelPlacement,
    ) -> Self {
        Self {
            route_id,
            provider_id,
            endpoint_class,
            egress,
            requested_model,
            model_placement,
            data_classes: Vec::new(),
        }
    }

    /// `requested_model` must already be redacted for its placement.
    /// `model_placement` defaults by egress: in-process is local, anything
    /// else remote unless the adapter knows better.
    pub fn from_dispatch(
        auth: &AuthorizedDispatch,
        endpoint_class: &'static str,
        requested_model: Option<String>,
        model_placement: Option<ModelPlacement>,
    ) -> Self {
        let model_placement = model_placement.unwrap_or(match auth.egress() {
            EgressBoundary::LocalInProcess | EgressBoundary::LoopbackEndpoint => {
                ModelPlacement::Local
            }
            EgressBoundary::Cloud => ModelPlacement::Remote,
        });
        Self {
            route_id: auth.route_id(),
            provider_id: auth.provider_id(),
            endpoint_class,
            egress: auth.egress(),
            requested_model,
            model_placement,
            data_classes: auth.data_classes().to_vec(),
        }
    }

    /// Re-point the receipt at the live route an adapter refined to within
    /// the same provider (ADR-0038: refinement never changes the provider).
    pub fn with_route(mut self, route_id: RouteId) -> Self {
        self.route_id = route_id;
        self
    }

    pub fn route_id(&self) -> RouteId {
        self.route_id
    }

    /// A call that ended before any content left the process.
    pub fn not_sent(&self, diagnostic: RuntimeDiagnostic) -> DataMovementReceipt {
        self.receipt(Vec::new(), None, UsageReport::default(), Some(diagnostic))
    }

    /// A call whose content was handed to the provider. `served_model` must be
    /// sanitized; `terminal_diagnostic` is set when the call failed after send.
    pub fn sent(
        &self,
        served_model: Option<String>,
        usage: UsageReport,
        terminal_diagnostic: Option<RuntimeDiagnostic>,
    ) -> DataMovementReceipt {
        self.receipt(
            self.data_classes.clone(),
            served_model,
            usage,
            terminal_diagnostic,
        )
    }

    fn receipt(
        &self,
        data_classes: Vec<crate::core::DataClass>,
        served_model: Option<String>,
        usage: UsageReport,
        terminal_diagnostic: Option<RuntimeDiagnostic>,
    ) -> DataMovementReceipt {
        let model_identity_source = if served_model.is_some() {
            ModelIdentitySource::Served
        } else {
            ModelIdentitySource::Requested
        };
        DataMovementReceipt {
            route_id: self.route_id.0.to_string(),
            provider_id: self.provider_id.0.to_string(),
            endpoint_class: self.endpoint_class.to_string(),
            egress: self.egress,
            requested_model: self.requested_model.clone(),
            served_model,
            model_identity_source,
            model_placement: self.model_placement,
            data_classes,
            usage,
            terminal_diagnostic,
        }
    }
}

fn llm_diagnostic(
    code: RuntimeErrorCode,
    action: RuntimeSafeRecoveryAction,
    auth: &AuthorizedDispatch,
) -> RuntimeDiagnostic {
    RuntimeErrorDiagnostic::new(
        code,
        false,
        action,
        RuntimeDiagnosticContext::new(auth.operation()).with_transport(auth.transport()),
    )
    .into()
}

/// The closed diagnostic for a call its caller cancelled.
pub fn cancelled_diagnostic(auth: &AuthorizedDispatch) -> RuntimeDiagnostic {
    llm_diagnostic(
        RuntimeErrorCode::Cancelled,
        RuntimeSafeRecoveryAction::None,
        auth,
    )
}

/// The closed diagnostic for an operation the route cannot serve.
pub fn unsupported_diagnostic(auth: &AuthorizedDispatch) -> RuntimeDiagnostic {
    llm_diagnostic(
        RuntimeErrorCode::Unsupported,
        RuntimeSafeRecoveryAction::ChooseSupportedProvider,
        auth,
    )
}

/// `RuntimeOperation` every LLM dispatch is admitted under.
pub const LLM_OPERATION: RuntimeOperation = RuntimeOperation::LanguageModelInference;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::core::{
        DataClass, DispatchAdmission, PrivacyMode, ProviderContentEgressPolicy, RuntimeTransport,
        authorize_dispatch,
    };

    /// Polls a future that never waits on anything external.
    fn ready<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
    }

    fn next_item(stream: &mut LlmEventStream) -> Option<LlmStreamItem> {
        let mut cx = Context::from_waker(Waker::noop());
        match stream.as_mut().poll_next(&mut cx) {
            Poll::Ready(item) => item,
            Poll::Pending => panic!("fake stream is never pending"),
        }
    }

    const ROUTE: RouteId = RouteId("route.fake_cloud");
    const PROVIDER: ProviderId = ProviderId("llm.fake_cloud");

    fn admission(policy: ProviderContentEgressPolicy) -> DispatchAdmission {
        DispatchAdmission {
            route_id: ROUTE,
            provider_id: PROVIDER,
            egress: EgressBoundary::Cloud,
            route_enabled: true,
            privacy_mode: PrivacyMode::ByokCloud,
            egress_policy: policy,
            operation: LLM_OPERATION,
            transport: RuntimeTransport::Http,
            data_classes: vec![DataClass::Prompts, DataClass::GraphContext],
        }
    }

    fn authorized() -> AuthorizedDispatch {
        authorize_dispatch(admission(ProviderContentEgressPolicy::allow("byok_cloud")))
            .expect("an allowed cloud admission mints")
    }

    fn request() -> LlmRequest {
        LlmRequest::new(
            authorized(),
            LlmPrompt::GroundedChat {
                context: "graph".to_string(),
                history: vec![LlmMessage {
                    role: LlmRole::User,
                    content: "hello".to_string(),
                }],
            },
        )
    }

    /// A provider that records each call and the cancel state it saw.
    struct FakeProvider {
        capabilities: LlmCapabilities,
        calls: AtomicUsize,
        usage: UsageReport,
        saw_cancelled: Mutex<Vec<bool>>,
    }

    impl FakeProvider {
        fn new(route_id: RouteId) -> Self {
            Self {
                capabilities: LlmCapabilities {
                    route_id,
                    provider_id: PROVIDER,
                    egress: EgressBoundary::Cloud,
                    supports_blocking: true,
                    supports_streaming: true,
                    supports_cancellation: true,
                    accepts_caller_messages: true,
                    constrained_decoding: LlmConstrainedDecoding::Unconstrained,
                    max_context_tokens: None,
                    max_completion_tokens: None,
                },
                calls: AtomicUsize::new(0),
                usage: UsageReport {
                    input_tokens: Some(12),
                    output_tokens: Some(3),
                    total_tokens: Some(15),
                    cache_read_tokens: Some(8),
                    cache_write_tokens: Some(4),
                    ..UsageReport::default()
                },
                saw_cancelled: Mutex::new(Vec::new()),
            }
        }

        fn template(request: &LlmRequest) -> LlmReceiptTemplate {
            LlmReceiptTemplate::from_dispatch(
                &request.auth,
                "cloud_http",
                Some("fake-model".to_string()),
                None,
            )
        }
    }

    #[async_trait]
    impl LlmProvider for FakeProvider {
        fn capabilities(&self) -> LlmCapabilities {
            self.capabilities.clone()
        }

        async fn complete(
            &self,
            request: LlmRequest,
            cancel: CancellationToken,
        ) -> Result<LlmCompletion, LlmCallError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.saw_cancelled
                .lock()
                .unwrap()
                .push(cancel.is_cancelled());
            let template = Self::template(&request);
            if cancel.is_cancelled() {
                let diagnostic = cancelled_diagnostic(&request.auth);
                return Err(LlmCallError {
                    receipt: Box::new(template.not_sent(diagnostic.clone())),
                    diagnostic,
                });
            }
            Ok(LlmCompletion {
                text: "reply".to_string(),
                terminal_status: LlmTerminalStatus::Completed,
                finish_reason: Some(LlmFinishReason::Stop),
                constrained_decoding: LlmConstrainedDecoding::Unconstrained,
                served_upstream_provider: None,
                usage: self.usage.clone(),
                receipt: template.sent(Some("served-model".to_string()), self.usage.clone(), None),
            })
        }

        async fn stream(
            &self,
            request: LlmRequest,
            cancel: CancellationToken,
        ) -> Result<LlmEventStream, LlmCallError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let template = Self::template(&request);
            let usage = self.usage.clone();
            let items = vec![
                LlmStreamItem::Delta {
                    content: "re".to_string(),
                    finish_reason: None,
                },
                LlmStreamItem::Terminal {
                    end: if cancel.is_cancelled() {
                        LlmStreamEnd::Cancelled
                    } else {
                        LlmStreamEnd::Done {
                            finish_reason: LlmFinishReason::Stop,
                        }
                    },
                    full_text: "re".to_string(),
                    usage: Some(usage.clone()),
                    receipt: Box::new(template.sent(None, usage, None)),
                },
            ];
            Ok(Box::pin(IterStream(items.into_iter())))
        }
    }

    struct IterStream(std::vec::IntoIter<LlmStreamItem>);

    impl Stream for IterStream {
        type Item = LlmStreamItem;
        fn poll_next(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<LlmStreamItem>> {
            Poll::Ready(self.0.next())
        }
    }

    #[test]
    fn the_provider_trait_is_object_safe_and_shared_as_arc_dyn() {
        let provider: Arc<dyn LlmProvider> = Arc::new(FakeProvider::new(ROUTE));
        let completion = ready(dispatch_completion(
            provider.as_ref(),
            request(),
            CancellationToken::new(),
        ))
        .expect("the matching route completes");
        assert_eq!(completion.text, "reply");
    }

    #[test]
    fn a_blocked_policy_cannot_mint_a_proof() {
        let blocked =
            authorize_dispatch(admission(ProviderContentEgressPolicy::block("local_only")));
        assert!(blocked.is_err());
    }

    #[test]
    fn a_proof_for_another_route_is_refused_before_the_provider_is_called() {
        let provider = FakeProvider::new(RouteId("route.other"));
        let error = ready(dispatch_completion(
            &provider,
            request(),
            CancellationToken::new(),
        ))
        .expect_err("no other route is tried");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            error.diagnostic.to_string(),
            ensure_dispatch_matches(&provider.capabilities(), &request().auth)
                .unwrap_err()
                .to_string()
        );
        assert!(
            error.receipt.data_classes.is_empty(),
            "nothing left the process"
        );
        assert_eq!(error.receipt.terminal_diagnostic, Some(error.diagnostic));

        let stream_error = ready(dispatch_stream(
            &provider,
            request(),
            CancellationToken::new(),
        ));
        assert!(stream_error.is_err());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cancelled_call_never_reaches_the_provider() {
        let provider = FakeProvider::new(ROUTE);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = ready(dispatch_completion(&provider, request(), cancel.clone()))
            .expect_err("cancelled before dispatch");
        assert_eq!(
            error.diagnostic,
            cancelled_diagnostic(&request().auth),
            "a closed cancelled code"
        );
        assert!(ready(dispatch_stream(&provider, request(), cancel)).is_err());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_unsupported_operation_or_prompt_is_refused_honestly() {
        let mut provider = FakeProvider::new(ROUTE);
        provider.capabilities.supports_blocking = false;
        provider.capabilities.accepts_caller_messages = false;
        let error = ready(dispatch_completion(
            &provider,
            request(),
            CancellationToken::new(),
        ))
        .expect_err("no blocking path");
        assert_eq!(error.diagnostic, unsupported_diagnostic(&request().auth));

        let messages = LlmRequest::new(authorized(), LlmPrompt::Messages(Vec::new()));
        assert!(
            ready(dispatch_stream(
                &provider,
                messages,
                CancellationToken::new()
            ))
            .is_err()
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    /// A stream cannot carry an output constraint, so a constrained streaming
    /// request is refused as unsupported before the provider is called. The
    /// same request on the blocking path still reaches the provider.
    #[test]
    fn a_constrained_output_form_is_refused_on_a_stream_before_any_send() {
        let provider = FakeProvider::new(ROUTE);
        let constrained = [
            LlmOutputForm::JsonObject,
            LlmOutputForm::StrictJsonSchema {
                name: "patch".to_string(),
                schema_json: "{\"type\":\"object\"}".to_string(),
            },
            LlmOutputForm::VllmStructuredOutputs {
                schema_json: "{\"type\":\"object\"}".to_string(),
            },
        ];
        for form in constrained {
            let error = ready(dispatch_stream(
                &provider,
                request().with_output_form(form.clone()),
                CancellationToken::new(),
            ))
            .err()
            .unwrap_or_else(|| panic!("{form:?} is refused on a stream"));
            assert_eq!(error.diagnostic, unsupported_diagnostic(&request().auth));
            assert!(error.receipt.data_classes.is_empty(), "nothing was sent");
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0, "{form:?}");
        }

        let completion = ready(dispatch_completion(
            &provider,
            request().with_output_form(LlmOutputForm::StrictJsonSchema {
                name: "patch".to_string(),
                schema_json: "{\"type\":\"object\"}".to_string(),
            }),
            CancellationToken::new(),
        ));
        assert!(completion.is_ok(), "blocking keeps its schema path");
        assert!(
            ready(dispatch_stream(
                &provider,
                request(),
                CancellationToken::new()
            ))
            .is_ok(),
            "an unconstrained stream still opens"
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    fn authorized_for(data_classes: Vec<DataClass>) -> AuthorizedDispatch {
        let mut admission = admission(ProviderContentEgressPolicy::allow("byok_cloud"));
        admission.data_classes = data_classes;
        authorize_dispatch(admission).expect("an allowed cloud admission mints")
    }

    #[test]
    fn egress_checks_the_classes_the_prompt_carries_not_only_the_minted_ones() {
        let provider = FakeProvider::new(ROUTE);
        let grounded = |auth| {
            LlmRequest::new(
                auth,
                LlmPrompt::GroundedChat {
                    context: "graph".to_string(),
                    history: Vec::new(),
                },
            )
        };

        // Grounded context the proof was not minted for never leaves.
        let error = ready(dispatch_completion(
            &provider,
            grounded(authorized_for(vec![DataClass::Prompts])),
            CancellationToken::new(),
        ))
        .expect_err("graph context was not admitted");
        assert!(matches!(
            &error.diagnostic,
            RuntimeDiagnostic::Runtime(e) if e.code == RuntimeErrorCode::PolicyBlocked
        ));
        assert!(error.receipt.data_classes.is_empty());

        // A prompt always carries `Prompts`, even when only another class was minted.
        let messages = LlmRequest::new(
            authorized_for(vec![DataClass::GraphContext]),
            LlmPrompt::Messages(Vec::new()),
        );
        assert!(messages.check_egress().is_err());

        // An empty context carries no graph context.
        let empty = LlmRequest::new(
            authorized_for(vec![DataClass::Prompts]),
            LlmPrompt::GroundedChat {
                context: String::new(),
                history: Vec::new(),
            },
        );
        assert_eq!(empty.carried_data_classes(), vec![DataClass::Prompts]);
        assert!(empty.check_egress().is_ok());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_completion_carries_its_receipt_with_cache_tokens_and_served_model() {
        let provider = FakeProvider::new(ROUTE);
        let completion = ready(dispatch_completion(
            &provider,
            request(),
            CancellationToken::new(),
        ))
        .expect("completes");
        let receipt = &completion.receipt;
        assert_eq!(receipt.route_id, ROUTE.0);
        assert_eq!(receipt.provider_id, PROVIDER.0);
        assert_eq!(receipt.egress, EgressBoundary::Cloud);
        assert_eq!(receipt.served_model.as_deref(), Some("served-model"));
        assert_eq!(receipt.model_identity_source, ModelIdentitySource::Served);
        assert_eq!(receipt.model_placement, ModelPlacement::Remote);
        assert_eq!(
            receipt.data_classes,
            vec![DataClass::Prompts, DataClass::GraphContext]
        );
        assert_eq!(receipt.usage.cache_read_tokens, Some(8));
        assert_eq!(receipt.usage.cache_write_tokens, Some(4));
        assert_eq!(receipt.terminal_diagnostic, None);
        assert_eq!(provider.saw_cancelled.lock().unwrap().as_slice(), &[false]);
    }

    #[test]
    fn a_stream_ends_in_exactly_one_terminal_with_a_receipt() {
        let provider = FakeProvider::new(ROUTE);
        let mut stream = ready(dispatch_stream(
            &provider,
            request(),
            CancellationToken::new(),
        ))
        .expect("opens");
        assert!(matches!(
            next_item(&mut stream),
            Some(LlmStreamItem::Delta { .. })
        ));
        match next_item(&mut stream) {
            Some(LlmStreamItem::Terminal {
                end,
                usage,
                receipt,
                ..
            }) => {
                assert_eq!(
                    end,
                    LlmStreamEnd::Done {
                        finish_reason: LlmFinishReason::Stop
                    }
                );
                assert_eq!(usage.and_then(|u| u.cache_read_tokens), Some(8));
                assert_eq!(
                    receipt.model_identity_source,
                    ModelIdentitySource::Requested
                );
                assert_eq!(receipt.requested_model.as_deref(), Some("fake-model"));
            }
            other => panic!("expected a terminal, got {other:?}"),
        }
        assert!(next_item(&mut stream).is_none());
    }

    #[test]
    fn a_refined_receipt_names_the_live_route() {
        let template = LlmReceiptTemplate::from_dispatch(&authorized(), "cloud_http", None, None)
            .with_route(RouteId("route.fake_cloud_pinned"));
        let receipt = template.sent(None, UsageReport::default(), None);
        assert_eq!(receipt.route_id, "route.fake_cloud_pinned");
        assert_eq!(
            receipt.provider_id, PROVIDER.0,
            "refinement keeps the provider"
        );
    }

    #[test]
    fn debug_output_carries_no_content() {
        let rendered = format!("{:?}", request());
        assert!(!rendered.contains("hello"));
        assert!(!rendered.contains("graph"));
        let message = LlmMessage {
            role: LlmRole::User,
            content: "secret words".to_string(),
        };
        assert!(!format!("{message:?}").contains("secret"));
    }
}
