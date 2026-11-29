//! Read-time speaker names for notes (#257).
//!
//! Generated notes cite a speaker by the anonymous label the projection prompt
//! showed (`Speaker 1`). The stored note keeps those words. A reader overlays
//! the name the user gave that speaker, the way `timeline.rs` does for
//! transcript segments, so every later rename, merge and unbind is resolved
//! from the same stored text and the current speaker timeline.
//!
//! A wrong name is worse than an anonymous label: whenever anything is
//! uncertain, the stored words are shown. [`Left`] lists every such case. The
//! rule is written out in `docs/designs/lazy-speaker-identification.md` §5.4.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Range;

use crate::identity::{BindingState, ClusterRef};
use crate::projections::{
    DiarizationSpanRevision, MaterializedNote, MaterializedNotes, ProjectionBasis, SpeakerTimeline,
    TranscriptEvent, TranscriptLedger, projection_event_is_eligible,
};
use crate::timeline::{candidate_keys, resolve_speaker, speaker_attribution_index};

const PREFIX: &str = "Speaker ";

/// Whether `label` is a placeholder this app makes: `Speaker <token>`, with an
/// optional ` [<lane>]`.
fn is_placeholder(label: &str) -> bool {
    let Some(rest) = label.strip_prefix(PREFIX) else {
        return false;
    };
    let token = match rest.split_once(" [") {
        Some((token, lane)) if lane.ends_with(']') => token,
        Some(_) => return false,
        None => rest,
    };
    token.bytes().all(|b| b.is_ascii_alphanumeric())
        && (token.bytes().any(|b| b.is_ascii_digit())
            || ((1..=2).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_uppercase())))
}

/// Every label the timeline has displayed, kept as revisions are applied:
/// `SpeakerTimeline::latest_spans` forgets a placeholder when its span is
/// renamed or corrected. Nothing is removed. Rebuilt by replay, never
/// serialized.
#[derive(Clone, Default)]
pub(crate) struct DisplayedLabels {
    /// Anonymous labels, exactly as displayed, per cluster.
    placeholders: BTreeMap<String, BTreeMap<ClusterRef, Displayed>>,
    /// Labels an identity edit set, in lower case.
    names: BTreeSet<String>,
}

/// When and where one cluster displayed one placeholder.
#[derive(Clone)]
struct Displayed {
    first_start: f64,
    first_received_ms: u64,
    /// The transcript ids the displaying spans cited, with their source.
    cited: HashSet<(Option<String>, String)>,
}

impl DisplayedLabels {
    pub(crate) fn record(&mut self, span: &DiarizationSpanRevision) {
        let Some(label) = span.speaker_label.as_deref().map(str::trim) else {
            return;
        };
        if span
            .identity
            .as_ref()
            .is_some_and(|stamp| stamp.state != BindingState::Anonymous)
        {
            self.names.insert(label.to_lowercase());
            return;
        }
        let Some(origin) = ClusterRef::origin(span).filter(|_| is_placeholder(label)) else {
            return;
        };
        let displayed = self
            .placeholders
            .entry(label.to_owned())
            .or_default()
            .entry(origin)
            .or_insert_with(|| Displayed {
                first_start: f64::INFINITY,
                first_received_ms: u64::MAX,
                cited: HashSet::new(),
            });
        displayed.first_start = displayed.first_start.min(span.start_time);
        displayed.first_received_ms = displayed.first_received_ms.min(span.received_at_ms);
        displayed.cited.extend(
            span.basis_transcript_segment_ids
                .iter()
                .chain(&span.basis_asr_span_ids)
                .map(|id| (span.source_id.clone(), id.clone())),
        );
    }
}

impl fmt::Debug for DisplayedLabels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DisplayedLabels { .. }")
    }
}

/// What every eligible transcript revision said that could read like a
/// placeholder, kept as revisions are applied: a later revision drops the
/// words, but a note written before it can still quote them. Nothing is
/// removed. Rebuilt by replay, never serialized, and no part of equality.
#[derive(Clone, Default)]
pub(crate) struct SpokenWords(Vec<(f64, u64, Speech)>);

impl SpokenWords {
    pub(crate) fn record(&mut self, event: &TranscriptEvent) {
        if projection_event_is_eligible(event) {
            let speech = Speech::of(&event.text);
            if speech != Speech::default() {
                self.0
                    .push((event.start_time, event.received_at_ms, speech));
            }
        }
    }
}

impl PartialEq for SpokenWords {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for SpokenWords {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SpokenWords { .. }")
    }
}

/// The parts of some speech that could make up a placeholder. Two texts are
/// merged as if either could follow the other: a phrase can be split across
/// segments, and segments of two sources interleave.
#[derive(Clone, Default, PartialEq)]
struct Speech {
    /// "speaker" before any number, in digits or in words, or "first speaker".
    number: bool,
    /// Short words said right after "speaker".
    words: BTreeSet<String>,
    ends_with_speaker: bool,
    starts_with_number: bool,
    /// A short first word.
    first_word: BTreeSet<String>,
}

impl Speech {
    const FILLERS: [&str; 8] = ["number", "no", "nr", "num", "uh", "um", "er", "called"];

    fn of(text: &str) -> Self {
        let words: Vec<String> = words(text).map(|(_, w)| w.to_lowercase()).collect();
        let short = |word: &str| word.chars().count() <= 3;
        let skip_fillers = |from: usize| {
            words[from..]
                .iter()
                .find(|w| !Self::FILLERS.contains(&w.as_str()))
        };
        let mut speech = Self::default();
        for (i, word) in words.iter().enumerate() {
            if word != "speaker" && word != "speakers" {
                continue;
            }
            speech.number |= i > 0 && is_ordinal(&words[i - 1]);
            match skip_fillers(i + 1) {
                Some(next) if is_number(next) || is_ordinal(next) => speech.number = true,
                Some(next) if short(next) => {
                    speech.words.insert(next.clone());
                }
                Some(_) => {}
                None => speech.ends_with_speaker = true,
            }
        }
        if let Some(first) = skip_fillers(0) {
            speech.starts_with_number = is_number(first) || is_ordinal(first);
            if short(first) {
                speech.first_word.insert(first.clone());
            }
        }
        speech
    }

