//! Issue #257, §§9.5 and 12.24. Run the timing check by itself in the release test binary.
use crate::identity::ClusterRef;
use crate::note_speakers::{
    NoteSpeakerAnchor, NoteSpeakerRef, NoteSpeakerRefs, note_anchors, resolve_note_speaker_labels,
};
use crate::projections::{
    MaterializedNotes, ProjectionBasis, ProjectionKind, ProjectionOperation, ProjectionPatch,
    ProjectionProvenance, SpeakerTimeline,
};
use crate::timeline::test_support::{anonymous_turn, rename};
use std::collections::HashSet;
use std::hint::black_box;
use std::time::{Duration, Instant};

const SESSION: &str = "reader-bounds";
const NOTES: usize = 280;
const TURNS: usize = 380;
const REFERENCES: usize = 1_000;
const PASSES: usize = 200;

fn fixture() -> (MaterializedNotes, SpeakerTimeline) {
    let (anchors, spans): (Vec<_>, Vec<_>) = (0..TURNS)
        .map(|turn| {
            let source = if turn % 2 == 0 { "mic" } else { "system" };
            let (event, _, span) =
                anonymous_turn(&format!("turn-{turn}"), source, (turn * 2) as f64);
            let anchor = NoteSpeakerAnchor {
                source_id: source.to_owned(),
                span_id: event.span_id,
                transcript_segment_id: event.transcript_segment_id,
                origin: ClusterRef {
                    provider: "deepgram".to_owned(),
                    timeline_id: source.to_owned(),
                    speaker_id: "1".to_owned(),
                },
            };
            (anchor, span)
        })
        .unzip();
    let mut speakers =
        SpeakerTimeline::replay(SESSION, spans.iter().cloned()).expect("accept all fixture spans");
    // Two cohesive, confirmed origins take all 380 anchors through name insertion.
    rename(&mut speakers, &spans[0], "Ada");
    rename(&mut speakers, &spans[1], "Grace");

    let mut reference = 0;
    let operations = (0..NOTES)
        .map(|note| {
            // Spread the 160 remainder references over otherwise three-reference notes.
            let count = REFERENCES / NOTES + usize::from(note < REFERENCES % NOTES);
            let mut body = String::new();
            let refs = (0..count)
                .map(|_| {
                    if !body.is_empty() {
                        body.push_str(", ");
                    }
                    let start = body.len() as u32;
                    body.push_str("Speaker 1");
                    let anchor = anchors[reference % TURNS].clone();
                    reference += 1;
                    NoteSpeakerRef {
                        start,
                        end: body.len() as u32,
                        fallback: "Speaker 1".to_owned(),
                        k: anchor.key(),
                        anchor,
                    }
                })
                .collect();
            ProjectionOperation::UpsertNote {
                speaker_refs: NoteSpeakerRefs {
                    title: vec![],
                    body: refs,
                },
                id: format!("note-{note}"),
                title: format!("Fixture note {note}"),
                body,
                tags: vec![],
                evidence: Default::default(),
                heading_level: None,
            }
        })
        .collect();
    let patch = ProjectionPatch {
        sequence: 1,
        kind: ProjectionKind::Notes,
        llm_request_id: SESSION.to_owned(),
        basis: ProjectionBasis {
            span_revisions: vec![],
            covered_prefix: None,
            diarization_span_revisions: vec![],
            transcript_hash: "fnv1a64:reader-bounds".to_owned(),
            summarized_through_revision: None,
        },
        operations,
        confidence: 1.0,
        provenance: ProjectionProvenance {
            provider: "test".to_owned(),
            model: SESSION.to_owned(),
            prompt_id: "projection_patch_v1".to_owned(),
            route_id: None,
            model_source: crate::llm::route::ModelIdentitySource::Requested,
            model_placement: None,
        },
        route: None,
        queued_at_ms: None,
        generation_latency_ms: None,
        apply_latency_ms: None,
        basis_currency_at_apply: None,
        created_at_ms: 1,
    };
    let mut notes = MaterializedNotes::new(SESSION);
    notes
        .apply_patch(&patch, None)
        .expect("materialize fixture");
    (notes, speakers)
}

#[test]
#[ignore = "wall-clock contract check; run by itself with --ignored"]
fn resolver_pass_scale_and_p95() {
    let (notes, speakers) = fixture();
    let anchors: Vec<_> = notes.notes.iter().flat_map(note_anchors).collect();
    assert_eq!(notes.notes.len(), NOTES);
    assert_eq!(speakers.latest_spans.len(), TURNS);
    for span in &speakers.latest_spans {
        assert_eq!(span.basis_asr_span_ids.len(), 1);
        assert_eq!(span.basis_transcript_segment_ids.len(), 1);
    }
    assert_eq!(anchors.len(), REFERENCES);
    assert_eq!(anchors.iter().copied().collect::<HashSet<_>>().len(), TURNS);

    // Collect the references outside the timer, then pass all 1,000 anchor
    // occurrences to include the resolver's own de-duplication.
    let anchors = black_box(anchors.as_slice());
    let speakers = black_box(&speakers);
    let mut samples = [Duration::ZERO; PASSES];
    let mut spans_visited = 0;
    for elapsed in &mut samples {
        let input = anchors.iter().copied();
        let start = Instant::now();
        let (labels, stats) = resolve_note_speaker_labels(input, speakers);
        *elapsed = start.elapsed();

        spans_visited = spans_visited.max(stats.spans_visited);
        assert!(stats.spans_visited <= 760, "{stats:?}");
        assert_eq!(stats.anchors_resolved, TURNS as u32);
        assert_eq!(stats.resolved, TURNS as u32);
        assert_eq!(labels.speaker_revision, 2 * TURNS as u64);
        assert_eq!(labels.labels.len(), TURNS);
        assert_eq!(
            labels.labels.values().filter(|name| *name == "Ada").count(),
            TURNS / 2
        );
        assert_eq!(
            labels
                .labels
                .values()
                .filter(|name| *name == "Grace")
                .count(),
            TURNS / 2
        );
    }
    samples.sort_unstable();
    let p95 = samples[(PASSES * 95).div_ceil(100) - 1];
    let limit = Duration::from_millis(if cfg!(debug_assertions) { 100 } else { 10 });
    let millis = |elapsed: Duration| elapsed.as_secs_f64() * 1_000.0;
    println!(
        "{PASSES} resolver passes on {NOTES} notes, {TURNS} spans and {REFERENCES} references: \
         min={:.3} ms, p50={:.3} ms, p95={:.3} ms, max={:.3} ms; \
         max spans_visited={spans_visited}, anchors_resolved={TURNS}, resolved={TURNS}",
        millis(samples[0]),
        millis(samples[PASSES / 2 - 1]),
        millis(p95),
        millis(samples[PASSES - 1]),
    );
    assert!(p95 <= limit, "resolver p95 {p95:?} exceeds {limit:?}");
}
