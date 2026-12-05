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
pub(crate) fn finish_capture_projections(state: &crate::state::AppState) {
    let Some(dispatch) = state
        .capture_projection_dispatch
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    else {
        return;
    };
    let session = state.current_session_id();
    let (token, decisions) = {
        let ledger = dispatch
            .transcript_ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if ledger.session_id != session {
            return;
        }
        dispatch
            .projection_schedulers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin_stop_pass(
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
    if !progress.contains(&StopCoverage::Pending) {
        return;
    }

    let status = state.status.clone();
    set_stage_activity(&status, progress);
    let lifecycle = state.session_lifecycle.clone();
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
