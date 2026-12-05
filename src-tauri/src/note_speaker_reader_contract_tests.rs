//! Independent contract tests for issue #257 reader PR. Expected values come
//! from the frozen issue contract, not from the production implementation.
use crate::identity::{ClusterRef, ManualEdit};
use crate::note_speakers::{
    NoteSpeakerAnchor, NoteSpeakerIndex, NoteSpeakerRef, NoteSpeakerRefs, neutral_note_text,
    render_note_text, resolve_note_speaker_labels,
};
use crate::projections::{
    DiarizationSpanRevision, MaterializedNotes, ProjectionBasis, ProjectionKind,
    ProjectionOperation, ProjectionPatch, ProjectionProvenance, SpeakerTimeline, TranscriptEvent,
};
use crate::timeline::test_support::{anonymous_turn, rename};
use serde::Deserialize;
use std::collections::BTreeMap;

const SESSION: &str = "reader-contract-session";

fn turn(source: &str, id: &str, speaker: &str) -> (TranscriptEvent, DiarizationSpanRevision) {
    let (event, _, mut span) = anonymous_turn(id, source, 1.0);
    span.span_id = format!("diarization:{source}:{id}");
    span.speaker_id = Some(speaker.to_string());
    span.speaker_label = Some(format!("Speaker {speaker}"));
    (event, span)
}

fn anchor(event: &TranscriptEvent, span: &DiarizationSpanRevision) -> NoteSpeakerAnchor {
    NoteSpeakerAnchor {
        source_id: event.source_id.clone(),
        span_id: event.span_id.clone(),
        transcript_segment_id: event.transcript_segment_id.clone(),
        origin: ClusterRef::origin(span).expect("test turn has an origin"),
    }
}

fn text_ref(text: &str, start: u32, end: u32, anchor: NoteSpeakerAnchor) -> NoteSpeakerRef {
    let fallback = text
        .chars()
        .skip(start as usize)
        .take((end - start) as usize)
        .collect::<String>();
    NoteSpeakerRef {
        start,
        end,
        fallback,
        k: anchor.key(),
        anchor,
    }
}

fn timeline(spans: impl IntoIterator<Item = DiarizationSpanRevision>) -> SpeakerTimeline {
    SpeakerTimeline::replay(SESSION, spans).expect("replay speaker fixture")
}

fn revise(
    speakers: &mut SpeakerTimeline,
    span_id: &str,
    change: impl FnOnce(&mut DiarizationSpanRevision),
) {
    let mut next = speakers
        .latest_spans
        .iter()
        .find(|span| span.span_id == span_id)
        .unwrap_or_else(|| panic!("missing test span {span_id}"))
        .clone();
    next.revision_number += 1;
    next.supersedes = Some(format!("{}@rev{}", next.span_id, next.revision_number - 1));
    next.received_at_ms += 1;
    change(&mut next);
    speakers.apply_event(next).expect("accept speaker revision");
}

fn edit(speakers: &mut SpeakerTimeline, cluster: &ClusterRef, edit: ManualEdit, original: &str) {
    let batch = crate::identity::manual_batch(speakers, cluster, edit, 1_700_000_100_000, || {
        Ok(original.to_string())
    })
    .expect("build speaker edit");
    speakers.apply_batch(&batch).expect("apply speaker edit");
}

fn resolved_name(anchor: &NoteSpeakerAnchor, speakers: &SpeakerTimeline) -> Option<String> {
    resolve_note_speaker_labels([anchor], speakers)
        .0
        .labels
        .remove(&anchor.key())
}

