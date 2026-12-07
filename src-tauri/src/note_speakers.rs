//! Stored speaker references are anchored to diarization evidence. Prose is never searched.
use crate::identity::{BindingState, ClusterRef};
use crate::projections::{
    DiarizationSpanRevision, MaterializedNote, MaterializedNotes, SpeakerTimeline,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct NoteSpeakerAnchor {
    pub source_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_segment_id: Option<String>,
    pub origin: ClusterRef,
}

impl NoteSpeakerAnchor {
    pub fn key(&self) -> String {
        let input = (
            &self.source_id,
            &self.span_id,
            &self.transcript_segment_id,
            &self.origin.provider,
            &self.origin.timeline_id,
            &self.origin.speaker_id,
        );
        let bytes = serde_json::to_vec(&input).expect("strings serialize to JSON");
        hex::encode(&Sha256::digest(bytes)[..8])
    }
}

impl fmt::Debug for NoteSpeakerAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteSpeakerAnchor")
            .field("k", &self.key())
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteSpeakerRef {
    pub start: u32,
    pub end: u32,
    pub fallback: String,
    pub k: String,
    pub anchor: NoteSpeakerAnchor,
}

impl fmt::Debug for NoteSpeakerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteSpeakerRef")
            .field("start", &self.start)
            .field("end", &self.end)
            .field("k", &self.anchor.key())
            .finish()
    }
}

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteSpeakerRefs {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub title: Vec<NoteSpeakerRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<NoteSpeakerRef>,
}
impl NoteSpeakerRefs {
    pub fn is_empty(&self) -> bool {
        self.title.is_empty() && self.body.is_empty()
    }
}
impl fmt::Debug for NoteSpeakerRefs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteSpeakerRefs")
            .field("title", &self.title.len())
            .field("body", &self.body.len())
            .finish()
    }
}

#[derive(Clone, Default, Serialize, PartialEq, Eq)]
pub struct NoteSpeakerLabels {
    pub speaker_revision: u64,
    pub labels: BTreeMap<String, String>,
}
impl fmt::Debug for NoteSpeakerLabels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteSpeakerLabels")
            .field("speaker_revision", &self.speaker_revision)
            .field("label_count", &self.labels.len())
            .finish()
    }
}

#[derive(Clone, Default, Debug, Serialize, PartialEq, Eq)]
pub struct NoteSpeakerResolveStats {
    pub spans_visited: u32,
    pub anchors_resolved: u32,
    pub resolved: u32,
    pub no_winner: u32,
    pub moved: u32,
    pub divided: u32,
    pub unconfirmed: u32,
    pub bad_label: u32,
}

fn lineage(span: &DiarizationSpanRevision) -> Option<(ClusterRef, ClusterRef)> {
    let origin = ClusterRef::origin(span)?;
    let canonical = span
        .identity
        .as_ref()
        .map_or(&origin, |s| &s.cluster_ref)
        .clone();
    Some((origin, canonical))
}

pub(crate) fn origin_cohesion(
    speakers: &SpeakerTimeline,
) -> HashMap<ClusterRef, Option<ClusterRef>> {
    let mut cohesion: HashMap<ClusterRef, Option<ClusterRef>> = HashMap::new();
    for span in &speakers.latest_spans {
        if let Some((origin, canonical)) = lineage(span) {
            cohesion
                .entry(origin)
                .and_modify(|held| {
                    if held.as_ref() != Some(&canonical) {
                        *held = None;
                    }
                })
                .or_insert(Some(canonical));
        }
    }
    cohesion
}

pub(crate) enum ConfirmedNameError {
    Unconfirmed,
    BadLabel,
}

pub(crate) fn confirmed_name<'a>(
    identity: Option<&crate::identity::SpeakerIdentityStamp>,
    label: Option<&'a str>,
) -> Result<&'a str, ConfirmedNameError> {
    if !identity.is_some_and(|s| s.state == BindingState::UserConfirmed && s.person_ref.is_some()) {
        return Err(ConfirmedNameError::Unconfirmed);
    }
    let name = label.unwrap_or_default().trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err(ConfirmedNameError::BadLabel);
    }
    Ok(name)
}

