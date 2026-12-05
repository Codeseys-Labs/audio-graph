//! Closed log fields for one Notes or Graph projection job (#614, #613).
//!
//! Three things a real session is graded on could not be read from the log:
//! why a job's generation failed, which apply error a `patch_apply_failed`
//! was, and how many provider calls and tokens each job and lane spent. The
//! types here carry those as closed codes and numbers only. Nothing here is
//! persisted, and no value carries provider text, a path, or user content:
//! every cause is chosen from an error's type, never from its message.
//!
//! The line formats are documented in `docs/ops/real-session-runbook.md`
//! ("Projection job log fields"); a change here changes that table.

use std::fmt;

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeStatusClass};

use super::http_diag::HttpFailure;
use super::route::{ReportedTokenUsage, TerminalStatus};

/// Why one projection job's generation failed: one closed code per path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectionGenerationCause {
    /// The configured provider has no authorized route for this dispatch, or
    /// the job's client points outside it. Nothing was sent.
    RouteRefused,
    /// The route's client or local engine is not configured or not loaded.
    /// Nothing was sent.
    ClientUnavailable,
    /// The job's client was replaced by a settings save, or its slot is
    /// poisoned, before the call. Nothing was sent.
    ClientRefused,
    /// The request could not be built (its output schema). Nothing was sent.
    RequestBuildFailed,
    /// The draft prompt could not be built for a reason other than a stale
    /// basis. Nothing was sent.
    PromptBuildFailed,
    /// The draft prompt refused a stale basis. Logged as a stale discard,
    /// never as a generation failure; listed so the set is total.
    StaleBasis,
    /// An HTTP provider call failed: transport, status, timeout, or an
    /// unreadable response. `provider_code` and `status_class` say which.
    ProviderCallFailed,
    /// A local engine call failed.
    LocalEngineFailed,
    /// The provider stopped the completion at its length limit.
    CompletionTruncated,
    /// The provider refused the completion (a content filter).
    CompletionRefused,
    /// The completion ended without usable output: an unusable stop reason
    /// or no content at all.
    CompletionFailed,
    /// The provider reported the stream as lost before it completed.
    CompletionTransportLost,
    /// The draft did not validate and its repair prompt could not be built.
    RepairPromptFailed,
    /// The draft did not validate and the repair reply did not either.
    RepairExhausted,
    /// A draft with unresolved speaker references could not be kept even
    /// with those references cleared.
    DraftUnusable,
    /// No executor worker answered the job: it never started, it ended, or
    /// the job was dropped from a full queue.
    ExecutorUnavailable,
    /// The executor answered the job with another kind of result.
    ExecutorMismatch,
}

impl ProjectionGenerationCause {
    pub const ALL: &'static [Self] = &[
        Self::RouteRefused,
        Self::ClientUnavailable,
        Self::ClientRefused,
        Self::RequestBuildFailed,
        Self::PromptBuildFailed,
        Self::StaleBasis,
        Self::ProviderCallFailed,
        Self::LocalEngineFailed,
        Self::CompletionTruncated,
        Self::CompletionRefused,
        Self::CompletionFailed,
        Self::CompletionTransportLost,
        Self::RepairPromptFailed,
        Self::RepairExhausted,
        Self::DraftUnusable,
        Self::ExecutorUnavailable,
        Self::ExecutorMismatch,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::RouteRefused => "route_refused",
            Self::ClientUnavailable => "client_unavailable",
            Self::ClientRefused => "client_refused",
            Self::RequestBuildFailed => "request_build_failed",
            Self::PromptBuildFailed => "prompt_build_failed",
            Self::StaleBasis => "stale_basis",
            Self::ProviderCallFailed => "provider_call_failed",
            Self::LocalEngineFailed => "local_engine_failed",
            Self::CompletionTruncated => "completion_truncated",
            Self::CompletionRefused => "completion_refused",
            Self::CompletionFailed => "completion_failed",
            Self::CompletionTransportLost => "completion_transport_lost",
            Self::RepairPromptFailed => "repair_prompt_failed",
            Self::RepairExhausted => "repair_exhausted",
            Self::DraftUnusable => "draft_unusable",
            Self::ExecutorUnavailable => "executor_unavailable",
            Self::ExecutorMismatch => "executor_mismatch",
        }
    }

    /// The cause for a completion that did not complete. `None` for
    /// `Completed`, which is not a failure.
    pub(crate) const fn for_terminal_status(status: TerminalStatus) -> Option<Self> {
        match status {
            TerminalStatus::Completed => None,
            TerminalStatus::Truncated => Some(Self::CompletionTruncated),
            TerminalStatus::Refused => Some(Self::CompletionRefused),
            TerminalStatus::Failed => Some(Self::CompletionFailed),
            TerminalStatus::TransportLost => Some(Self::CompletionTransportLost),
        }
    }

    /// Whether a call that failed this way was dispatched to the provider and
    /// so counts as one of the job's calls.
    pub(crate) const fn dispatched(self) -> bool {
        matches!(self, Self::ProviderCallFailed | Self::LocalEngineFailed)
    }
}