#[test]
fn resolver_r1_through_r5_and_success_use_the_contract_join_and_stats() {
    let (event, span) = turn("mic", "turn-r", "1");
    let anchor = anchor(&event, &span);

    let empty = SpeakerTimeline::new(SESSION);
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &empty);
    assert!(labels.labels.is_empty());
    assert_eq!(stats.no_winner, 1, "R1: no winning diarization span");
    assert_eq!(stats.anchors_resolved, 1);

    let mut moved = timeline([span.clone()]);
    rename(&mut moved, &span, "Ada");
    revise(&mut moved, &span.span_id, |next| {
        next.speaker_id = Some("2".to_string());
        next.speaker_label = Some("Speaker 2".to_string());
    });
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &moved);
    assert!(labels.labels.is_empty());
    assert_eq!(stats.moved, 1, "R2: the turn moved away from its origin");
    assert_eq!(stats.unconfirmed, 0, "R2 must fail before identity checks");

    let (_, sibling) = turn("mic", "turn-sibling", "1");
    let mut divided = timeline([span.clone(), sibling.clone()]);
    rename(&mut divided, &span, "Ada");
    revise(&mut divided, &sibling.span_id, |next| {
        next.identity.as_mut().expect("named sibling").cluster_ref = ClusterRef {
            provider: "deepgram".to_string(),
            timeline_id: "mic".to_string(),
            speaker_id: "divided".to_string(),
        };
    });
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &divided);
    assert!(labels.labels.is_empty());
    assert_eq!(
        stats.divided, 1,
        "R3: one origin has two canonical clusters"
    );
    assert_eq!(stats.unconfirmed, 0, "R3 must fail before identity checks");

    let anonymous = timeline([span.clone()]);
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &anonymous);
    assert!(labels.labels.is_empty());
    assert_eq!(stats.unconfirmed, 1, "R4: anonymous identity is not a name");

    let mut bad_label = timeline([span.clone()]);
    rename(&mut bad_label, &span, "Ada");
    revise(&mut bad_label, &span.span_id, |next| {
        next.speaker_label = Some("bad\nlabel".to_string());
    });
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &bad_label);
    assert!(labels.labels.is_empty());
    assert_eq!(stats.bad_label, 1, "R5: control characters reject a label");

    let mut named = timeline([span.clone()]);
    rename(&mut named, &span, "Ada");
    let revision = named.accepted_event_count;
    let (labels, stats) = resolve_note_speaker_labels([&anchor], &named);
    assert_eq!(
        labels.labels.get(&anchor.key()).map(String::as_str),
        Some("Ada")
    );
    assert_eq!(labels.speaker_revision, revision);
    assert_eq!(stats.resolved, 1);
    assert_eq!(
        stats.spans_visited, 2,
        "winner and cohesion each visit one span"
    );
    assert_eq!(stats.anchors_resolved, 1);
    assert_eq!(
        stats.no_winner + stats.moved + stats.divided + stats.unconfirmed + stats.bad_label,
        0
    );
}

#[test]
fn cross_source_shared_display_ids_never_exchange_names_or_fallbacks() {
    let (mic_event, mic_span) = turn("mic", "shared-turn", "1");
    let (system_event, system_span) = turn("system", "shared-turn", "1");
    let mic = anchor(&mic_event, &mic_span);
    let system = anchor(&system_event, &system_span);
    assert_eq!(mic.transcript_segment_id, system.transcript_segment_id);

    let mut speakers = timeline([mic_span.clone(), system_span.clone()]);
    rename(&mut speakers, &mic_span, "Mic Name");
    rename(&mut speakers, &system_span, "System Name");
    let text = "Speaker 1 / Speaker 1";
    let refs = vec![
        text_ref(text, 0, 9, mic.clone()),
        text_ref(text, 12, 21, system.clone()),
    ];
    let (labels, _) = resolve_note_speaker_labels([&mic, &system], &speakers);
    assert_eq!(
        render_note_text(text, &refs, &labels.labels),
        "Mic Name / System Name"
    );

    revise(&mut speakers, &mic_span.span_id, |next| {
        next.speaker_id = Some("2".to_string());
        next.speaker_label = Some("System Name".to_string());
    });
    let (labels, stats) = resolve_note_speaker_labels([&mic, &system], &speakers);
    assert_eq!(stats.moved, 1);
    assert_eq!(
        render_note_text(text, &refs, &labels.labels),
        "Speaker 1 / System Name"
    );
}

#[test]
fn rename_and_second_rename_replace_only_the_marked_range() {
    let (event, span) = turn("mic", "rename-turn", "1");
    let anchor = anchor(&event, &span);
    let text = "😀 Speaker 1's unchanged prose";
    let refs = vec![text_ref(text, 2, 11, anchor.clone())];
    let mut speakers = timeline([span.clone()]);

    rename(&mut speakers, &span, "Ada");
    let (labels, _) = resolve_note_speaker_labels([&anchor], &speakers);
    assert_eq!(
        render_note_text(text, &refs, &labels.labels),
        "😀 Ada's unchanged prose"
    );

    rename(&mut speakers, &span, "Grace");
    let (labels, _) = resolve_note_speaker_labels([&anchor], &speakers);
    assert_eq!(
        render_note_text(text, &refs, &labels.labels),
        "😀 Grace's unchanged prose"
    );
    assert_eq!(refs[0].fallback, "Speaker 1");
}

