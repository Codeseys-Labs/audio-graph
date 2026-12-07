use super::*;
use crate::llm::projection_job_log::{
    ProjectionGenerationCause as Cause, ProjectionGenerationFailure,
};
use crate::test_log_capture::ThreadLogCapture;
use std::time::{Duration, Instant};

fn fixture() -> (ProjectionSchedulers, TranscriptLedger) {
    (
        ProjectionSchedulers::new("private-canary"),
        TranscriptLedger::replay("private-canary", [event("a", 1, "private-canary")]).unwrap(),
    )
}

fn job(decision: ProjectionSchedulerDecision) -> ProjectionJob {
    let ProjectionSchedulerDecision::StartJob { job } = decision else {
        panic!("expected job")
    };
    job
}

fn fail(
    lanes: &mut ProjectionSchedulers,
    job: &ProjectionJob,
    ledger: &TranscriptLedger,
    cause: Cause,
) {
    let decision = lanes.fail_notes_in_flight(&job.id, &job.session_id, ledger, 1);
    lanes.record_job_failure(
        job,
        StopFailure::generation(ProjectionGenerationFailure::new(cause)),
        &decision,
        ledger,
    );
}

#[test]
fn stop_retry_brings_forward_only_the_eligible_deferral() {
    let (mut lanes, ledger) = fixture();
    let obs = lanes.observe_ledger(&ledger, 1);
    let first = job(obs.notes);
    let graph = job(obs.graph);
    fail(&mut lanes, &first, &ledger, Cause::RepairExhausted);
    let decision = lanes.fail_graph_in_flight(&graph.id, &graph.session_id, &ledger, 1);
    lanes.record_job_failure(
        &graph,
        StopFailure::terminal("projection_save_confirmation_pending"),
        &decision,
        &ledger,
    );
    let before = lanes.snapshot_queue();
    assert!(
        before.notes_deferred_retry_at_ms.is_some() && before.graph_deferred_retry_at_ms.is_some()
    );
    let now = Instant::now();
    let (token, obs) = lanes.begin_stop_pass(&ledger, 2, now + Duration::from_secs(60));
    assert!(matches!(obs.notes, ProjectionSchedulerDecision::Idle));
    assert_eq!(
        lanes.stop_progress(&token, now),
        Some([StopCoverage::Pending, StopCoverage::JobFailed])
    );
    let snapshot = lanes.snapshot_queue();
    assert_eq!(snapshot.notes_deferred_retry_at_ms, None);
    assert_eq!(
        snapshot.graph_deferred_retry_at_ms,
        before.graph_deferred_retry_at_ms
    );
    let retries = lanes.take_stop_retries(&token, &ledger, now, 3);
    assert_eq!(retries.len(), 1);
    let retry = &retries[0];
    assert_ne!(first.id, retry.id);
    assert!(lanes.admit_stop_job(retry));
    assert!(lanes.start_stop_retry_call(&token, retry, &ledger, now));
    lanes.complete_notes_in_flight(&retry.id, &retry.session_id, &ledger, 4);
    assert_eq!(
        lanes.stop_progress(&token, now).unwrap()[0],
        StopCoverage::Covered
    );
}

#[test]
fn stop_retry_cleared_deferral_still_requires_eligible_cause() {
    for (cause, expected_retries) in [(Cause::ClientRefused, 0), (Cause::DraftUnusable, 1)] {
        let (mut lanes, ledger) = fixture();
        let first = job(lanes.observe_ledger(&ledger, 1).notes);
        fail(&mut lanes, &first, &ledger, cause);
        let due = lanes.notes.deferred_retry_at_ms.unwrap();
        lanes.abandon_deferred_retry(&first.kind, &first.id, due);
        let now = Instant::now();
        let (token, initial) = lanes.begin_stop_pass(&ledger, 2, now + Duration::from_secs(60));
        assert!(matches!(initial.notes, ProjectionSchedulerDecision::Idle));
        let retries = lanes.take_stop_retries(&token, &ledger, now, 3);
        assert_eq!(retries.len(), expected_retries);
        if let Some(retry) = retries.first() {
            assert!(lanes.start_stop_retry_call(&token, retry, &ledger, now));
            fail(&mut lanes, retry, &ledger, cause);
            assert!(lanes.take_stop_retries(&token, &ledger, now, 4).is_empty());
        }
        assert_eq!(
            lanes.stop_progress(&token, now).unwrap()[0],
            StopCoverage::JobFailed
        );
    }
}