    fn merge(&mut self, other: &Self) {
        self.number |= other.number;
        self.ends_with_speaker |= other.ends_with_speaker;
        self.starts_with_number |= other.starts_with_number;
        self.words.extend(other.words.iter().cloned());
        self.first_word.extend(other.first_word.iter().cloned());
    }

    /// Whether this speech could be what `label` quotes.
    fn says(&self, label: &str) -> bool {
        let token = label[PREFIX.len()..].to_lowercase();
        let token = token.split(' ').next().unwrap_or_default();
        let letters = &token[..token
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(token.len())];
        self.words.contains(letters)
            || (self.ends_with_speaker && self.first_word.contains(letters))
            || (token.contains(|c: char| c.is_ascii_digit())
                && (self.number || (self.ends_with_speaker && self.starts_with_number)))
    }
}

/// Why a reference keeps its stored words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Left {
    /// The ledger no longer holds the exact transcript the note is pinned to.
    BasisRevised,
    /// No cluster displayed this exact label on the transcript the note covers.
    NotDisplayed,
    /// Another cluster displayed it too, or an event has it from no cluster.
    Shared,
    /// A turn displayed under it belongs to another cluster now.
    Corrected,
    /// Its cluster has no one name that a user confirmed.
    Unnamed,
    /// A user-chosen name contains it.
    InAName,
    /// Somebody could have said it.
    Spoken,
    /// In, or after the start of, a code span or code block.
    Code,
    /// A number, or a single capital letter, stands near it.
    List,
    /// What surrounds it could make it part of something longer.
    Context,
}

/// Overlay current speaker names on `notes`, in place. Changes nothing while
/// the three belong to different sessions, or before any identity edit.
pub(crate) fn resolve_note_speakers(
    notes: &mut MaterializedNotes,
    ledger: &TranscriptLedger,
    speakers: &SpeakerTimeline,
) {
    if !can_resolve(notes, speakers) || notes.session_id != ledger.session_id {
        return;
    }
    let index = SpeakerIndex::new(ledger, speakers);
    let mut covered = HashMap::new();
    for note in notes.notes.iter_mut().filter(|n| mentions_placeholder(n)) {
        let basis = std::sync::Arc::clone(&note.basis);
        let covered = covered
            .entry(std::sync::Arc::as_ptr(&basis))
            .or_insert_with(|| Covered::new(&basis, ledger));
        let Ok(covered) = covered else {
            continue;
        };
        let written_ms = note.updated_at_ms;
        let texts = [&mut note.title, &mut note.body]
            .into_iter()
            .chain(note.tags.iter_mut())
            .chain(note.blocks.iter_mut().map(|block| &mut block.text));
        for text in texts {
            let mut named = String::new();
            let mut copied = 0;
            for (range, verdict) in index.judge(text, covered, written_ms) {
                if let Ok(name) = verdict {
                    named.push_str(&text[copied..range.start]);
                    named.push_str(name);
                    copied = range.end;
                }
            }
            if copied > 0 {
                named.push_str(&text[copied..]);
                *text = named;
            }
        }
    }
}

/// Whether [`resolve_note_speakers`] could change anything.
pub(crate) fn can_resolve(notes: &MaterializedNotes, speakers: &SpeakerTimeline) -> bool {
    notes.session_id == speakers.session_id
        && speakers.latest_spans.iter().any(|s| s.identity.is_some())
        && notes.notes.iter().any(mentions_placeholder)
}

fn mentions_placeholder(note: &MaterializedNote) -> bool {
    [&note.title, &note.body]
        .into_iter()
        .chain(&note.tags)
        .chain(note.blocks.iter().map(|block| &block.text))
        .any(|text| text.contains(PREFIX))
}

/// The exact transcript revisions a basis pins, the compacted prefix included.
struct Covered {
    span_ids: Vec<String>,
    until: f64,
    speech: Speech,
}

impl Covered {
    fn new(basis: &ProjectionBasis, ledger: &TranscriptLedger) -> Result<Self, Left> {
        let events = basis.resolve_covered_events(&ledger.latest_spans);
        if events.is_empty() || events.len() != basis.covered_span_count() {
            return Err(Left::BasisRevised);
        }
        let mut speech = Speech::default();
        let mut until = f64::NEG_INFINITY;
        for event in &events {
            speech.merge(&Speech::of(&event.text));
            until = until.max(event.end_time);
        }
        Ok(Self {
            span_ids: events.into_iter().map(|event| event.span_id).collect(),
            until,
            speech,
        })
    }
}

/// A transcript id a displaying span cited, with that span's source.
type CitedId<'a> = (Option<&'a str>, &'a str);

/// A displayed label and the cluster that displayed it.
type LabelOf<'a> = (&'a str, &'a ClusterRef);

/// What one transcript event has displayed, and whose it is now.
struct EventSpeakers<'a> {
    inline: Option<&'a str>,
    displayed: Vec<LabelOf<'a>>,
    current: Option<ClusterRef>,
}

struct SpeakerIndex<'a> {
    labels: &'a DisplayedLabels,
    spoken: &'a SpokenWords,
    events: HashMap<&'a str, EventSpeakers<'a>>,
    /// The one name a user confirmed for every span of the cluster.
    names: BTreeMap<ClusterRef, Option<&'a str>>,
}