#[test]
fn merge_named_anonymous_and_chained_merge_follow_the_surviving_cluster() {
    let (a_event, a_span) = turn("mic", "merge-a", "1");
    let (_, b_span) = turn("mic", "merge-b", "2");
    let (_, c_span) = turn("mic", "merge-c", "3");
    let a = anchor(&a_event, &a_span);
    let a_origin = ClusterRef::origin(&a_span).unwrap();
    let b_origin = ClusterRef::origin(&b_span).unwrap();
    let c_origin = ClusterRef::origin(&c_span).unwrap();

    let mut named = timeline([a_span.clone(), b_span.clone()]);
    rename(&mut named, &b_span, "Bo");
    edit(
        &mut named,
        &a_origin,
        ManualEdit::Merge(b_origin.clone()),
        "",
    );
    assert_eq!(resolved_name(&a, &named).as_deref(), Some("Bo"));

    let mut anonymous = timeline([a_span.clone(), b_span.clone()]);
    edit(
        &mut anonymous,
        &a_origin,
        ManualEdit::Merge(b_origin.clone()),
        "",
    );
    assert_eq!(resolved_name(&a, &anonymous), None);

    let mut chained = timeline([a_span.clone(), b_span.clone(), c_span.clone()]);
    rename(&mut chained, &c_span, "Cy");
    edit(
        &mut chained,
        &a_origin,
        ManualEdit::Merge(b_origin.clone()),
        "",
    );
    edit(&mut chained, &b_origin, ManualEdit::Merge(c_origin), "");
    assert_eq!(resolved_name(&a, &chained).as_deref(), Some("Cy"));
}

#[test]
fn separating_only_one_origin_restores_its_anchored_words() {
    let (event, member) = turn("mic", "member", "1");
    let (other, target) = turn("mic", "target", "2");
    let member_ref = ClusterRef::origin(&member).unwrap();
    let target_ref = ClusterRef::origin(&target).unwrap();
    let stored = "Speaker 1 / Speaker 2";
    let refs = [
        text_ref(stored, 0, 9, anchor(&event, &member)),
        text_ref(stored, 12, 21, anchor(&other, &target)),
    ];
    let rendered = |speakers: &SpeakerTimeline| {
        let (labels, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), speakers);
        render_note_text(stored, &refs, &labels.labels)
    };
    let mut speakers = timeline([member, target.clone()]);
    assert_eq!(rendered(&speakers), stored);
    rename(&mut speakers, &target, "Confirmed");
    edit(
        &mut speakers,
        &member_ref,
        ManualEdit::Merge(target_ref),
        "",
    );
    assert_eq!(rendered(&speakers), "Confirmed / Confirmed");
    edit(&mut speakers, &member_ref, ManualEdit::Separate, "");
    assert_eq!(rendered(&speakers), "Speaker 1 / Confirmed");
}

#[test]
fn unbind_after_merge_restores_each_reference_own_stored_words() {
    let (a_event, a_span) = turn("mic", "unbind-a", "1");
    let (b_event, b_span) = turn("mic", "unbind-b", "2");
    let a = anchor(&a_event, &a_span);
    let b = anchor(&b_event, &b_span);
    let a_origin = ClusterRef::origin(&a_span).unwrap();
    let b_origin = ClusterRef::origin(&b_span).unwrap();
    let mut speakers = timeline([a_span, b_span.clone()]);
    rename(&mut speakers, &b_span, "Bo");
    edit(
        &mut speakers,
        &a_origin,
        ManualEdit::Merge(b_origin.clone()),
        "",
    );
    edit(&mut speakers, &b_origin, ManualEdit::Unbind, "Speaker 2");

    let text = "Speaker 1 and Speaker 2";
    let refs = vec![text_ref(text, 0, 9, a), text_ref(text, 14, 23, b)];
    let (labels, stats) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), &speakers);
    assert!(labels.labels.is_empty());
    assert_eq!(stats.unconfirmed, 2);
    assert_eq!(render_note_text(text, &refs, &labels.labels), text);
}

