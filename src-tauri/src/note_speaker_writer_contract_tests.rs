//! Independent writer contract tests for #257 / Goal #646, PR 2.
//!
//! Expected codes, offsets, prompt text, and repair outcomes come from
//! docs/designs/note-speaker-references.md and hand-counted Unicode scalars.
//! No model or production writer implementation supplies an expected value.

use crate::identity::{ClusterRef, ManualEdit};
use crate::llm::engine::ChatMessage;
use crate::llm::executor::ProjectionPatchOutcome;
use crate::llm::openrouter::{OpenRouterConfig, OpenRouterRoutingPolicy};
use crate::llm::{ApiClient, ApiConfig, LlmExecutor, OpenRouterClient};
use crate::note_speakers::{
    NoteSpeakerAnchor, NoteSpeakerRef, NoteSpeakerRefs, display_note, render_note_text,
    resolve_note_speaker_labels,
};
use crate::projection_llm::{
    ProjectionContext, ProjectionPatchBuildContext, ProjectionPatchDraftError, ProjectionSnapshots,
    SpeakerFaultPolicy, TrustedProjectionPatch, projection_patch_prompt_messages,
    trusted_projection_patch_from_model_json,
};
use crate::projections::{
    DiarizationSpanRevision, MaterializedNotes, MaterializedProjectionState, ProjectionBasis,
    ProjectionJob, ProjectionKind, ProjectionOperation, ProjectionPatch, ProjectionPriority,
    ProjectionProvenance, SpeakerTimeline, TranscriptEvent, TranscriptLedger,
};
use crate::settings::LlmProvider;
use crate::timeline::test_support::{anonymous_turn, rename};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const SESSION: &str = "writer-contract-session";
const SPAN: &str = "deepgram:mic:12400";
const SECOND_SPAN: &str = "deepgram:mic:15800";
const SYSTEM_SPAN: &str = "deepgram:system:900";
const CODE: &str = "{{s:71f5-eb1771af}}";
const SECOND_CODE: &str = "{{s:71f5-e1a2b5f1}}";
const SECOND_ORIGIN_CODE: &str = "{{s:a483-e1a2b5f1}}";
const SYSTEM_CODE: &str = "{{s:c548-bed59caa}}";
const ANCHOR_KEY: &str = "7b6a9e0d4b4d8d76";
const RENAME_CANARY: &str = "rename-canary-965173";
const NOTE_CANARY: &str = "note-canary-730241";
const TRANSCRIPT_CANARY: &str = "transcript-canary-418663";

const SPEAKER_INSTRUCTION: &str = "Speaker references: a turn's speaker_label may be a code such as {{s:71f5-eb1771af}}. The four characters before the dash identify the speaker; the rest identify the turn. In `title` and `body`, to say who said, asked, decided or will do something, write the code of a turn in which that speaker says it, copied exactly with its braces, where a name would go: \"- {{s:71f5-eb1771af}} agreed to send the draft\". Never write \"Speaker 1\" or any other speaker label in its place, never alter, shorten or invent a code, and never put a code inside a quotation or in `tags`. A name spoken aloud in the transcript is ordinary text. To mention a numbered label literally, such as a device or a quoted phrase, write {{l:Speaker 1}}. If no turn has a code for the speaker, state the fact without saying who. The Document outline shows earlier speaker references as \"the speaker\"; when you send a section again, keep its title as shown.";

const MALFORMED_DISPLAY: &str = "speaker_ref_malformed: a speaker code or literal in title, body or tags is malformed or misplaced. In a title or body, copy the whole code, braces included, from a turn's speaker_label, or write a literal label as {{l:Speaker 1}}. In tags, use plain text or remove the tag. Return every operation of your previous draft, changing only that.";
const UNKNOWN_DISPLAY: &str = "speaker_ref_unknown: a speaker code in title or body is not the speaker_label of any turn in this prompt. Copy the code from a turn in which that speaker says it, or state the fact without saying who. Return every operation of your previous draft, changing only that.";
const TOO_MANY_DISPLAY: &str = "speaker_ref_too_many: one section carries more than 32 speaker codes. Split it into subsections or attribute fewer statements. Return every operation of your previous draft, changing only that.";
const BARE_LABEL_DISPLAY: &str = "speaker_ref_bare_label: title or body names a speaker by a numbered label instead of a code. Replace it with the code copied from a turn in which that speaker says it, or, if the numbered label is a literal mention, write it as {{l:Speaker 1}}. Return every operation of your previous draft, changing only that.";

struct Fixture {
    ledger: TranscriptLedger,
    speakers: SpeakerTimeline,
    job: ProjectionJob,
}

fn offered_turn(
    id: &str,
    source: &str,
    start: f64,
    speaker: &str,
) -> (TranscriptEvent, DiarizationSpanRevision) {
    let (mut event, _, mut span) = anonymous_turn(id, source, start);
    event.transcript_segment_id = None;
    event.speaker_id = Some(speaker.to_string());
    event.speaker_label = Some("Speaker 1".to_string());
    span.basis_transcript_segment_ids.clear();
    span.speaker_id = Some(speaker.to_string());
    span.speaker_label = Some("Speaker 1".to_string());
    (event, span)
}

fn standard_turn() -> (TranscriptEvent, DiarizationSpanRevision) {
    offered_turn("12400", "mic", 12.4, "0")
}

fn make_fixture(turns: Vec<(TranscriptEvent, DiarizationSpanRevision)>) -> Fixture {
    fixture_with_kind(turns, ProjectionKind::Notes)
}

fn fixture_with_kind(
    turns: Vec<(TranscriptEvent, DiarizationSpanRevision)>,
    kind: ProjectionKind,
) -> Fixture {
    let events = turns
        .iter()
        .map(|(event, _)| event.clone())
        .collect::<Vec<_>>();
    let ledger =
        TranscriptLedger::replay(SESSION, events.clone()).expect("replay transcript fixture");
    let speakers = SpeakerTimeline::replay(SESSION, turns.into_iter().map(|(_, span)| span))
        .expect("replay speaker fixture");
    let basis = ProjectionBasis::from_transcript_events(&events);
    let job = ProjectionJob {
        id: format!("projection:{SESSION}:notes:1"),
        session_id: SESSION.to_string(),
        kind,
        basis,
        priority: ProjectionPriority::Realtime,
        queued_at_ms: 10,
    };
    Fixture {
        ledger,
        speakers,
        job,
    }
}

fn single() -> Fixture {
    make_fixture(vec![standard_turn()])
}

fn anchor() -> NoteSpeakerAnchor {
    NoteSpeakerAnchor {
        source_id: "mic".to_string(),
        span_id: SPAN.to_string(),
        transcript_segment_id: None,
        origin: ClusterRef {
            provider: "deepgram".to_string(),
            timeline_id: "mic".to_string(),
            speaker_id: "0".to_string(),
        },
    }
}

fn reference(start: u32, end: u32, fallback: &str) -> NoteSpeakerRef {
    NoteSpeakerRef {
        start,
        end,
        fallback: fallback.to_string(),
        k: ANCHOR_KEY.to_string(),
        anchor: anchor(),
    }
}

fn prompt(
    fixture: &Fixture,
    notes: Option<&MaterializedNotes>,
    speakers: Option<&SpeakerTimeline>,
) -> Vec<ChatMessage> {
    projection_patch_prompt_messages(
        &fixture.job,
        &fixture.ledger,
        ProjectionContext { notes, speakers },
    )
    .expect("build contract prompt")
}

fn recent_events(messages: &[ChatMessage]) -> Vec<TranscriptEvent> {
    const PREFIX: &str = "Recent transcript (verbatim, most recent turns):\n";
    let message = messages
        .iter()
        .find(|message| message.content.starts_with(PREFIX))
        .expect("recent transcript message");
    serde_json::from_str(message.content.strip_prefix(PREFIX).unwrap()).expect("transcript JSON")
}

fn prompt_chars(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|message| message.content.chars().count())
        .sum()
}

fn build_context() -> ProjectionPatchBuildContext {
    ProjectionPatchBuildContext {
        sequence: 7,
        llm_request_id: "writer-contract-direct".to_string(),
        provider: "test".to_string(),
        model: "writer-contract".to_string(),
        model_source: crate::llm::route::ModelIdentitySource::Requested,
        model_placement: Some(audio_graph_ipc_contract::model_id::ModelPlacement::Local),
        route_id: None,
        route: None,
        prompt_id: "writer_contract_direct".to_string(),
        created_at_ms: 20,
    }
}

fn compile_under_repair(
    raw: &str,
    fixture: &Fixture,
    notes: Option<&MaterializedNotes>,
) -> Result<TrustedProjectionPatch, ProjectionPatchDraftError> {
    // Integration point: the writer adds SpeakerFaultPolicy::Repair to this call.
    // Keeping the policy in this one helper leaves every expectation below on
    // the real trusted-ingest seam rather than on a test-side compiler.
    trusted_projection_patch_from_model_json(
        raw,
        &fixture.job,
        &fixture.ledger,
        ProjectionContext {
            notes,
            speakers: Some(&fixture.speakers),
        },
        build_context(),
        SpeakerFaultPolicy::Repair,
    )
}

