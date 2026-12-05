use super::*;
use crate::projection_scheduler::StopCoverage;
use std::time::{Duration, Instant};

const STOP_PASS_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) fn may_dispatch(dispatch: &ProjectionDispatchContext, job: &ProjectionJob) -> bool {
    let mut lanes = dispatch
        .projection_schedulers
        .lock()
        .unwrap_or_else(|p| p.into_inner());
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
) {
    let Some(dispatch) = state
        .capture_projection_dispatch
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    else {
        return;
    };
    let session = state.current_session_id();
    let lifecycle = state.session_lifecycle.clone();
    let status = state.status.clone();
    let producers = state.transcript_producers.clone();
    // An outer ASR thread may have exited while a nested receiver or canonical
    // receipt is still holding a producer lease. Do not pin the Stop basis
    // until the final durable transcript has actually arrived.
    if producers.wait_for_drain(Some(capture), Duration::ZERO) {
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
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _visit = lifecycle.lock().await;
            if !dispatch
                .projection_schedulers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .owns_stop_settlement(&token)
            {
                return;
            }
            if producers.wait_for_drain(Some(capture), Duration::ZERO) {
                settle_stop_projection(dispatch, session, lifecycle.clone(), status, Some(&token));
                return;
            }
        }
    });
}

fn settle_stop_projection(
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
    dispatch_projection_observation(dispatch, decisions, None);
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
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // A later Start or rotation invalidates the token before we can
            // publish another status or write the outgoing session's snapshot.
            let _visit = lifecycle.lock().await;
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