#[test]
fn moving_a_cited_turn_falls_back_and_moving_it_back_restores_the_name() {
    let (event, span) = turn("mic", "moving-turn", "1");
    let (steady_event, steady_span) = turn("mic", "steady-turn", "1");
    let (_, other_span) = turn("mic", "other-turn", "2");
    let text = "Speaker 1 / Speaker 1";
    let refs = [
        text_ref(text, 0, 9, anchor(&event, &span)),
        text_ref(text, 12, 21, anchor(&steady_event, &steady_span)),
    ];
    let mut speakers = timeline([span.clone(), steady_span, other_span.clone()]);
    rename(&mut speakers, &span, "Ada");
    rename(&mut speakers, &other_span, "Bo");
    let named_span = speakers
        .latest_spans
        .iter()
        .find(|current| current.span_id == span.span_id)
        .unwrap()
        .clone();
    let other_identity = speakers
        .latest_spans
        .iter()
        .find(|current| current.span_id == other_span.span_id)
        .unwrap()
        .identity
        .clone();
    let display = |speakers: &SpeakerTimeline| {
        let (labels, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), speakers);
        render_note_text(text, &refs, &labels.labels)
    };
    assert_eq!(display(&speakers), "Ada / Ada");

    revise(&mut speakers, &span.span_id, |next| {
        next.speaker_id = other_span.speaker_id.clone();
        next.speaker_label = Some("Bo".to_string());
        next.identity = other_identity;
    });
    assert_eq!(display(&speakers), "Speaker 1 / Ada");

    revise(&mut speakers, &span.span_id, |next| {
        next.speaker_id = named_span.speaker_id;
        next.speaker_label = named_span.speaker_label;
        next.identity = named_span.identity;
    });
    assert_eq!(display(&speakers), "Ada / Ada");
}

#[test]
fn moving_every_cited_turn_falls_back_to_all_stored_words() {
    let (first_event, first_span) = turn("mic", "cited-first", "1");
    let (last_event, last_span) = turn("mic", "cited-last", "1");
    let (_, uncited_span) = turn("mic", "uncited-sibling", "1");
    let (_, other_span) = turn("mic", "named-destination", "2");
    let text = "Speaker 1 / Speaker 1";
    let refs = [
        text_ref(text, 0, 9, anchor(&first_event, &first_span)),
        text_ref(text, 12, 21, anchor(&last_event, &last_span)),
    ];
    let mut speakers = timeline([
        first_span.clone(),
        last_span.clone(),
        uncited_span,
        other_span.clone(),
    ]);
    rename(&mut speakers, &first_span, "Ada");
    rename(&mut speakers, &other_span, "Bo");
    let (before, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), &speakers);
    assert_eq!(render_note_text(text, &refs, &before.labels), "Ada / Ada");

    let other_identity = speakers
        .latest_spans
        .iter()
        .find(|current| current.span_id == other_span.span_id)
        .unwrap()
        .identity
        .clone();
    for span in [&first_span, &last_span] {
        revise(&mut speakers, &span.span_id, |next| {
            next.speaker_id = other_span.speaker_id.clone();
            next.speaker_label = Some("Bo".to_string());
            next.identity = other_identity.clone();
        });
    }
    let (after, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), &speakers);
    assert_eq!(render_note_text(text, &refs, &after.labels), text);
}

#[test]
fn unmarked_prose_is_byte_identical_under_an_arbitrary_label_map() {
    let examples = [
        "`Speaker 1` said \"Speaker 1\"",
        "Speaker 1 AND 2",
        "1. Speaker 1\n2. Orador 2\n3. المتحدث 1",
        "Speaker 1's and, on the opposite wall, 2's",
        "Speaker E1 and E1 Speaker 2",
        "{{s:71f5-eb1771af}} is ordinary unmarked text here",
    ];
    let labels = BTreeMap::from([
        ("251e62c43da86fa0".to_string(), "Ada".to_string()),
        ("other-key".to_string(), "Bo".to_string()),
    ]);
    for text in examples {
        assert_eq!(render_note_text(text, &[], &labels), text);
        assert_eq!(neutral_note_text(text, &[]), text);
    }
}

