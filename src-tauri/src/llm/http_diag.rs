//! Classify HTTP failures without retaining a request, headers, body, or source.

use std::fmt;

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode as Code, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction as Action, RuntimeTransport,
};
use reqwest::StatusCode;

pub(super) const INFERENCE: RuntimeDiagnosticContext =
    http_context(RuntimeOperation::LanguageModelInference);

pub(super) const fn http_context(operation: RuntimeOperation) -> RuntimeDiagnosticContext {
    RuntimeDiagnosticContext::new(operation).with_transport(RuntimeTransport::Http)
}

/// reqwest's own default bound on one redirect chain.
const MAX_REDIRECTS: usize = 10;

/// Follow a redirect only within the origin the request was addressed to.
///
/// reqwest drops `Authorization` on a cross-origin hop, so a status from there
/// says nothing about the credential this client sent, and a 307 or 308 would
/// carry the prompt to a host the egress policy never authorized. Stopping
/// hands the 3xx back to the caller, which reports a rejected request.
///
/// For a client that only fetches catalogs or runs a readiness check. A
/// client an executor job sends from uses [`job_client_builder`] and
/// [`send_admitted`] instead.
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|origin| origin.origin() == attempt.url().origin());
        if !same_origin {
            attempt.stop()
        } else if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

/// The builder for a client an executor job sends from. It sends nothing the
/// caller did not ask leave for:
///
/// - no automatic redirect: [`send_admitted`] follows a same-origin 307 or
///   308 itself, as one more attempt;
/// - no implicit retry: reqwest 0.13 otherwise resends a request on an HTTP/2
///   protocol NACK (`REFUSED_STREAM`, or a graceful `GOAWAY`) on its own
///   (`reqwest::retry` module docs). `retry::never()` is the documented way to
///   turn that off. The caller's own retry loop sees the refusal instead and
///   asks leave before resending.
///
/// hyper-util still resends a request that never left this machine because
/// the pooled connection it was given was already closed; no byte of that
/// first attempt reached the server, and reqwest exposes no setting for it.
///
/// The clients themselves are built by [`crate::http_client::build`].
pub(crate) fn job_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

/// The `LoopbackEndpoint` transport invariant (#698) for an async client: no
/// proxy (explicit or from the system), and no redirect followed. A loopback
/// proof is minted only for an IP-literal loopback host, so with these the
/// request can reach nothing but that address.
pub(crate) fn loopback_async_builder(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
}

/// Why [`send_admitted`] returned no response.
#[derive(Debug)]
pub(super) enum SendError {
    /// Leave was refused, before this attempt or a redirect hop.
    Refused(crate::llm::admission::SendRefused),
    /// The request got no response. Kept so a retry loop can classify it.
    Transport(reqwest::Error),
    /// The URL does not parse.
    InvalidUrl,
    /// More same-origin redirects than one chain may hold.
    TooManyRedirects,
    /// The chain's time ran out before a send. `sent` is whether any request
    /// of the chain had gone out by then.
    DeadlineExceeded { sent: bool },
}

impl SendError {
    pub(super) fn into_failure(self) -> HttpFailure {
        match self {
            // The caller stopped waiting: not a refusal of its client.
            Self::Refused(crate::llm::admission::SendRefused::Cancelled) => {
                HttpFailure::new(Code::Cancelled, INFERENCE)
            }
            Self::Refused(refused) => HttpFailure {
                refused_at_admission: true,
                ..HttpFailure::new(refused.report(), INFERENCE)
            },
            Self::Transport(error) => HttpFailure::request(&error, INFERENCE),
            Self::InvalidUrl => HttpFailure::new(Code::RequestRejected, INFERENCE),
            Self::TooManyRedirects => HttpFailure::new(Code::ProtocolError, INFERENCE),
            // Classified as a timeout after a send is in
            // `HttpFailure::request`: the remote effect is unknown.
            Self::DeadlineExceeded { sent: true } => HttpFailure::sent_timeout(INFERENCE),
            Self::DeadlineExceeded { sent: false } => HttpFailure::new(Code::Timeout, INFERENCE),
        }
    }
}

/// Send `request(url)` once leave is given, and follow a same-origin 307 or
/// 308 by sending again to its `Location`, asking leave again first: a
/// redirect hop is a new transport attempt.
///
/// A hop is followed only to the same origin and the same userinfo (user
/// name and password) as `url`: reqwest turns userinfo into an
/// `Authorization` header, so a `Location` that adds, changes or removes it
/// would change the credentials the request carries. A redirect that fails
/// either test, like any other response, is returned to the caller, which
/// reports a non-success status as a rejected request. 301, 302 and 303 are
/// not followed: they turn a POST into a GET without its body.
///
/// Every hop of the chain shares one `budget`: each hop is given the time that
/// remains once leave is given and its request is built, as the request's own
/// timeout. That timeout runs from the send until the response body has been
/// read, so the final response's body must be read within it too (as it had
/// to be with the blocking client, whose inner request carried the same
/// timeout). A retry by the caller starts a new chain. As under reqwest's policy, at most `MAX_REDIRECTS` requests are
/// sent, the first and nine hops; a tenth redirect ends the chain as too many.
///
/// A hop that an HTTP/2 server refuses unprocessed (see [`is_refused_stream`])
/// is sent again in place, once, after asking leave again and within the same
/// budget; reqwest's own resend stays off. A second refusal is returned.
///
/// `sent_one` is told of each request handed to the transport, answered or not,
/// as it returns; a refusal, an address that does not parse, a deadline that
/// runs out before the send and a request the builder rejects tell it nothing. It is evidence for the
/// caller's records only and changes nothing here.
///
/// The hooks above, and [`wire_attempts`], run on the thread that polls the
/// returned future. A caller that observes the call ([`wire_attempts::observe`])
/// drives it on its own thread, with [`crate::shared_runtime::block_on`].
pub(super) async fn send_admitted(
    url: &str,
    budget: std::time::Duration,
    leave: impl Fn() -> Result<(), crate::llm::admission::SendRefused>,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    sent_one: impl Fn(),
) -> Result<reqwest::Response, SendError> {
    send_admitted_with(url, budget, true, leave, request, sent_one).await
}

