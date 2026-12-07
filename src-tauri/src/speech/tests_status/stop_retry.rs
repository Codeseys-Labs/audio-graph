use super::*;
use crate::llm::projection_job_log::{
    ProjectionGenerationCause as Cause, ProjectionGenerationFailure,
};
use crate::projection_scheduler::StopCoverage;
use std::time::Instant;

fn run_stop(failures: usize, cause: Cause, expected_calls: usize, expected: StopCoverage) {
    crate::user_data::in_private_test_process(|| {
        let app = AppState::new();
        app.app_settings.write().unwrap().llm_provider = LlmProvider::LocalLlama;
        seed_projection_source(&app, projection_asr_payload("a", 1, "", true));
        let notes_jobs = Arc::new(Mutex::new(Vec::new()));
        let observed = notes_jobs.clone();
        let (generator, calls) = FnProjectionPatchGenerator::new(move |job, _, _, seq, now| {
            if job.kind == ProjectionKind::Notes {
                let mut ids = observed.lock().unwrap();
                assert!(!ids.contains(&job.id));
                ids.push(job.id.clone());
                if ids.len() <= failures {
                    return Err("private-canary".into());
                }
            }
            Ok(ProjectionPatchOutcome {
                patch: test_projection_patch(&job, seq, now),
                tokens_used: 1,
                no_op_filtered_count: 0,
                speaker_diagnostics: Default::default(),
            })
        });
        let generator =
            generator.with_report(ProjectionGenerationFailure::new(cause), Default::default());
        let (dispatch, sink) = projection_dispatch_for_app(&app, generator);
        app.projection_lane_stopping.store(true, Ordering::SeqCst);
        super::super::stop_projection::settle_stop_projection(
            dispatch,
            app.current_session_id(),
            app.session_lifecycle.clone(),
            app.status.clone(),
            None,
        );
        wait_until("both Stop lanes settled", || {
            app.projection_schedulers
                .lock()
                .unwrap()
                .snapshot_queue()
                .stop_coverage
                == Some([expected, StopCoverage::Covered])
        });
        assert_eq!(notes_jobs.lock().unwrap().len(), expected_calls);
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls + 1);
        let patches = load_projection_events(&app.current_session_id()).unwrap();
        let accepted = usize::from(expected == StopCoverage::Covered);
        assert_eq!(
            patches
                .iter()
                .filter(|patch| patch.kind == ProjectionKind::Notes)
                .count(),
            accepted
        );
        assert_eq!(patches.len(), accepted + 1);
        assert_eq!(sink.patch_count(), patches.len());
        drain_app_writers(&app);
    });
}

#[test]
fn stop_retry_covers_only_the_failed_lane_with_a_new_draft() {
    run_stop(1, Cause::DraftUnusable, 2, StopCoverage::Covered);
}

#[test]
fn stop_retry_two_failures_end_the_lane() {
    run_stop(
        2,
        Cause::CompletionTransportLost,
        2,
        StopCoverage::JobFailed,
    );
}

#[test]
fn stop_retry_truncation_ends_after_one_call() {
    run_stop(1, Cause::CompletionTruncated, 1, StopCoverage::JobFailed);
}