#[test]
fn anchor_key_matches_both_frozen_vectors() {
    let mut anchor = NoteSpeakerAnchor {
        source_id: "mic".to_string(),
        span_id: "deepgram:mic:12400".to_string(),
        transcript_segment_id: None,
        origin: ClusterRef {
            provider: "deepgram".to_string(),
            timeline_id: "mic".to_string(),
            speaker_id: "0".to_string(),
        },
    };
    assert_eq!(anchor.key(), "7b6a9e0d4b4d8d76");
    anchor.transcript_segment_id = Some("turn-3@final".to_string());
    assert_eq!(anchor.key(), "251e62c43da86fa0");
}

#[derive(Deserialize)]
struct Fixture {
    #[serde(rename = "sessionId")]
    session_id: String,
    anchor: NoteSpeakerAnchor,
    #[serde(rename = "anchorKey")]
    anchor_key: String,
    patches: Vec<PatchCase>,
    #[serde(rename = "renderCases")]
    render_cases: Vec<RenderCase>,
}

#[derive(Deserialize)]
struct PatchCase {
    patch: ProjectionPatch,
    expected: ExpectedNotes,
}

#[derive(Deserialize)]
struct ExpectedNotes {
    title: String,
    body: String,
    #[serde(rename = "titleRefCount")]
    title_ref_count: usize,
    #[serde(rename = "blockRefCounts")]
    block_ref_counts: Vec<usize>,
}

#[derive(Deserialize)]
struct RenderCase {
    name: String,
    text: String,
    refs: Vec<FixtureRef>,
    labels: BTreeMap<String, String>,
    expected: String,
    #[serde(rename = "neutralExpected")]
    neutral_expected: String,
}

#[derive(Deserialize)]
struct FixtureRef {
    start: u32,
    end: u32,
    fallback: String,
    k: String,
}

impl FixtureRef {
    fn with_anchor(&self, anchor: &NoteSpeakerAnchor) -> NoteSpeakerRef {
        NoteSpeakerRef {
            start: self.start,
            end: self.end,
            fallback: self.fallback.clone(),
            k: self.k.clone(),
            anchor: anchor.clone(),
        }
    }
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(
        "../../src/test/fixtures/note-speaker-reader-contract.json"
    ))
    .expect("parse independent reader fixture")
}

#[test]
fn shared_patch_fixture_materializes_and_replays_reference_lifecycle() {
    let fixture = fixture();
    assert_eq!(fixture.anchor.key(), fixture.anchor_key);
    let mut notes = MaterializedNotes::new(&fixture.session_id);
    let mut replayed = MaterializedNotes::new(&fixture.session_id);
    for case in &fixture.patches {
        notes
            .apply_patch(&case.patch, None)
            .expect("materialize fixture patch");
        replayed
            .apply_patch(&case.patch, None)
            .expect("replay fixture patch");
        let note = &notes.notes[0];
        assert_eq!(note.title, case.expected.title);
        assert_eq!(note.body, case.expected.body);
        assert_eq!(note.title_speaker_refs.len(), case.expected.title_ref_count);
        assert_eq!(
            note.blocks
                .iter()
                .map(|block| block.speaker_refs.len())
                .collect::<Vec<_>>(),
            case.expected.block_ref_counts
        );
    }
    assert_eq!(notes, replayed);
}

#[test]
fn shared_render_fixture_covers_unicode_splicing_and_every_invalid_range_rule() {
    let fixture = fixture();
    assert!(fixture.render_cases.len() >= 10);
    for case in &fixture.render_cases {
        let refs = case
            .refs
            .iter()
            .map(|reference| reference.with_anchor(&fixture.anchor))
            .collect::<Vec<_>>();
        assert_eq!(
            render_note_text(&case.text, &refs, &case.labels),
            case.expected,
            "{}",
            case.name
        );
        assert_eq!(
            neutral_note_text(&case.text, &refs),
            case.neutral_expected,
            "neutral: {}",
            case.name
        );
    }
}