pub fn resolve_note_speaker_labels<'a>(
    anchors: impl IntoIterator<Item = &'a NoteSpeakerAnchor>,
    speakers: &SpeakerTimeline,
) -> (NoteSpeakerLabels, NoteSpeakerResolveStats) {
    let mut result = NoteSpeakerLabels {
        speaker_revision: speakers.accepted_event_count,
        ..Default::default()
    };
    let mut stats = NoteSpeakerResolveStats::default();
    let anchors: HashSet<_> = anchors.into_iter().collect();
    if anchors.is_empty() {
        return (result, stats);
    }
    let winners = crate::timeline::speaker_attribution_index(speakers);
    stats.spans_visited = speakers.latest_spans.len() as u32;
    let cohesion = origin_cohesion(speakers);
    stats.spans_visited += speakers.latest_spans.len() as u32;
    for a in anchors {
        stats.anchors_resolved += 1;
        let Some(w) = crate::timeline::resolve_speaker(
            &a.source_id,
            a.transcript_segment_id.as_deref(),
            &a.span_id,
            &winners,
        ) else {
            stats.no_winner += 1;
            continue;
        };
        if !a.origin.matches_origin(w) {
            stats.moved += 1;
            continue;
        }
        if cohesion.get(&a.origin).and_then(Option::as_ref).is_none() {
            stats.divided += 1;
            continue;
        }
        let name = match confirmed_name(w.identity.as_ref(), w.speaker_label.as_deref()) {
            Ok(name) => name,
            Err(ConfirmedNameError::Unconfirmed) => {
                stats.unconfirmed += 1;
                continue;
            }
            Err(ConfirmedNameError::BadLabel) => {
                stats.bad_label += 1;
                continue;
            }
        };
        result.labels.insert(a.key(), name.to_owned());
        stats.resolved += 1;
    }
    (result, stats)
}

pub fn render_note_text(
    text: &str,
    refs: &[NoteSpeakerRef],
    labels: &BTreeMap<String, String>,
) -> String {
    if labels.is_empty() {
        return text.to_owned();
    }
    render_ranges(text, refs, |r| labels.get(&r.k).unwrap_or(&r.fallback))
}

pub fn neutral_note_text(text: &str, refs: &[NoteSpeakerRef]) -> String {
    render_ranges(text, refs, |_| "the speaker")
}

fn render_ranges<'a>(
    text: &str,
    refs: &'a [NoteSpeakerRef],
    replacement: impl Fn(&'a NoteSpeakerRef) -> &'a str,
) -> String {
    if refs.is_empty() {
        return text.to_owned();
    }
    let mut offsets: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    offsets.push(text.len());
    let mut end = 0;
    let mut output = String::with_capacity(text.len());
    for r in refs {
        let start = r.start as usize;
        let next = r.end as usize;
        if start < end
            || start >= next
            || next >= offsets.len()
            || r.fallback.contains('\n')
            || text[offsets[start]..offsets[next]] != r.fallback
        {
            return text.to_owned();
        }
        output.push_str(&text[offsets[end]..offsets[start]]);
        output.push_str(replacement(r));
        end = next;
    }
    output.push_str(&text[offsets[end]..]);
    output
}

pub fn note_anchors(note: &MaterializedNote) -> impl Iterator<Item = &NoteSpeakerAnchor> {
    note.title_speaker_refs
        .iter()
        .chain(note.blocks.iter().flat_map(|b| &b.speaker_refs))
        .map(|r| &r.anchor)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteDisplay {
    pub id: String,
    pub title: String,
    pub body: String,
}
impl fmt::Debug for NoteDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteDisplay").finish_non_exhaustive()
    }
}