impl<'a> SpeakerIndex<'a> {
    fn new(ledger: &'a TranscriptLedger, speakers: &'a SpeakerTimeline) -> Self {
        let labels = &speakers.displayed_labels;
        let mut names: BTreeMap<ClusterRef, Option<&'a str>> = BTreeMap::new();
        for span in &speakers.latest_spans {
            if let Some(origin) = ClusterRef::origin(span) {
                let name = span
                    .identity
                    .as_ref()
                    .filter(|s| {
                        matches!(s.state, BindingState::Bound | BindingState::UserConfirmed)
                    })
                    .and(span.speaker_label.as_deref());
                names
                    .entry(origin)
                    .and_modify(|known| *known = known.filter(|known| Some(*known) == name))
                    .or_insert(name);
            }
        }
        let mut by_key: HashMap<CitedId<'_>, Vec<LabelOf<'a>>> = HashMap::new();
        for (label, origins) in &labels.placeholders {
            for (origin, displayed) in origins {
                for (source, id) in &displayed.cited {
                    by_key
                        .entry((source.as_deref(), id.as_str()))
                        .or_default()
                        .push((label.as_str(), origin));
                }
            }
        }
        let winners = speaker_attribution_index(speakers);
        let events = ledger
            .latest_spans
            .iter()
            .map(|event| {
                let mut displayed = Vec::new();
                for key in candidate_keys(event.transcript_segment_id.as_deref(), &event.span_id) {
                    for source in [None, Some(event.source_id.as_str())] {
                        if let Some(shown) = by_key.get(&(source, key.as_str())) {
                            displayed.extend(shown.iter().copied());
                        }
                    }
                }
                let current = resolve_speaker(
                    &event.source_id,
                    event.transcript_segment_id.as_deref(),
                    &event.span_id,
                    &winners,
                )
                .and_then(ClusterRef::origin);
                let speakers = EventSpeakers {
                    inline: event.speaker_label.as_deref().map(str::trim),
                    displayed,
                    current,
                };
                (event.span_id.as_str(), speakers)
            })
            .collect();
        Self {
            labels,
            spoken: &ledger.spoken_words,
            events,
            names,
        }
    }

    /// Every reference in `text` that could be a placeholder, with the name to
    /// show or the reason its words stay.
    fn judge(
        &self,
        text: &str,
        covered: &Covered,
        written_ms: u64,
    ) -> Vec<(Range<usize>, Result<&'a str, Left>)> {
        let code = code_start(text);
        text.match_indices(PREFIX)
            .filter(|(start, _)| !text[..*start].chars().next_back().is_some_and(is_word))
            .map(|(start, _)| {
                let rest = &text[start..];
                let label = self
                    .labels
                    .placeholders
                    .keys()
                    .filter(|label| {
                        rest.strip_prefix(label.as_str())
                            .is_some_and(|after| !after.starts_with(is_word))
                    })
                    .max_by_key(|label| label.len());
                let Some(label) = label else {
                    return (start..start + PREFIX.len(), Err(Left::NotDisplayed));
                };
                let range = start..start + label.len();
                let verdict = if start >= code || in_indented_code(text, start) {
                    Err(Left::Code)
                } else if !stands_before(&text[..start]) || !stands_after(&text[range.end..]) {
                    Err(Left::Context)
                } else if near_a_number(&text[..start], &text[range.end..]) {
                    Err(Left::List)
                } else {
                    self.name(label, covered, written_ms)
                };
                (range, verdict)
            })
            .collect()
    }

    /// The name of the one speaker `label` can mean in a note that covers
    /// `covered` and was written at `written_ms`.
    fn name(&self, label: &str, covered: &Covered, written_ms: u64) -> Result<&'a str, Left> {
        let origins = self
            .labels
            .placeholders
            .get(label)
            .ok_or(Left::NotDisplayed)?;
        let mut speaker: Option<&ClusterRef> = None;
        let mut is = |origin: &'a ClusterRef| *speaker.get_or_insert(origin) == origin;
        for event in covered
            .span_ids
            .iter()
            .filter_map(|id| self.events.get(id.as_str()))
        {
            for (_, origin) in event.displayed.iter().filter(|(shown, _)| *shown == label) {
                if !is(origin) {
                    return Err(Left::Shared);
                }
                if event.current.as_ref() != Some(origin) {
                    return Err(Left::Corrected);
                }
            }
            if event.inline == Some(label) {
                let current = event
                    .current
                    .as_ref()
                    .and_then(|current| origins.get_key_value(current));
                if !current.is_some_and(|(origin, _)| is(origin)) {
                    return Err(Left::Shared);
                }
            }
        }
        // Another cluster that displayed the label by then counts even if the
        // transcript it cited is not covered.
        for (origin, displayed) in origins {
            if (displayed.first_start <= covered.until || displayed.first_received_ms <= written_ms)
                && speaker.is_some_and(|speaker| speaker != origin)
            {
                return Err(Left::Shared);
            }
        }
        let speaker = speaker.ok_or(Left::NotDisplayed)?;
        let quoted = label.to_lowercase();
        if self.labels.names.iter().any(|name| name.contains(&quoted)) {
            return Err(Left::InAName);
        }
        let mut speech = covered.speech.clone();
        for (start, received_ms, said) in &self.spoken.0 {
            if *start <= covered.until || *received_ms <= written_ms {
                speech.merge(said);
            }
        }
        if speech.says(label) {
            return Err(Left::Spoken);
        }
        self.names
            .get(speaker)
            .copied()
            .flatten()
            .ok_or(Left::Unnamed)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The words of `text`: runs of letters and runs of digits. `GPT4` is two.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut rest = 0;
    std::iter::from_fn(move || {
        let start = rest + text[rest..].find(char::is_alphanumeric)?;
        let numeric = text[start..].starts_with(char::is_numeric);
        let end = text[start..]
            .find(|c: char| !c.is_alphanumeric() || c.is_numeric() != numeric)
            .map_or(text.len(), |len| start + len);
        rest = end;
        Some((start, &text[start..end]))
    })
}

fn is_number(word: &str) -> bool {
    const NUMBERS: [&str; 30] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
        "thirty",
        "forty",
        "fifty",
        "sixty",
        "seventy",
        "eighty",
        "ninety",
        "hundred",
        "thousand",
    ];
    word.starts_with(char::is_numeric) || NUMBERS.contains(&word.to_lowercase().as_str())
}

fn is_ordinal(word: &str) -> bool {
    const ORDINALS: [&str; 10] = [
        "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
        "tenth",
    ];
    ORDINALS.contains(&word)
}

/// Where code may start: the first backtick, `~~~` or code tag. Where it ends
/// is not guessed.
fn code_start(text: &str) -> usize {
    ["`", "~~~", "<code", "<pre", "<CODE", "<PRE"]
        .iter()
        .filter_map(|mark| text.find(mark))
        .min()
        .unwrap_or(text.len())
}

fn in_indented_code(text: &str, at: usize) -> bool {
    let line = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
    text[line..at].starts_with("    ") || text[line..at].starts_with('\t')
}

