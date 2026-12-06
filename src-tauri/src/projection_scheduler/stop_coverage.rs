//! Bounded admissions per lane for the final, immutable transcript basis of a stopped capture.
use super::*;
use std::sync::Arc;
use std::time::{Duration, Instant};

// In two 25-minute runs the slowest accepted patch arrived 13.1 seconds
// after its final transcript, including holdback.
const STOP_RETRY_MIN_REMAINING: Duration = Duration::from_secs(15);

#[derive(Debug, Copy, Clone)]
pub(crate) struct StopFailure {
    code: &'static str,
    retryable: bool,
}

impl StopFailure {
    pub(crate) fn generation(
        failure: crate::llm::projection_job_log::ProjectionGenerationFailure,
    ) -> Self {
        use crate::llm::projection_job_log::ProjectionGenerationCause as Cause;
        let retryable = match failure.cause {
            Cause::ProviderCallFailed => matches!(
                failure.provider_code,
                Some("timeout" | "network_unreachable" | "rate_limited" | "provider_unavailable")
            ),
            Cause::CompletionTransportLost
            | Cause::CompletionFailed
            | Cause::RepairExhausted
            | Cause::DraftUnusable => true,
            _ => false,
        };
        Self {
            code: failure.cause.code(),
            retryable,
        }
    }

    pub(crate) fn apply(error: &crate::projections::ProjectionApplyError) -> Self {
        use crate::projections::ProjectionApplyError::*;
        let retryable = matches!(
            error,
            WrongKind { .. }
                | UnsupportedOperation { .. }
                | MissingGraphNode { .. }
                | MissingGraphNodeForOperation { .. }
                | MissingGraphEdgeForOperation { .. }
                | InvalidGraphEdgeWeightDelta { .. }
                | InvalidGraphMerge { .. }
                | InvalidGraphSplit { .. }
                | MissingNoteForReorder { .. }
                | MissingNoteAfter { .. }
                | MissingNoteForOperation { .. }
                | MissingNoteBlockForOperation { .. }
                | InvalidNoteTextAnchor { .. }
        );
        Self {
            code: error.log_cause(),
            retryable,
        }
    }

