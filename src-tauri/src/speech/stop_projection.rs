use super::*;
use crate::projection_scheduler::StopCoverage;
use std::time::{Duration, Instant};

const STOP_PASS_TIMEOUT: Duration = Duration::from_secs(60);
// Match capture Stop's existing three-second producer drain budget. A
// confirmation-pending receipt may retain its lease until writer recovery;
// that must not indefinitely extend the separate projection settlement.
const STOP_PRODUCER_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn may_dispatch(dispatch: &ProjectionDispatchContext, job: &ProjectionJob) -> bool {
    let mut lanes = dispatch
        .projection_schedulers
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if dispatch.projection_runtime.workers.is_closed() {
        lanes.abandon_in_flight(&job.kind, &job.id, &job.session_id);
        return false;
    }
    if !dispatch.projection_lane_stopping.load(Ordering::SeqCst) {
        // A new capture clears the Stop flag and can supersede an older job
        // between its scheduler decision and its registration with the worker.
        return lanes.owns_in_flight(&job.kind, &job.id, &job.session_id);
    }
    if lanes.admit_stop_job(job) {
        if dispatch
            .projection_runtime
            .allows_stop_projection(&dispatch.llm_provider)
        {
            return true;
        }
        lanes.refuse_stop_job_policy(job);
        log::warn!("projection_stop.policy_refused");
    }
    // Decide and release atomically: a concurrent Stop must see either an
    // admitted worker or an idle slot it can use for the final basis.
    lanes.abandon_in_flight(&job.kind, &job.id, &job.session_id);
    false
}