#[test]
fn stop_retry_writer_recovers_uncertain_receipt_once() {
    crate::user_data::in_private_test_process(|| {
        let app = AppState::new();
        app.app_settings.write().unwrap().llm_provider = LlmProvider::LocalLlama;
        seed_projection_source(&app, projection_asr_payload("a", 1, "", true));
        app.projection_event_writer
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .fail_next_projection_sync();
        let (generator, calls) = FnProjectionPatchGenerator::new(|job, _, _, seq, now| {
            Ok(ProjectionPatchOutcome {
                patch: test_projection_patch(&job, seq, now),
                tokens_used: 1,
                no_op_filtered_count: 0,
                speaker_diagnostics: Default::default(),
            })
        });
        let (dispatch, _) = projection_dispatch_for_app(&app, generator);
        app.projection_lane_stopping.store(true, Ordering::SeqCst);
        super::super::stop_projection::settle_stop_projection(
            dispatch,
            app.current_session_id(),
            app.session_lifecycle.clone(),
            app.status.clone(),
            None,
        );
        wait_until("uncertain receipt settled", || {
            app.projection_schedulers
                .lock()
                .unwrap()
                .snapshot_queue()
                .stop_coverage
                == Some([StopCoverage::Covered; 2])
        });
        let rows = load_projection_events(&app.current_session_id()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        for lane in [ProjectionKind::Notes, ProjectionKind::Graph] {
            assert_eq!(rows.iter().filter(|p| p.kind == lane).count(), 1);
        }
        drain_app_writers(&app);
    });
}

fn fence_retry(deadline: bool) {
    crate::user_data::in_private_test_process(|| {
        let app = AppState::new();
        app.app_settings.write().unwrap().llm_provider = LlmProvider::LocalLlama;
        seed_projection_source(&app, projection_asr_payload("a", 1, "", true));
        let now = Instant::now();
        let (token, jobs) = app.projection_schedulers.lock().unwrap().begin_stop_pass(
            &app.transcript_ledger.lock().unwrap(),
            1,
            now + Duration::from_secs(60),
        );
        let ProjectionSchedulerDecision::StartJob { job } = jobs.notes else {
            panic!("expected Notes")
        };
        let schedulers = app.projection_schedulers.clone();
        let first = AtomicBool::new(true);
        let (generator, calls) = FnProjectionPatchGenerator::new(move |job, _, _, seq, clock| {
            if first.swap(false, Ordering::SeqCst) {
                return Err("private-canary".into());
            }
            let mut lanes = schedulers.lock().unwrap();
            if deadline {
                lanes.expire_stop_deadline();
            } else {
                lanes.supersede_stop_pass();
            }
            Ok(ProjectionPatchOutcome {
                patch: test_projection_patch(&job, seq, clock),
                tokens_used: 1,
                no_op_filtered_count: 0,
                speaker_diagnostics: Default::default(),
            })
        });
        let (dispatch, sink) = projection_dispatch_for_app(
            &app,
            generator.with_report(
                ProjectionGenerationFailure::new(Cause::CompletionFailed),
                Default::default(),
            ),
        );
        app.projection_lane_stopping.store(true, Ordering::SeqCst);
        run_projection_job(dispatch.clone(), job);
        let retry = {
            let ledger = app.transcript_ledger.lock().unwrap();
            let mut lanes = app.projection_schedulers.lock().unwrap();
            assert_eq!(
                lanes.stop_progress(&token, now).unwrap()[0],
                StopCoverage::Pending
            );
            let job = lanes
                .take_stop_retries(&token, &ledger, now, 2)
                .pop()
                .unwrap();
            assert!(lanes.start_stop_retry_call(&token, &job, &ledger, now));
            job
        };
        run_projection_job(dispatch, retry);
        let status = app
            .projection_schedulers
            .lock()
            .unwrap()
            .stop_progress(&token, Instant::now())
            .unwrap();
        assert_eq!(
            status[0],
            if deadline {
                StopCoverage::DeadlineExceeded
            } else {
                StopCoverage::Superseded
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(sink.patch_count(), 0);
        assert!(
            load_projection_events(&app.current_session_id())
                .unwrap()
                .is_empty()
        );
        drain_app_writers(&app);
    });
}

#[test]
fn stop_retry_deadline_before_submission_leaves_writer_empty() {
    fence_retry(true);
}

#[test]
fn stop_retry_supersession_before_submission_leaves_writer_empty() {
    fence_retry(false);
}

#[test]
fn stop_retry_diagnostic_keeps_only_the_unconsumed_clock() {
    crate::user_data::in_private_test_process(|| {
        let app = AppState::new();
        app.app_settings.write().unwrap().llm_provider = LlmProvider::LocalLlama;
        seed_projection_source(&app, projection_asr_payload("a", 1, "", true));
        let first_graph = AtomicBool::new(true);
        let (generator, calls) = FnProjectionPatchGenerator::new(move |job, _, _, seq, now| {
            if job.kind == ProjectionKind::Notes {
                return Err("private-canary".into());
            }
            let mut patch = test_projection_patch(&job, seq, now);
            if first_graph.swap(false, Ordering::SeqCst) {
                patch.operations = vec![ProjectionOperation::UpsertGraphEdge {
                    id: "private-canary".into(),
                    source: "missing".into(),
                    target: "missing".into(),
                    relation_type: "related".into(),
                    label: None,
                    weight: 1.0,
                    evidence: Default::default(),
                }];
            }
            Ok(ProjectionPatchOutcome {
                patch,
                tokens_used: 1,
                no_op_filtered_count: 0,
                speaker_diagnostics: Default::default(),
            })
        });
        let (dispatch, _) = projection_dispatch_for_app(
            &app,
            generator.with_report(
                ProjectionGenerationFailure::new(Cause::ClientRefused),
                Default::default(),
            ),
        );
        let jobs = {
            let ledger = app.transcript_ledger.lock().unwrap();
            app.projection_schedulers
                .lock()
                .unwrap()
                .observe_ledger(&ledger, current_unix_millis() + 5_000)
        };
        for decision in [jobs.notes, jobs.graph] {
            let ProjectionSchedulerDecision::StartJob { job } = decision else {
                panic!("expected initial job")
            };
            run_projection_job(dispatch.clone(), job);
        }
        let snapshot = app.projection_schedulers.lock().unwrap().snapshot_queue();
        assert!(
            snapshot.notes_deferred_retry_at_ms.is_some()
                && snapshot.graph_deferred_retry_at_ms.is_some()
        );
        app.projection_lane_stopping.store(true, Ordering::SeqCst);
        let logs = crate::test_log_capture::ThreadLogCapture::start();
        super::super::stop_projection::settle_stop_projection(
            dispatch,
            app.current_session_id(),
            app.session_lifecycle.clone(),
            app.status.clone(),
            None,
        );
        let abandoned: Vec<_> = logs
            .finish()
            .into_iter()
            .map(|row| row.message)
            .filter(|line| {
                line.starts_with("projection_scheduler.deferred_retry_abandoned_at_stop")
            })
            .collect();
        assert_eq!(
            abandoned,
            [
                "projection_scheduler.deferred_retry_abandoned_at_stop abandoned_count=1 kinds=[Notes]"
            ]
        );
        wait_until("only Graph catches up", || {
            app.projection_schedulers
                .lock()
                .unwrap()
                .snapshot_queue()
                .stop_coverage
                == Some([StopCoverage::JobFailed, StopCoverage::Covered])
        });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let patches = load_projection_events(&app.current_session_id()).unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].kind, ProjectionKind::Graph);
        drain_app_writers(&app);
    });
}