#[test]
fn stop_retry_refuses_exhausted_budget_and_unknown_failure() {
    for exhausted in [false, true] {
        let (mut lanes, ledger) = fixture();
        let mut tick = 1;
        for _ in 0..if exhausted {
            PROJECTION_LANE_ATTEMPT_BUDGET
        } else {
            1
        } {
            let first = job(lanes.observe_ledger(&ledger, tick).notes);
            if exhausted {
                fail(&mut lanes, &first, &ledger, Cause::DraftUnusable);
            } else {
                lanes.fail_notes_in_flight(&first.id, &first.session_id, &ledger, tick);
            }
            tick += PROJECTION_DEFERRED_RETRY_DELAY_MS;
        }
        let now = Instant::now();
        let (token, obs) = lanes.begin_stop_pass(&ledger, tick, now + Duration::from_secs(60));
        assert!(matches!(
            obs.notes,
            ProjectionSchedulerDecision::Idle
                | ProjectionSchedulerDecision::AttemptBudgetExhausted { .. }
        ));
        assert!(
            lanes
                .take_stop_retries(&token, &ledger, now, tick)
                .is_empty()
        );
        assert_eq!(
            lanes.stop_progress(&token, now).unwrap()[0],
            StopCoverage::JobFailed
        );
    }
}

#[test]
fn stop_retry_requires_time_and_current_basis_after_pause() {
    for changed_basis in [false, true] {
        let (mut lanes, mut ledger) = fixture();
        let now = Instant::now();
        let (token, obs) = lanes.begin_stop_pass(&ledger, 1, now + Duration::from_secs(60));
        fail(
            &mut lanes,
            &job(obs.notes),
            &ledger,
            Cause::CompletionTransportLost,
        );
        assert_eq!(
            lanes.stop_progress(&token, now).unwrap()[0],
            StopCoverage::Pending
        );
        let poll = if changed_basis {
            ledger.apply_event(event("b", 2, "")).unwrap();
            now
        } else {
            now + Duration::from_secs(46)
        };
        assert!(lanes.take_stop_retries(&token, &ledger, poll, 2).is_empty());
        assert_eq!(
            lanes.stop_progress(&token, poll).unwrap()[0],
            StopCoverage::JobFailed
        );
    }
}

#[test]
fn stop_retry_start_during_pause_revokes_admission() {
    let (mut lanes, ledger) = fixture();
    let now = Instant::now();
    let (token, obs) = lanes.begin_stop_pass(&ledger, 1, now + Duration::from_secs(60));
    fail(
        &mut lanes,
        &job(obs.notes),
        &ledger,
        Cause::CompletionTransportLost,
    );
    lanes.supersede_stop_pass();
    assert!(lanes.take_stop_retries(&token, &ledger, now, 2).is_empty());
    assert_eq!(
        lanes.stop_progress(&token, now).unwrap()[0],
        StopCoverage::Superseded
    );
}

#[test]
fn stop_retry_logs_only_closed_values_once_per_failure() {
    let (mut lanes, ledger) = fixture();
    let now = Instant::now();
    let logs = ThreadLogCapture::start();
    let (token, obs) = lanes.begin_stop_pass(&ledger, 1, now + Duration::from_secs(60));
    fail(&mut lanes, &job(obs.notes), &ledger, Cause::DraftUnusable);
    let retry = lanes
        .take_stop_retries(&token, &ledger, now, 2)
        .pop()
        .unwrap();
    assert!(lanes.start_stop_retry_call(&token, &retry, &ledger, now));
    fail(&mut lanes, &retry, &ledger, Cause::CompletionTruncated);
    for _ in 0..2 {
        assert!(lanes.take_stop_retries(&token, &ledger, now, 3).is_empty());
        lanes.stop_progress(&token, now);
    }
    let lines: Vec<_> = logs
        .finish()
        .into_iter()
        .map(|row| row.message)
        .filter(|line| line.starts_with("projection_stop."))
        .collect();
    assert_eq!(
        lines,
        [
            "projection_stop.retry_started lane=notes cause=draft_unusable",
            "projection_stop.retry_outcome lane=notes outcome=failed cause=completion_truncated",
            "projection_stop.not_retried lane=notes reason=retry_already_used"
        ]
    );
}

#[test]
fn stop_retry_rechecks_the_fifteen_second_boundary_at_worker_start() {
    for seconds in [10, 60] {
        let (mut lanes, ledger) = fixture();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(seconds);
        let (token, obs) = lanes.begin_stop_pass(&ledger, 1, deadline);
        fail(
            &mut lanes,
            &job(obs.notes),
            &ledger,
            Cause::CompletionFailed,
        );
        if seconds == 10 {
            assert_eq!(
                lanes.stop_progress(&token, start).unwrap()[0],
                StopCoverage::JobFailed
            );
            assert!(
                lanes
                    .take_stop_retries(&token, &ledger, start, 2)
                    .is_empty()
            );
        } else {
            let boundary = deadline - Duration::from_secs(15);
            let retry = lanes
                .take_stop_retries(&token, &ledger, boundary, 2)
                .pop()
                .unwrap();
            assert!(!lanes.start_stop_retry_call(
                &token,
                &retry,
                &ledger,
                boundary + Duration::from_millis(1)
            ));
            assert_eq!(
                lanes.stop_progress(&token, boundary).unwrap()[0],
                StopCoverage::JobFailed
            );
        }
    }
}