fn model_note(id: &str, title: &str, body: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "upsert_note",
        "id": id,
        "title": title,
        "body": body,
        "tags": ["contract"],
        "heading_level": 3,
        "evidence": {"claim_class": "grounded_inference", "span_id": SPAN}
    })
}

fn model_draft(operations: Vec<serde_json::Value>) -> String {
    serde_json::json!({"operations": operations, "confidence": 0.8}).to_string()
}

fn stored_patch(
    id: &str,
    title: &str,
    body: &str,
    speaker_refs: NoteSpeakerRefs,
) -> ProjectionPatch {
    ProjectionPatch {
        sequence: 1,
        kind: ProjectionKind::Notes,
        llm_request_id: "writer-stored".to_string(),
        basis: ProjectionBasis::from_transcript_events(&[]),
        operations: vec![ProjectionOperation::UpsertNote {
            speaker_refs,
            id: id.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            tags: vec!["contract".to_string()],
            evidence: Default::default(),
            heading_level: Some(3),
        }],
        confidence: 0.8,
        provenance: ProjectionProvenance {
            provider: "test".to_string(),
            model: "writer-contract".to_string(),
            prompt_id: "projection_patch_v2".to_string(),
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
    }
}

fn stored_notes(
    id: &str,
    title: &str,
    body: &str,
    speaker_refs: NoteSpeakerRefs,
) -> MaterializedNotes {
    let mut notes = MaterializedNotes::new(SESSION);
    notes
        .apply_patch(&stored_patch(id, title, body, speaker_refs), None)
        .expect("materialize stored note");
    notes
}

fn legacy_user_messages(fixture: &Fixture, outline: Option<&str>) -> Vec<String> {
    let events = fixture
        .job
        .basis
        .resolve_covered_events(&fixture.ledger.latest_spans);
    let transcript = serde_json::to_string_pretty(&events).expect("legacy transcript JSON");
    let mut messages = vec![
        "Pinned facts (must-never-lose, structured):\nspeaker: Speaker 1\n\nConversation summary (older turns, oldest first):\n(no earlier turns yet)".to_string(),
        format!("Recent transcript (verbatim, most recent turns):\n{transcript}"),
    ];
    if let Some(outline) = outline {
        messages.push(outline.to_string());
    }
    messages.push(format!(
        "Projection job:\nid: {}\nsession_id: {}\nkind: {}\nbasis_hash: {}\nspan_count: {}\n\nReturn a compact patch draft as JSON: {{\"operations\": [...], \"confidence\": 0.0-1.0}}.",
        fixture.job.id,
        fixture.job.session_id,
        if fixture.job.kind == ProjectionKind::Notes { "notes" } else { "graph" },
        fixture.job.basis.transcript_hash,
        fixture.job.basis.covered_span_count(),
    ));
    messages
}

fn assert_reference(actual: &NoteSpeakerRef, start: u32, end: u32, fallback: &str) {
    assert_eq!(actual, &reference(start, end, fallback));
}

#[test]
fn offer_vectors_no_winner_and_turn_collision_use_the_real_prompt() {
    let fixture = make_fixture(vec![
        standard_turn(),
        offered_turn("15800", "mic", 15.8, "0"),
        offered_turn("900", "system", 9.0, "0"),
    ]);
    let messages = prompt(&fixture, None, Some(&fixture.speakers));
    let events = recent_events(&messages);
    let labels = events
        .iter()
        .map(|event| (event.span_id.as_str(), event.speaker_label.as_deref()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(labels[SPAN], Some(CODE));
    assert_eq!(labels[SECOND_SPAN], Some(SECOND_CODE));
    assert_eq!(labels[SYSTEM_SPAN], Some(SYSTEM_CODE));
    assert!(events.iter().all(|event| event.speaker_id.is_none()));
    assert!(messages[1].content.contains("speaker: c548\nspeaker: 71f5"));
    assert!(!messages[1].content.contains("Speaker 1"));

    let orphan = offered_turn("no-winner", "mic", 20.0, "9").0;
    let mixed = make_fixture(vec![standard_turn()]);
    let mut ledger = mixed.ledger.clone();
    ledger.apply_event(orphan).expect("add unowned turn");
    let mut job = mixed.job.clone();
    job.basis = ProjectionBasis::from_transcript_events(&ledger.latest_spans);
    let messages = projection_patch_prompt_messages(
        &job,
        &ledger,
        ProjectionContext {
            notes: None,
            speakers: Some(&mixed.speakers),
        },
    )
    .expect("mixed prompt");
    let events = recent_events(&messages);
    let orphan = events
        .iter()
        .find(|event| event.span_id == "deepgram:mic:no-winner")
        .expect("unowned turn");
    assert_eq!(orphan.speaker_id, None);
    assert_eq!(orphan.speaker_label, None);

    // Independently found with SHA-256 over ["mic", span_id]. Both have
    // turn prefix 43706f72; neither may be offered. The ordinary third turn
    // keeps the table non-empty so collision handling remains observable.
    let turns = vec![
        offered_turn("collision-turn-2296", "mic", 1.0, "0"),
        offered_turn("collision-turn-60189", "mic", 2.0, "0"),
        standard_turn(),
    ];
    let collided = make_fixture(turns);
    let messages = prompt(&collided, None, Some(&collided.speakers));
    let events = recent_events(&messages);
    for id in [
        "deepgram:mic:collision-turn-2296",
        "deepgram:mic:collision-turn-60189",
    ] {
        let event = events.iter().find(|event| event.span_id == id).unwrap();
        assert_eq!(event.speaker_label, None, "colliding turn {id}");
        assert_eq!(event.speaker_id, None);
    }
    let standard = events.iter().find(|event| event.span_id == SPAN).unwrap();
    assert_eq!(standard.speaker_label.as_deref(), Some(CODE));
    assert_eq!(messages[2].content.matches("{{s:").count(), 1);
}

#[test]
fn summary_lines_use_codes_and_unknown_without_names() {
    let turns = (0..7)
        .map(|index| offered_turn(&format!("summary-{index}"), "mic", (index + 1) as f64, "0"))
        .collect::<Vec<_>>();
    let mut fixture = make_fixture(turns);
    let orphan = offered_turn("summary-orphan", "mic", 1.5, "9").0;
    fixture
        .ledger
        .apply_event(orphan)
        .expect("add unowned summary turn");
    fixture.job.basis = ProjectionBasis::from_transcript_events(&fixture.ledger.latest_spans);
    let renamed_span = fixture
        .speakers
        .latest_spans
        .iter()
        .find(|span| {
            span.basis_asr_span_ids
                .iter()
                .any(|id| id == "deepgram:mic:summary-0")
        })
        .unwrap()
        .clone();
    rename(&mut fixture.speakers, &renamed_span, RENAME_CANARY);
    let messages = prompt(&fixture, None, Some(&fixture.speakers));
    assert!(
        messages[1]
            .content
            .contains("[{{s:71f5-8cd50d90}}] turn summary-0?\n[Unknown] turn summary-orphan?")
    );
    assert_eq!(messages[1].content.matches("speaker: 71f5").count(), 1);
    assert!(!messages[1].content.contains("Speaker 1"));
    assert!(!messages[1].content.contains(RENAME_CANARY));
}

#[test]
fn cluster_collision_removes_both_origins_but_keeps_an_unrelated_offer() {
    // ["deepgram","mic","cluster-38"] and
    // ["deepgram","mic","cluster-170"] both have C=b22e.
    let fixture = make_fixture(vec![
        offered_turn("12400", "mic", 12.4, "cluster-38"),
        offered_turn("15800", "mic", 15.8, "cluster-170"),
        offered_turn("900", "system", 9.0, "0"),
    ]);
    let messages = prompt(&fixture, None, Some(&fixture.speakers));
    let events = recent_events(&messages);
    for id in [SPAN, SECOND_SPAN] {
        let event = events.iter().find(|event| event.span_id == id).unwrap();
        assert_eq!(event.speaker_label, None, "colliding origin at {id}");
        assert_eq!(event.speaker_id, None);
    }
    let system = events
        .iter()
        .find(|event| event.span_id == SYSTEM_SPAN)
        .unwrap();
    assert_eq!(system.speaker_label.as_deref(), Some(SYSTEM_CODE));
    assert!(!messages[1].content.contains("b22e"));
    assert!(messages[1].content.contains("speaker: c548"));
    assert!(!messages[1].content.contains("71f5"));
}

#[test]
fn notes_prompt_is_rename_independent_and_graph_keeps_legacy_bytes() {
    let (event, span) = standard_turn();
    let mut fixture = make_fixture(vec![(event, span.clone())]);
    let anonymous = prompt(&fixture, None, Some(&fixture.speakers));
    rename(&mut fixture.speakers, &span, RENAME_CANARY);
    let named = prompt(&fixture, None, Some(&fixture.speakers));
    assert_eq!(
        anonymous
            .iter()
            .map(|m| (&m.role, &m.content))
            .collect::<Vec<_>>(),
        named
            .iter()
            .map(|m| (&m.role, &m.content))
            .collect::<Vec<_>>()
    );
    for message in &named {
        assert!(!message.content.contains(RENAME_CANARY));
    }
    let recent = recent_events(&named);
    assert_eq!(recent[0].speaker_label.as_deref(), Some(CODE));
    assert_eq!(recent[0].text, "turn 12400?");
    assert!(!named[1].content.contains("Speaker 1"));

    let graph = fixture_with_kind(vec![standard_turn()], ProjectionKind::Graph);
    let messages = prompt(&graph, None, Some(&graph.speakers));
    let contents = messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>();
    assert!(!contents[0].contains("Speaker references:"));
    assert_eq!(
        contents[1..].to_vec(),
        legacy_user_messages(&graph, None)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

#[test]
fn empty_offers_with_zero_refs_preserve_prechange_user_bytes() {
    let fixture = single();
    let legacy = stored_notes(
        "legacy-note",
        "Legacy decision",
        "- Keep the existing bytes",
        NoteSpeakerRefs::default(),
    );
    let legacy_outline = "Document outline (section ids in document order — reuse exactly; mint a new id only for a genuinely new topic):\n  [legacy-note] h3  Legacy decision · 1 bullet · 25 chars\n       recent: \"- Keep the existing bytes\"\n1 section(s) total.";
    let empty_speakers = SpeakerTimeline::new(SESSION);
    let messages = prompt(&fixture, Some(&legacy), Some(&empty_speakers));
    let expected = legacy_user_messages(&fixture, Some(legacy_outline));
    assert_eq!(
        messages[1..].iter().map(|m| &m.content).collect::<Vec<_>>(),
        expected.iter().collect::<Vec<_>>(),
        "zero offers and zero historical references keep every old user byte"
    );
}

#[test]
fn empty_offers_with_prior_refs_neutralize_only_the_outline() {
    let fixture = single();
    let empty_speakers = SpeakerTimeline::new(SESSION);
    let canary_title = format!("{RENAME_CANARY} plans");
    let canary_body = format!("Preface\n{RENAME_CANARY} agreed");
    let referenced = stored_notes(
        "referenced-note",
        &canary_title,
        &canary_body,
        NoteSpeakerRefs {
            title: vec![reference(0, 20, RENAME_CANARY)],
            body: vec![reference(8, 28, RENAME_CANARY)],
        },
    );
    let legacy_twin = stored_notes(
        "referenced-note",
        &canary_title,
        &canary_body,
        NoteSpeakerRefs::default(),
    );
    let referenced_messages = prompt(&fixture, Some(&referenced), Some(&empty_speakers));
    let legacy_messages = prompt(&fixture, Some(&legacy_twin), None);
    for index in [1, 2, 4] {
        assert_eq!(
            referenced_messages[index].content, legacy_messages[index].content,
            "message {index} keeps legacy transcript, facts, and job bytes"
        );
    }
    let neutral_outline = "Document outline (section ids in document order — reuse exactly; mint a new id only for a genuinely new topic):\n  [referenced-note] h3  the speaker plans · 0 bullets · 35 chars\n       recent: \"the speaker agreed\"\n1 section(s) total.";
    assert_eq!(referenced_messages[3].content, neutral_outline);
    assert!(!referenced_messages[3].content.contains(RENAME_CANARY));
    assert!(!referenced_messages[3].content.contains("{{s:"));
}

#[test]
fn notes_instruction_is_exact_and_380_turn_growth_matches_hand_arithmetic() {
    assert_eq!(SPEAKER_INSTRUCTION.chars().count(), 924);
    assert!(SPEAKER_INSTRUCTION.is_ascii());
    assert!(!SPEAKER_INSTRUCTION.ends_with('\n'));
    assert_eq!(
        hex::encode(&Sha256::digest(SPEAKER_INSTRUCTION.as_bytes())[..8]),
        "435573416312ad0d"
    );
    let fixture = single();
    let notes = prompt(&fixture, None, Some(&fixture.speakers));
    assert_eq!(notes[0].content.matches(SPEAKER_INSTRUCTION).count(), 1);
    let graph = fixture_with_kind(vec![standard_turn()], ProjectionKind::Graph);
    assert!(
        !prompt(&graph, None, Some(&graph.speakers))[0]
            .content
            .contains("Speaker references:")
    );

    let turns = (0..380)
        .map(|index| {
            let (mut event, mut span) = offered_turn(
                &format!("cost-{index}"),
                "mic",
                (index + 1) as f64,
                if index % 2 == 0 { "0" } else { "1" },
            );
            if index % 2 == 1 {
                event.speaker_label = Some("Speaker 2".to_string());
                span.speaker_label = Some("Speaker 2".to_string());
            }
            (event, span)
        })
        .collect::<Vec<_>>();
    let fixture = make_fixture(turns);
    let legacy = prompt(&fixture, None, None);
    let offered = prompt(&fixture, None, Some(&fixture.speakers));
    // 374 summary lines gain 10 chars each. Six hot turns lose 13 each.
    // Two pinned facts shrink from "Speaker N" to four hex chars: -10 total.
    let user_growth = prompt_chars(&offered) - prompt_chars(&legacy);
    let total_growth = user_growth + SPEAKER_INSTRUCTION.chars().count() + 1;
    assert_eq!(user_growth, 3_652);
    assert!(total_growth <= 925 + 3_800);
}

#[test]
fn compile_spectrum_has_hand_counted_scalar_offsets() {
    let fixture = single();
    let cases = [
        ("alone", CODE.to_string(), "Speaker 1", vec![(0, 9)]),
        (
            "bullet",
            format!("* {CODE} agreed"),
            "- Speaker 1 agreed",
            vec![(2, 11)],
        ),
        (
            "possessive",
            format!("{CODE}'s draft"),
            "Speaker 1's draft",
            vec![(0, 9)],
        ),
        (
            "backticks",
            format!("`{CODE} decided`"),
            "Speaker 1 decided",
            vec![(0, 9)],
        ),
        (
            "bold",
            format!("**{CODE}** agreed"),
            "Speaker 1 agreed",
            vec![(0, 9)],
        ),
        (
            "link text",
            format!("[{CODE}](https://example.test)"),
            "Speaker 1",
            vec![(0, 9)],
        ),
        (
            "heading",
            format!("### {CODE} decided"),
            "Speaker 1 decided",
            vec![(0, 9)],
        ),
        (
            "two on one line",
            format!("{CODE} and {CODE}"),
            "Speaker 1 and Speaker 1",
            vec![(0, 9), (14, 23)],
        ),
        (
            "across lines",
            format!("{CODE}\n{CODE}"),
            "Speaker 1\nSpeaker 1",
            vec![(0, 9), (10, 19)],
        ),
        (
            "after emoji",
            format!("😀 {CODE}"),
            "😀 Speaker 1",
            vec![(2, 11)],
        ),
    ];
    for (name, body, expected, offsets) in cases {
        let raw = model_draft(vec![model_note("note-spectrum", "Decision", &body)]);
        let trusted = compile_under_repair(&raw, &fixture, None)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let ProjectionOperation::UpsertNote {
            title,
            body,
            speaker_refs,
            ..
        } = &trusted.patch.operations[0]
        else {
            panic!("{name}: wrong operation")
        };
        assert_eq!(title, "Decision", "{name}");
        assert_eq!(body, expected, "{name}");
        assert!(speaker_refs.title.is_empty(), "{name}");
        assert_eq!(speaker_refs.body.len(), offsets.len(), "{name}");
        for (actual, (start, end)) in speaker_refs.body.iter().zip(offsets) {
            assert_reference(actual, start, end, "Speaker 1");
        }
    }

    let raw = model_draft(vec![model_note(
        "note-link-target",
        "Decision",
        &format!("[draft](https://example.test/{CODE})"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("link target is not a fault");
    let ProjectionOperation::UpsertNote {
        body, speaker_refs, ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(body, "draft");
    assert!(speaker_refs.is_empty());

    let raw = model_draft(vec![model_note("note-title", CODE, "A decision")]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("title mark");
    let ProjectionOperation::UpsertNote {
        title,
        speaker_refs,
        ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(title, "Speaker 1");
    assert_eq!(speaker_refs.title.len(), 1);
    assert_reference(&speaker_refs.title[0], 0, 9, "Speaker 1");
}

#[test]
fn literal_is_stored_without_a_reference_or_bare_label_fault() {
    let fixture = single();
    let raw = model_draft(vec![model_note(
        "literal-note",
        "Literal device",
        "{{l:Speaker 1}}",
    )]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("valid literal");
    let ProjectionOperation::UpsertNote {
        body, speaker_refs, ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(body, "Speaker 1");
    assert!(speaker_refs.is_empty());
}

fn assert_repair_error(raw: String, expected_display: &str, expected_faults: usize) {
    let fixture = single();
    let error = compile_under_repair(&raw, &fixture, None).expect_err("speaker fault must repair");
    assert_eq!(error.to_string(), expected_display);
    let debug = format!("{error:?}");
    assert!(
        debug.contains(&format!("faults: {expected_faults}")),
        "{debug}"
    );
    assert!(!error.to_string().contains(NOTE_CANARY));
}

#[test]
fn repair_fault_codes_fixed_display_and_native_hard_c_fault_count() {
    assert_repair_error(
        model_draft(vec![model_note(
            "malformed",
            NOTE_CANARY,
            "{{s:71f5_eb1771af}}",
        )]),
        MALFORMED_DISPLAY,
        1,
    );
    assert_repair_error(
        model_draft(vec![model_note(
            "unknown",
            "Decision",
            "{{s:71f5-deadbeef}}",
        )]),
        UNKNOWN_DISPLAY,
        1,
    );
    assert_repair_error(
        model_draft(vec![model_note(
            "too-many",
            "Decision",
            &vec![CODE; 33].join(" "),
        )]),
        TOO_MANY_DISPLAY,
        1,
    );
    assert_repair_error(
        model_draft(vec![model_note("bare", "Decision", "Speaker 2 decided")]),
        BARE_LABEL_DISPLAY,
        1,
    );

    // Equivalent to the production native hard-C shape, independently authored:
    // one malformed atom, one valid mark, and one bare numbered title label.
    let raw = native_hard_c_first();
    assert_repair_error(raw, MALFORMED_DISPLAY, 2);
}

fn native_hard_c_first() -> String {
    model_draft(vec![
        model_note(
            "note-native",
            "Speaker 2 review",
            "- {{s:71f5_eb1771af}} owns draft\n- {{s:71f5-eb1771af}} sent it",
        ),
        model_note("note-retain", "Retain", "Keep this operation"),
    ])
}

fn native_hard_c_repair() -> String {
    model_draft(vec![
        model_note(
            "note-native",
            &format!("{CODE} review"),
            "- {{s:71f5-eb1771af}} owns draft\n- {{s:71f5-eb1771af}} sent it",
        ),
        model_note("note-retain", "Retain", "Keep this operation"),
    ])
}

/// A code is valid only as a whole (contract 3.1, 5.3): its speaker half must
/// be the canonical cluster of the turn its turn half names. Each crossed code
/// below joins one offered code's speaker half to the other offered code's
/// turn half, so every half is real and only the pairing is wrong. Added after
/// review: with the lookup changed to match on the turn half alone, every
/// earlier test in this file still passed.
#[test]
fn a_code_with_another_clusters_speaker_half_is_unknown_never_an_anchor() {
    let fixture = make_fixture(vec![
        standard_turn(),
        offered_turn("15800", "mic", 15.8, "1"),
    ]);
    // Offered here: {{s:71f5-eb1771af}} (speaker 0, first turn) and
    // {{s:a483-e1a2b5f1}} (speaker 1, second turn).
    for crossed in ["{{s:71f5-e1a2b5f1}}", "{{s:a483-eb1771af}}"] {
        let raw = model_draft(vec![model_note(
            "crossed",
            "Decision",
            &format!("{crossed} agreed"),
        )]);
        let error = compile_under_repair(&raw, &fixture, None)
            .expect_err("a crossed code must be a speaker fault");
        assert_eq!(error.to_string(), UNKNOWN_DISPLAY, "{crossed}");
        let debug = format!("{error:?}");
        assert!(debug.contains("faults: 1"), "{crossed}: {debug}");
    }
    // Control: each whole code compiles, so the fixture offers both turns and
    // the refusals above are about the pairing, not about a missing offer.
    let raw = model_draft(vec![model_note(
        "whole",
        "Decision",
        &format!("{CODE} drafts; {SECOND_ORIGIN_CODE} reviews"),
    )]);
    compile_under_repair(&raw, &fixture, None).expect("whole codes compile");
}

#[test]
fn speaker_fault_priority_is_malformed_unknown_too_many_then_bare_label() {
    let many = vec![CODE; 33].join(" ");
    assert_repair_error(
        model_draft(vec![model_note(
            "priority-malformed",
            "Decision",
            &format!("{{{{s:BAD}}}} {{{{s:71f5-deadbeef}}}} {many} Speaker 2"),
        )]),
        MALFORMED_DISPLAY,
        4,
    );
    assert_repair_error(
        model_draft(vec![model_note(
            "priority-unknown",
            "Decision",
            &format!("{{{{s:71f5-deadbeef}}}} {many} Speaker 2"),
        )]),
        UNKNOWN_DISPLAY,
        3,
    );
    assert_repair_error(
        model_draft(vec![model_note(
            "priority-too-many",
            "Decision",
            &format!("{many} Speaker 2"),
        )]),
        TOO_MANY_DISPLAY,
        2,
    );
}

#[test]
fn numbered_label_matching_and_empty_offer_exemption_follow_the_contract() {
    let fixture = single();
    for body in [
        "Speaker 1 said",
        "speaker  12's",
        "(SPEAKER 3)",
        "E1 Speaker 2",
        "Speaker\t9",
    ] {
        let raw = model_draft(vec![model_note("bare-match", "Decision", body)]);
        assert_repair_error(raw, BARE_LABEL_DISPLAY, 1);
    }
    for body in [
        "Speaker E1",
        "loudspeaker 1",
        "Speaker 1a",
        "Speaker one",
        "speaker_1",
        "{{l:Speaker 1}}",
        CODE,
    ] {
        let raw = model_draft(vec![model_note("bare-no-match", "Decision", body)]);
        compile_under_repair(&raw, &fixture, None)
            .unwrap_or_else(|error| panic!("{body:?} must not fault: {error}"));
    }

    let mut empty_fixture = single();
    empty_fixture.speakers = SpeakerTimeline::new(SESSION);
    let raw = model_draft(vec![model_note(
        "empty-offer",
        "Decision",
        "Speaker 2 decided",
    )]);
    compile_under_repair(&raw, &empty_fixture, None)
        .expect("numbered labels are not checked without offers");
}

#[test]
fn title_carryover_and_no_op_filter_compare_references_not_only_text() {
    let fixture = single();
    let existing = stored_notes(
        "carried-note",
        "Speaker 1 plans",
        "Speaker 1 agreed",
        NoteSpeakerRefs {
            title: vec![reference(0, 9, "Speaker 1")],
            body: vec![reference(0, 9, "Speaker 1")],
        },
    );
    let raw = model_draft(vec![model_note(
        "carried-note",
        "the speaker plans",
        &format!("{CODE} updated"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, Some(&existing)).expect("carry title");
    let ProjectionOperation::UpsertNote {
        title,
        speaker_refs,
        ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(title, "Speaker 1 plans");
    assert_eq!(speaker_refs.title, existing.notes[0].title_speaker_refs);

    let raw = model_draft(vec![model_note(
        "carried-note",
        "the speaker changed",
        &format!("{CODE} updated"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, Some(&existing)).expect("changed title");
    let ProjectionOperation::UpsertNote {
        title,
        speaker_refs,
        ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(title, "the speaker changed");
    assert!(speaker_refs.title.is_empty());

    let raw = model_draft(vec![model_note(
        "carried-note",
        "the speaker plans",
        &format!("{CODE} agreed"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, Some(&existing)).expect("exact no-op");
    assert!(trusted.patch.operations.is_empty());
    assert_eq!(trusted.no_op_filtered_count, 1);

    let mut legacy_without_blocks = stored_notes(
        "legacy-without-blocks",
        "Decision",
        "Decision reached",
        NoteSpeakerRefs::default(),
    );
    legacy_without_blocks.notes[0].blocks.clear();
    let raw = model_draft(vec![model_note(
        "legacy-without-blocks",
        "Decision",
        "Decision reached",
    )]);
    let trusted = compile_under_repair(&raw, &fixture, Some(&legacy_without_blocks))
        .expect("legacy note without blocks can be a no-op");
    assert!(trusted.patch.operations.is_empty());
    assert_eq!(trusted.no_op_filtered_count, 1);

    let without_refs = stored_notes(
        "new-ref-note",
        "Decision",
        "Speaker 1 agreed",
        NoteSpeakerRefs::default(),
    );
    let raw = model_draft(vec![model_note(
        "new-ref-note",
        "Decision",
        &format!("{CODE} agreed"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, Some(&without_refs))
        .expect("same text with a new reference is not a no-op");
    assert_eq!(trusted.patch.operations.len(), 1);
    assert_eq!(trusted.no_op_filtered_count, 0);
    let ProjectionOperation::UpsertNote { speaker_refs, .. } = &trusted.patch.operations[0] else {
        unreachable!()
    };
    assert_eq!(speaker_refs.body.len(), 1);

    let unchanged_title = stored_notes(
        "unchanged-title",
        "Speaker 1 plans",
        "Old body",
        NoteSpeakerRefs::default(),
    );
    let raw = model_draft(vec![model_note(
        "unchanged-title",
        "Speaker 1 plans",
        &format!("{CODE} updated"),
    )]);
    compile_under_repair(&raw, &fixture, Some(&unchanged_title))
        .expect("an unchanged stored title is exempt from the bare-label check");
}

#[test]
fn outline_replaces_before_truncation_and_counts_stored_body() {
    let fixture = single();
    let prefix = "x".repeat(115);
    let title_prefix = "t".repeat(55);
    let title = format!("{title_prefix}Speaker 1");
    let body = format!("first line\n{prefix}Speaker 1");
    let stored = stored_notes(
        "outline-note",
        &title,
        &body,
        NoteSpeakerRefs {
            title: vec![reference(55, 64, "Speaker 1")],
            body: vec![reference(126, 135, "Speaker 1")],
        },
    );
    let messages = prompt(&fixture, Some(&stored), Some(&fixture.speakers));
    let outline = &messages[3].content;
    assert!(outline.contains(&format!(
        "[outline-note] h3  {title_prefix}the speak… · 0 bullets · 135 chars"
    )));
    assert!(
        outline.contains(&format!("recent: \"{prefix}the s…\"")),
        "{outline}"
    );
    assert!(!outline.contains("Speaker 1"));
    assert!(!outline.contains("{{s:"));
}

#[test]
fn identical_upsert_preserves_unreferenced_block_ids() {
    let fixture = single();
    let mut notes = stored_notes(
        "split",
        "Existing section",
        "Alpha\n\nBeta",
        NoteSpeakerRefs::default(),
    );
    let original = notes.notes[0].blocks[0].clone();
    notes.notes[0].blocks = vec![
        crate::projections::NoteBlock {
            block_id: "alpha".into(),
            text: "Alpha".into(),
            ..original.clone()
        },
        crate::projections::NoteBlock {
            block_id: "beta".into(),
            text: "Beta".into(),
            ..original
        },
    ];
    let op = model_note("split", "Existing section", "Alpha\n\nBeta");
    let draft = compile_under_repair(&model_draft(vec![op.clone()]), &fixture, Some(&notes))
        .expect("unchanged patch");
    assert_eq!(draft.no_op_filtered_count, 1);
    assert!(draft.patch.operations.is_empty());

    let mut updated = op;
    updated["tags"] = serde_json::json!(["updated"]);
    let draft = compile_under_repair(&model_draft(vec![updated]), &fixture, Some(&notes))
        .expect("changed patch");
    assert_eq!(upsert_ids(&draft.patch), ["split"]);
}

#[test]
fn anonymous_fallback_precedes_names_and_missing_labels_use_unknown() {
    let (event, span) = standard_turn();
    let mut named = make_fixture(vec![(event, span.clone())]);
    rename(&mut named.speakers, &span, RENAME_CANARY);
    let raw = model_draft(vec![model_note(
        "named-before-mention",
        "Decision",
        &format!("{CODE} agreed"),
    )]);
    let trusted = compile_under_repair(&raw, &named, None).expect("compile named speaker");
    let ProjectionOperation::UpsertNote {
        body, speaker_refs, ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(body, "Speaker 1 agreed");
    assert_eq!(speaker_refs.body[0].fallback, "Speaker 1");
    assert!(!body.contains(RENAME_CANARY));
    let (labels, _) = resolve_note_speaker_labels(
        speaker_refs.body.iter().map(|reference| &reference.anchor),
        &named.speakers,
    );
    assert_eq!(
        render_note_text(body, &speaker_refs.body, &labels.labels),
        format!("{RENAME_CANARY} agreed")
    );

    let (event, mut span) = standard_turn();
    span.speaker_label = None;
    let anonymous = make_fixture(vec![(event, span)]);
    let trusted = compile_under_repair(&raw, &anonymous, None).expect("unknown fallback");
    let ProjectionOperation::UpsertNote {
        body, speaker_refs, ..
    } = &trusted.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(body, "Unknown speaker agreed");
    assert_reference(&speaker_refs.body[0], 0, 15, "Unknown speaker");
}

#[test]
fn replay_never_compiles_or_repairs_stored_atoms() {
    let patch = stored_patch(
        "replay-note",
        "Stored title",
        CODE,
        NoteSpeakerRefs::default(),
    );
    let replayed = MaterializedProjectionState::replay_accepted_patches(SESSION, [patch])
        .expect("replay accepted patch");
    let note = &replayed.notes.notes[0];
    assert_eq!(note.body, CODE);
    assert!(note.title_speaker_refs.is_empty());
    assert!(note.blocks[0].speaker_refs.is_empty());
}

#[test]
fn recorded_reply_replay_and_relabels_share_the_real_reader_seam() {
    let fixture = make_fixture(vec![
        standard_turn(),
        offered_turn("15800", "mic", 15.8, "1"),
    ]);
    let raw = model_draft(vec![model_note(
        "recorded-note",
        "Decision",
        &format!("{CODE} drafts; {SECOND_ORIGIN_CODE} reviews"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("recorded reply compiles");
    let mut notes = MaterializedNotes::new(SESSION);
    notes
        .apply_patch(&trusted.patch, None)
        .expect("materialize recorded reply");
    let replayed =
        MaterializedProjectionState::replay_accepted_patches(SESSION, [trusted.patch.clone()])
            .expect("fresh replay");
    assert_eq!(notes, replayed.notes);

    let mut speakers = fixture.speakers.clone();
    let first_span = speakers
        .latest_spans
        .iter()
        .find(|span| span.basis_asr_span_ids.iter().any(|id| id == SPAN))
        .unwrap()
        .clone();
    let second_span = speakers
        .latest_spans
        .iter()
        .find(|span| span.basis_asr_span_ids.iter().any(|id| id == SECOND_SPAN))
        .unwrap()
        .clone();
    rename(&mut speakers, &first_span, "Ada");
    rename(&mut speakers, &second_span, "Bo");
    let anchors = notes.notes[0].blocks[0]
        .speaker_refs
        .iter()
        .map(|reference| &reference.anchor)
        .collect::<Vec<_>>();
    let (labels, _) = resolve_note_speaker_labels(anchors, &speakers);
    let display = display_note(&notes.notes[0], &labels.labels);
    assert_eq!(display.body, "Ada drafts; Bo reviews");

    let replay_anchors = replayed.notes.notes[0].blocks[0]
        .speaker_refs
        .iter()
        .map(|reference| &reference.anchor)
        .collect::<Vec<_>>();
    let (replay_labels, _) = resolve_note_speaker_labels(replay_anchors, &speakers);
    assert_eq!(
        display,
        display_note(&replayed.notes.notes[0], &replay_labels.labels)
    );
}

#[test]
fn direct_writer_seams_do_not_log_names_codes_or_content() {
    let (mut event, span) = standard_turn();
    event.text = TRANSCRIPT_CANARY.to_string();
    let fixture = make_fixture(vec![(event, span.clone())]);
    let capture = crate::test_log_capture::ThreadLogCapture::start();
    let raw = model_draft(vec![model_note(
        NOTE_CANARY,
        "Private decision",
        &format!("{CODE} agreed"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("compile private fixture");
    let mut speakers = fixture.speakers.clone();
    rename(&mut speakers, &span, RENAME_CANARY);
    let mut notes = MaterializedNotes::new(SESSION);
    notes
        .apply_patch(&trusted.patch, None)
        .expect("apply private patch");
    let refs = &notes.notes[0].blocks[0].speaker_refs;
    let (labels, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), &speakers);
    let _ = display_note(&notes.notes[0], &labels.labels);
    let logs = crate::test_log_capture::render(&capture.finish());
    for private in [
        RENAME_CANARY,
        NOTE_CANARY,
        TRANSCRIPT_CANARY,
        CODE,
        SESSION,
        "Private decision",
    ] {
        assert!(!logs.contains(private), "log leaked {private:?}: {logs}");
    }
}

#[derive(Clone, Copy, Debug)]
enum RouteMode {
    Strict,
    JsonObject,
    Downgraded,
}

impl RouteMode {
    fn label(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::JsonObject => "json",
            Self::Downgraded => "downgraded",
        }
    }
}

struct StubCompletion {
    raw: String,
    tokens: u32,
    finish_reason: &'static str,
}

fn completed(raw: String, tokens: u32) -> StubCompletion {
    StubCompletion {
        raw,
        tokens,
        finish_reason: "stop",
    }
}

fn unusable_completion(raw: String, tokens: u32) -> StubCompletion {
    StubCompletion {
        raw,
        tokens,
        finish_reason: "length",
    }
}

fn completion_reply(completion: &StubCompletion) -> String {
    serde_json::json!({
        "choices": [{
            "message": {"content": completion.raw},
            "finish_reason": completion.finish_reason
        }],
        "usage": {"total_tokens": completion.tokens}
    })
    .to_string()
}

async fn spawn_route_stub(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback route stub");
    let address = listener.local_addr().expect("route stub address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buffer = [0u8; 8192];
            let mut request = Vec::new();
            let mut expected_len = None;
            loop {
                let count = match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                request.extend_from_slice(&buffer[..count]);
                if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let body_start = header_end + 4;
                    if expected_len.is_none() {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        expected_len = Some(body_start + content_length);
                    }
                    if request.len() >= expected_len.unwrap() {
                        break;
                    }
                }
            }
            if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                captured
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(String::from_utf8_lossy(&request[header_end + 4..]).into_owned());
            }
            let reply = format!(
                "HTTP/1.1 {status} Stub\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://{address}"), requests)
}

struct RouteObservation {
    outcome: Result<ProjectionPatchOutcome, String>,
    requests: Vec<serde_json::Value>,
}

fn loopback_api_executor(base: String, model: String) -> (LlmExecutor, LlmProvider) {
    let client = ApiClient::new(ApiConfig {
        endpoint: base.clone(),
        api_key: None,
        model: model.clone(),
        max_tokens: 128,
        temperature: 0.0,
    })
    .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
    let executor = LlmExecutor::new(
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(Some(client))),
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(None)),
    );
    let provider = LlmProvider::Api {
        endpoint: base,
        api_key: String::new(),
        model,
    };
    (executor, provider)
}

fn run_route(
    mode: RouteMode,
    case: &str,
    fixture: &Fixture,
    first: StubCompletion,
    repair: Option<StubCompletion>,
) -> RouteObservation {
    let completions = std::iter::once(first).chain(repair).collect::<Vec<_>>();
    let mut responses = Vec::new();
    for completion in &completions {
        if matches!(mode, RouteMode::Downgraded) {
            responses.push((
                400,
                "{\"error\":{\"message\":\"schema rejected\"}}".to_string(),
            ));
        }
        responses.push((200, completion_reply(completion)));
    }
    let runtime = tokio::runtime::Runtime::new().expect("route stub runtime");
    let (base, requests) = runtime.block_on(spawn_route_stub(responses));
    let model = format!("writer-{}-{case}", mode.label());
    let (executor, provider) = match mode {
        RouteMode::JsonObject => loopback_api_executor(base, model),
        RouteMode::Strict | RouteMode::Downgraded => {
            let routing_policy =
                matches!(mode, RouteMode::Strict).then(|| OpenRouterRoutingPolicy {
                    order: vec!["cerebras".to_string()],
                    allow_fallbacks: Some(false),
                    ..Default::default()
                });
            let client = OpenRouterClient::new(OpenRouterConfig {
                base_url: base.clone(),
                model: model.clone(),
                routing_policy,
                max_tokens: 128,
                temperature: 0.0,
                ..OpenRouterConfig::with_defaults("stub-key".to_string(), model.clone())
            })
            .with_content_egress_policy(crate::asr::ProviderContentEgressPolicy::allow());
            let executor = LlmExecutor::new(
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(None)),
                Arc::new(Mutex::new(Some(client))),
                Arc::new(Mutex::new(None)),
            );
            let provider = LlmProvider::OpenRouter {
                model,
                base_url: base,
                provider_order: None,
                include_usage_in_stream: true,
                api_key: "stub-key".to_string(),
            };
            (executor, provider)
        }
    };
    let snapshots = ProjectionSnapshots {
        notes: None,
        speakers: Some(Arc::new(fixture.speakers.clone())),
    };
    let attempt = executor.generate_projection_patch(
        fixture.job.clone(),
        fixture.ledger.clone(),
        snapshots,
        provider,
        7,
        20,
    );
    let requests = requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|body| serde_json::from_str(body).expect("JSON request body"))
        .collect();
    RouteObservation {
        outcome: attempt.outcome.map_err(String::from),
        requests,
    }
}

fn assert_request_forms(mode: RouteMode, requests: &[serde_json::Value], completions: usize) {
    let expected = match mode {
        RouteMode::Strict => vec!["json_schema"; completions],
        RouteMode::JsonObject => vec!["json_object"; completions],
        RouteMode::Downgraded => (0..completions)
            .flat_map(|_| ["json_schema", "json_object"])
            .collect(),
    };
    let actual = requests
        .iter()
        .map(|request| request["response_format"]["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "{} request forms", mode.label());
}

fn upsert_ids(patch: &ProjectionPatch) -> Vec<String> {
    patch
        .operations
        .iter()
        .map(|operation| match operation {
            ProjectionOperation::UpsertNote { id, .. } => id.clone(),
            other => panic!("unexpected operation {other:?}"),
        })
        .collect()
}

fn assert_native_clamped(patch: &ProjectionPatch) {
    assert_eq!(upsert_ids(patch), ["note-native", "note-retain"]);
    let ProjectionOperation::UpsertNote {
        title,
        body,
        speaker_refs,
        ..
    } = &patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(title, "Speaker 2 review");
    assert_eq!(body, "- Unknown speaker owns draft\n- Speaker 1 sent it");
    assert!(speaker_refs.title.is_empty());
    assert_eq!(speaker_refs.body.len(), 1);
    assert_reference(&speaker_refs.body[0], 31, 40, "Speaker 1");
}

fn assert_native_repaired(patch: &ProjectionPatch) {
    assert_eq!(upsert_ids(patch), ["note-native", "note-retain"]);
    let ProjectionOperation::UpsertNote {
        title,
        body,
        speaker_refs,
        ..
    } = &patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(title, "Speaker 1 review");
    assert_eq!(body, "- Speaker 1 owns draft\n- Speaker 1 sent it");
    assert_eq!(speaker_refs.title.len(), 1);
    assert_reference(&speaker_refs.title[0], 0, 9, "Speaker 1");
    assert_eq!(speaker_refs.body.len(), 2);
    assert_reference(&speaker_refs.body[0], 2, 11, "Speaker 1");
    assert_reference(&speaker_refs.body[1], 25, 34, "Speaker 1");
}

#[derive(Clone, Copy)]
enum FlowCase {
    Clean,
    BetterRepair,
    NotBetter,
    DroppedOperation,
    AddedDelete,
    BlankRepair,
    StructuralFailure,
    CallFailure,
}

impl FlowCase {
    fn label(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::BetterRepair => "better",
            Self::NotBetter => "not-better",
            Self::DroppedOperation => "dropped",
            Self::AddedDelete => "added-delete",
            Self::BlankRepair => "blank-repair",
            Self::StructuralFailure => "structural",
            Self::CallFailure => "call-failure",
        }
    }

    fn completions(self) -> (StubCompletion, Option<StubCompletion>) {
        let first = native_hard_c_first();
        let repair = native_hard_c_repair();
        match self {
            Self::Clean => (completed(repair, 11), None),
            Self::BetterRepair => (completed(first, 11), Some(completed(repair, 13))),
            Self::NotBetter => (completed(first.clone(), 11), Some(completed(first, 13))),
            Self::DroppedOperation => {
                let dropped = model_draft(vec![model_note(
                    "note-native",
                    CODE,
                    "- {{s:71f5-eb1771af}} owns draft\n- {{s:71f5-eb1771af}} sent it",
                )]);
                (completed(first, 11), Some(completed(dropped, 13)))
            }
            Self::AddedDelete | Self::BlankRepair => {
                let mut candidate: serde_json::Value = serde_json::from_str(&repair).unwrap();
                if matches!(self, Self::AddedDelete) {
                    candidate["operations"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!({"type": "delete_note", "id": "unrelated"}));
                } else {
                    candidate["operations"][0]["body"] = serde_json::json!("{{l: }}");
                }
                (
                    completed(first, 11),
                    Some(completed(candidate.to_string(), 13)),
                )
            }
            Self::StructuralFailure => (
                completed(first, 11),
                Some(completed(
                    "{\"operations\":[{\"type\":\"delete_note\",\"id\":\"\"}]}".to_string(),
                    13,
                )),
            ),
            Self::CallFailure => (completed(first, 11), Some(unusable_completion(repair, 13))),
        }
    }

    fn completions_count(self) -> usize {
        if matches!(self, Self::Clean) { 1 } else { 2 }
    }
}

#[test]
fn repair_decisions_and_v2_provenance_match_on_every_route_form() {
    for mode in [
        RouteMode::Strict,
        RouteMode::JsonObject,
        RouteMode::Downgraded,
    ] {
        for case in [
            FlowCase::Clean,
            FlowCase::BetterRepair,
            FlowCase::NotBetter,
            FlowCase::DroppedOperation,
            FlowCase::AddedDelete,
            FlowCase::BlankRepair,
            FlowCase::StructuralFailure,
            FlowCase::CallFailure,
        ] {
            let fixture = single();
            let (first, repair) = case.completions();
            let observation = run_route(mode, case.label(), &fixture, first, repair);
            assert_request_forms(mode, &observation.requests, case.completions_count());
            if !matches!(case, FlowCase::Clean) {
                let repair_request = observation.requests.last().expect("repair request");
                let messages = repair_request["messages"]
                    .as_array()
                    .expect("repair messages");
                let repair_instruction = messages
                    .last()
                    .and_then(|message| message["content"].as_str())
                    .expect("repair instruction");
                assert!(repair_instruction.contains(MALFORMED_DISPLAY));
                assert!(
                    !repair_instruction
                        .contains("Prefer the smallest operation set needed to repair the draft.")
                );
            }
            let outcome = observation.outcome.unwrap_or_else(|error| {
                panic!("{} {} failed: {error}", mode.label(), case.label())
            });
            assert_eq!(
                outcome.tokens_used,
                if case.completions_count() == 1 {
                    11
                } else {
                    24
                }
            );
            match case {
                FlowCase::Clean => {
                    assert_native_repaired(&outcome.patch);
                    assert_eq!(outcome.patch.provenance.prompt_id, "projection_patch_v2");
                    assert!(!outcome.patch.llm_request_id.ends_with(":repair"));
                }
                FlowCase::BetterRepair => {
                    assert_native_repaired(&outcome.patch);
                    assert_eq!(
                        outcome.patch.provenance.prompt_id,
                        "projection_patch_repair_v2"
                    );
                    assert!(outcome.patch.llm_request_id.ends_with(":repair"));
                }
                _ => {
                    assert_native_clamped(&outcome.patch);
                    assert_eq!(outcome.patch.provenance.prompt_id, "projection_patch_v2");
                    assert!(!outcome.patch.llm_request_id.ends_with(":repair"));
                }
            }
        }
    }

    let graph = fixture_with_kind(vec![standard_turn()], ProjectionKind::Graph);
    let observation = run_route(
        RouteMode::JsonObject,
        "graph-id",
        &graph,
        completed("{\"operations\":[]}".to_string(), 5),
        None,
    );
    let outcome = observation.outcome.expect("graph patch");
    assert_eq!(outcome.patch.provenance.prompt_id, "projection_patch_v1");
    assert_eq!(observation.requests.len(), 1);
}

#[test]
fn blank_speaker_fields_preserve_existing_sections_when_repair_fails() {
    for (field, atom) in [("title", "{{l: }}"), ("body", "{{l:")] {
        let fixture = single();
        let mut blank = model_note("note-existing", "Original title", "Original body");
        blank[field] = serde_json::json!(atom);
        let raw = model_draft(vec![blank, model_note("sibling", "Other", "Preserve this")]);
        assert!(matches!(
            compile_under_repair(&raw, &fixture, None),
            Err(ProjectionPatchDraftError::SpeakerReference { faults: 1, .. })
        ));
        let kept = run_route(
            RouteMode::JsonObject,
            field,
            &fixture,
            completed(raw, 11),
            Some(unusable_completion("{\"operations\":[".into(), 13)),
        )
        .outcome
        .expect("keep valid sibling");
        assert_eq!(upsert_ids(&kept.patch), ["sibling"]);
        let mut notes = stored_notes(
            "note-existing",
            "Original title",
            "Original body",
            NoteSpeakerRefs::default(),
        );
        notes
            .apply_patch(&kept.patch, None)
            .expect("apply selected patch");
        assert!(notes.notes.iter().any(|note| {
            note.id == "note-existing"
                && note.title == "Original title"
                && note.body == "Original body"
        }));
    }
}

/// Found by review of #656: when a new section is omitted because its title
/// or body compiles blank, a move in the same draft that names it has to go
/// too. Otherwise the move fails at apply (`MissingNoteAfter`) and every valid
/// sibling operation is lost with it.
#[test]
fn a_move_that_names_an_omitted_new_section_is_dropped_and_siblings_apply() {
    for field in ["title", "body"] {
        let fixture = single();
        let mut blank = model_note("new-blank", "Placeholder title", "Placeholder body");
        blank[field] = serde_json::json!("{{l: }}");
        let move_after_blank = serde_json::json!({
            "type": "reorder_note",
            "id": "note-existing",
            "after_id": "new-blank",
        });
        let raw = model_draft(vec![
            blank,
            move_after_blank,
            model_note("sibling", "Other", "Preserve this"),
        ]);
        let kept = run_route(
            RouteMode::JsonObject,
            field,
            &fixture,
            completed(raw, 11),
            Some(unusable_completion("{\"operations\":[".into(), 13)),
        )
        .outcome
        .expect("keep valid sibling");
        assert_eq!(upsert_ids(&kept.patch), ["sibling"]);
        assert!(
            !kept
                .patch
                .operations
                .iter()
                .any(|op| matches!(op, ProjectionOperation::ReorderNote { .. })),
            "the move that named the omitted section must be dropped"
        );
        let mut notes = stored_notes(
            "note-existing",
            "Original title",
            "Original body",
            NoteSpeakerRefs::default(),
        );
        notes
            .apply_patch(&kept.patch, None)
            .expect("the kept operations apply");
        assert!(
            notes
                .notes
                .iter()
                .any(|note| note.id == "sibling" && note.body == "Preserve this")
        );
        assert!(notes.notes.iter().any(|note| note.id == "note-existing"));
        assert!(!notes.notes.iter().any(|note| note.id == "new-blank"));
    }
}

#[test]
fn speaker_repair_can_split_a_section_and_preserve_an_existing_delete() {
    let fixture = single();
    let delete = serde_json::json!({"type": "delete_note", "id": "requested"});
    let mut first: serde_json::Value = serde_json::from_str(&native_hard_c_first()).unwrap();
    first["operations"]
        .as_array_mut()
        .unwrap()
        .push(delete.clone());
    let mut repair: serde_json::Value = serde_json::from_str(&native_hard_c_repair()).unwrap();
    let operations = repair["operations"].as_array_mut().unwrap();
    operations.push(delete);
    operations.push(model_note(
        "another-section",
        "Split section",
        "More detail",
    ));
    let outcome = run_route(
        RouteMode::JsonObject,
        "split",
        &fixture,
        completed(first.to_string(), 11),
        Some(completed(repair.to_string(), 13)),
    )
    .outcome
    .expect("additive repair");
    assert_eq!(
        outcome.patch.provenance.prompt_id,
        "projection_patch_repair_v2"
    );
    assert!(
        outcome.patch.operations.iter().any(|op| {
            matches!(op, ProjectionOperation::DeleteNote { id } if id == "requested")
        })
    );
    assert!(outcome.patch.operations.iter().any(|op| {
        matches!(op, ProjectionOperation::UpsertNote { id, .. } if id == "another-section")
    }));
}

#[test]
fn speaker_repair_cap_resets_before_suspension_and_stays_suspended_per_session() {
    let session = single();
    let mut other_session = single();
    other_session.job.session_id = "writer-contract-other-session".into();
    other_session.ledger.session_id = other_session.job.session_id.clone();
    other_session.speakers.session_id = other_session.job.session_id.clone();
    let cases = [
        (&session, FlowCase::NotBetter, true),
        (&session, FlowCase::NotBetter, true),
        (&session, FlowCase::Clean, false),
        (&session, FlowCase::NotBetter, true),
        (&session, FlowCase::NotBetter, true),
        (&session, FlowCase::NotBetter, true),
        (&session, FlowCase::NotBetter, false),
        (&session, FlowCase::Clean, false),
        (&session, FlowCase::NotBetter, false),
        (&other_session, FlowCase::NotBetter, true),
        (&session, FlowCase::NotBetter, false),
    ];
    let mut responses = Vec::new();
    for (_, case, repair_expected) in cases {
        let (first, repair) = case.completions();
        responses.push((200, completion_reply(&first)));
        if repair_expected {
            responses.push((200, completion_reply(&repair.expect("faulty draft"))));
        }
    }
    let runtime = tokio::runtime::Runtime::new().expect("route stub runtime");
    let (base, requests) = runtime.block_on(spawn_route_stub(responses));
    let (executor, provider) = loopback_api_executor(base, "writer-repair-cap".into());
    let mut total_requests = 0;
    for (i, (fixture, case, repair_expected)) in cases.into_iter().enumerate() {
        let mut job = fixture.job.clone();
        job.id = format!("projection:{}:notes:{i}", job.session_id);
        let outcome = executor
            .generate_projection_patch(
                job,
                fixture.ledger.clone(),
                ProjectionSnapshots {
                    notes: None,
                    speakers: Some(Arc::new(fixture.speakers.clone())),
                },
                provider.clone(),
                i as u64 + 1,
                20,
            )
            .outcome
            .unwrap_or_else(|error| panic!("job {i} failed: {error}"));
        total_requests += 1 + usize::from(repair_expected);
        assert_eq!(requests.lock().unwrap().len(), total_requests, "job {i}");
        assert_eq!(
            outcome.speaker_diagnostics.speaker_repairs,
            u32::from(repair_expected),
            "job {i}"
        );
        if matches!(case, FlowCase::Clean) {
            assert_native_repaired(&outcome.patch);
        } else {
            assert_native_clamped(&outcome.patch);
        }
    }
}

fn clamped_single_operation(name: &str, operation: serde_json::Value) -> ProjectionPatchOutcome {
    let fixture = single();
    let observation = run_route(
        RouteMode::JsonObject,
        name,
        &fixture,
        completed(model_draft(vec![operation]), 11),
        Some(unusable_completion("{\"operations\":[".to_string(), 13)),
    );
    assert_request_forms(RouteMode::JsonObject, &observation.requests, 2);
    let outcome = observation.outcome.expect("first draft is clamped");
    assert_eq!(outcome.tokens_used, 24);
    assert_eq!(outcome.patch.provenance.prompt_id, "projection_patch_v2");
    outcome
}

#[test]
fn clamp_replaces_atoms_accepts_labels_and_leaves_the_33rd_mark_unreferenced() {
    let cases = [
        (
            "unknown",
            model_note("clamp-unknown", "Decision", "{{s:71f5-deadbeef}}"),
            "Unknown speaker",
            0,
        ),
        (
            "malformed-mark",
            model_note("clamp-mark", "Decision", "before {{s:71f5_eb1771af}} after"),
            "before Unknown speaker after",
            0,
        ),
        (
            "malformed-literal",
            model_note("clamp-literal", "Decision", "before {{l:Speaker 1 after"),
            "before Speaker 1 after",
            0,
        ),
        (
            "bare-label",
            model_note("clamp-bare", "Decision", "Speaker 2 stays"),
            "Speaker 2 stays",
            0,
        ),
    ];
    for (name, operation, expected_body, expected_refs) in cases {
        let outcome = clamped_single_operation(name, operation);
        let ProjectionOperation::UpsertNote {
            body, speaker_refs, ..
        } = &outcome.patch.operations[0]
        else {
            unreachable!()
        };
        assert_eq!(body, expected_body, "{name}");
        assert_eq!(speaker_refs.body.len(), expected_refs, "{name}");
    }

    let mut tagged = model_note("clamp-tags", "Decision", "Decision reached");
    tagged["tags"] = serde_json::json!(["prefix {{s:71f5_eb1771af}} {{l:Speaker 1}} suffix"]);
    let outcome = clamped_single_operation("tags", tagged);
    let ProjectionOperation::UpsertNote {
        tags, speaker_refs, ..
    } = &outcome.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(tags, &["prefix Unknown speaker Speaker 1 suffix"]);
    assert!(speaker_refs.is_empty());

    let outcome = clamped_single_operation(
        "too-many",
        model_note("clamp-many", "Decision", &vec![CODE; 33].join(" ")),
    );
    let ProjectionOperation::UpsertNote {
        body, speaker_refs, ..
    } = &outcome.patch.operations[0]
    else {
        unreachable!()
    };
    assert_eq!(body, &vec!["Speaker 1"; 33].join(" "));
    assert_eq!(speaker_refs.body.len(), 32);
    for (index, reference) in speaker_refs.body.iter().enumerate() {
        let start = (index * 10) as u32;
        assert_reference(reference, start, start + 9, "Speaker 1");
    }
    assert_eq!(body.chars().skip(320).collect::<String>(), "Speaker 1");
}

fn apply_speaker_edit(
    speakers: &mut SpeakerTimeline,
    cluster: &ClusterRef,
    edit: ManualEdit,
    original: &str,
) {
    let batch = crate::identity::manual_batch(speakers, cluster, edit, 1_700_000_100_000, || {
        Ok(original.to_string())
    })
    .expect("build speaker edit");
    speakers.apply_batch(&batch).expect("apply speaker edit");
}

#[test]
fn recorded_reply_follows_rename_exchange_merge_and_unbind_after_replay() {
    let (second_event, mut second_span) = offered_turn("15800", "mic", 15.8, "1");
    let mut second_event = second_event;
    second_event.speaker_label = Some("Speaker 2".to_string());
    second_span.speaker_label = Some("Speaker 2".to_string());
    let fixture = make_fixture(vec![standard_turn(), (second_event, second_span)]);
    let raw = model_draft(vec![model_note(
        "recorded-lifecycle",
        "Decision",
        &format!("{CODE} drafts; {SECOND_ORIGIN_CODE} reviews"),
    )]);
    let trusted = compile_under_repair(&raw, &fixture, None).expect("recorded reply compiles");
    let mut notes = MaterializedNotes::new(SESSION);
    notes
        .apply_patch(&trusted.patch, None)
        .expect("apply recorded reply");
    let replayed =
        MaterializedProjectionState::replay_accepted_patches(SESSION, [trusted.patch.clone()])
            .expect("replay recorded reply");
    assert_eq!(notes, replayed.notes);
    let mut speakers = fixture.speakers.clone();
    let first_span = speakers
        .latest_spans
        .iter()
        .find(|span| span.basis_asr_span_ids.iter().any(|id| id == SPAN))
        .unwrap()
        .clone();
    let second_span = speakers
        .latest_spans
        .iter()
        .find(|span| span.basis_asr_span_ids.iter().any(|id| id == SECOND_SPAN))
        .unwrap()
        .clone();
    let first_origin = ClusterRef::origin(&first_span).unwrap();
    let second_origin = ClusterRef::origin(&second_span).unwrap();
    let display = |notes: &MaterializedNotes, speakers: &SpeakerTimeline| {
        let refs = &notes.notes[0].blocks[0].speaker_refs;
        let (labels, _) = resolve_note_speaker_labels(refs.iter().map(|r| &r.anchor), speakers);
        display_note(&notes.notes[0], &labels.labels).body
    };
    let assert_displays = |expected: &str,
                           notes: &MaterializedNotes,
                           replayed: &MaterializedProjectionState,
                           speakers: &SpeakerTimeline| {
        assert_eq!(display(notes, speakers), expected);
        assert_eq!(display(&replayed.notes, speakers), expected);
    };

    rename(&mut speakers, &first_span, "Ada");
    rename(&mut speakers, &second_span, "Bo");
    assert_displays("Ada drafts; Bo reviews", &notes, &replayed, &speakers);
    // Each concurrent display name is unique. Free Ada before exchanging it.
    rename(&mut speakers, &first_span, "Temporary");
    assert_displays("Temporary drafts; Bo reviews", &notes, &replayed, &speakers);
    rename(&mut speakers, &second_span, "Ada");
    rename(&mut speakers, &first_span, "Bo");
    assert_displays("Bo drafts; Ada reviews", &notes, &replayed, &speakers);
    apply_speaker_edit(
        &mut speakers,
        &first_origin,
        ManualEdit::Merge(second_origin.clone()),
        "",
    );
    assert_displays("Ada drafts; Ada reviews", &notes, &replayed, &speakers);
    apply_speaker_edit(
        &mut speakers,
        &second_origin,
        ManualEdit::Unbind,
        "Speaker 2",
    );
    assert_displays(
        "Speaker 1 drafts; Speaker 2 reviews",
        &notes,
        &replayed,
        &speakers,
    );
}

#[test]
fn title_echo_carries_only_the_anchored_title_actually_shown_for_that_note() {
    let fixture = single();
    let stored_title = format!("Speaker 1  {}", "é".repeat(80));
    let title_refs = vec![reference(0, 9, "Speaker 1")];
    let mut notes = stored_notes(
        "tail-note",
        &stored_title,
        "Earlier",
        NoteSpeakerRefs {
            title: title_refs.clone(),
            body: vec![],
        },
    );
    // A dropped id longer than 48 scalars is counted without a tail entry.
    let omitted_id = "z".repeat(49);
    let seed = notes.notes[0].clone();
    let mut omitted = seed.clone();
    omitted.id.clone_from(&omitted_id);
    notes.notes.push(omitted);
    for sequence in 2..=91 {
        let mut note = seed.clone();
        note.id = format!("section-{sequence}");
        note.updated_by_sequence = sequence;
        notes.notes.push(note);
    }
    // "the speaker " takes 12 scalars after the outline collapses whitespace.
    let full = format!("the speaker {}…", "é".repeat(52));
    let tail = format!("the speaker {}…", "é".repeat(12));
    let messages = prompt(&fixture, Some(&notes), Some(&fixture.speakers));
    let outline = &messages[3].content;
    assert!(outline.contains(&format!("[section-91] h3  {full} ·")));
    assert!(outline.contains(&format!("\ntail-note — {tail}\n")));
    assert!(!outline.contains(&omitted_id));

    let changed = full.replace('é', "x");
    let literal = full.replacen("the speaker", "{{l:the speaker}}", 1);
    let marked = full.replacen("the speaker", CODE, 1);
    let draft = model_draft(vec![
        model_note("section-91", &full, "New body"),
        model_note("tail-note", &tail, "New body"),
        model_note("section-90", &tail, "New body"),
        model_note(&omitted_id, &tail, "New body"),
        model_note("section-89", &changed, "New body"),
        model_note("section-88", &literal, "New body"),
        model_note("section-87", &marked, "New body"),
    ]);
    let result =
        compile_under_repair(&draft, &fixture, Some(&notes)).expect("compile title echoes");
    let marked_title = full.replacen("the speaker", "Speaker 1", 1);
    let expected = [
        ("section-91", &stored_title, &title_refs[..]),
        ("tail-note", &stored_title, &title_refs[..]),
        ("section-90", &tail, &[][..]),
        (omitted_id.as_str(), &tail, &[][..]),
        ("section-89", &changed, &[][..]),
        ("section-88", &full, &[][..]),
        ("section-87", &marked_title, &title_refs[..]),
    ];
    assert_eq!(result.patch.operations.len(), expected.len());
    for (op, (expected_id, expected_title, expected_refs)) in
        result.patch.operations.iter().zip(expected)
    {
        let ProjectionOperation::UpsertNote {
            id,
            title,
            speaker_refs,
            ..
        } = op
        else {
            panic!("expected upsert_note")
        };
        assert_eq!(id, expected_id);
        assert_eq!(title, expected_title, "{id}");
        assert_eq!(speaker_refs.title.as_slice(), expected_refs, "{id}");
    }
}