fn notes_with_anchor(anchor: NoteSpeakerAnchor) -> MaterializedNotes {
    let reference = text_ref("Speaker 1", 0, 9, anchor);
    let patch = ProjectionPatch {
        sequence: 1,
        kind: ProjectionKind::Notes,
        llm_request_id: "reader-index".to_string(),
        basis: ProjectionBasis {
            span_revisions: vec![],
            covered_prefix: None,
            diarization_span_revisions: vec![],
            transcript_hash: "fnv1a64:reader-index".to_string(),
            summarized_through_revision: None,
        },
        operations: vec![ProjectionOperation::UpsertNote {
            speaker_refs: NoteSpeakerRefs {
                title: vec![],
                body: vec![reference],
            },
            id: "indexed-note".to_string(),
            title: "Indexed".to_string(),
            body: "Speaker 1".to_string(),
            tags: vec![],
            evidence: Default::default(),
            heading_level: None,
        }],
        confidence: 1.0,
        provenance: ProjectionProvenance {
            provider: "test".to_string(),
            model: "reader-index".to_string(),
            prompt_id: "projection_patch_v1".to_string(),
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
        .expect("materialize indexed note");
    notes
}

#[test]
fn invalidation_includes_a_removed_previous_winning_basis() {
    let (event, span) = turn("mic", "previous-basis", "1");
    let anchor = anchor(&event, &span);
    let mut speakers = timeline([span.clone()]);
    rename(&mut speakers, &span, "Ada");
    let notes = notes_with_anchor(anchor.clone());
    let mut index = NoteSpeakerIndex::default();
    assert!(index.replace_notes(&notes, &speakers));
    assert_eq!(
        index
            .refresh(&speakers)
            .unwrap()
            .labels
            .get(&anchor.key())
            .map(String::as_str),
        Some("Ada")
    );

    let old = speakers.latest_spans[0].clone();
    let mut next = old.clone();
    next.revision_number += 1;
    next.supersedes = Some(format!("{}@rev{}", next.span_id, old.revision_number));
    next.basis_asr_span_ids.clear();
    next.basis_transcript_segment_ids.clear();
    assert!(
        index.observe(SESSION, Some(&old), &next),
        "the old basis still invalidates"
    );
    speakers.apply_event(next).expect("remove winning basis");
    let labels = index.refresh(&speakers).expect("name removal must publish");
    assert!(labels.labels.is_empty());
    assert_eq!(index.resolver_passes, 2);
}

#[test]
fn uncited_sibling_divides_and_reunifies_an_indexed_origin() {
    let (event, span) = turn("mic", "cohesion-anchor", "1");
    let (_, sibling) = turn("mic", "cohesion-sibling", "1");
    let anchor = anchor(&event, &span);
    let mut speakers = timeline([span.clone(), sibling.clone()]);
    rename(&mut speakers, &span, "Ada");
    let notes = notes_with_anchor(anchor.clone());
    let mut index = NoteSpeakerIndex::default();
    assert!(index.replace_notes(&notes, &speakers));
    assert!(
        index
            .refresh(&speakers)
            .unwrap()
            .labels
            .contains_key(&anchor.key())
    );

    let old = speakers
        .latest_spans
        .iter()
        .find(|candidate| candidate.span_id == sibling.span_id)
        .unwrap()
        .clone();
    let mut divided = old.clone();
    divided.revision_number += 1;
    divided.supersedes = Some(format!("{}@rev{}", divided.span_id, old.revision_number));
    divided.identity.as_mut().unwrap().cluster_ref.speaker_id = "divided".to_string();
    assert!(index.observe(SESSION, Some(&old), &divided));
    speakers.apply_event(divided).expect("divide origin");
    assert!(
        index
            .refresh(&speakers)
            .expect("division must publish")
            .labels
            .is_empty()
    );

    let old = speakers
        .latest_spans
        .iter()
        .find(|candidate| candidate.span_id == sibling.span_id)
        .unwrap()
        .clone();
    let mut reunited = old.clone();
    reunited.revision_number += 1;
    reunited.supersedes = Some(format!("{}@rev{}", reunited.span_id, old.revision_number));
    reunited.identity.as_mut().unwrap().cluster_ref = ClusterRef::origin(&span).unwrap();
    assert!(index.observe(SESSION, Some(&old), &reunited));
    speakers.apply_event(reunited).expect("reunify origin");
    assert_eq!(
        index
            .refresh(&speakers)
            .unwrap()
            .labels
            .get(&anchor.key())
            .map(String::as_str),
        Some("Ada")
    );
    assert_eq!(index.resolver_passes, 3);

    let unrelated_old = speakers
        .latest_spans
        .iter()
        .find(|candidate| candidate.span_id == sibling.span_id)
        .unwrap()
        .clone();
    let mut unrelated = unrelated_old.clone();
    unrelated.received_at_ms += 1;
    assert!(!index.observe(SESSION, Some(&unrelated_old), &unrelated));
}