/// Called with the lifecycle lock held, after the final speech workers have drained.
/// Reuse this capture's admitted executor. Historical reads never enter this path.
pub(crate) fn finish_capture_projections(
    state: &crate::state::AppState,
    capture: crate::events::CaptureId,
    wait_for_producers: bool,
) {
    let Some(dispatch) = state
        .capture_projection_dispatch
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    else {
        if !state
            .projection_schedulers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_active_stop_settlement()
        {
            crate::commands::log_abandoned_deferred_retries_after_stop(
                &state.projection_schedulers,
                &state.current_session_id(),
            );
        }
        return;
    };
    let session = state.current_session_id();
    let lifecycle = state.session_lifecycle.clone();
    let status = state.status.clone();
    let producers = state.transcript_producers.clone();
    // An outer ASR thread may have exited while a nested receiver or canonical
    // receipt is still holding a producer lease. Capture Stop has already
    // spent its bounded producer wait and logged an unconfirmed tail if
    // necessary. Stop Transcription gets the same budget here.
    if !wait_for_producers || producers.wait_for_drain(Some(capture), Duration::ZERO) {
        settle_stop_projection(dispatch, session, lifecycle, status, None);
        return;
    }
    let token = dispatch
        .projection_schedulers
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .reserve_stop_settlement();
    log::warn!("projection_stop.waiting_for_transcript_tail");
    set_stage_activity(&status, [StopCoverage::Pending; 2]);
    let deadline = Instant::now() + STOP_PRODUCER_DRAIN_TIMEOUT;
    state.app_workers.spawn_timer(async move {
        loop {
            let next_poll = (Instant::now() + Duration::from_millis(100)).min(deadline);
            tokio::time::sleep_until(tokio::time::Instant::from_std(next_poll)).await;
            let _visit = lifecycle.lock().await;
            let drained = producers.wait_for_drain(Some(capture), Duration::ZERO);
            match poll_stop_producer_drain(
                &dispatch.projection_schedulers,
                &token,
                deadline,
                Instant::now(),
                drained,
            ) {
                StopProducerDrain::Waiting => {}
                StopProducerDrain::Drained | StopProducerDrain::DeadlineExceeded => {
                    settle_stop_projection(
                        dispatch,
                        session,
                        lifecycle.clone(),
                        status,
                        Some(&token),
                    );
                    return;
                }
                StopProducerDrain::Superseded => return,
            }
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StopProducerDrain {
    Waiting,
    Drained,
    DeadlineExceeded,
    Superseded,
}

/// Called under the lifecycle lock, with the monotonic time supplied by the
/// caller. The writer's producer lease is never changed by this decision.
pub(super) fn poll_stop_producer_drain(
    schedulers: &Mutex<crate::projection_scheduler::ProjectionSchedulers>,
    token: &Arc<()>,
    deadline: Instant,
    now: Instant,
    drained: bool,
) -> StopProducerDrain {
    let decision = {
        let lanes = schedulers.lock().unwrap_or_else(|p| p.into_inner());
        if !lanes.owns_stop_settlement(token) {
            StopProducerDrain::Superseded
        } else if drained {
            StopProducerDrain::Drained
        } else if now >= deadline {
            // Keep ownership until begin_stop_pass consumes it. Settle the
            // current durable basis, without changing writer recovery.
            StopProducerDrain::DeadlineExceeded
        } else {
            StopProducerDrain::Waiting
        }
    };
    if decision == StopProducerDrain::DeadlineExceeded {
        log::warn!("projection_stop.transcript_tail_unconfirmed");
    }
    decision
}

pub(super) fn settle_stop_projection(
    dispatch: ProjectionDispatchContext,
    session: String,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    status: crate::status::StatusAuthority,
    expected_token: Option<&Arc<()>>,
) {
    let (token, decisions) = {
        let ledger = dispatch
            .transcript_ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if ledger.session_id != session {
            return;
        }
        let mut lanes = dispatch
            .projection_schedulers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if expected_token.is_some_and(|token| !lanes.owns_stop_settlement(token)) {
            return;
        }
        lanes.begin_stop_pass(
            &ledger,
            current_unix_millis(),
            Instant::now() + STOP_PASS_TIMEOUT,
        )
    };
    let lanes = dispatch.projection_schedulers.clone();
    crate::commands::log_abandoned_deferred_retries_after_stop(&lanes, &session);
    dispatch_projection_observation(dispatch.clone(), decisions, None);
    let (mut progress, snapshot) = {
        let mut lanes = lanes.lock().unwrap_or_else(|p| p.into_inner());
        let Some(progress) = lanes.stop_progress(&token, Instant::now()) else {
            return;
        };
        (progress, lanes.snapshot_queue())
    };
    crate::persistence::save_scheduler_queue_state(&session, &snapshot);
    set_stage_activity(&status, progress);
    if !progress.contains(&StopCoverage::Pending) {
        return;
    }
    let workers = dispatch.projection_runtime.workers.clone();
    spawn_projection_timer(&workers, async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // A later Start or rotation invalidates the token before we can
            // publish another status or write the outgoing session's snapshot.
            let _visit = lifecycle.lock().await;
            // One poll gives a provider or transport a short pause without another clock.
            let jobs = {
                let ledger = dispatch
                    .transcript_ledger
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let mut lanes = lanes.lock().unwrap_or_else(|p| p.into_inner());
                lanes.take_stop_retries(&token, &ledger, Instant::now(), current_unix_millis())
            };
            for job in jobs {
                spawn_projection_job_with_stop_token(dispatch.clone(), job, Some(token.clone()));
            }
            let changed = {
                let mut lanes = lanes.lock().unwrap_or_else(|p| p.into_inner());
                let Some(next) = lanes.stop_progress(&token, Instant::now()) else {
                    return;
                };
                if next == progress {
                    continue;
                }
                progress = next;
                lanes.snapshot_queue()
            };
            crate::persistence::save_scheduler_queue_state(&session, &changed);
            set_stage_activity(&status, progress);
            if !progress.contains(&StopCoverage::Pending) {
                return;
            }
        }
    });
}

/// Publish the two projection stages as `Running` while their lane is
/// pending in the Stop pass, `Idle` otherwise.
fn set_stage_activity(status: &crate::status::StatusAuthority, lanes: [StopCoverage; 2]) {
    let activity = |lane| {
        if lane == StopCoverage::Pending {
            StageStatus::Running { processed_count: 0 }
        } else {
            StageStatus::Idle
        }
    };
    status.publish(|status| {
        let stages = status.stages_mut();
        stages.entity_extraction = activity(lanes[0]);
        stages.graph = activity(lanes[1]);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holdback_stop_producer_deadline_expires_without_releasing_lease() {
        let schedulers = Mutex::new(crate::projection_scheduler::ProjectionSchedulers::new("s"));
        let producers = Arc::new(crate::persistence::TranscriptProducers::default());
        let capture = crate::events::CaptureId::default();
        let _lease = producers.register(capture);
        let token = schedulers.lock().unwrap().reserve_stop_settlement();
        let start = Instant::now();
        let deadline = start + STOP_PRODUCER_DRAIN_TIMEOUT;
        let poll = |token: &Arc<()>, now| {
            poll_stop_producer_drain(
                &schedulers,
                token,
                deadline,
                now,
                producers.wait_for_drain(Some(capture), Duration::ZERO),
            )
        };
        let logs = crate::test_log_capture::ThreadLogCapture::start();
        assert_eq!(
            poll(&token, deadline - Duration::from_millis(1)),
            StopProducerDrain::Waiting
        );
        assert!(schedulers.lock().unwrap().owns_stop_settlement(&token));
        assert_eq!(poll(&token, deadline), StopProducerDrain::DeadlineExceeded);
        assert!(schedulers.lock().unwrap().owns_stop_settlement(&token));
        assert!(
            !producers.wait_for_drain(Some(capture), Duration::ZERO),
            "writer lease untouched"
        );
        let logged = logs.finish();
        assert_eq!(
            logged
                .iter()
                .filter(|r| r.message == "projection_stop.transcript_tail_unconfirmed")
                .count(),
            1
        );

        let replacement = schedulers.lock().unwrap().reserve_stop_settlement();
        assert_eq!(poll(&token, deadline), StopProducerDrain::Superseded);
        assert!(
            schedulers
                .lock()
                .unwrap()
                .owns_stop_settlement(&replacement)
        );
    }
}