    pub(crate) fn terminal(code: &'static str) -> Self {
        Self {
            code,
            retryable: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum Retry {
    #[default]
    Unused,
    Waiting(StopFailure),
    Reserved(StopFailure),
    Running,
    Finished,
}

impl StopPass {
    fn consider_failure(
        &mut self,
        i: usize,
        lane: &mut ProjectionScheduler,
        current: &ProjectionBasis,
        now: Instant,
    ) {
        let name = projection_kind_key(&lane.kind);
        let reason = if matches!(self.retry[i], Retry::Running) {
            let cause = lane.last_failure.map_or("unknown", |failure| failure.code);
            if now >= self.deadline {
                log::info!("projection_stop.retry_outcome lane={name} outcome=deadline_exceeded");
            } else {
                log::info!(
                    "projection_stop.retry_outcome lane={name} outcome=failed cause={cause}"
                );
            }
            "retry_already_used"
        } else if current != &self.basis {
            "basis_no_longer_current"
        } else if lane.failed_attempts >= PROJECTION_LANE_ATTEMPT_BUDGET {
            "attempts_used_up"
        } else if now + STOP_RETRY_MIN_REMAINING > self.deadline {
            "too_little_time_left"
        } else {
            match lane.last_failure {
                None => "cause_unknown",
                Some(cause) if !cause.retryable => "cause_never_retried",
                Some(cause) => {
                    self.retry[i] = Retry::Waiting(cause);
                    lane.clear_orphaned_deferred_retry();
                    return;
                }
            }
        };
        self.deny_retry(i, name, reason, now);
    }

    fn deny_retry(&mut self, i: usize, lane: &'static str, reason: &'static str, now: Instant) {
        log::info!("projection_stop.not_retried lane={lane} reason={reason}");
        self.retry[i] = Retry::Finished;
        self.status[i] = if now >= self.deadline {
            StopCoverage::DeadlineExceeded
        } else {
            StopCoverage::JobFailed
        };
    }

    fn finish_retry(&mut self, i: usize, kind: &ProjectionKind, outcome: &'static str) {
        let lane = projection_kind_key(kind);
        match self.retry[i] {
            Retry::Running => {
                log::info!("projection_stop.retry_outcome lane={lane} outcome={outcome}")
            }
            Retry::Waiting(_) | Retry::Reserved(_) => {
                let reason = if outcome == "superseded" {
                    "basis_no_longer_current"
                } else {
                    "too_little_time_left"
                };
                log::info!("projection_stop.not_retried lane={lane} reason={reason}");
            }
            _ => return,
        }
        self.retry[i] = Retry::Finished;
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCoverage {
    Pending,
    Covered,
    JobFailed,
    DeadlineExceeded,
    Superseded,
}

#[derive(Debug, Clone)]
pub(super) struct StopPass {
    token: Arc<()>,
    basis: ProjectionBasis,
    deadline: std::time::Instant,
    admitted: [Option<String>; 2],
    retry: [Retry; 2],
    pub(super) status: [StopCoverage; 2],
}

impl ProjectionSchedulers {
    pub(crate) fn begin_stop_pass(
        &mut self,
        ledger: &TranscriptLedger,
        now_ms: u64,
        deadline: std::time::Instant,
    ) -> (Arc<()>, ProjectionSchedulersObservation) {
        self.cancel_stop_settlement();
        self.cancel_coverage_check();
        self.holdback_clock = None;
        let basis = ledger.current_projection_basis();
        self.notes.bypass_holdback = true;
        self.graph.bypass_holdback = true;
        let observe = |lane: &mut ProjectionScheduler| {
            // Starting a different final basis can clear an older live clock.
            // Keep its deadline for the abandoned-deferral diagnostic.
            if lane.last_failed_basis.as_ref() != Some(&basis)
                && let Some(due) = lane.deferred_retry_at_ms.take()
            {
                lane.discarded_retry_at_stop_ms = Some(due);
            }
            if lane.in_flight.is_none()
                && lane.failed_attempts < PROJECTION_LANE_ATTEMPT_BUDGET
                && lane.last_failed_basis.as_ref() == Some(&basis)
            {
                ProjectionSchedulerDecision::Idle
            } else {
                lane.observe_ledger(ledger, now_ms)
            }
        };
        let decisions = ProjectionSchedulersObservation {
            notes: observe(&mut self.notes),
            graph: observe(&mut self.graph),
        };
        self.holdback_due_ms = None;
        let lanes = [&self.notes, &self.graph];
        let token = Arc::new(());
        let mut pass = StopPass {
            retry: [Retry::Unused; 2],
            token: token.clone(),
            admitted: lanes.map(|lane| {
                lane.in_flight_job()
                    .filter(|j| j.basis == basis)
                    .map(|j| j.id.clone())
            }),
            status: lanes.map(|lane| {
                if basis.span_revisions.is_empty()
                    || lane.last_completed_basis.as_ref() == Some(&basis)
                {
                    StopCoverage::Covered
                } else if lane.in_flight.is_some() {
                    StopCoverage::Pending
                } else {
                    StopCoverage::JobFailed
                }
            }),
            basis: basis.clone(),
            deadline,
        };
        for (i, lane) in [&mut self.notes, &mut self.graph].into_iter().enumerate() {
            if pass.status[i] == StopCoverage::JobFailed
                && lane.last_failed_basis.as_ref() == Some(&basis)
            {
                pass.status[i] = StopCoverage::Pending;
                pass.consider_failure(i, lane, &basis, Instant::now());
            }
        }
        self.stop_pass = Some(pass);
        (token, decisions)
    }

    /// Called under the same lock as failure settlement, before a Stop poll can see an idle slot.
    pub(crate) fn record_job_failure(
        &mut self,
        job: &ProjectionJob,
        cause: StopFailure,
        decision: &ProjectionSchedulerDecision,
        ledger: &TranscriptLedger,
    ) {
        if matches!(
            decision,
            ProjectionSchedulerDecision::IgnoredSupersededCompletion { .. }
        ) {
            return;
        }
        let (i, lane) = match job.kind {
            ProjectionKind::Notes => (0, &mut self.notes),
            ProjectionKind::Graph => (1, &mut self.graph),
        };
        if matches!(decision, ProjectionSchedulerDecision::FailedCurrent { .. }) {
            lane.last_failure = Some(cause);
        }
        if let Some(pass) = &mut self.stop_pass
            && pass.status[i] == StopCoverage::Pending
            && pass.basis == job.basis
        {
            lane.last_failure = Some(cause);
            pass.consider_failure(i, lane, &ledger.current_projection_basis(), Instant::now());
        }
    }

    /// Poll under the lifecycle, ledger and scheduler locks. A waiting lane owns no worker.
    pub(crate) fn take_stop_retries(
        &mut self,
        token: &Arc<()>,
        ledger: &TranscriptLedger,
        now: Instant,
        now_ms: u64,
    ) -> Vec<ProjectionJob> {
        let mut jobs = Vec::new();
        let Some(pass) = self
            .stop_pass
            .as_mut()
            .filter(|p| Arc::ptr_eq(&p.token, token))
        else {
            return jobs;
        };
        for (i, lane) in [&mut self.notes, &mut self.graph].into_iter().enumerate() {
            let Retry::Waiting(failure) = pass.retry[i] else {
                continue;
            };
            let basis = ledger.current_projection_basis();
            if basis != pass.basis || now + STOP_RETRY_MIN_REMAINING > pass.deadline {
                pass.consider_failure(i, lane, &basis, now);
                continue;
            }
            let job = lane.start_failed_basis_job(basis, now_ms);
            pass.admitted[i] = Some(job.id.clone());
            pass.retry[i] = Retry::Reserved(failure);
            jobs.push(job);
        }
        jobs
    }

    pub(crate) fn start_stop_retry_call(
        &mut self,
        token: &Arc<()>,
        job: &ProjectionJob,
        ledger: &TranscriptLedger,
        now: Instant,
    ) -> bool {
        let Some(pass) = self
            .stop_pass
            .as_mut()
            .filter(|p| Arc::ptr_eq(&p.token, token))
        else {
            return false;
        };
        let (i, lane) = match job.kind {
            ProjectionKind::Notes => (0, &mut self.notes),
            ProjectionKind::Graph => (1, &mut self.graph),
        };
        let Retry::Reserved(failure) = pass.retry[i] else {
            return false;
        };
        if !lane.owns_in_flight(&job.id, &job.session_id) {
            return false;
        }
        let current = ledger.current_projection_basis();
        if current != pass.basis || now + STOP_RETRY_MIN_REMAINING > pass.deadline {
            lane.abandon_in_flight(&job.id, &job.session_id);
            pass.consider_failure(i, lane, &current, now);
            return false;
        }
        let lane = projection_kind_key(&job.kind);
        let cause = failure.code;
        log::info!("projection_stop.retry_started lane={lane} cause={cause}");
        pass.retry[i] = Retry::Running;
        true
    }

    // Publication checks this under the scheduler lock before submitting a
    // patch to the canonical writer, even if the status observer is delayed.
    pub(crate) fn stop_deadline_elapsed(&self, kind: &ProjectionKind) -> bool {
        self.stop_pass.as_ref().is_some_and(|pass| {
            let i = match kind {
                ProjectionKind::Notes => 0,
                ProjectionKind::Graph => 1,
            };
            pass.status[i] == StopCoverage::Pending && std::time::Instant::now() >= pass.deadline
        })
    }

    #[cfg(test)]
    pub(crate) fn expire_stop_deadline(&mut self) {
        self.stop_pass.as_mut().unwrap().deadline = Instant::now();
    }

    pub(crate) fn admit_stop_job(&mut self, job: &ProjectionJob) -> bool {
        if !self.owns_in_flight(&job.kind, &job.id, &job.session_id) {
            return false;
        }
        let Some(pass) = &mut self.stop_pass else {
            return false;
        };
        let i = match job.kind {
            ProjectionKind::Notes => 0,
            ProjectionKind::Graph => 1,
        };
        if pass.status[i] != StopCoverage::Pending
            || job.basis != pass.basis
            || std::time::Instant::now() >= pass.deadline
        {
            return false;
        }
        pass.admitted[i].get_or_insert_with(|| job.id.clone()) == &job.id
    }

    pub(crate) fn refuse_stop_job_policy(&mut self, job: &ProjectionJob) {
        // Admission and this refusal are serialized under the scheduler lock.
        let i = match job.kind {
            ProjectionKind::Notes => 0,
            ProjectionKind::Graph => 1,
        };
        if let Some(pass) = &mut self.stop_pass {
            pass.deny_retry(
                i,
                projection_kind_key(&job.kind),
                "cause_never_retried",
                Instant::now(),
            );
        }
    }

    pub(crate) fn stop_progress(
        &mut self,
        token: &Arc<()>,
        now: std::time::Instant,
    ) -> Option<[StopCoverage; 2]> {
        let pass = self
            .stop_pass
            .as_mut()
            .filter(|p| Arc::ptr_eq(&p.token, token))?;
        for (i, lane) in [&mut self.notes, &mut self.graph].into_iter().enumerate() {
            if pass.status[i] != StopCoverage::Pending {
                continue;
            }
            if lane.last_completed_basis.as_ref() == Some(&pass.basis) {
                pass.finish_retry(i, &lane.kind, "covered");
                pass.status[i] = StopCoverage::Covered;
            } else if now >= pass.deadline {
                // Fence any late generator result before it can publish a patch.
                if let Some(job) = lane.in_flight.clone() {
                    lane.abandon_in_flight(&job.id, &job.session_id);
                }
                pass.finish_retry(i, &lane.kind, "deadline_exceeded");
                pass.status[i] = StopCoverage::DeadlineExceeded;
            } else if lane.in_flight.is_none() && !matches!(pass.retry[i], Retry::Waiting(_)) {
                let name = projection_kind_key(&lane.kind);
                if matches!(pass.retry[i], Retry::Running) {
                    log::info!(
                        "projection_stop.retry_outcome lane={name} outcome=failed cause=unknown"
                    );
                    pass.deny_retry(i, name, "retry_already_used", now);
                } else if matches!(pass.retry[i], Retry::Reserved(_))
                    || lane.last_failed_basis.as_ref() == Some(&pass.basis)
                {
                    pass.deny_retry(i, name, "cause_unknown", now);
                }
                pass.status[i] = StopCoverage::JobFailed;
            }
        }
        Some(pass.status)
    }

    pub(super) fn pending_stop_basis(&self) -> Option<ProjectionBasis> {
        self.stop_pass
            .as_ref()
            .filter(|pass| pass.status.contains(&StopCoverage::Pending))
            .map(|pass| pass.basis.clone())
    }

    pub(crate) fn supersede_stop_pass(&mut self) {
        if let Some(pass) = self.stop_pass.as_mut() {
            for (i, lane) in [&mut self.notes, &mut self.graph].into_iter().enumerate() {
                if pass.status[i] == StopCoverage::Pending {
                    if let Some(job) = lane.in_flight.clone() {
                        lane.abandon_in_flight(&job.id, &job.session_id);
                    }
                    pass.finish_retry(i, &lane.kind, "superseded");
                    pass.status[i] = StopCoverage::Superseded;
                    log::info!("projection_stop.superseded");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::projection_job_log::{
        ProjectionGenerationCause as Cause, ProjectionGenerationFailure,
    };

    #[test]
    fn stop_retry_classifies_closed_generation_and_apply_causes() {
        for &cause in Cause::ALL {
            let failure = StopFailure::generation(ProjectionGenerationFailure::new(cause));
            assert_eq!(
                failure.retryable,
                matches!(
                    cause,
                    Cause::CompletionFailed
                        | Cause::CompletionTransportLost
                        | Cause::DraftUnusable
                        | Cause::RepairExhausted
                )
            );
        }
        for (code, eligible) in [
            ("timeout", true),
            ("network_unreachable", true),
            ("rate_limited", true),
            ("provider_unavailable", true),
            ("capacity_exhausted", false),
            ("credential_rejected", false),
            ("private-canary", false),
        ] {
            let mut failure = ProjectionGenerationFailure::new(Cause::ProviderCallFailed);
            failure.provider_code = Some(code);
            let cause = StopFailure::generation(failure);
            assert_eq!(cause.retryable, eligible);
            assert_eq!(cause.code, "provider_call_failed");
        }
        let missing = crate::projections::ProjectionApplyError::MissingGraphNode {
            edge_id: "private-canary".into(),
            node_id: "private-canary".into(),
        };
        let failure = StopFailure::apply(&missing);
        assert!(failure.retryable);
        assert_eq!(failure.code, "missing_edge_endpoint");
    }
}
