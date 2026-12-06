//! Speaker offers and fresh Notes draft compilation.

use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::identity::ClusterRef;
use crate::note_speakers::{NoteSpeakerAnchor, NoteSpeakerRef, neutral_note_text};
use crate::projections::{
    MaterializedNote, MaterializedNotes, ProjectionOperation, SpeakerTimeline, TranscriptEvent,
    ordered_for_window,
};
use crate::timeline::{resolve_speaker, speaker_attribution_index};

const UNKNOWN_SPEAKER: &str = "Unknown speaker";
const MAX_MARKS: usize = 32;

pub struct NoteSpeakerOffer {
    pub code: String,
    pub anchor: NoteSpeakerAnchor,
    pub fallback: String,
}

#[derive(Default)]
pub struct NoteSpeakerOffers {
    by_code: BTreeMap<String, NoteSpeakerOffer>,
    by_source_and_span: BTreeMap<String, BTreeMap<String, String>>,
    collisions: u32,
}

impl NoteSpeakerOffers {
    pub fn get(&self, code: &str) -> Option<&NoteSpeakerOffer> {
        self.by_code.get(code)
    }

    pub fn len(&self) -> usize {
        self.by_code.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_code.is_empty()
    }

    /// Counts distinct turn and canonical cluster prefixes with collisions.
    pub fn collision_count(&self) -> u32 {
        self.collisions
    }

    pub fn code_for(&self, source_id: &str, span_id: &str) -> Option<&str> {
        self.by_source_and_span
            .get(source_id)?
            .get(span_id)
            .map(String::as_str)
    }
}

fn digest_prefix<const N: usize>(input: impl Serialize) -> [u8; N] {
    let bytes = serde_json::to_vec(&input).expect("strings serialize to JSON");
    Sha256::digest(bytes)[..N]
        .try_into()
        .expect("fixed digest length")
}

fn insert_prefix<K: Ord + Copy, V: Eq>(
    prefixes: &mut BTreeMap<K, V>,
    collisions: &mut BTreeSet<K>,
    prefix: K,
    value: V,
) {
    match prefixes.entry(prefix) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(value);
        }
        std::collections::btree_map::Entry::Occupied(entry) if *entry.get() != value => {
            collisions.insert(prefix);
        }
        _ => {}
    }
}

/// Build from the original covered events and the session's pinned speaker timeline.
pub fn note_speaker_offers(
    events: &[TranscriptEvent],
    speakers: &SpeakerTimeline,
) -> NoteSpeakerOffers {
    let winners = speaker_attribution_index(speakers);
    let mut candidates = Vec::new();
    let mut turn_keys = BTreeMap::new();
    let mut cluster_keys = BTreeMap::new();
    let mut turn_collisions = BTreeSet::new();
    let mut cluster_collisions = BTreeSet::new();
    for event in events {
        let key = (event.source_id.as_str(), event.span_id.as_str());
        let Some(winner) = resolve_speaker(
            key.0,
            event.transcript_segment_id.as_deref(),
            key.1,
            &winners,
        ) else {
            continue;
        };
        let Some(origin) = ClusterRef::origin(winner) else {
            continue;
        };
        let canonical = winner.identity.as_ref().map_or(&origin, |s| &s.cluster_ref);
        let t = digest_prefix::<4>(key);
        let c = digest_prefix::<2>((
            &canonical.provider,
            &canonical.timeline_id,
            &canonical.speaker_id,
        ));
        insert_prefix(&mut turn_keys, &mut turn_collisions, t, key);
        insert_prefix(
            &mut cluster_keys,
            &mut cluster_collisions,
            c,
            canonical.clone(),
        );
        candidates.push((event, origin, t, c));
    }

    let mut offers = NoteSpeakerOffers {
        collisions: (turn_collisions.len() + cluster_collisions.len()) as u32,
        ..Default::default()
    };
    for (event, origin, t, c) in candidates {
        if turn_collisions.contains(&t) || cluster_collisions.contains(&c) {
            continue;
        }
        let code = format!("{{{{s:{}-{}}}}}", hex::encode(c), hex::encode(t));
        let fallback = speakers
            .anonymous_label(&origin)
            .filter(|s| {
                !s.is_empty() && s.chars().count() <= 64 && !s.chars().any(char::is_control)
            })
            .unwrap_or(UNKNOWN_SPEAKER)
            .to_owned();
        offers
            .by_source_and_span
            .entry(event.source_id.clone())
            .or_default()
            .insert(event.span_id.clone(), code.clone());
        offers.by_code.insert(
            code.clone(),
            NoteSpeakerOffer {
                code,
                anchor: NoteSpeakerAnchor {
                    source_id: event.source_id.clone(),
                    span_id: event.span_id.clone(),
                    transcript_segment_id: event.transcript_segment_id.clone(),
                    origin,
                },
                fallback,
            },
        );
    }
    offers
}

