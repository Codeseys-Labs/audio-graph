//! One admission per lane for the final, immutable transcript basis of a stopped capture.
use super::*;
use std::sync::Arc;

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
        let decisions = self.observe_ledger(ledger, now_ms);
        self.holdback_due_ms = None;
        let lanes = [&self.notes, &self.graph];
        let token = Arc::new(());
        self.stop_pass = Some(StopPass {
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
            basis,
            deadline,
        });
        (token, decisions)
    }

    // Publication checks this under the scheduler lock before submitting a
    // patch to the canonical writer, even if the status observer is delayed.
    pub(super) fn stop_deadline_elapsed(&self, kind: &ProjectionKind) -> bool {
        self.stop_pass.as_ref().is_some_and(|pass| {
            let i = match kind {
                ProjectionKind::Notes => 0,
                ProjectionKind::Graph => 1,
            };
            pass.status[i] == StopCoverage::Pending && std::time::Instant::now() >= pass.deadline
        })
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
                pass.status[i] = StopCoverage::Covered;
            } else if now >= pass.deadline {
                // Fence any late generator result before it can publish a patch.
                if let Some(job) = lane.in_flight.clone() {
                    lane.abandon_in_flight(&job.id, &job.session_id);
                }
                pass.status[i] = StopCoverage::DeadlineExceeded;
            } else if lane.in_flight.is_none() {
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
            for (status, lane) in pass
                .status
                .iter_mut()
                .zip([&mut self.notes, &mut self.graph])
            {
                if *status == StopCoverage::Pending {
                    if let Some(job) = lane.in_flight.clone() {
                        lane.abandon_in_flight(&job.id, &job.session_id);
                    }
                    *status = StopCoverage::Superseded;
                    log::info!("projection_stop.superseded");
                }
            }
        }
    }
}