/// [`send_admitted`], with same-origin redirect following switched off when
/// `follow_redirects` is `false`: a loopback endpoint follows none, so a 307
/// or 308 from it is returned to the caller like any other response.
pub(super) async fn send_admitted_with(
    url: &str,
    budget: std::time::Duration,
    follow_redirects: bool,
    leave: impl Fn() -> Result<(), crate::llm::admission::SendRefused>,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    sent_one: impl Fn(),
) -> Result<reqwest::Response, SendError> {
    let deadline = std::time::Instant::now() + budget;
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let mut current = url::Url::parse(url).map_err(|_| SendError::InvalidUrl)?;
    let origin = current.origin();
    let userinfo = (
        current.username().to_owned(),
        current.password().map(str::to_owned),
    );
    let mut sent = false;
    for _ in 0..MAX_REDIRECTS {
        let mut resent = false;
        let response = loop {
            if remaining().is_zero() {
                return Err(SendError::DeadlineExceeded { sent });
            }
            #[cfg(test)]
            before_leave::run();
            leave().map_err(SendError::Refused)?;
            let builder = request(current.as_str());
            // Leave can wait on the slot's mutex: what is left is measured
            // after it, just before the send.
            let left = remaining();
            if left.is_zero() {
                return Err(SendError::DeadlineExceeded { sent });
            }
            wire_attempts::sending();
            let outcome = builder.timeout(left).send().await;
            sent = true;
            // A builder error (a header value that cannot be sent, say) is
            // returned before anything reaches the transport: not a send.
            if matches!(&outcome, Err(error) if error.is_builder()) {
                wire_attempts::not_sent();
            } else {
                sent_one();
                wire_attempts::sent();
            }
            #[cfg(test)]
            after_send::run();
            match outcome {
                Ok(response) => break response,
                Err(error) if !resent && is_refused_stream(&error) => {
                    // The refused request reached the server: its own attempt.
                    wire_attempts::retried(
                        HttpFailure::request(&error, INFERENCE).diagnostic,
                        None,
                    );
                    resent = true;
                }
                Err(error) => return Err(SendError::Transport(error)),
            }
        };
        if !follow_redirects || !matches!(response.status().as_u16(), 307 | 308) {
            return Ok(response);
        }
        let next = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|location| location.to_str().ok())
            .and_then(|location| current.join(location).ok());
        match next {
            Some(next)
                if next.origin() == origin
                    && next.username() == userinfo.0
                    && next.password() == userinfo.1.as_deref() =>
            {
                // The redirected request carried the prompt too: its own
                // attempt, answered with the redirect this chain follows.
                wire_attempts::redirected();
                current = next;
            }
            _ => return Ok(response),
        }
    }
    Err(SendError::TooManyRedirects)
}

/// The wire attempts inside one HTTP client call that the call went past
/// with another send: an OpenRouter transient retry, a vLLM structured-output
/// resend in JSON mode, a same-origin 307 or 308 [`send_admitted`] followed,
/// or its resend of a request an HTTP/2 server refused unprocessed. Each was
/// sent, so each gets its own receipt (#698):
/// [`crate::llm::provider::metered`] observes the call and records them
/// before the final attempt's receipt.
///
/// Each attempt's movement is its own: [`sent`] marks the attempt under way
/// as having reached the transport, and reporting it closes it, so the final
/// attempt is classified by its own send and never by an earlier one's.
///
/// A scoped observation follows the call across async polls. Synchronous
/// executor calls enter the same scope for the duration of their work.
pub(crate) mod wire_attempts {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use audio_graph_ipc_contract::runtime_diagnostic::RuntimeDiagnostic;

    use crate::llm::route::ReportedTokenUsage;

    /// One earlier attempt: the closed diagnostic it ended in (`None` for a
    /// redirect the chain followed) and any usage it reported.
    pub(crate) type RetriedAttempt = (Option<RuntimeDiagnostic>, Option<ReportedTokenUsage>);

    /// What one observed call reported.
    #[derive(Default)]
    struct Observation {
        attempts: Vec<RetriedAttempt>,
        /// Whether the attempt under way has reached the transport.
        current_sent: bool,
        /// The caller's side of a call that can continue after cancellation.
        handoff: Option<Arc<AttemptHandoff>>,
        /// Evidence a nested synchronous observer returned on its way out.
        nested_unwind: Option<Observed>,
    }

    /// One observed call's earlier attempts, and whether its final attempt
    /// reached the transport.
    pub(crate) struct Observed {
        pub(crate) earlier: Vec<RetriedAttempt>,
        pub(crate) final_sent: bool,
    }

    /// The one owner of each attempt's receipt when an async caller stops
    /// waiting for a completion that is still running.
    ///
    /// The worker marks each attempt in flight from just before its send
    /// until the attempt closes (a retry, a followed redirect), and its final
    /// attempt stays claimable until the call's value is handed back. A
    /// caller that cancels [`Self::abandon`]s the call and claims the attempt
    /// in flight, if any, recording it as sent itself; the worker then
    /// records no receipt for that attempt. Every attempt the caller did not
    /// claim, one sent after the caller left included, the worker records.
    #[derive(Debug, Default)]
    pub(crate) struct AttemptHandoff(Mutex<HandoffState>);

    #[derive(Debug, Default)]
    struct HandoffState {
        /// The attempt under way, counted from 0.
        attempt: u64,
        /// Whether the attempt under way may have reached the transport.
        in_flight: bool,
        /// The attempt the caller claimed when it stopped waiting.
        claimed: Option<u64>,
        abandoned: bool,
    }

    impl AttemptHandoff {
        fn state(&self) -> MutexGuard<'_, HandoffState> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn sending(&self) {
            self.state().in_flight = true;
        }

        fn not_sent(&self) {
            let mut state = self.state();
            if state.claimed != Some(state.attempt) {
                state.in_flight = false;
            }
        }

        /// Close the attempt under way; whether the caller claimed it.
        fn close(&self) -> bool {
            let mut state = self.state();
            let claimed = state.claimed == Some(state.attempt);
            state.attempt += 1;
            state.in_flight = false;
            claimed
        }

        /// The caller stops waiting. Whether it claimed an attempt in flight,
        /// whose receipt it then records as sent.
        pub(crate) fn abandon(&self) -> bool {
            let mut state = self.state();
            state.abandoned = true;
            if state.in_flight && state.claimed.is_none() {
                state.claimed = Some(state.attempt);
                true
            } else {
                false
            }
        }