impl NoteSpeakerOffers {
    pub(super) fn prompt_events(&self, events: &mut [TranscriptEvent]) -> Vec<String> {
        let mut clusters = BTreeSet::new();
        let facts = ordered_for_window(events)
            .into_iter()
            .filter_map(|event| {
                let c = &self.code_for(&event.source_id, &event.span_id)?[4..8];
                clusters.insert(c).then(|| format!("speaker: {c}"))
            })
            .collect();
        for event in events {
            event.speaker_id = None;
            event.speaker_label = self
                .code_for(&event.source_id, &event.span_id)
                .map(str::to_owned);
        }
        facts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakerFaultPolicy {
    Repair,
    Clamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakerFaultCode {
    Malformed,
    Unknown,
    TooMany,
    BareLabel,
}

impl SpeakerFaultCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "speaker_ref_malformed",
            Self::Unknown => "speaker_ref_unknown",
            Self::TooMany => "speaker_ref_too_many",
            Self::BareLabel => "speaker_ref_bare_label",
        }
    }
}

impl fmt::Display for SpeakerFaultCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl SpeakerFaultCode {
    pub(super) const fn repair_instruction(self) -> &'static str {
        match self {
            Self::Malformed => {
                "a speaker code or literal in title, body or tags is malformed or misplaced. In a title or body, copy the whole code, braces included, from a turn's speaker_label, or write a literal label as {{l:Speaker 1}}. In tags, use plain text or remove the tag. Return every operation of your previous draft, changing only that."
            }
            Self::Unknown => {
                "a speaker code in title or body is not the speaker_label of any turn in this prompt. Copy the code from a turn in which that speaker says it, or state the fact without saying who. Return every operation of your previous draft, changing only that."
            }
            Self::TooMany => {
                "one section carries more than 32 speaker codes. Split it into subsections or attribute fewer statements. Return every operation of your previous draft, changing only that."
            }
            Self::BareLabel => {
                "title or body names a speaker by a numbered label instead of a code. Replace it with the code copied from a turn in which that speaker says it, or, if the numbered label is a literal mention, write it as {{l:Speaker 1}}. Return every operation of your previous draft, changing only that."
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoteSpeakerDiagnostics {
    pub references_stored: u32,
    pub speaker_repairs: u32,
    pub clamped_atoms: u32,
    pub numbered_labels_accepted: u32,
    pub first_draft_kept: u32,
    pub offer_collisions: u32,
    /// Graph jobs (#735): `person` node upserts tied to a speaker origin.
    pub graph_origins_tied: u32,
    /// Graph jobs (#735): `person` node upserts left untied because their
    /// name was a label different speakers shared.
    pub graph_shared_labels_untied: u32,
}

#[derive(Default)]
pub(super) struct SpeakerFaults {
    malformed: u32,
    unknown: u32,
    too_many: u32,
    pub numbered_labels: u32,
    pub clamped_atoms: u32,
}

impl SpeakerFaults {
    pub fn total(&self) -> u32 {
        self.malformed + self.unknown + self.too_many + self.numbered_labels
    }

    pub fn code(&self) -> Option<SpeakerFaultCode> {
        [
            (self.malformed, SpeakerFaultCode::Malformed),
            (self.unknown, SpeakerFaultCode::Unknown),
            (self.too_many, SpeakerFaultCode::TooMany),
            (self.numbered_labels, SpeakerFaultCode::BareLabel),
        ]
        .into_iter()
        .find_map(|(count, code)| (count > 0).then_some(code))
    }
}

enum Atom<'a> {
    Mark(&'a str),
    Literal(&'a str),
    MalformedMark,
    MalformedLiteral,
}

fn hex_lower(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn atom_at(input: &str) -> Option<(Atom<'_>, usize)> {
    if let Some(tail) = input.strip_prefix("{{s:") {
        if let Some(mark) = tail.as_bytes().get(..15)
            && mark[..4].iter().copied().all(hex_lower)
            && mark[4] == b'-'
            && mark[5..13].iter().copied().all(hex_lower)
            && &mark[13..] == b"}}"
        {
            return Some((Atom::Mark(&input[..19]), 19));
        }
        let run = tail
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
            .count();
        let close = &tail[run..];
        let braces = if close.starts_with("}}") {
            2
        } else {
            usize::from(close.starts_with('}'))
        };
        Some((Atom::MalformedMark, 4 + run + braces))
    } else if let Some(tail) = input.strip_prefix("{{l:") {
        for (scalars, (end, ch)) in tail.char_indices().take(65).enumerate() {
            let rest = &tail[end..];
            if scalars > 0 && rest.starts_with("}}") {
                return Some((Atom::Literal(&tail[..end]), 4 + end + 2));
            }
            if matches!(ch, '\r' | '\n') || rest.starts_with("{{") || rest.starts_with("}}") {
                break;
            }
        }
        Some((Atom::MalformedLiteral, 4))
    } else {
        None
    }
}

#[derive(Default)]
struct CompiledField {
    text: String,
    refs: Vec<NoteSpeakerRef>,
    excluded: Vec<Range<usize>>,
}

fn compile_field(
    input: &str,
    offers: &NoteSpeakerOffers,
    marks: &mut usize,
    faults: &mut SpeakerFaults,
    tag: bool,
) -> CompiledField {
    if !input.contains("{{") {
        return CompiledField {
            text: input.to_owned(),
            ..Default::default()
        };
    }
    let mut out = CompiledField::default();
    let malformed_before = faults.malformed;
    let mut input = input;
    let mut scalar = 0;
    while !input.is_empty() {
        let Some((atom, len)) = atom_at(input) else {
            let ch = input.chars().next().expect("nonempty input");
            out.text.push(ch);
            scalar += 1;
            input = &input[ch.len_utf8()..];
            continue;
        };
        let start_byte = out.text.len();
        let mut reference = None;
        let mut exclude_numbered_check = false;
        // A tag already contributes exactly one malformed fault for the entry.
        // Its atoms are normalized without contributing further draft faults.
        faults.clamped_atoms += u32::from(tag);
        let emitted = match atom {
            Atom::Mark(code) => {
                if !tag {
                    *marks += 1;
                    faults.too_many += u32::from(*marks == MAX_MARKS + 1);
                }
                if let Some(offer) = offers.get(code) {
                    // A known mark still supplied its attribution explicitly
                    // if the reference budget ran out at this position.
                    exclude_numbered_check = true;
                    if !tag && *marks <= MAX_MARKS {
                        reference = Some(offer);
                    } else if !tag {
                        faults.clamped_atoms += 1;
                    }
                    &offer.fallback
                } else {
                    faults.unknown += u32::from(!tag);
                    faults.clamped_atoms += u32::from(!tag);
                    UNKNOWN_SPEAKER
                }
            }
            Atom::Literal(literal) => {
                exclude_numbered_check = true;
                literal
            }
            Atom::MalformedMark | Atom::MalformedLiteral => {
                faults.malformed += u32::from(!tag);
                faults.clamped_atoms += u32::from(!tag);
                match atom {
                    Atom::MalformedMark => UNKNOWN_SPEAKER,
                    _ => "",
                }
            }
        };
        let end = scalar + emitted.chars().count() as u32;
        out.text.push_str(emitted);
        if let Some(offer) = reference {
            out.refs.push(NoteSpeakerRef {
                start: scalar,
                end,
                fallback: offer.fallback.clone(),
                k: offer.anchor.key(),
                anchor: offer.anchor.clone(),
            });
        }
        if exclude_numbered_check && !tag {
            out.excluded.push(start_byte..out.text.len());
        }
        scalar = end;
        input = &input[len..];
    }
    if !tag && out.text.trim().is_empty() && faults.malformed == malformed_before {
        faults.malformed += 1;
    }
    out
}

static NUMBERED_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u:speaker)[ \t]+[0-9]+").expect("fixed numbered label pattern")
});

fn numbered_labels(field: &CompiledField) -> u32 {
    let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    let bytes = field.text.as_bytes();
    NUMBERED_LABEL
        .find_iter(&field.text)
        .filter(|m| {
            let range = m.range();
            let first = field.excluded.partition_point(|r| r.end <= range.start);
            field
                .excluded
                .get(first)
                .is_none_or(|r| r.start >= range.end)
                && !range
                    .start
                    .checked_sub(1)
                    .and_then(|i| bytes.get(i))
                    .is_some_and(word)
                && !bytes.get(range.end).is_some_and(word)
        })
        .count() as u32
}

pub(super) fn neutral_title(note: &MaterializedNote) -> String {
    neutral_note_text(&note.title, &note.title_speaker_refs)
}

pub(super) fn neutral_body(note: &MaterializedNote) -> String {
    if !note
        .blocks
        .iter()
        .any(|block| !block.speaker_refs.is_empty())
    {
        return note.body.clone();
    }
    note.blocks
        .iter()
        .filter(|block| block.valid_until_ms.is_none())
        .map(|block| neutral_note_text(&block.text, &block.speaker_refs))
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn compile_note_speakers(
    operations: &mut [ProjectionOperation],
    offers: &NoteSpeakerOffers,
    notes: Option<&MaterializedNotes>,
) -> SpeakerFaults {
    let mut faults = SpeakerFaults::default();
    // Rebuild the exact bounded outline at most once per draft, and only
    // when a raw unmarked title could echo a shortened anchored heading.
    let shown_titles = LazyCell::new(|| {
        notes
            .map(super::shown_anchored_outline_titles)
            .unwrap_or_default()
    });
    for operation in operations {
        let ProjectionOperation::UpsertNote {
            id,
            title,
            body,
            tags,
            speaker_refs,
            ..
        } = operation
        else {
            continue;
        };
        let existing = notes.and_then(|notes| notes.notes.iter().find(|note| &note.id == id));
        let mut marks = 0;
        let mut compiled_title = compile_field(title, offers, &mut marks, &mut faults, false);
        let compiled_body = compile_field(body, offers, &mut marks, &mut faults, false);
        for tag in tags {
            if tag.contains("{{s:") || tag.contains("{{l:") {
                faults.malformed += 1;
                *tag = compile_field(tag, offers, &mut marks, &mut faults, true).text;
            }
        }
        if let Some(existing) = existing.filter(|existing| {
            if !compiled_title.refs.is_empty() {
                return false;
            }
            let neutral = neutral_title(existing);
            compiled_title.text == neutral
                || (!existing.title_speaker_refs.is_empty()
                    && compiled_title.text == *title
                    && super::could_be_bounded_outline_title(&neutral, title)
                    && shown_titles.get(id) == Some(&*title))
        }) {
            compiled_title.text.clone_from(&existing.title);
            compiled_title.refs.clone_from(&existing.title_speaker_refs);
        }
        if !offers.is_empty() {
            if existing.is_none_or(|note| note.title != compiled_title.text) {
                faults.numbered_labels += numbered_labels(&compiled_title);
            }
            faults.numbered_labels += numbered_labels(&compiled_body);
        }
        *title = compiled_title.text;
        *body = compiled_body.text;
        speaker_refs.title = compiled_title.refs;
        speaker_refs.body = compiled_body.refs;
    }
    faults
}
