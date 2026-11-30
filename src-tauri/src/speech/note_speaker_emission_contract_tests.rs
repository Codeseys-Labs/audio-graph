//! Publication contract §12.19, 21–23 and 29. Each case runs alone with its
//! own Tauri listener registry, managed state, Tokio runtime and data root.
use super::{
    DiarizationDispatchContext, ProjectionRuntimeEventSink, TauriDiarizationEventSink,
    TauriProjectionRuntimeEventSink, emit_and_dispatch_diarization_span_revision,
    emit_and_dispatch_speaker_relabel_batch, shared_test_app_handle,
};
use crate::events::DiarizationSpanRevisionPayload;
use crate::identity::{BindingState, ClusterRef, LabelSource, ManualEdit, SpeakerIdentityStamp};
use crate::note_speakers::{NoteSpeakerAnchor, resolve_note_speaker_labels};
use crate::persistence::{FileMemoryRepository, LocalMemoryRepository};
use crate::projections::{MaterializedNotes, ProjectionPatch};
use crate::state::AppState;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tauri::{AppHandle, Listener, Manager};
use tokio::time::Instant;

const KEY: &str = "251e62c43da86fa0";
const LABELS: &str = "note-speaker-labels";
const GRAPH: &str = "graph-update";
const NOTES: &str = "materialized-notes-update";
const LIMIT: Duration = Duration::from_millis(300);

struct Live {
    app: AppHandle,
    session: String,
    notes: MaterializedNotes,
    anchor: NoteSpeakerAnchor,
    events: Arc<Mutex<Vec<(&'static str, String)>>>,
}

fn isolated<F: Future<Output = ()>>(check: impl FnOnce(Live) -> F) {
    crate::user_data::in_private_test_process(|| {
        // The real production timer runs via tauri::async_runtime::spawn.
        // A common paused clock controls ingress and trailing tasks even when
        // durable Windows appends take longer than the simulated burst.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        tauri::async_runtime::set(runtime.handle().clone());
        let app = shared_test_app_handle();
        assert!(app.manage(AppState::new()));
        let session = app.state::<AppState>().current_session_id();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../src/test/fixtures/note-speaker-reader-contract.json"
        ))
        .unwrap();
        let patch: ProjectionPatch =
            serde_json::from_value(fixture["patches"][0]["patch"].clone()).unwrap();
        let anchor = serde_json::from_value(fixture["anchor"].clone()).unwrap();
        let mut notes = MaterializedNotes::new(&session);
        notes.apply_patch(&patch, None).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        for name in [LABELS, GRAPH, NOTES] {
            let capture = Arc::clone(&events);
            app.listen_any(name, move |e| {
                capture.lock().unwrap().push((name, e.payload().to_owned()));
            });
        }
        runtime.block_on(check(Live {
            app,
            session,
            notes,
            anchor,
            events,
        }));
    });
}

fn span() -> DiarizationSpanRevisionPayload {
    let (_, _, span) = crate::timeline::test_support::anonymous_turn("turn-3@final", "mic", 12.4);
    let mut event: DiarizationSpanRevisionPayload =
        serde_json::from_value(serde_json::to_value(span).unwrap()).unwrap();
    event.basis_asr_span_ids = vec!["deepgram:mic:12400".into()];
    event.speaker_id = Some("0".into());
    event
}

fn revise(span: &mut DiarizationSpanRevisionPayload) {
    span.supersedes = Some(format!("{}@rev{}", span.span_id, span.revision_number));
    span.revision_number += 1;
    span.received_at_ms += 1;
}

fn admit(app: &AppHandle, session: &str, event: DiarizationSpanRevisionPayload) {
    let state = app.state::<AppState>();
    let sink = TauriDiarizationEventSink { app_handle: app };
    let context = DiarizationDispatchContext {
        event_sink: &sink,
        speaker_timeline: &state.speaker_timeline,
        knowledge_graph: &state.knowledge_graph,
        graph_snapshot: &state.graph_snapshot,
        transcript_ledger: &state.transcript_ledger,
        session_id: session,
    };
    assert!(emit_and_dispatch_diarization_span_revision(&context, event).accepted);
}

impl Live {
    fn publish(&self) {
        TauriProjectionRuntimeEventSink {
            app_handle: self.app.clone(),
        }
        .emit_materialized_notes(&self.notes);
    }

    fn edit(&self, edit: ManualEdit) {
        emit_and_dispatch_speaker_relabel_batch(
            &self.app.state::<AppState>(),
            &self.app,
            &self.session,
            &self.anchor.origin,
            edit,
        )
        .unwrap();
    }

    fn admit(&self, event: &DiarizationSpanRevisionPayload) {
        admit(&self.app, &self.session, event.clone());
    }

    fn passes(&self) -> u64 {
        self.app
            .state::<AppState>()
            .note_speaker_index
            .lock()
            .unwrap()
            .resolver_passes
    }