/// Whether what comes before cannot make the label part of a longer name or a
/// quotation: the start of a line or list item, punctuation, or a word that no
/// name starts with, outside open quotation marks.
fn stands_before(before: &str) -> bool {
    // Words that introduce a label or a noun rather than refer to a speaker.
    const INTRODUCE: [&str; 40] = [
        "the", "a", "an", "this", "that", "these", "those", "each", "every", "any", "no",
        "another", "my", "our", "your", "his", "her", "their", "its", "called", "named",
        "labelled", "labeled", "titled", "dubbed", "tagged", "as", "like", "keynote", "guest",
        "panel", "main", "lead", "first", "second", "next", "last", "other", "speaker", "speakers",
    ];
    const START_A_SENTENCE: [&str; 24] = [
        "after", "although", "and", "because", "before", "both", "but", "by", "for", "from",
        "here", "how", "if", "in", "later", "now", "since", "so", "then", "though", "when",
        "while", "why", "with",
    ];
    let line = before.rsplit('\n').next().unwrap_or_default();
    let open = |start: char, end: char| line.matches(start).count() > line.matches(end).count();
    if line.matches('"').count() % 2 == 1
        || [
            ('\u{201c}', '\u{201d}'),
            ('\u{2018}', '\u{2019}'),
            ('\u{ab}', '\u{bb}'),
        ]
        .iter()
        .any(|(start, end)| open(*start, *end))
    {
        return false;
    }
    let line = line.trim_end_matches('*');
    if line.is_empty() || line.ends_with('(') {
        return true;
    }
    if !line.ends_with(' ') {
        return false;
    }
    let token = line.split_whitespace().next_back().unwrap_or_default();
    if token.is_empty() || token.ends_with(['.', ',', ';', ':', '!', '?', ')']) {
        return true;
    }
    if line.trim() == token
        && (["-", "*", "+", "•", "–"].contains(&token) || token.bytes().all(|b| b == b'#'))
    {
        return true;
    }
    let word = token.trim_start_matches(['(', '*']);
    if word.is_empty() || !word.chars().all(char::is_alphabetic) {
        return false;
    }
    let lower = word.to_lowercase();
    if INTRODUCE.contains(&lower.as_str()) {
        return false;
    }
    word.chars().all(char::is_lowercase) || START_A_SENTENCE.contains(&lower.as_str())
}

/// The text after a possessive ending. `Speaker 1's point` is the point of the
/// same person under any name, so the ending does not change who is meant.
fn after_possessive(after: &str) -> &str {
    ["'s", "\u{2019}s"]
        .iter()
        .find_map(|ending| after.strip_prefix(ending))
        .filter(|rest| !rest.starts_with(is_word))
        .unwrap_or(after)
}

/// Whether what comes after cannot make the label part of something longer:
/// the end of the text or the line, punctuation that closes, or a word in lower
/// case.
fn stands_after(after: &str) -> bool {
    let closes = |c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | '*');
    let after = after_possessive(after);
    let rest = after.trim_start_matches(closes);
    if rest.is_empty() || rest.starts_with(['\n', '\r']) {
        return true;
    }
    if !rest.starts_with(' ') {
        return false;
    }
    if after[..after.len() - rest.len()].contains(['.', '!', '?', ':', ';', ',', ')']) {
        return true;
    }
    let rest = rest.trim_start_matches(' ').trim_start_matches('*');
    if rest.is_empty() || rest.starts_with(['\n', '\r', '(']) {
        return true;
    }
    let word = &rest[..rest.find(|c| !is_word(c)).unwrap_or(rest.len())];
    !word.is_empty() && word.chars().all(char::is_lowercase)
}