pub fn display_note(note: &MaterializedNote, labels: &BTreeMap<String, String>) -> NoteDisplay {
    let body = if note.blocks.is_empty() {
        note.body.clone()
    } else {
        note.blocks
            .iter()
            .filter(|b| b.valid_until_ms.is_none())
            .map(|b| render_note_text(&b.text, &b.speaker_refs, labels))
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    NoteDisplay {
        id: note.id.clone(),
        title: render_note_text(&note.title, &note.title_speaker_refs, labels),
        body,
    }
}

/// Updated under the live timeline lock. The index lock is always acquired last.
#[derive(Default)]
pub(crate) struct NoteSpeakerIndex {
    session_id: String,
    sequence: u64,
    #[cfg(test)]
    pub(crate) resolver_passes: u64,
    anchors: HashSet<NoteSpeakerAnchor>,
    turn_keys: HashSet<String>,
    // Only indexed origins have an entry. Counts distinguish a new sibling in the
    // same cluster from the first sibling that makes a formerly cohesive origin split.
    populations: HashMap<ClusterRef, HashMap<ClusterRef, usize>>,
    last_labels: Option<BTreeMap<String, String>>,
    last_pass: Option<tokio::time::Instant>,
    pending: Option<tokio::time::Instant>,
}

pub(crate) enum Refresh {
    Now,
    At(tokio::time::Instant),
    None,
}

impl NoteSpeakerIndex {
    pub(crate) fn replace_notes(
        &mut self,
        notes: &MaterializedNotes,
        speakers: &SpeakerTimeline,
    ) -> bool {
        if notes.session_id != speakers.session_id {
            return false;
        }
        if self.session_id != notes.session_id {
            *self = Self {
                session_id: notes.session_id.clone(),
                ..Default::default()
            };
        } else if notes.last_sequence < self.sequence {
            return false;
        }
        self.sequence = notes.last_sequence;
        self.anchors = notes.notes.iter().flat_map(note_anchors).cloned().collect();
        self.turn_keys.clear();
        self.populations.clear();
        for anchor in &self.anchors {
            self.turn_keys.insert(anchor.span_id.clone());
            self.turn_keys
                .extend(anchor.transcript_segment_id.iter().cloned());
            self.populations.entry(anchor.origin.clone()).or_default();
        }
        self.recount(speakers);
        true
    }

    pub(crate) fn recount(&mut self, speakers: &SpeakerTimeline) {
        if self.session_id != speakers.session_id || self.populations.is_empty() {
            return;
        }
        self.populations.values_mut().for_each(HashMap::clear);
        for span in &speakers.latest_spans {
            if let Some((origin, canonical)) = lineage(span)
                && let Some(counts) = self.populations.get_mut(&origin)
            {
                *counts.entry(canonical).or_default() += 1;
            }
        }
    }

    /// Inspect before replacing an accepted span, while its old basis is still available.
    pub(crate) fn observe(
        &mut self,
        session: &str,
        old: Option<&DiarizationSpanRevision>,
        new: &DiarizationSpanRevision,
    ) -> bool {
        if self.session_id != session || self.anchors.is_empty() {
            return false;
        }
        let touches_turn = old.into_iter().chain([new]).any(|s| {
            s.basis_asr_span_ids
                .iter()
                .chain(&s.basis_transcript_segment_ids)
                .any(|k| self.turn_keys.contains(k))
        });
        let before = old.and_then(lineage);
        let after = lineage(new);
        if before == after {
            return touches_turn;
        }
        // An uncited sibling affects its origin's winners only when it creates or
        // heals a division. Compare before/after the whole span replacement.
        let mut changed = false;
        let mut update = |origin: &ClusterRef| {
            let Some(counts) = self.populations.get_mut(origin) else {
                return;
            };
            let was_divided = counts.len() > 1;
            if let Some((o, c)) = &before
                && o == origin
                && let Some(n) = counts.get_mut(c)
            {
                *n -= 1;
                if *n == 0 {
                    counts.remove(c);
                }
            }
            if let Some((o, c)) = &after
                && o == origin
            {
                *counts.entry(c.clone()).or_default() += 1;
            }
            changed |= was_divided != (counts.len() > 1);
        };
        if let Some((origin, _)) = &before {
            update(origin);
        }
        if let Some((origin, _)) = &after
            && before.as_ref().map(|(o, _)| o) != Some(origin)
        {
            update(origin);
        }
        touches_turn || changed
    }

    pub(crate) fn emission_failed(&mut self, session: &str) {
        if self.session_id == session {
            self.last_labels = None;
        }
    }

    pub(crate) fn schedule(&mut self, now: tokio::time::Instant) -> Refresh {
        if let Some(last) = self.last_pass {
            let deadline = last + std::time::Duration::from_millis(250);
            if deadline > now {
                if self.pending == Some(deadline) {
                    return Refresh::None;
                }
                self.pending = Some(deadline);
                return Refresh::At(deadline);
            }
        }
        Refresh::Now
    }

    pub(crate) fn due(&self, session: &str, deadline: tokio::time::Instant) -> bool {
        self.session_id == session && self.pending == Some(deadline)
    }

    pub(crate) fn refresh(&mut self, speakers: &SpeakerTimeline) -> Option<NoteSpeakerLabels> {
        self.pending = None;
        if self.session_id != speakers.session_id || self.anchors.is_empty() {
            return None;
        }
        #[cfg(test)]
        {
            self.resolver_passes += 1;
        }
        self.last_pass = Some(tokio::time::Instant::now());
        let (result, _) = resolve_note_speaker_labels(&self.anchors, speakers);
        if self.last_labels.as_ref() == Some(&result.labels) {
            return None;
        }
        self.last_labels = Some(result.labels.clone());
        Some(result)
    }
}