/// Which of a job's model calls a failure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionCallPhase {
    Draft,
    Repair,
}

impl ProjectionCallPhase {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Repair => "repair",
        }
    }
}

/// The closed classification of one failed generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionGenerationFailure {
    pub cause: ProjectionGenerationCause,
    /// The step of the job the failure came from: the draft call, or the
    /// repair (its prompt or its call). `None` before the draft call.
    pub phase: Option<ProjectionCallPhase>,
    /// For `provider_call_failed`: the closed runtime error code.
    pub provider_code: Option<&'static str>,
    /// For `provider_call_failed` on an HTTP status: its class.
    pub status_class: Option<RuntimeStatusClass>,
}

impl ProjectionGenerationFailure {
    pub const fn new(cause: ProjectionGenerationCause) -> Self {
        Self {
            cause,
            phase: None,
            provider_code: None,
            status_class: None,
        }
    }
}

/// `error_code=<cause> phase=<draft|repair|none> provider_code=<code|none>
/// status_class=<redirect|client_error|server_error|none>`
impl fmt::Display for ProjectionGenerationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error_code={} phase={} provider_code={} status_class={}",
            self.cause.code(),
            self.phase.map_or("none", ProjectionCallPhase::code),
            self.provider_code.unwrap_or("none"),
            self.status_class.map_or("none", RuntimeStatusClass::as_str),
        )
    }
}

/// The closed `provider_code` of a diagnostic: its runtime error code, or
/// `credential_store` for a credential-store failure.
fn provider_code(diagnostic: &RuntimeDiagnostic) -> (&'static str, Option<RuntimeStatusClass>) {
    match diagnostic {
        RuntimeDiagnostic::Runtime(error) => (error.code.as_str(), error.context.status_class),
        RuntimeDiagnostic::Credential(_) => ("credential_store", None),
    }
}

/// Why a projection job's generation, or one of its model calls, produced
/// no patch. The message is the string this path returned before the type
/// existed, kept so the job's error text is unchanged; the log reads only
/// the closed `failure`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionGenerationError {
    pub failure: ProjectionGenerationFailure,
    message: String,
}

/// The error reads as its message, as the plain string it replaced did.
impl std::ops::Deref for ProjectionGenerationError {
    type Target = str;

    fn deref(&self) -> &str {
        &self.message
    }
}

impl PartialEq<&str> for ProjectionGenerationError {
    fn eq(&self, other: &&str) -> bool {
        self.message == *other
    }
}

impl ProjectionGenerationError {
    /// A failure before anything was dispatched.
    pub fn before_call(cause: ProjectionGenerationCause, message: impl Into<String>) -> Self {
        Self {
            failure: ProjectionGenerationFailure::new(cause),
            message: message.into(),
        }
    }

    /// A failure already classified, with the text its path returns.
    pub fn with_failure(failure: ProjectionGenerationFailure, message: impl Into<String>) -> Self {
        Self {
            failure,
            message: message.into(),
        }
    }

    /// A provider call that failed with this diagnostic.
    pub(crate) fn provider(diagnostic: &RuntimeDiagnostic) -> Self {
        let (code, status_class) = provider_code(diagnostic);
        Self {
            failure: ProjectionGenerationFailure {
                cause: ProjectionGenerationCause::ProviderCallFailed,
                phase: None,
                provider_code: Some(code),
                status_class,
            },
            message: diagnostic.to_string(),
        }
    }

    /// A local engine call that failed.
    pub(crate) fn local_engine(message: impl Into<String>) -> Self {
        Self::before_call(ProjectionGenerationCause::LocalEngineFailed, message)
    }

    pub fn cause(&self) -> ProjectionGenerationCause {
        self.failure.cause
    }

    pub(crate) fn in_phase(mut self, phase: ProjectionCallPhase) -> Self {
        self.failure.phase = Some(phase);
        self
    }
}

impl From<HttpFailure> for ProjectionGenerationError {
    fn from(error: HttpFailure) -> Self {
        Self::provider(&error.diagnostic)
    }
}

impl From<ProjectionGenerationError> for String {
    fn from(error: ProjectionGenerationError) -> Self {
        error.message
    }
}

impl fmt::Display for ProjectionGenerationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// One token count summed over a job's usage reports. Known only when every
/// report carried it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TokenSum {
    sum: u64,
    missing: bool,
}