        /// Whether the worker records the final attempt's receipt itself:
        /// the caller stopped waiting and did not claim it.
        pub(crate) fn worker_owns_final(&self) -> bool {
            let state = self.state();
            state.abandoned && state.claimed != Some(state.attempt)
        }
    }

    tokio::task_local! {
        static OBSERVED: RefCell<Observation>;
    }
    thread_local! {
        /// What an observed call that unwound had reported, kept for the
        /// unwind guard that records its receipts (#773 review).
        static UNWOUND: RefCell<Option<Observed>> = const { RefCell::new(None) };
    }

    /// Return panic evidence to the enclosing observation, or to the
    /// synchronous executor's unwind guard on this thread.
    pub(crate) fn resume_unwind(report: Observed, payload: Box<dyn std::any::Any + Send>) -> ! {
        let mut report = Some(report);
        if OBSERVED
            .try_with(|outer| outer.borrow_mut().nested_unwind = report.take())
            .is_err()
        {
            UNWOUND.with(|slot| slot.replace(report));
        }
        std::panic::resume_unwind(payload)
    }

    pub(crate) fn take_unwound() -> Option<Observed> {
        OBSERVED
            .try_with(|outer| outer.borrow_mut().nested_unwind.take())
            .unwrap_or_else(|_| UNWOUND.with(RefCell::take))
    }

    /// Run `call`, collecting the attempts it reports. If `call` unwinds,
    /// what it reported is left for [`take_unwound`].
    #[cfg(test)]
    pub(crate) fn observe<T>(call: impl FnOnce() -> T) -> (T, Observed) {
        observe_with(None, call)
    }

    /// [`observe`], keeping `handoff` told of each attempt's send state. An
    /// earlier attempt the caller claimed is left out of what is returned.
    pub(crate) fn observe_with<T>(
        handoff: Option<Arc<AttemptHandoff>>,
        call: impl FnOnce() -> T,
    ) -> (T, Observed) {
        // An earlier unwind that no guard consumed is not this call's.
        let _ = take_unwound();
        let observation = Observation {
            handoff,
            ..Observation::default()
        };
        let (result, report) = OBSERVED.sync_scope(RefCell::new(observation), || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(call));
            let report = observed(result.is_err());
            (result, report)
        });
        match result {
            Ok(value) => (value, report),
            Err(payload) => resume_unwind(report, payload),
        }
    }

    pub(crate) async fn observe_async<T>(
        handoff: Arc<AttemptHandoff>,
        call: impl Future<Output = T>,
    ) -> (std::thread::Result<T>, Observed) {
        use futures_util::FutureExt;
        let observation = Observation {
            handoff: Some(handoff),
            ..Observation::default()
        };
        OBSERVED
            .scope(RefCell::new(observation), async {
                let value = std::panic::AssertUnwindSafe(call).catch_unwind().await;
                let report = observed(value.is_err());
                (value, report)
            })
            .await
    }

    fn observed(unwound: bool) -> Observed {
        let mut observation = OBSERVED.with(|slot| slot.take());
        if unwound && let Some(mut nested) = observation.nested_unwind {
            observation.attempts.append(&mut nested.earlier);
            return Observed {
                earlier: observation.attempts,
                final_sent: nested.final_sent,
            };
        }
        // A panic after handoff to the transport gives us no response that
        // could disprove movement, just like cancellation during a send.
        let in_flight = unwound && observation.handoff.is_some_and(|h| h.state().in_flight);
        Observed {
            earlier: observation.attempts,
            final_sent: observation.current_sent || in_flight,
        }
    }

    fn with_observation(update: impl FnOnce(&mut Observation)) {
        let _ = OBSERVED.try_with(|slot| update(&mut slot.borrow_mut()));
    }

    /// The attempt under way is about to hand a request to the transport.
    pub(crate) fn sending() {
        with_observation(|observation| {
            if let Some(handoff) = &observation.handoff {
                handoff.sending();
            }
        });
    }

    /// The attempt under way was stopped before anything reached the
    /// transport after all.
    pub(crate) fn not_sent() {
        with_observation(|observation| {
            if let Some(handoff) = &observation.handoff {
                handoff.not_sent();
            }
        });
    }

    /// The attempt under way handed a request to the transport.
    pub(crate) fn sent() {
        with_observation(|observation| observation.current_sent = true);
    }

    /// Close the attempt under way as `attempt`, unless the caller claimed
    /// its receipt.
    fn close(observation: &mut Observation, attempt: RetriedAttempt) {
        let claimed = observation
            .handoff
            .as_ref()
            .is_some_and(|handoff| handoff.close());
        if !claimed {
            observation.attempts.push(attempt);
        }
        observation.current_sent = false;
    }

    /// Report an attempt that was sent and ended in `diagnostic`, after which
    /// the call went on to another attempt.
    pub(crate) fn retried(diagnostic: RuntimeDiagnostic, usage: Option<ReportedTokenUsage>) {
        with_observation(|observation| close(observation, (Some(diagnostic), usage)));
    }

    /// Report an attempt that was answered with a redirect the call followed.
    pub(crate) fn redirected() {
        with_observation(|observation| close(observation, (None, None)));
    }
}

/// A hook a test runs on the sending thread before each admission check, to
/// change the job's client after the executor's own check passed.
#[cfg(test)]
pub(crate) mod before_leave {
    use std::cell::RefCell;