/// Whether a number, or a single capital letter, stands near the label and so
/// could be a second speaker (`Speaker 1 and 2`, `Speaker 1 as well as 2`).
/// Looks two words back and four words on, across any language, punctuation or
/// line. The token of another whole `Speaker <token>` is not such a number.
fn near_a_number(before: &str, after: &str) -> bool {
    let stray_at = |words: &[&str], i: usize| {
        let word = words[i];
        (is_number(word) || (word.len() == 1 && word.bytes().all(|b| b.is_ascii_uppercase())))
            && (i == 0 || words[i - 1] != "Speaker")
    };
    let back: Vec<&str> = words(before).map(|(_, word)| word).collect();
    let mut on: Vec<&str> = Vec::new();
    let mut counted = 0;
    for (_, word) in words(after_possessive(after)) {
        if counted == 4 {
            break;
        }
        if on.last() != Some(&"Speaker") {
            counted += 1;
        }
        on.push(word);
    }
    (back.len().saturating_sub(2)..back.len()).any(|i| stray_at(&back, i))
        || (0..on.len()).any(|i| stray_at(&on, i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ManualEdit;
    use crate::projections::{NoteBlock, ProjectionProvenance, ROLLING_SUMMARY_HOT_WINDOW_TURNS};
    use crate::timeline::test_support::{anonymous_turn, rename};
    use std::sync::Arc;

    const SESSION: &str = "session";

    /// A session of final turns, `(source, speaker, text)`, two seconds apart.
    pub(super) struct Session {
        pub(super) events: Vec<crate::projections::TranscriptEvent>,
        /// Transcript revisions that land after every note.
        revisions: Vec<crate::projections::TranscriptEvent>,
        spans: Vec<DiarizationSpanRevision>,
        pub(super) speakers: SpeakerTimeline,
    }

    impl Session {
        pub(super) fn new(turns: &[(&str, &str, &str)]) -> Self {
            let (events, spans): (Vec<_>, Vec<_>) = turns
                .iter()
                .enumerate()
                .map(|(n, (source, speaker, text))| {
                    let (mut event, _, mut span) =
                        anonymous_turn(&format!("turn-{n}"), source, 2.0 * n as f64);
                    event.text = text.to_string();
                    event.speaker_id = Some(speaker.to_string());
                    event.speaker_label = Some(format!("Speaker {speaker}"));
                    span.speaker_id = event.speaker_id.clone();
                    span.speaker_label = event.speaker_label.clone();
                    (event, span)
                })
                .unzip();
            let speakers = SpeakerTimeline::replay(SESSION, spans.clone()).unwrap();
            Self {
                events,
                revisions: vec![],
                spans,
                speakers,
            }
        }

        pub(super) fn two_speakers() -> Self {
            Self::new(&[("system", "1", "Welcome."), ("system", "2", "Thanks.")])
        }

        pub(super) fn both_named() -> Self {
            let mut session = Self::two_speakers();
            session.rename(0, "E1 Host");
            session.rename(1, "E1 Guest");
            session
        }

        pub(super) fn rename(&mut self, turn: usize, name: &str) {
            rename(&mut self.speakers, &self.spans[turn], name);
        }

        fn edit(&mut self, turn: usize, edit: ManualEdit) {
            let batch = crate::identity::manual_batch(
                &self.speakers,
                &ClusterRef::origin(&self.spans[turn]).unwrap(),
                edit,
                1_700_000_000_900,
                || Ok(self.spans[turn].speaker_label.clone().unwrap()),
            )
            .unwrap();
            self.speakers.apply_batch(&batch).unwrap();
        }

        /// The provider moves a turn to another speaker.
        pub(super) fn correct(&mut self, turn: usize, speaker: &str) {
            let old = self
                .speakers
                .latest_spans
                .iter()
                .find(|span| span.span_id == self.spans[turn].span_id)
                .unwrap()
                .clone();
            let mut corrected = old.clone();
            corrected.revision_number += 1;
            corrected.supersedes = Some(format!("{}@rev{}", old.span_id, old.revision_number));
            corrected.speaker_id = Some(speaker.to_string());
            corrected.speaker_label = Some(format!("Speaker {speaker}"));
            corrected.identity = None;
            self.speakers.apply_event(corrected).unwrap();
        }

        /// The recognizer revises a turn's words.
        pub(super) fn revise(&mut self, turn: usize, text: &str) {
            let mut revision = self.events[turn].clone();
            revision.revision_number += 1;
            revision.supersedes = Some(format!("{}@rev1", revision.span_id));
            revision.text = text.to_string();
            self.revisions.push(revision);
        }

        /// A note whose basis covers the first `covered` turns.
        fn note(&self, covered: usize, body: &str) -> MaterializedNote {
            self.note_over(&self.events[..covered], body)
        }

        fn note_over(
            &self,
            events: &[crate::projections::TranscriptEvent],
            body: &str,
        ) -> MaterializedNote {
            MaterializedNote {
                id: "note".to_string(),
                title: String::new(),
                body: body.to_string(),
                tags: vec![],
                blocks: vec![],
                valid_from_ms: 0,
                valid_until_ms: None,
                updated_by_sequence: 1,
                updated_at_ms: 1,
                basis: Arc::new(crate::projections::ProjectionBasis::from_transcript_events(
                    events,
                )),
                provenance: ProjectionProvenance {
                    provider: "test".to_string(),
                    model: "test".to_string(),
                    prompt_id: "test".to_string(),
                    route_id: None,
                    model_source: crate::llm::route::ModelIdentitySource::Requested,
                    model_placement: None,
                },
                evidence: None,
                heading_level: None,
            }
        }

        pub(super) fn ledger(&self) -> TranscriptLedger {
            let events = self.events.iter().chain(&self.revisions).cloned();
            TranscriptLedger::replay(SESSION, events).unwrap()
        }

        fn resolve(&self, note: MaterializedNote) -> MaterializedNote {
            let mut notes = MaterializedNotes::new(SESSION);
            notes.notes.push(note);
            resolve_note_speakers(&mut notes, &self.ledger(), &self.speakers);
            notes.notes.pop().unwrap()
        }

        fn body(&self, covered: usize, body: &str) -> String {
            self.resolve(self.note(covered, body)).body
        }

        /// The body of a note that covers the whole session.
        fn read(&self, body: &str) -> String {
            self.body(self.events.len(), body)
        }
    }

    #[test]
    fn every_rename_resolves_from_the_stored_words_and_clusters_never_swap() {
        let mut session = Session::two_speakers();
        let stored = "Speaker 1 asked, Speaker 2 answered Speaker 1.";
        assert_eq!(session.read(stored), stored);
        session.rename(0, "E1 Host");
        assert_eq!(
            session.read(stored),
            "E1 Host asked, Speaker 2 answered E1 Host."
        );
        session.rename(1, "E1 Guest");
        assert_eq!(
            session.read(stored),
            "E1 Host asked, E1 Guest answered E1 Host."
        );
        // The two names change places, through a third.
        session.rename(0, "E1 Third");
        session.rename(1, "E1 Host");
        session.rename(0, "E1 Guest");
        assert_eq!(
            session.read(stored),
            "E1 Guest asked, E1 Host answered E1 Guest."
        );
        session.edit(0, ManualEdit::Unbind);
        assert_eq!(
            session.read(stored),
            "Speaker 1 asked, E1 Host answered Speaker 1."
        );
        session.rename(0, "E1 Again");
        assert_eq!(
            session.read(stored),
            "E1 Again asked, E1 Host answered E1 Again."
        );
    }

    #[test]
    fn a_replayed_speaker_log_resolves_the_same_names() {
        let mut session = Session::two_speakers();
        let mut log = session.spans.clone();
        for name in ["E1 Host", "E1 Anchor"] {
            log.extend(rename(&mut session.speakers, &session.spans[0], name).revisions);
        }
        session.speakers = SpeakerTimeline::replay(SESSION, log).unwrap();
        assert_eq!(
            session.read("Speaker 1, then Speaker 2"),
            "E1 Anchor, then Speaker 2"
        );
    }

    #[test]
    fn a_merge_names_both_placeholders() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        let into = ClusterRef::origin(&session.spans[0]).unwrap();
        session.edit(1, ManualEdit::Merge(into));
        assert_eq!(session.read("Speaker 2 (Speaker 1)"), "E1 Host (E1 Host)");
    }

    #[test]
    fn every_text_of_a_note_is_named_and_nothing_else_changes() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        let mut note = session.note(2, "Speaker 1 agreed.");
        note.title = "Speaker 1's plan".to_string();
        note.tags = vec!["Speaker 1".to_string(), "plan".to_string()];
        note.blocks = vec![NoteBlock {
            block_id: MaterializedNote::BODY_BLOCK_ID.to_string(),
            text: note.body.clone(),
            valid_from_ms: 1,
            valid_until_ms: None,
        }];
        let mut expected = note.clone();
        expected.title = "E1 Host's plan".to_string();
        expected.body = "E1 Host agreed.".to_string();
        expected.tags[0] = "E1 Host".to_string();
        expected.blocks[0].text = expected.body.clone();
        assert!(session.resolve(note) == expected);
    }

    #[test]
    fn a_reference_that_stands_alone_is_named() {
        let session = Session::both_named();
        for stored in [
            "Speaker 1",
            "Speaker 1 agreed.",
            "Speaker 1's plan; Speaker 1\u{2019}s plan",
            "**Speaker 1:** hi",
            "**Speaker 1** agreed (Speaker 1).",
            "- Speaker 1: hi\n- Speaker 1, then.\n  * *Speaker 1* left",
            "## Speaker 1\nDecided by Speaker 1.",
            "When Speaker 1 spoke, everyone asked Speaker 1 why",
            "\u{d}\nSpeaker 1\r\nagreed",
        ] {
            let named = stored.replace("Speaker 1", "E1 Host");
            assert_eq!(session.read(stored), named);
        }
        assert_eq!(
            session.read("Speaker 1 and Speaker 2 met, so Speaker 2 asked."),
            "E1 Host and E1 Guest met, so E1 Guest asked."
        );
    }

    /// F3: the label, whole, and nothing longer.
    #[test]
    fn part_of_a_longer_name_or_token_is_left_alone() {
        let session = Session::both_named();
        for left in [
            "E1 Speaker 2",
            "E1 Speaker 2 agreed",
            "Keynote Speaker 2 agreed",
            "keynote Speaker 2 agreed",
            "the Speaker 2 slot",
            "called Speaker 2",
            "Speaker 2 Award",
            "Speaker 2-led",
            "Speaker 2_x",
            "_Speaker 2_ agreed",
            "E1 **Speaker 2**",
            "Speaker 20 spoke",
            "Speaker 3 spoke",
            "Speaker 1st",
            "Loudspeaker 1, speaker 1, SPEAKER 1",
            "KeynoteSpeaker 1",
            "\u{628}\u{639}\u{62f} Speaker 1",
            "\"Speaker 1\" on the badge",
            "\"then Speaker 1 spoke\"",
            "\u{201c}then Speaker 1 spoke\u{201d}",
            "> Speaker 1",
            "#Speaker 1",
            "[Speaker 1](x)",
            "/Speaker 1",
            "Speaker  1",
            "Speaker",
            "Speaker ",
            "Speaker \u{e9}",
        ] {
            assert_eq!(session.read(left), left);
        }
    }

    /// F3: a name the user chose is never a placeholder, whatever its shape.
    #[test]
    fn a_user_chosen_name_is_never_a_placeholder() {
        let mut session = Session::two_speakers();
        session.rename(0, "Speaker E1");
        session.rename(0, "E1 Host");
        assert_eq!(session.read("Speaker E1 agreed."), "Speaker E1 agreed.");
        assert_eq!(session.read("Speaker 1 agreed."), "E1 Host agreed.");
        // An earlier name is prose.
        assert_eq!(session.read("E1 Host agreed."), "E1 Host agreed.");
        // And a name that contains the placeholder makes it uncertain.
        session.rename(1, "E1 Speaker 1");
        session.rename(1, "E1 Guest");
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
        assert_eq!(session.read("Speaker 2 agreed."), "E1 Guest agreed.");
    }

    /// F3: a lane the app never displayed is not consumed.
    #[test]
    fn a_lane_that_was_never_displayed_is_left_alone() {
        let session = Session::both_named();
        for lane in [hex::encode("system"), hex::encode("mic"), "00:12".into()] {
            let left = format!("Speaker 1 [{lane}] agreed.");
            assert_eq!(session.read(&left), left);
        }
    }

    #[test]
    fn a_displayed_lane_label_resolves_whole_and_never_bare() {
        let mut session = Session::two_speakers();
        for (n, span) in session.spans.iter_mut().enumerate() {
            let (id, label) = crate::identity::local_cluster_key("system", n as u32);
            session.events[n].speaker_id = Some(id.clone());
            session.events[n].speaker_label = Some(label.clone());
            span.speaker_id = Some(id);
            span.speaker_label = Some(label);
        }
        session.speakers = SpeakerTimeline::replay(SESSION, session.spans.clone()).unwrap();
        session.rename(0, "E1 Host");
        let full = session.spans[0].speaker_label.clone().unwrap();
        assert_eq!(session.read(&format!("{full} agreed.")), "E1 Host agreed.");
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
    }

    #[test]
    fn letter_placeholders_resolve() {
        let mut session = Session::new(&[("system", "A", "Welcome."), ("system", "B", "Thanks.")]);
        session.rename(1, "E1 Guest");
        assert_eq!(
            session.read("Speaker A asked. Speaker B answered."),
            "Speaker A asked. E1 Guest answered."
        );
        assert_eq!(session.read("Speaker B and A"), "Speaker B and A");
    }

    /// F4: code, and everything after it may have started.
    #[test]
    fn code_is_left_alone() {
        let session = Session::both_named();
        for left in [
            "`Speaker 1`",
            "Set `label = Speaker 1 agreed` there",
            "```\nSpeaker 1\n```",
            "~~~\nSpeaker 1\n~~~",
            "    Speaker 1 agreed",
            "\tSpeaker 1 agreed",
            "<pre>\nSpeaker 1\n</pre>",
            "<code>\nSpeaker 1\n</code>",
        ] {
            assert_eq!(session.read(left), left);
        }
        assert_eq!(
            session.read("Speaker 1 wrote `x`.\nSpeaker 1 left."),
            "E1 Host wrote `x`.\nSpeaker 1 left."
        );
    }

    /// F4: a number near the label, whatever joins them.
    #[test]
    fn lists_and_ranges_are_left_alone() {
        let session = Session::both_named();
        for left in [
            "Speaker 1 and 2 agreed",
            "Speaker 1 AND 2 agreed",
            "Speaker 1 & 2",
            "Speaker 1 / 2",
            "Speaker 1 /2",
            "Speaker 1  /  2",
            "Speaker 1/2",
            "Speaker 1-3",
            "Speaker 1 to 3",
            "Speaker 1.5",
            "Speaker 1:30",
            "Speaker 1, 2, and the rest",
            "Speaker 1 y 2",
            "Speaker 1 und 2",
            "Speaker 1 \u{438} 2",
            "Speaker 1 \u{648} 2",
            "Speaker 1 \u{648}2",
            "Speaker 1 \u{200f}\u{648} \u{662}",
            "Speaker 1 and \u{ff12}",
            "Speaker 1 and two agreed",
            "Speaker 1 as well as 2",
            "Speaker 1 and\n2",
            "Speaker 1's and 2's points",
            "Speakers 2 and Speaker 1",
            "Speaker 1 and B",
        ] {
            assert_eq!(session.read(left), left);
        }
    }

    /// F2: the words were said, so a note may quote them.
    #[test]
    fn words_somebody_said_are_never_a_reference() {
        for said in [
            vec!["The next one is speaker 1."],
            vec!["Please welcome Speaker One!"],
            vec!["That is speaker number one, I think."],
            vec!["The winner is speaker eleven."],
            vec!["The winner is speaker twenty one."],
            vec!["The first speaker is late."],
            vec!["Please ask speaker", "one about it."],
            vec!["Please ask speaker number", "Yes.", "one about it."],
        ] {
            let mut turns = vec![("system", "1", "Welcome."), ("system", "2", "Thanks.")];
            turns.extend(said.iter().map(|text| ("system", "1", *text)));
            let mut session = Session::new(&turns);
            session.rename(0, "E1 Host");
            session.rename(1, "E1 Guest");
            for left in ["Speaker 1 agreed.", "Speaker 2 agreed."] {
                assert_eq!(session.read(left), left, "{said:?}");
            }
            assert_eq!(
                session.body(2, "Speaker 1 agreed."),
                "E1 Host agreed.",
                "a note written before the words were said cannot quote them"
            );
        }
        let mut session = Session::new(&[
            (
                "system",
                "1",
                "The speaker was good, and the speakers list is long.",
            ),
            ("system", "2", "One thing first."),
        ]);
        session.rename(0, "E1 Host");
        assert_eq!(session.read("Speaker 1 agreed."), "E1 Host agreed.");
    }

    /// F2: the note is pinned to the revision that said it.
    #[test]
    fn a_quotation_whose_speech_was_revised_away_is_left_alone() {
        let mut session = Session::new(&[
            ("system", "1", "Welcome."),
            ("system", "2", "Thanks, Speaker 1."),
        ]);
        session.rename(0, "E1 Host");
        session.revise(1, "Thanks, everyone.");
        let quoted = "Quoted: Speaker 1";
        assert_eq!(session.read(quoted), quoted);
        // A later note can carry the words over from that one.
        let mut pinned = session.events.clone();
        pinned[1] = session.revisions[0].clone();
        let carried = session.note_over(&pinned, quoted);
        assert_eq!(session.resolve(carried).body, quoted);
    }

    /// F2: any pinned revision that can no longer be read makes it uncertain.
    #[test]
    fn a_note_pinned_to_a_revised_turn_is_left_alone() {
        let mut session = Session::both_named();
        session.revise(1, "Thank you.");
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
        assert_eq!(session.body(1, "Speaker 1 agreed."), "E1 Host agreed.");
    }

    /// F2: the compacted prefix counts as pinned.
    #[test]
    fn the_compacted_prefix_is_read_too() {
        let long = |first: &'static str| {
            let mut turns = vec![("system", "1", first)];
            turns.resize(
                ROLLING_SUMMARY_HOT_WINDOW_TURNS + 3,
                ("system", "2", "Thanks."),
            );
            let mut session = Session::new(&turns);
            session.rename(0, "E1 Host");
            session
        };
        let reference = "Speaker 1 agreed.";
        let mut session = long("Welcome.");
        assert!(
            session
                .note(session.events.len(), "")
                .basis
                .covered_prefix
                .is_some()
        );
        assert_eq!(session.read(reference), "E1 Host agreed.");
        session.revise(0, "Welcome all.");
        assert_eq!(session.read(reference), reference);
        assert_eq!(long("Ask speaker one.").read(reference), reference);
        let mut session = long("Ask speaker one.");
        session.revise(0, "Ask someone.");
        assert_eq!(session.read(reference), reference);
    }

    /// F1: one source's first turn is corrected, so its cluster now starts
    /// after the note. The note still read both.
    #[test]
    fn a_correction_never_gives_a_note_another_sources_name() {
        let mut session = Session::new(&[
            ("mic", "1", "Welcome."),
            ("system", "1", "Thanks."),
            ("mic", "1", "So."),
        ]);
        session.rename(1, "E1 Guest");
        let reference = "Speaker 1 agreed.";
        assert_eq!(session.body(2, reference), reference);
        session.correct(0, "2");
        assert_eq!(session.body(2, reference), reference);
        session.rename(2, "E1 Host");
        assert_eq!(session.body(2, reference), reference);
    }

    /// F1: the only turn a note can mean now belongs to somebody else.
    #[test]
    fn a_corrected_turn_leaves_its_placeholder_alone() {
        let mut session = Session::new(&[
            ("system", "1", "Welcome."),
            ("system", "1", "Thanks."),
            ("system", "2", "Sure."),
        ]);
        session.rename(0, "E1 Host");
        assert_eq!(session.read("Speaker 1 asked."), "E1 Host asked.");
        session.correct(1, "2");
        assert_eq!(session.read("Speaker 1 asked."), "Speaker 1 asked.");
        assert_eq!(session.body(1, "Speaker 1 asked."), "E1 Host asked.");
        session.rename(2, "E1 Guest");
        assert_eq!(session.read("Speaker 2 asked."), "E1 Guest asked.");
    }

    #[test]
    fn a_placeholder_two_speakers_share_is_left_alone() {
        let mut session = Session::new(&[("mic", "1", "Welcome."), ("system", "1", "Thanks.")]);
        session.rename(0, "E1 Host");
        session.rename(1, "E1 Guest");
        let reference = "Speaker 1 agreed.";
        assert_eq!(session.read(reference), reference);
        assert_eq!(
            session.body(1, reference),
            "E1 Host agreed.",
            "only one speaker had the placeholder when this note was written"
        );
        let mut late = session.note(1, reference);
        late.updated_at_ms = 1_700_000_000_000;
        assert_eq!(
            session.resolve(late).body,
            reference,
            "the other speaker had displayed it by then"
        );
    }

    #[test]
    fn a_placeholder_no_cluster_accounts_for_is_left_alone() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        let (mut stray, _, _) = anonymous_turn("turn-9", "mic", 9.0);
        stray.speaker_id = Some("9".to_string());
        session.events.push(stray);
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
        assert_eq!(session.body(2, "Speaker 1 agreed."), "E1 Host agreed.");
    }

    #[test]
    fn a_note_or_session_that_cannot_be_placed_is_left_alone() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        assert_eq!(session.body(0, "Speaker 1 agreed."), "Speaker 1 agreed.");
        let note = session.note(2, "Speaker 1 agreed.");
        let mut elsewhere = Session::new(&[("mic", "1", "Other.")]);
        elsewhere.rename(0, "E1 Other");
        assert_eq!(elsewhere.resolve(note).body, "Speaker 1 agreed.");

        let mut notes = MaterializedNotes::new("another session");
        notes.notes.push(session.note(2, "Speaker 1 agreed."));
        resolve_note_speakers(&mut notes, &session.ledger(), &session.speakers);
        assert_eq!(notes.notes[0].body, "Speaker 1 agreed.");
    }
}