impl TokenSum {
    fn add(&mut self, count: Option<u32>) {
        match count {
            Some(count) => self.sum = self.sum.saturating_add(u64::from(count)),
            None => self.missing = true,
        }
    }
}

/// The provider calls one projection job made and the token counts the
/// provider reported for them. In memory and in the log only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionJobUsage {
    /// Model calls dispatched to the provider or local engine, answered or
    /// not: the draft, and the repair when there was one. A call refused
    /// before dispatch (no route, no client) is not counted. Resends inside
    /// one call (a transport retry, or the same-route resend in JSON mode
    /// after a refused output schema) are not counted separately; only the
    /// answer that ended the call reports usage.
    pub calls: u32,
    /// Of `calls`, the repair calls.
    pub repair_calls: u32,
    /// Of `calls`, the answers that carried a usage report.
    pub usage_reports: u32,
    input: TokenSum,
    output: TokenSum,
    total: TokenSum,
    cached_input: TokenSum,
}

impl ProjectionJobUsage {
    fn count_call(&mut self, phase: ProjectionCallPhase) {
        self.calls = self.calls.saturating_add(1);
        if phase == ProjectionCallPhase::Repair {
            self.repair_calls = self.repair_calls.saturating_add(1);
        }
    }

    /// A call that came back with output and, maybe, a usage report.
    pub fn record_answer(&mut self, phase: ProjectionCallPhase, usage: Option<ReportedTokenUsage>) {
        self.count_call(phase);
        if let Some(usage) = usage {
            self.usage_reports = self.usage_reports.saturating_add(1);
            self.input.add(usage.input);
            self.output.add(usage.output);
            self.total.add(usage.total);
            self.cached_input.add(usage.cached_input);
        }
    }

    /// A call that ended in a failure. Counted when it was dispatched.
    pub fn record_failure(&mut self, phase: ProjectionCallPhase, cause: ProjectionGenerationCause) {
        if cause.dispatched() {
            self.count_call(phase);
        }
    }

    fn known(&self, sum: TokenSum) -> Option<u64> {
        (self.usage_reports > 0 && !sum.missing).then_some(sum.sum)
    }

    pub fn input_tokens(&self) -> Option<u64> {
        self.known(self.input)
    }

    pub fn output_tokens(&self) -> Option<u64> {
        self.known(self.output)
    }

    pub fn total_tokens(&self) -> Option<u64> {
        self.known(self.total)
    }

    pub fn cached_input_tokens(&self) -> Option<u64> {
        self.known(self.cached_input)
    }
}

struct Count(Option<u64>);

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(count) => write!(f, "{count}"),
            None => f.write_str("unknown"),
        }
    }
}

/// `calls=<n> repair_calls=<n> usage_reports=<n> input_tokens=<n|unknown>
/// output_tokens=<n|unknown> total_tokens=<n|unknown>
/// cached_input_tokens=<n|unknown>`
impl fmt::Display for ProjectionJobUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "calls={} repair_calls={} usage_reports={} input_tokens={} output_tokens={} \
             total_tokens={} cached_input_tokens={}",
            self.calls,
            self.repair_calls,
            self.usage_reports,
            Count(self.input_tokens()),
            Count(self.output_tokens()),
            Count(self.total_tokens()),
            Count(self.cached_input_tokens()),
        )
    }
}

/// How a projection job that reached generation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectionJobOutcome {
    /// Its patch was applied.
    Accepted,
    /// A newer job, a Stop, or a session change took its place after
    /// generation; its patch was discarded unapplied.
    Superseded,
    /// Its prompt refused a stale basis before any call.
    StaleBeforePrompt,
    /// Its patch was discarded at apply on a stale basis.
    StaleAtApply,
    /// Its generation failed.
    GenerationFailed,
    /// Its patch failed to apply.
    ApplyFailed,
}

impl ProjectionJobOutcome {
    pub const ALL: &'static [Self] = &[
        Self::Accepted,
        Self::Superseded,
        Self::StaleBeforePrompt,
        Self::StaleAtApply,
        Self::GenerationFailed,
        Self::ApplyFailed,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Superseded => "superseded",
            Self::StaleBeforePrompt => "stale_before_prompt",
            Self::StaleAtApply => "stale_at_apply",
            Self::GenerationFailed => "generation_failed",
            Self::ApplyFailed => "apply_failed",
        }
    }
}

