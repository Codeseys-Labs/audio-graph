use super::*;
use crate::commands::{load_session_graph_artifact_cmd, load_session_notes_artifacts_cmd};
use crate::projection_scheduler::StopCoverage;
use crate::projections::{ProjectionCoverageStatus, ProjectionPriority};
use tauri::Manager;

#[test]
fn stopped_review_shows_the_failed_final_graph_gap() {
    check_stopped_review(StopCoverage::JobFailed);
}

#[test]
fn stopped_review_accepts_a_zero_operation_final_graph_patch() {
    check_stopped_review(StopCoverage::Covered);
}

fn check_stopped_review(final_graph: StopCoverage) {
    crate::user_data::in_private_test_process(|| {
        let runtime = tauri::test::mock_builder()
            .manage(AppState::new())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let state = runtime.state::<AppState>();
        let session = state.current_session_id();
        state.app_settings.write().unwrap().llm_provider = LlmProvider::LocalLlama;
        let (generator, calls) = FnProjectionPatchGenerator::new(move |job, _, _, seq, now| {
            assert_eq!(job.basis.covered_span_count(), 2);
            let mut patch = test_projection_patch(&job, seq, now);
            if job.kind == ProjectionKind::Graph {
                patch.operations.clear();
                if final_graph == StopCoverage::JobFailed {
                    patch.operations.push(ProjectionOperation::MergeGraphNodes {
                        source_id: "missing-source".into(),
                        target_id: "missing-target".into(),
                    });
                }
            }
            Ok(ProjectionPatchOutcome {
                patch,
                tokens_used: 1,
                no_op_filtered_count: 0,
                speaker_diagnostics: Default::default(),
            })
        });
        let (dispatch, _) = projection_dispatch_for_app(&state, generator);
        attach_projection_test_capture(&state, &dispatch);
        seed_projection_source(&state, projection_asr_payload("a", 1, "", true));
        let job = ProjectionJob {
            id: "first".into(),
            session_id: session.clone(),
            kind: ProjectionKind::Graph,
            basis: state
                .transcript_ledger
                .lock()
                .unwrap()
                .current_projection_basis(),
            priority: ProjectionPriority::Realtime,
            queued_at_ms: 0,
        };
        assert_eq!(job.basis.covered_span_count(), 1);
        state
            .apply_runtime_projection_patch(&session, &job.basis, test_projection_patch(&job, 1, 1))
            .unwrap();
        let mut tail = projection_asr_payload("b", 1, "", true);
        tail.start_time = 3.0;
        tail.end_time = 4.0;
        seed_projection_source(&state, tail);
        stop_synthetic_transcribing_source(&state);
        wait_until("durable Stop result", || {
            crate::persistence::load_scheduler_queue_state(&session)
                .and_then(|queue| queue.stop_coverage)
                == Some([StopCoverage::Covered, final_graph])
        });
        // Both Graph drafts contain the same missing target. Notes succeeds once.
        let (graph_failures, expected_calls) = if final_graph == StopCoverage::JobFailed {
            (2, 3)
        } else {
            (0, 2)
        };
        assert_eq!(
            state
                .projection_schedulers
                .lock()
                .unwrap()
                .graph()
                .metrics()
                .apply_failures,
            graph_failures
        );
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);

        let canonical_inputs = || {
            (
                load_transcript_events(&session).unwrap(),
                load_projection_events(&session).unwrap(),
            )
        };
        let inputs = canonical_inputs();
        assert_eq!(inputs.0.len(), 2);
        let notes_patch = inputs
            .1
            .iter()
            .find(|p| p.kind == ProjectionKind::Notes)
            .unwrap();
        assert_eq!(notes_patch.basis.covered_span_count(), 2);
        let graph_patches: Vec<_> = inputs
            .1
            .iter()
            .filter(|p| p.kind == ProjectionKind::Graph)
            .collect();
        assert_eq!(graph_patches[0].basis.covered_span_count(), 1);
        if final_graph == StopCoverage::Covered {
            assert_eq!(graph_patches.len(), 2);
            assert!(graph_patches[1].operations.is_empty());
            assert_eq!(graph_patches[1].basis.covered_span_count(), 2);
        } else {
            assert_eq!(graph_patches.len(), 1);
        }
        let review = || {
            tauri::async_runtime::block_on(async {
                let graph = load_session_graph_artifact_cmd(session.clone(), state.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    graph.transcript_coverage,
                    (final_graph == StopCoverage::JobFailed)
                        .then_some(ProjectionCoverageStatus::BehindTranscript)
                );
                assert!(graph.projection_recovery.is_none());
                let notes = load_session_notes_artifacts_cmd(session.clone(), state.clone())
                    .await
                    .unwrap()
                    .notes
                    .unwrap();
                assert!(notes.transcript_coverage.is_none() && notes.projection_recovery.is_none());
                assert_eq!(
                    (graph.nodes.len(), graph.edges.len(), notes.notes.len()),
                    (1, 0, 1)
                );
                assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
            })
        };
        assert!(state.current_session_id() == session);
        review();
        assert!(matches!(
            state.rotate_session(&uuid::Uuid::new_v4().to_string()),
            crate::state::RotateOutcome::Rotated(_)
        ));
        review();
        assert!(
            canonical_inputs() == inputs,
            "review changed canonical inputs"
        );
        drain_app_writers(&state);
    });
}