    thread_local! {
        static HOOK: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(hook: impl FnMut() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run() {
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
}

/// A hook a test runs on the sending thread after each send, to unwind a
/// dial after its request went out.
#[cfg(test)]
pub(crate) mod after_send {
    use std::cell::RefCell;

    thread_local! {
        static HOOK: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    }

    pub(crate) fn set(hook: impl FnMut() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run() {
        let hook = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = hook {
            hook();
            HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
        }
    }
}

/// Whether an HTTP/2 server refused the request before processing it: a
/// `REFUSED_STREAM` reset or a graceful `GOAWAY`, the two protocol NACKs
/// reqwest's default policy would have resent on its own.
pub(super) fn is_refused_stream(error: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = source {
        if let Some(h2) = cause.downcast_ref::<h2::Error>() {
            return h2.is_remote()
                && ((h2.is_reset() && h2.reason() == Some(h2::Reason::REFUSED_STREAM))
                    || (h2.is_go_away() && h2.reason() == Some(h2::Reason::NO_ERROR)));
        }
        source = cause.source();
    }
    false
}

pub(super) const fn diagnostic(code: Code, context: RuntimeDiagnosticContext) -> RuntimeDiagnostic {
    let (retryable, action) = match code {
        Code::NetworkUnreachable => (true, Action::CheckNetwork),
        Code::Timeout | Code::InvalidResponse => (true, Action::Retry),
        Code::RateLimited | Code::CapacityExhausted | Code::ProviderUnavailable => {
            (true, Action::RetryAfterDelay)
        }
        Code::LocalVramExhausted | Code::LocalResourceBusy => (true, Action::RetryAfterDelay),
        Code::CredentialRejected => (false, Action::ReenterCredential),
        Code::CredentialExpired => (false, Action::RefreshCredential),
        Code::ProtocolError
        | Code::RequestRejected
        | Code::PermissionDenied
        | Code::InvalidConfiguration => (false, Action::ReviewConfiguration),
        Code::Unsupported => (false, Action::ChooseSupportedProvider),
        Code::PolicyBlocked => (false, Action::ReviewPolicy),
        Code::Cancelled | Code::Internal => (false, Action::None),
    };
    RuntimeDiagnostic::Runtime(RuntimeErrorDiagnostic::new(
        code, retryable, action, context,
    ))
}

#[cfg(feature = "provider-aws")]
pub(super) const fn with_status(
    context: RuntimeDiagnosticContext,
    status: u16,
) -> RuntimeDiagnosticContext {
    use audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass;
    match status {
        300..=399 => context.with_status_class(RuntimeStatusClass::Redirect),
        400..=499 => context.with_status_class(RuntimeStatusClass::ClientError),
        500..=599 => context.with_status_class(RuntimeStatusClass::ServerError),
        _ => context,
    }
}

/// Private recovery evidence for the projection schema downgrade. Never
/// rendered or serialized as part of the public diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SchemaRejection {
    Request,
    Model,
}

#[derive(Debug)]
pub(super) struct HttpFailure {
    pub(super) diagnostic: RuntimeDiagnostic,
    pub(super) schema_rejection: Option<SchemaRejection>,
    /// The transport's admission check refused the attempt. For the
    /// projection log's cause only; the diagnostic is the same as before.
    pub(super) refused_at_admission: bool,
    /// The usage block of a reply that failed validation, for the projection
    /// job's token line only.
    pub(super) usage: Option<crate::llm::route::ReportedTokenUsage>,
}

impl HttpFailure {
    pub(super) const fn new(code: Code, context: RuntimeDiagnosticContext) -> Self {
        Self {
            diagnostic: diagnostic(code, context),
            schema_rejection: None,
            refused_at_admission: false,
            usage: None,
        }
    }

    /// This failure, keeping the usage block the reply carried.
    pub(super) fn with_usage(self, usage: Option<crate::llm::route::ReportedTokenUsage>) -> Self {
        Self { usage, ..self }
    }

    /// Classified by the contract's shared status mapping. `credential_sent`
    /// is whether the request carried a provider credential: without one a
    /// 401 is an ordinary rejection, not a rejected credential.
    pub(super) fn status(
        status: StatusCode,
        context: RuntimeDiagnosticContext,
        credential_sent: bool,
    ) -> Self {
        let diagnostic =
            RuntimeErrorDiagnostic::from_http_status(status.as_u16(), credential_sent, context);
        Self {
            diagnostic: diagnostic.into(),
            schema_rejection: match status.as_u16() {
                400 | 422 => Some(SchemaRejection::Request),
                404 => Some(SchemaRejection::Model),
                _ => None,
            },
            refused_at_admission: false,
            usage: None,
        }
    }

    pub(super) fn request(error: &reqwest::Error, context: RuntimeDiagnosticContext) -> Self {
        let code = if error.is_timeout() {
            Code::Timeout
        } else if error.is_connect() {
            Code::NetworkUnreachable
        } else if error.is_builder() {
            Code::RequestRejected
        } else if error.is_redirect() {
            Code::ProtocolError
        } else if is_refused_stream(error) {
            // Not processed: the server said so. Safe to send again.
            Code::ProviderUnavailable
        } else {
            Code::Internal
        };
        if code == Code::Timeout {
            return Self::sent_timeout(context);
        }
        Self::new(code, context)
    }

    /// A timeout once a request was sent: a remote effect may already have
    /// happened, so it is not offered as safe to retry.
    pub(super) fn sent_timeout(context: RuntimeDiagnosticContext) -> Self {
        Self {
            diagnostic: RuntimeErrorDiagnostic::new(Code::Timeout, false, Action::None, context)
                .into(),
            schema_rejection: None,
            refused_at_admission: false,
            usage: None,
        }
    }

    pub(super) fn response(error: &reqwest::Error, context: RuntimeDiagnosticContext) -> Self {
        Self::new(
            if error.is_timeout() {
                Code::Timeout
            } else {
                Code::InvalidResponse
            },
            context,
        )
    }
}

/// A success reply's body decoded as `T` exactly as `reqwest::Response::json`
/// decodes it (the whole body, then `serde_json::from_slice`), returned with
/// the bytes it was decoded from so a separate read can look at them.
pub(super) async fn json_and_body<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<(T, bytes::Bytes), JsonBodyError> {
    let body = response.bytes().await.map_err(JsonBodyError::Read)?;
    let value = serde_json::from_slice(&body).map_err(|_| JsonBodyError::Decode)?;
    Ok((value, body))
}

/// Why [`json_and_body`] has no value: the two cases `json()` returns as
/// one `reqwest` error.
#[derive(Debug)]
pub(super) enum JsonBodyError {
    /// The body could not be read: the error `json()` returns for it.
    Read(reqwest::Error),
    /// The body is not a `T`, which `json()` returns as a decode error that
    /// is never a timeout.
    Decode,
}

impl JsonBodyError {
    /// What [`HttpFailure::response`] makes of the error `json()` returns.
    pub(super) fn into_failure(self, context: RuntimeDiagnosticContext) -> HttpFailure {
        match self {
            Self::Read(error) => HttpFailure::response(&error, context),
            Self::Decode => HttpFailure::new(Code::InvalidResponse, context),
        }
    }
}

impl fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.diagnostic, f)
    }
}

impl From<HttpFailure> for String {
    fn from(error: HttpFailure) -> Self {
        error.to_string()
    }
}

/// Canary check for what crosses a returned error, terminal frame, or log.
#[cfg(test)]
pub(super) mod canary {
    pub(crate) fn assert_absent(output: &str, canaries: &[&str]) {
        for canary in canaries {
            assert!(!output.contains(canary), "leaked {canary}: {output}");
        }
    }
}

/// Lets a test fail the next HTTP client builds on its thread, which reqwest
/// gives no way to provoke.
#[cfg(test)]
pub(crate) mod client_build {
    use std::cell::Cell;

    thread_local! {
        static FAILURES: Cell<u32> = const { Cell::new(0) };
    }

    pub(crate) fn fail_next(count: u32) {
        FAILURES.set(count);
    }