    fn take(&self) -> Vec<(&'static str, Value)> {
        std::mem::take(&mut *self.events.lock().unwrap())
            .into_iter()
            .map(|(name, wire)| (name, serde_json::from_str(&wire).unwrap()))
            .collect()
    }

    fn event(&self, revision: u64, name: Option<&str>) -> Value {
        let labels = name.map_or_else(|| json!({}), |name| json!({ (KEY): name }));
        json!({ "session_id": self.session, "speaker_revision": revision, "labels": labels })
    }

    fn assert_settled(&self, revision: u64, name: Option<&str>) {
        let actual = self.take();
        assert_eq!(actual, [(LABELS, self.event(revision, name))]);
        let state = self.app.state::<AppState>();
        let timeline = state.speaker_timeline.lock().unwrap();
        let fresh = resolve_note_speaker_labels([&self.anchor], &timeline).0;
        assert_eq!(actual[0].1["labels"], json!(fresh.labels));
        assert_eq!(fresh.speaker_revision, revision);
    }
}

async fn advance(duration: Duration) {
    // Let a just-spawned trailing task register its timer before advancing it.
    tokio::task::yield_now().await;
    tokio::time::advance(duration).await;
    tokio::task::yield_now().await;
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao requires the macOS main thread"
)]
fn emitted_relabel_matches_reload_and_graph_snapshot_despite_concurrent_revision() {
    isolated(|live| async move {
        let original = span();
        live.admit(&original);
        live.publish();
        let initial = live.take();
        assert_eq!(
            initial.iter().map(|e| e.0).collect::<Vec<_>>(),
            [NOTES, LABELS]
        );
        assert_eq!(initial[1].1, live.event(1, None));
        let before = live.passes();
        live.edit(ManualEdit::Name("Ada".into()));
        let named = live.take();
        assert_eq!(
            named.iter().map(|e| e.0).collect::<Vec<_>>(),
            [GRAPH, LABELS]
        );
        assert_eq!(named[1].1, live.event(2, Some("Ada")));
        assert_eq!(live.passes(), before + 1);

        FileMemoryRepository::user_data()
            .save_materialized_notes(&live.session, &live.notes)
            .unwrap();
        let reloaded = crate::commands::load_session_notes_artifacts_cmd(
            live.session.clone(),
            live.app.state::<AppState>(),
        )
        .await
        .unwrap();
        assert_eq!(named[1].1["labels"], json!(reloaded.speaker_labels));
        assert_eq!(
            reloaded.notes.unwrap().notes[0].body,
            live.notes.notes[0].body
        );

        // Hold graph event delivery until a second thread has durably admitted
        // another span. This forces the live timeline beyond the graph snapshot
        // before the following label event is observable.
        let (graph_tx, graph_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let done_rx = Mutex::new(done_rx);
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&finished);
        live.app.listen_any(GRAPH, move |_| {
            let _ = graph_tx.send(());
            let ok = done_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .is_ok();
            observed.store(ok, std::sync::atomic::Ordering::SeqCst);
        });
        let other_app = live.app.clone();
        let session = live.session.clone();
        let worker = std::thread::spawn(move || {
            graph_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut unrelated = original;
            unrelated.span_id = "uncited-other".into();
            unrelated.speaker_id = Some("8".into());
            unrelated.basis_asr_span_ids.clear();
            unrelated.basis_transcript_segment_ids.clear();
            admit(&other_app, &session, unrelated);
            let _ = done_tx.send(());
        });
        live.edit(ManualEdit::Name("Grace".into()));
        worker.join().unwrap();
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            live.app
                .state::<AppState>()
                .speaker_timeline
                .lock()
                .unwrap()
                .accepted_event_count,
            4
        );
        let raced = live.take();
        assert_eq!(
            raced.iter().map(|e| e.0).collect::<Vec<_>>(),
            [GRAPH, LABELS]
        );
        assert_eq!(raced[1].1, live.event(3, Some("Grace")));
        assert_eq!(live.passes(), before + 2);
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao requires the macOS main thread"
)]
fn newly_winning_and_removed_previous_basis_publish_within_the_staleness_bound() {
    isolated(|live| async move {
        let mut original = span();
        let mut uncited = original.clone();
        uncited.span_id = "earlier-uncited".into();
        uncited.basis_asr_span_ids.clear();
        uncited.basis_transcript_segment_ids.clear();
        live.admit(&uncited);
        live.edit(ManualEdit::Name("Ada".into()));
        live.publish();
        assert_eq!(live.take().last().unwrap().1, live.event(2, None));
        advance(LIMIT).await;
        // After quiet, the new turn inherits its origin's name and publishes immediately.
        live.admit(&original);
        live.assert_settled(3, Some("Ada"));

        // A later first revision wins the same indexed turn for a different origin.
        let mut competing = original.clone();
        competing.span_id = "competing".into();
        competing.received_at_ms += 1;
        competing.speaker_id = Some("8".into());
        live.admit(&competing);
        let before_trailing = live.passes();
        advance(Duration::from_millis(249)).await;
        assert!(
            live.take().is_empty(),
            "the correction coalesces with the preceding pass"
        );
        assert_eq!(live.passes(), before_trailing);
        advance(LIMIT - Duration::from_millis(249)).await;
        live.assert_settled(4, None);

        revise(&mut competing);
        competing.basis_asr_span_ids.clear();
        competing.basis_transcript_segment_ids.clear();
        live.admit(&competing);
        advance(LIMIT).await;
        live.assert_settled(5, Some("Ada"));

        // Erratum: the sole previous winner removes its only citations.
        revise(&mut original);
        original.basis_asr_span_ids.clear();
        original.basis_transcript_segment_ids.clear();
        live.admit(&original);
        advance(LIMIT).await;
        live.assert_settled(6, None);
        let before = live.passes();
        revise(&mut competing);
        live.admit(&competing);
        advance(LIMIT).await;
        assert_eq!(live.passes(), before);
        assert!(live.take().is_empty());
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao requires the macOS main thread"
)]
fn uncited_sibling_division_and_restoration_publish_but_stable_cohesion_does_no_work() {
    isolated(|live| async move {
        use crate::identity::relabel::{RelabelKind, build_relabel_batch};
        let cited = span();
        let mut sibling = cited.clone();
        sibling.span_id = "uncited-sibling".into();
        sibling.basis_asr_span_ids = vec!["unrelated-asr".into()];
        sibling.basis_transcript_segment_ids = vec!["unrelated-segment".into()];
        live.admit(&cited);
        live.admit(&sibling);
        // A valid split groups these two spans in B while keeping A as their
        // origin. Split decisions apply only to their member spans.
        let stamp = SpeakerIdentityStamp {
            schema_version: 1,
            cluster_ref: ClusterRef {
                speaker_id: "B".into(),
                ..live.anchor.origin.clone()
            },
            person_ref: Some("fixture-person".into()),
            state: BindingState::UserConfirmed,
            label_source: LabelSource::User,
            binding_id: "fixture-split".into(),
            binding_revision: 1,
            confidence: None,
            evidence: vec![],
            batch: None,
        };
        {
            let state = live.app.state::<AppState>();
            let mut timeline = state.speaker_timeline.lock().unwrap();
            let batch = build_relabel_batch(
                &timeline.latest_spans,
                RelabelKind::Split,
                "Ada",
                &stamp,
                cited.received_at_ms + 1,
                vec![],
            )
            .unwrap();
            timeline
                .admit_batch(&batch, || {
                    FileMemoryRepository::user_data()
                        .append_speaker_relabel_batch(&live.session, &batch)
                })
                .unwrap();
        }
        live.publish();
        assert_eq!(live.take().last().unwrap().1, live.event(4, Some("Ada")));
        revise(&mut sibling);
        live.admit(&sibling);
        advance(LIMIT).await;
        live.assert_settled(5, None);
        revise(&mut sibling);
        sibling.identity = Some(stamp);
        sibling.speaker_label = Some("Ada".into());
        live.admit(&sibling);
        advance(LIMIT).await;
        live.assert_settled(6, Some("Ada"));
        let before = live.passes();
        revise(&mut sibling);
        live.admit(&sibling);
        advance(LIMIT).await;
        assert_eq!(live.passes(), before);
        assert!(live.take().is_empty());
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao requires the macOS main thread"
)]
fn one_hundred_intersecting_revisions_coalesce_and_publish_the_final_map() {
    isolated(|live| async move {
        let mut next = span();
        live.admit(&next);
        live.edit(ManualEdit::Name("Ada".into()));
        live.publish();
        assert_eq!(live.take().last().unwrap().1, live.event(2, Some("Ada")));
        let before = live.passes();
        let started = Instant::now();
        for i in 0..100 {
            if i != 0 {
                advance(Duration::from_millis(10)).await;
            }
            revise(&mut next);
            if i == 99 {
                next.speaker_id = Some("8".into());
                next.speaker_label = Some("Speaker 8".into());
            }
            live.admit(&next);
        }
        assert_eq!(started.elapsed(), Duration::from_millis(990));
        advance(LIMIT).await;
        let passes = live.passes() - before;
        assert!(
            (1..=5).contains(&passes),
            "{passes} passes for 100 revisions"
        );
        live.assert_settled(102, None);
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao requires the macOS main thread"
)]
fn a_session_with_only_unmarked_notes_emits_no_label_event() {
    isolated(|mut live| async move {
        let note = &mut live.notes.notes[0];
        note.title_speaker_refs.clear();
        for block in &mut note.blocks {
            block.speaker_refs.clear();
        }
        let mut next = span();
        live.admit(&next);
        live.publish();
        live.edit(ManualEdit::Name("Ada".into()));
        revise(&mut next);
        live.admit(&next);
        advance(LIMIT).await;
        assert_eq!(
            live.take().iter().map(|e| e.0).collect::<Vec<_>>(),
            [NOTES, GRAPH]
        );
        assert_eq!(live.passes(), 0);
    });
}