/// What the conservative rule costs, on made-up note sentences.
#[cfg(test)]
mod cost {
    use super::tests::Session;
    use super::*;

    /// Judge every reference of `texts` in a note that covers the session.
    fn tally(session: &Session, texts: &[&str]) -> (usize, BTreeMap<Left, usize>) {
        let ledger = session.ledger();
        let index = SpeakerIndex::new(&ledger, &session.speakers);
        let basis = ProjectionBasis::from_transcript_events(&session.events);
        let covered = Covered::new(&basis, &ledger);
        let mut resolved = 0;
        let mut left = BTreeMap::new();
        for text in texts {
            let verdicts = match &covered {
                Ok(covered) => index.judge(text, covered, 1),
                Err(reason) => text
                    .match_indices(PREFIX)
                    .map(|(at, _)| (at..at, Err(*reason)))
                    .collect(),
            };
            for (_, verdict) in verdicts {
                match verdict {
                    Ok(_) => resolved += 1,
                    Err(reason) => *left.entry(reason).or_insert(0) += 1,
                }
            }
        }
        (resolved, left)
    }

    /// Thirty ordinary sentences of generated notes, every reference of which
    /// a person would read as the speaker.
    const ORDINARY: [&str; 30] = [
        "Speaker 1 introduced the topic.",
        "Speaker 2 disagreed with the estimate.",
        "Speaker 1 asked Speaker 2 about the schedule.",
        "According to Speaker 2, the plan is late.",
        "Speaker 1's view: ship it early.",
        "**Speaker 2:** the budget is fixed.",
        "- Speaker 1 will write it up.",
        "- Owner: Speaker 2",
        "Action item for Speaker 1.",
        "Speaker 1 and Speaker 2 agreed to wait.",
        "Speaker 2 thinks models need better memory.",
        "Speaker 1 (host) opened the session.",
        "The question came from Speaker 1.",
        "Both Speaker 1 and Speaker 2 want more data.",
        "When Speaker 2 objected, Speaker 1 moved on.",
        "Speaker 2 described a failed experiment.",
        "Discussion between Speaker 1 and Speaker 2",
        "Decision by Speaker 2: no change.",
        "However, Speaker 1 was not convinced.",
        "Speaker 2 said it takes a decade.",
        "Speaker 2 expects progress within 10 years.",
        "Speaker 1 cited three reasons.",
        "In 2024 Speaker 2 left the team.",
        "1. Speaker 1 to share the draft.",
        "Speaker 2 Explains Why Agents Fail",
        "Question From Speaker 1",
        "Speaker 1 — opening remarks",
        "Speaker 2 trained GPT-2 from scratch.",
        "The Speaker 1 segment ran long.",
        "Speaker 1 uses `cargo`; Speaker 2 does not.",
    ];