/// The body of the INFO line a projection job logs when it ends.
pub fn job_tokens_line(
    lane: &str,
    outcome: ProjectionJobOutcome,
    usage: &ProjectionJobUsage,
) -> String {
    format!(
        "projection.job_tokens lane={lane} outcome={} {usage}",
        outcome.code()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_ipc_contract::runtime_diagnostic::{
        RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic, RuntimeOperation,
    };

    fn report(input: u32, output: u32, total: u32, cached: Option<u32>) -> ReportedTokenUsage {
        ReportedTokenUsage {
            input: Some(input),
            output: Some(output),
            total: Some(total),
            cached_input: cached,
        }
    }

    #[test]
    fn closed_codes_are_unique_lowercase_words() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ProjectionGenerationCause::ALL
            .iter()
            .map(|cause| cause.code())
            .chain(
                ProjectionJobOutcome::ALL
                    .iter()
                    .map(|outcome| outcome.code()),
            )
        {
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
            assert!(seen.insert(code), "duplicate code {code}");
        }
        assert_eq!(ProjectionGenerationCause::ALL.len(), 17);
        assert_eq!(ProjectionJobOutcome::ALL.len(), 6);
    }

    #[test]
    fn a_job_with_one_repair_sums_both_answers() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_answer(
            ProjectionCallPhase::Draft,
            Some(report(100, 20, 120, Some(64))),
        );
        usage.record_answer(
            ProjectionCallPhase::Repair,
            Some(report(150, 30, 180, Some(0))),
        );
        assert_eq!(
            usage.to_string(),
            "calls=2 repair_calls=1 usage_reports=2 input_tokens=250 output_tokens=50 \
             total_tokens=300 cached_input_tokens=64"
        );
    }

    #[test]
    fn a_count_one_answer_omits_is_unknown_not_zero() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_answer(
            ProjectionCallPhase::Draft,
            Some(report(100, 20, 120, Some(8))),
        );
        usage.record_answer(ProjectionCallPhase::Repair, Some(report(10, 2, 12, None)));
        assert_eq!(usage.cached_input_tokens(), None);
        assert_eq!(usage.total_tokens(), Some(132));
        assert!(usage.to_string().ends_with("cached_input_tokens=unknown"));
    }

    #[test]
    fn no_usage_report_leaves_every_count_unknown() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_answer(ProjectionCallPhase::Draft, None);
        assert_eq!(
            usage.to_string(),
            "calls=1 repair_calls=0 usage_reports=0 input_tokens=unknown \
             output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown"
        );
        assert_eq!(
            ProjectionJobUsage::default().to_string(),
            "calls=0 repair_calls=0 usage_reports=0 input_tokens=unknown \
             output_tokens=unknown total_tokens=unknown cached_input_tokens=unknown"
        );
    }

    #[test]
    fn only_dispatched_failures_count_as_calls() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_failure(
            ProjectionCallPhase::Draft,
            ProjectionGenerationCause::ClientUnavailable,
        );
        assert_eq!(usage.calls, 0);
        usage.record_failure(
            ProjectionCallPhase::Repair,
            ProjectionGenerationCause::ProviderCallFailed,
        );
        assert_eq!(
            (usage.calls, usage.repair_calls, usage.usage_reports),
            (1, 1, 0)
        );
    }

    #[test]
    fn a_provider_failure_keeps_its_code_and_status_class_only() {
        let context = RuntimeDiagnosticContext::new(RuntimeOperation::LanguageModelInference);
        let diagnostic = RuntimeDiagnostic::Runtime(RuntimeErrorDiagnostic::from_http_status(
            429, true, context,
        ));
        let failure =
            ProjectionGenerationError::provider(&diagnostic).in_phase(ProjectionCallPhase::Repair);
        assert_eq!(
            failure.failure.to_string(),
            "error_code=provider_call_failed phase=repair provider_code=rate_limited \
             status_class=client_error"
        );
        let timeout = RuntimeDiagnostic::Runtime(RuntimeErrorDiagnostic::new(
            RuntimeErrorCode::Timeout,
            false,
            audio_graph_ipc_contract::runtime_diagnostic::RuntimeSafeRecoveryAction::None,
            context,
        ));
        assert_eq!(
            ProjectionGenerationError::provider(&timeout)
                .failure
                .to_string(),
            "error_code=provider_call_failed phase=none provider_code=timeout status_class=none"
        );
    }

    #[test]
    fn the_job_tokens_line_has_the_documented_shape() {
        let mut usage = ProjectionJobUsage::default();
        usage.record_answer(ProjectionCallPhase::Draft, Some(report(7, 3, 10, None)));
        assert_eq!(
            job_tokens_line("graph", ProjectionJobOutcome::Accepted, &usage),
            "projection.job_tokens lane=graph outcome=accepted calls=1 repair_calls=0 \
             usage_reports=1 input_tokens=7 output_tokens=3 total_tokens=10 \
             cached_input_tokens=unknown"
        );
    }
}