    pub(in crate::llm) fn take_failure() -> bool {
        let pending = FAILURES.get();
        FAILURES.set(pending.saturating_sub(1));
        pending > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interleaved_http_observers_own_their_attempts_and_nested_panics() {
        use wire_attempts::{observe, observe_async, redirected, sent, take_unwound};

        // This synchronous caller's pending unwind evidence must survive a
        // task that later panics while being polled on the same OS thread.
        let _ = std::panic::catch_unwind(|| {
            observe(|| {
                sent();
                panic!("synchronous caller");
            })
        });
        let both_started = tokio::sync::Barrier::new(2);
        let ok = observe_async(Default::default(), async {
            sent();
            both_started.wait().await;
        });
        let failed = observe_async(Default::default(), async {
            redirected();
            both_started.wait().await;
            observe(|| {
                redirected();
                panic!("nested call before its final send");
            });
        });
        let ((ok, sent_report), (failed, failed_report)) = tokio::join!(ok, failed);
        assert!(ok.is_ok() && sent_report.final_sent && sent_report.earlier.is_empty());
        assert!(failed.is_err() && !failed_report.final_sent);
        assert_eq!(failed_report.earlier.len(), 2);
        let synchronous = take_unwound().expect("synchronous caller's own report");
        assert!(synchronous.final_sent && synchronous.earlier.is_empty());
    }

    #[test]
    fn a_401_is_a_credential_failure_only_for_a_credential_that_was_sent() {
        let token = |status: u16, credential_sent| {
            HttpFailure::status(
                StatusCode::from_u16(status).unwrap(),
                INFERENCE,
                credential_sent,
            )
            .to_string()
        };
        assert_eq!(token(401, true), "runtime/credential_rejected");
        assert_eq!(token(401, false), "runtime/request_rejected");
        assert_eq!(token(403, true), "runtime/permission_denied");
        assert_eq!(token(429, true), "runtime/rate_limited");
    }

    /// An HTTP/2 server (prior knowledge, no TLS) that refuses every stream
    /// with `REFUSED_STREAM`, counting them.
    async fn spawn_refusing_h2() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering::SeqCst;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind h2 mock");
        let addr = listener.local_addr().expect("local addr");
        let streams = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = streams.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let counted = counted.clone();
                tokio::spawn(async move {
                    let Ok(mut connection) = h2::server::handshake(socket).await else {
                        return;
                    };
                    while let Some(Ok((_request, mut respond))) = connection.accept().await {
                        counted.fetch_add(1, SeqCst);
                        respond.send_reset(h2::Reason::REFUSED_STREAM);
                    }
                });
            }
        });
        (format!("http://{addr}/v1/chat/completions"), streams)
    }

    #[test]
    fn a_job_client_does_not_resend_a_refused_stream_on_its_own() {
        use std::sync::atomic::Ordering::SeqCst;

        let rt = tokio::runtime::Runtime::new().expect("rt");
        let send = |builder: reqwest::ClientBuilder| {
            rt.block_on(async {
                let (url, streams) = spawn_refusing_h2().await;
                let client = builder
                    .http2_prior_knowledge()
                    .build()
                    .expect("build client");
                let error = client
                    .post(&url)
                    .body("{}")
                    .send()
                    .await
                    .expect_err("every stream is refused");
                (error, streams.load(SeqCst))
            })
        };

        // reqwest's default policy resends a refused stream without asking:
        // what a job client must not do, since a resend skips admission.
        let (_, default_streams) = send(reqwest::Client::builder());
        assert!(default_streams > 1, "{default_streams}");

        let (error, streams) = send(job_client_builder());
        assert_eq!(streams, 1, "the refusal comes back to the caller instead");
        assert!(is_refused_stream(&error));
        assert_eq!(
            HttpFailure::request(&error, INFERENCE).to_string(),
            "runtime/provider_unavailable"
        );
    }

    #[test]
    fn a_refused_leave_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        // Leave is asked before anything is sent; a refusal sends nothing,
        // so no server is needed (port 9 would refuse a connection).
        let (asked, sent) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let client = job_client_builder().build().expect("build client");
        let result = crate::shared_runtime::block_on(send_admitted(
            "http://127.0.0.1:9/v1/chat/completions",
            std::time::Duration::from_secs(5),
            || {
                asked.fetch_add(1, SeqCst);
                Err(crate::llm::admission::SendRefused::Replaced)
            },
            |url| client.post(url),
            || {
                sent.fetch_add(1, SeqCst);
            },
        ));
        assert!(matches!(
            result,
            Err(SendError::Refused(
                crate::llm::admission::SendRefused::Replaced
            ))
        ));
        assert_eq!((asked.load(SeqCst), sent.load(SeqCst)), (1, 0));
        // A refusal is the admission check's cause, kept for the projection
        // log; the diagnostic is the one it always was.
        let failure = result.expect_err("refused").into_failure();
        assert!(failure.refused_at_admission);
        assert_eq!(failure.to_string(), "runtime/policy_blocked");
    }

    #[test]
    fn an_address_that_does_not_parse_sends_nothing() {
        let client = job_client_builder().build().expect("build client");
        let sent = std::cell::Cell::new(0);
        let result = crate::shared_runtime::block_on(send_admitted(
            "http://127.0.0.1:99999/v1/chat/completions",
            std::time::Duration::from_secs(5),
            || Ok(()),
            |url| client.post(url),
            || sent.set(sent.get() + 1),
        ));
        assert!(matches!(result, Err(SendError::InvalidUrl)));
        assert_eq!(sent.get(), 0);
    }

    /// Counts the connections it accepts and answers each with the next of
    /// `script`: `Some(status)` a reply with that status, `None` a close
    /// before any reply.
    async fn spawn_counting_listener(
        script: Vec<Option<u16>>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind counting listener");
        let addr = listener.local_addr().expect("local addr").to_string();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = accepted.clone();
        tokio::spawn(async move {
            for status in script {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                if let Some(status) = status {
                    let response = format!(
                        "HTTP/1.1 {status} Scripted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                }
                let _ = stream.shutdown().await;
            }
        });
        (addr, accepted)
    }

    /// Sends one request built by `extra` onto a keyless job client's POST
    /// through [`send_admitted`], waiting on the shared runtime as the
    /// executor does; returns the outcome and the sends it reported.
    fn send_counted(
        url: String,
        extra: fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> (Result<u16, SendError>, usize) {
        let client = job_client_builder().build().expect("build client");
        let sent = std::cell::Cell::new(0);
        let outcome = crate::shared_runtime::block_on(send_admitted(
            &url,
            std::time::Duration::from_secs(10),
            || Ok(()),
            |url| extra(client.post(url).body("{}")),
            || sent.set(sent.get() + 1),
        ))
        .map(|response| response.status().as_u16());
        (outcome, sent.get())
    }

    /// A request the builder rejects never reaches the transport: no send is
    /// reported and no connection is made; the error is the transport error
    /// it always was. A reply of any status and a transport error after the
    /// request went out each report one send.
    #[test]
    fn a_request_the_builder_rejects_is_not_a_send() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (addr, accepted) = rt.block_on(spawn_counting_listener(vec![Some(429), None]));
        let url = format!("http://{addr}/v1/chat/completions");

        let (outcome, sends) = send_counted(url.clone(), |builder| {
            builder.header("X-Probe", "line\nbreak")
        });
        let error = match outcome {
            Err(SendError::Transport(error)) => error,
            other => panic!("expected the builder's error: {other:?}"),
        };
        assert!(error.is_builder());
        assert_eq!(
            HttpFailure::request(&error, INFERENCE).to_string(),
            "runtime/request_rejected"
        );
        assert_eq!(sends, 0, "a rejected request reports no send");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 0);

        let (outcome, sends) = send_counted(url.clone(), |builder| builder);
        assert_eq!(outcome.expect("a 429 is a reply"), 429);
        assert_eq!(sends, 1);

        let (outcome, sends) = send_counted(url, |builder| builder);
        assert!(matches!(outcome, Err(SendError::Transport(_))));
        assert_eq!(sends, 1, "a transport error after the send is a send");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// An HTTP/1.1 server that answers each connection with the next
    /// `(status, Location)` of `script` after `delay`, and keeps each
    /// request's head. `{addr}` in a location is replaced by its own address.
    async fn spawn_redirect_mock(
        script: Vec<(u16, Option<&'static str>)>,
        delay: std::time::Duration,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind redirect mock");
        let addr = listener.local_addr().expect("local addr").to_string();
        let heads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = heads.clone();
        let own = addr.clone();
        tokio::spawn(async move {
            for (status, location) in script {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                kept.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                tokio::time::sleep(delay).await;
                let location = location
                    .map(|location| format!("Location: {}\r\n", location.replace("{addr}", &own)))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {status} Scripted\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (addr, heads)
    }

    /// Send `url` through [`send_admitted`] from a keyless job client,
    /// waiting on the shared runtime as the executor does.
    fn send_chain(url: String, budget: std::time::Duration) -> Result<u16, SendError> {
        let client = job_client_builder().build().expect("build client");
        crate::shared_runtime::block_on(send_admitted(
            &url,
            budget,
            || Ok(()),
            |url| client.post(url).body("{}"),
            || {},
        ))
        .map(|response| response.status().as_u16())
    }

    fn authorization_values(head: &str) -> Vec<&str> {
        head.lines()
            .filter(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .collect()
    }

    #[test]
    fn a_redirect_that_changes_the_userinfo_is_not_followed() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let budget = std::time::Duration::from_secs(10);
        for (base_userinfo, location) in [
            // Adds userinfo.
            ("", "http://plainuser:plainword@{addr}/moved"),
            // Changes it.
            (
                "plainuser:plainword@",
                "http://otheruser:otherword@{addr}/moved",
            ),
            // Changes only the password.
            (
                "plainuser:plainword@",
                "http://plainuser:otherword@{addr}/moved",
            ),
            // Removes it.
            ("plainuser:plainword@", "http://{addr}/moved"),
        ] {
            let (addr, heads) = rt.block_on(spawn_redirect_mock(
                vec![(307, Some(location)), (200, None)],
                std::time::Duration::ZERO,
            ));
            let url = format!("http://{base_userinfo}{addr}/v1/chat/completions");
            let status = send_chain(url, budget).expect("the 307 is returned");
            assert_eq!(status, 307, "{location}");
            assert_eq!(heads.lock().unwrap().len(), 1, "{location}");
        }
    }

    #[test]
    fn a_relative_redirect_on_a_userinfo_base_keeps_the_same_headers() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (addr, heads) = rt.block_on(spawn_redirect_mock(
            vec![(307, Some("/moved/chat/completions")), (200, None)],
            std::time::Duration::ZERO,
        ));
        let url = format!("http://plainuser:plainword@{addr}/v1/chat/completions");
        let status = send_chain(url, std::time::Duration::from_secs(10)).expect("followed");
        assert_eq!(status, 200);
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 2);
        let first = authorization_values(&heads[0]);
        assert_eq!(first.len(), 1, "{}", heads[0]);
        assert_eq!(authorization_values(&heads[1]), first);
    }

    #[test]
    fn a_redirect_chain_shares_one_deadline() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (addr, heads) = rt.block_on(spawn_redirect_mock(
            vec![(307, Some("/moved/chat/completions")), (200, None)],
            std::time::Duration::from_millis(650),
        ));
        let url = format!("http://{addr}/v1/chat/completions");
        let error = send_chain(url, std::time::Duration::from_secs(1))
            .expect_err("two 650 ms answers do not fit one second");
        assert_eq!(error.into_failure().to_string(), "runtime/timeout");
        assert!(heads.lock().unwrap().len() <= 2);
    }

    #[test]
    fn a_redirect_chain_sends_at_most_ten_requests() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (addr, heads) = rt.block_on(spawn_redirect_mock(
            vec![(307, Some("/again")); MAX_REDIRECTS + 2],
            std::time::Duration::ZERO,
        ));
        let url = format!("http://{addr}/v1/chat/completions");
        let error =
            send_chain(url, std::time::Duration::from_secs(10)).expect_err("too many redirects");
        assert!(matches!(error, SendError::TooManyRedirects));
        // The first request and nine hops, as reqwest's policy allowed.
        assert_eq!(heads.lock().unwrap().len(), 10);
    }

    /// What [`spawn_scripted_h2`] does with one stream.
    #[derive(Clone, Copy)]
    enum H2Answer {
        Refuse,
        Status(u16, Option<&'static str>),
    }

    /// An HTTP/2 server (prior knowledge, no TLS) that answers its streams by
    /// `script`, in order, and keeps each stream's path.
    async fn spawn_scripted_h2(
        script: Vec<H2Answer>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind h2 mock");
        let addr = listener.local_addr().expect("local addr");
        let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = paths.clone();
        let script = std::sync::Arc::new(std::sync::Mutex::new(script.into_iter()));
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (kept, script) = (kept.clone(), script.clone());
                tokio::spawn(async move {
                    let Ok(mut connection) = h2::server::handshake(socket).await else {
                        return;
                    };
                    while let Some(Ok((request, mut respond))) = connection.accept().await {
                        kept.lock().unwrap().push(request.uri().path().to_string());
                        let answer = script.lock().unwrap().next();
                        match answer {
                            Some(H2Answer::Status(status, location)) => {
                                let mut response = tauri::http::Response::builder().status(status);
                                if let Some(location) = location {
                                    response = response.header("location", location);
                                }
                                let _ = respond.send_response(response.body(()).unwrap(), true);
                            }
                            Some(H2Answer::Refuse) | None => {
                                respond.send_reset(h2::Reason::REFUSED_STREAM);
                            }
                        }
                    }
                });
            }
        });
        (format!("http://{addr}/v1/chat/completions"), paths)
    }

    /// Send `url` from an HTTP/2 job client through [`send_admitted`], with
    /// `leave` answering each ask by its number (0 first).
    fn send_h2(
        url: String,
        leave: impl Fn(usize) -> Result<(), crate::llm::admission::SendRefused> + Send + 'static,
    ) -> (Result<u16, SendError>, usize) {
        let client = job_client_builder()
            .http2_prior_knowledge()
            .build()
            .expect("build client");
        let (asked, sent) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let result = crate::shared_runtime::block_on(send_admitted(
            &url,
            std::time::Duration::from_secs(10),
            || {
                let ask = asked.get();
                asked.set(ask + 1);
                leave(ask)
            },
            |url| client.post(url).body("{}"),
            || sent.set(sent.get() + 1),
        ))
        .map(|response| response.status().as_u16());
        // Every send the server saw was reported, and nothing else: a
        // refused ask is not a send.
        let refused = matches!(result, Err(SendError::Refused(_)));
        assert_eq!(sent.get(), asked.get() - usize::from(refused));
        (result, asked.get())
    }

    #[test]
    fn a_refused_stream_is_sent_again_once_after_asking_leave() {
        let rt = tokio::runtime::Runtime::new().expect("rt");

        // Refused, then accepted: two streams, two asks.
        let (url, paths) = rt.block_on(spawn_scripted_h2(vec![
            H2Answer::Refuse,
            H2Answer::Status(200, None),
        ]));
        let (result, asked) = send_h2(url, |_| Ok(()));
        assert_eq!(result.expect("the resend is answered"), 200);
        assert_eq!(asked, 2);
        assert_eq!(paths.lock().unwrap().len(), 2);

        // Refused twice: the second refusal is returned, as before.
        let (url, paths) = rt.block_on(spawn_scripted_h2(vec![H2Answer::Refuse; 3]));
        let (result, asked) = send_h2(url, |_| Ok(()));
        let Err(SendError::Transport(error)) = result else {
            panic!("a second refusal is returned");
        };
        assert!(is_refused_stream(&error));
        assert_eq!((asked, paths.lock().unwrap().len()), (2, 2));

        // A save between the refusal and the resend stops the resend.
        let (url, paths) = rt.block_on(spawn_scripted_h2(vec![
            H2Answer::Refuse,
            H2Answer::Status(200, None),
        ]));
        let (result, asked) = send_h2(url, |ask| match ask {
            0 => Ok(()),
            _ => Err(crate::llm::admission::SendRefused::Replaced),
        });
        let error = result.expect_err("the resend is refused");
        assert_eq!(error.into_failure().to_string(), "runtime/policy_blocked");
        assert_eq!((asked, paths.lock().unwrap().len()), (2, 1));
    }

    /// [`send_h2`] under [`wire_attempts::observe`]: the earlier attempts
    /// the chain reported (each one's diagnostic, `None` for a followed
    /// redirect) and whether its final attempt reached the transport.
    fn observe_h2(
        url: String,
        leave: impl Fn(usize) -> Result<(), crate::llm::admission::SendRefused> + Send + 'static,
    ) -> (Result<u16, SendError>, Vec<Option<String>>, bool) {
        let client = job_client_builder()
            .http2_prior_knowledge()
            .build()
            .expect("build client");
        let asked = std::cell::Cell::new(0);
        let (result, observed) = wire_attempts::observe(|| {
            crate::shared_runtime::block_on(send_admitted(
                &url,
                std::time::Duration::from_secs(10),
                || {
                    let ask = asked.get();
                    asked.set(ask + 1);
                    leave(ask)
                },
                |url| client.post(url).body("{}"),
                || {},
            ))
            .map(|response| response.status().as_u16())
        });
        let earlier = observed
            .earlier
            .into_iter()
            .map(|(diagnostic, _)| diagnostic.map(|d| d.to_string()))
            .collect();
        (result, earlier, observed.final_sent)
    }

    /// #773 review: a redirect the chain follows and a refused stream it
    /// sends again are each their own wire attempt, and the final attempt's
    /// movement is its own: a resend refused at admission sent nothing.
    #[test]
    fn each_followed_redirect_and_refused_stream_is_its_own_wire_attempt() {
        let rt = tokio::runtime::Runtime::new().expect("rt");

        // A direct answer: one attempt, nothing earlier.
        let (url, _) = rt.block_on(spawn_scripted_h2(vec![H2Answer::Status(200, None)]));
        let (result, earlier, final_sent) = observe_h2(url, |_| Ok(()));
        assert_eq!(result.expect("answered"), 200);
        assert!(earlier.is_empty(), "{earlier:?}");
        assert!(final_sent);

        // Redirected, the hop refused, the resend answered: three sends.
        let (url, _) = rt.block_on(spawn_scripted_h2(vec![
            H2Answer::Status(307, Some("/moved/chat/completions")),
            H2Answer::Refuse,
            H2Answer::Status(200, None),
        ]));
        let (result, earlier, final_sent) = observe_h2(url, |_| Ok(()));
        assert_eq!(result.expect("the resent hop is answered"), 200);
        assert_eq!(
            earlier,
            [None, Some("runtime/provider_unavailable".to_string())]
        );
        assert!(final_sent);

        // Refused, then a save stops the resend: the refused stream was
        // sent, the resend was not.
        let (url, paths) = rt.block_on(spawn_scripted_h2(vec![
            H2Answer::Refuse,
            H2Answer::Status(200, None),
        ]));
        let (result, earlier, final_sent) = observe_h2(url, |ask| match ask {
            0 => Ok(()),
            _ => Err(crate::llm::admission::SendRefused::Replaced),
        });
        assert!(matches!(result, Err(SendError::Refused(_))));
        assert_eq!(earlier, [Some("runtime/provider_unavailable".to_string())]);
        assert!(!final_sent, "the refused resend moved nothing");
        assert_eq!(paths.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_refused_redirect_hop_is_sent_again_not_the_original_request() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let (url, paths) = rt.block_on(spawn_scripted_h2(vec![
            H2Answer::Status(307, Some("/moved/chat/completions")),
            H2Answer::Refuse,
            H2Answer::Status(200, None),
        ]));
        let (result, asked) = send_h2(url, |_| Ok(()));
        assert_eq!(result.expect("the resent hop is answered"), 200);
        assert_eq!(asked, 3);
        assert_eq!(
            *paths.lock().unwrap(),
            [
                "/v1/chat/completions",
                "/moved/chat/completions",
                "/moved/chat/completions"
            ]
        );
    }

    #[test]
    fn an_expired_chain_is_safe_to_retry_only_if_nothing_was_sent() {
        let retryable = |error: SendError| match error.into_failure().diagnostic {
            RuntimeDiagnostic::Runtime(detail) => {
                assert_eq!(detail.code, Code::Timeout);
                detail.retryable
            }
            other => panic!("{other:?}"),
        };
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let budget = std::time::Duration::from_millis(200);
        let slow_leave = || std::thread::sleep(std::time::Duration::from_millis(300));

        // The first ask outlasts the budget: measured after leave, nothing sent.
        let (addr, heads) = rt.block_on(spawn_redirect_mock(
            vec![(200, None)],
            std::time::Duration::ZERO,
        ));
        let (error, sends) = {
            let client = job_client_builder().build().expect("build client");
            let sent = std::cell::Cell::new(0);
            let error = crate::shared_runtime::block_on(send_admitted(
                &format!("http://{addr}/v1/chat/completions"),
                budget,
                || {
                    slow_leave();
                    Ok(())
                },
                |url| client.post(url),
                || sent.set(sent.get() + 1),
            ))
            .expect_err("no time is left to send");
            (error, sent.get())
        };
        assert!(matches!(error, SendError::DeadlineExceeded { sent: false }));
        assert_eq!(sends, 0, "a deadline before the send reports no send");
        assert!(retryable(error));
        assert!(heads.lock().unwrap().is_empty());

        // The POST was answered with a redirect, then the hop's ask outlasts
        // the budget: something was sent, so it is not offered as safe to retry.
        let (addr, heads) = rt.block_on(spawn_redirect_mock(
            vec![(307, Some("/moved")), (200, None)],
            std::time::Duration::ZERO,
        ));
        let (error, sends) = {
            let client = job_client_builder().build().expect("build client");
            let (asked, sent) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let error = crate::shared_runtime::block_on(send_admitted(
                &format!("http://{addr}/v1/chat/completions"),
                budget,
                || {
                    if asked.replace(asked.get() + 1) > 0 {
                        slow_leave();
                    }
                    Ok(())
                },
                |url| client.post(url),
                || sent.set(sent.get() + 1),
            ))
            .expect_err("no time is left for the hop");
            (error, sent.get())
        };
        assert!(matches!(error, SendError::DeadlineExceeded { sent: true }));
        assert_eq!(sends, 1, "the first request was sent");
        assert!(!retryable(error));
        assert_eq!(heads.lock().unwrap().len(), 1);
    }

    /// Run `call` on a thread of its own and fail, instead of hanging, if it
    /// has not returned within `limit`.
    fn within<T: Send + 'static>(
        limit: std::time::Duration,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(call());
        });
        finished
            .recv_timeout(limit)
            .unwrap_or_else(|_| panic!("the call did not return within {limit:?}"))
    }

    /// Accepts connections, reads each request head, writes `prefix` (maybe
    /// nothing) and then holds the connection open without another byte.
    async fn spawn_stalling_server(prefix: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalling server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let _ = stream.write_all(prefix.as_bytes()).await;
                    // Held until the client gives up and closes.
                    let _ = stream.read(&mut chunk).await;
                });
            }
        });
        format!("http://{addr}/v1/chat/completions")
    }

    /// #717 part 2: a server that never answers fails the chain at its
    /// budget, as a timeout after a send: the diagnostic the blocking client
    /// produced (`HttpFailure::sent_timeout`, not offered as safe to retry).
    ///
    /// Control: without the per-request timeout `send_admitted` sets, the
    /// async client has none, and this fails at `within`'s limit.
    #[test]
    fn a_server_that_never_answers_fails_at_the_budget_as_a_sent_timeout() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let url = rt.block_on(spawn_stalling_server(""));
        let budget = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let (error, elapsed) = within(std::time::Duration::from_secs(20), move || {
            let client = job_client_builder().build().expect("build client");
            let outcome = crate::shared_runtime::block_on(send_admitted(
                &url,
                budget,
                || Ok(()),
                |url| client.post(url).body("{}"),
                || {},
            ));
            (outcome.expect_err("nothing answers"), started.elapsed())
        });
        let SendError::Transport(transport) = error else {
            panic!("expected the transport's timeout: {error:?}");
        };
        assert!(transport.is_timeout(), "{transport:?}");
        assert!(elapsed >= budget, "{elapsed:?}");
        assert!(elapsed < budget * 10, "{elapsed:?}");
        assert_eq!(
            SendError::Transport(transport).into_failure().diagnostic,
            HttpFailure::sent_timeout(INFERENCE).diagnostic
        );
    }

    /// #717 part 2: a reply whose body stops part-way fails at the same
    /// budget, which runs until the body is read, as the blocking client's
    /// inner request did. The read reports a timeout
    /// (`HttpFailure::response`: `runtime/timeout`, safe to retry).
    ///
    /// Control: without the per-request timeout the body read never ends,
    /// and this fails at `within`'s limit.
    #[test]
    fn a_body_that_stops_part_way_fails_at_the_same_budget() {
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let url = rt.block_on(spawn_stalling_server(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"cho",
        ));
        let budget = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let (error, elapsed) = within(std::time::Duration::from_secs(20), move || {
            let client = job_client_builder().build().expect("build client");
            let read = crate::shared_runtime::block_on(async {
                let response = send_admitted(
                    &url,
                    budget,
                    || Ok(()),
                    |url| client.post(url).body("{}"),
                    || {},
                )
                .await
                .expect("the headers arrive");
                json_and_body::<serde_json::Value>(response).await
            });
            (read.expect_err("the body never ends"), started.elapsed())
        });
        let JsonBodyError::Read(read) = error else {
            panic!("expected the body read's timeout: {error:?}");
        };
        assert!(read.is_timeout(), "{read:?}");
        assert!(elapsed >= budget, "{elapsed:?}");
        assert!(elapsed < budget * 10, "{elapsed:?}");
        let expected = HttpFailure::response(&read, INFERENCE).diagnostic;
        assert_eq!(
            expected,
            HttpFailure::new(Code::Timeout, INFERENCE).diagnostic
        );
        assert_eq!(
            JsonBodyError::Read(read).into_failure(INFERENCE).diagnostic,
            expected
        );
    }
}