    #[test]
    fn ordinary_sentences_are_mostly_named() {
        let (resolved, left) = tally(&Session::both_named(), &ORDINARY);
        let expected = BTreeMap::from([(Left::Code, 1), (Left::List, 4), (Left::Context, 4)]);
        assert_eq!((resolved, left), (27, expected));
    }

    /// One case per session-wide reason: it leaves every sentence alone.
    #[test]
    fn a_session_wide_doubt_leaves_every_reference_alone() {
        let one = ["Speaker 1 agreed."];
        let left = |session: Session| tally(&session, &one).1.into_keys().next();
        let mut session = Session::both_named();
        session.revise(0, "Hello.");
        assert_eq!(left(session), Some(Left::BasisRevised));
        assert_eq!(left(Session::two_speakers()), Some(Left::Unnamed));
        let mut session = Session::new(&[("mic", "1", "Hi."), ("system", "1", "Hi.")]);
        session.rename(0, "E1 Host");
        assert_eq!(left(session), Some(Left::Shared));
        let mut session = Session::new(&[("system", "1", "Hi."), ("system", "1", "Hi.")]);
        session.rename(0, "E1 Host");
        session.correct(1, "2");
        assert_eq!(left(session), Some(Left::Corrected));
        let mut session = Session::both_named();
        session.rename(1, "E1 Speaker 1");
        assert_eq!(left(session), Some(Left::InAName));
        let mut session = Session::new(&[("system", "1", "Ask speaker two.")]);
        session.rename(0, "E1 Host");
        assert_eq!(left(session), Some(Left::Spoken));
        assert_eq!(
            tally(&Session::both_named(), &["Speaker 9 agreed."]).1,
            BTreeMap::from([(Left::NotDisplayed, 1)])
        );
    }
}
