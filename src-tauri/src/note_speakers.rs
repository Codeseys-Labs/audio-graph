//! Read-time speaker names for notes (#257).
//!
//! Generated notes cite a speaker by the anonymous label the projection prompt
//! showed (`Speaker 1`). The stored note keeps those words. A reader overlays
//! the name the user gave that speaker, the way `timeline.rs` does for
//! transcript segments, so every rename, second rename, merge and unbind is
//! resolved from the same stored text and the current speaker timeline.
//!
//! Only the placeholder this app generates is resolved, never a person's name,
//! which prose can use for anyone. A reference is resolved only when all of
//! these hold, and otherwise its words are left exactly as stored:
//!
//! 1. It is a whole placeholder that some cluster of this session displayed.
//! 2. It names one speaker: every cluster that displayed the placeholder within
//!    the transcript the note covers carries one and the same label now, set
//!    by an identity edit.
//! 3. The words are not speech: nobody said them in the transcript the note
//!    covers, so the note can only have them from a speaker label.
//! 4. It is not part of a list or a range (`Speaker 1 and 2`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use crate::identity::ClusterRef;
use crate::projections::{
    DiarizationSpanRevision, MaterializedNote, MaterializedNotes, SpeakerTimeline, TranscriptLedger,
};
use crate::timeline::{resolve_speaker, speaker_attribution_index};

const PREFIX: &str = "Speaker ";

/// The placeholders each cluster has displayed, kept as its spans are applied.
/// `SpeakerTimeline::latest_spans` cannot answer this after a rename: each span
/// then carries only the name. Rebuilt by replay, never serialized.
#[derive(Clone, Default)]
pub(crate) struct DisplayedPlaceholders(BTreeMap<ClusterRef, BTreeSet<String>>);

impl DisplayedPlaceholders {
    pub(crate) fn record(&mut self, span: &DiarizationSpanRevision) {
        if let Some(label) = span.speaker_label.as_deref().map(str::trim)
            && Placeholder::parse(label).is_some()
            && let Some(origin) = ClusterRef::origin(span)
        {
            self.0.entry(origin).or_default().insert(label.to_owned());
        }
    }
}

impl fmt::Debug for DisplayedPlaceholders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DisplayedPlaceholders { .. }")
    }
}

/// `Speaker <token>`, optionally followed by a ` [<lane>]` qualifier that tells
/// two sources' speakers apart.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Placeholder<'a> {
    token: &'a str,
    lane: Option<&'a str>,
}

impl<'a> Placeholder<'a> {
    fn parse(label: &'a str) -> Option<Self> {
        let rest = label.strip_prefix(PREFIX)?;
        let (token, lane) = match rest.split_once(" [") {
            Some((token, lane)) => (token, Some(lane.strip_suffix(']')?)),
            None => (rest, None),
        };
        let shaped = token.bytes().all(|b| b.is_ascii_alphanumeric())
            && (token.bytes().any(|b| b.is_ascii_digit())
                || ((1..=2).contains(&token.len())
                    && token.bytes().all(|b| b.is_ascii_uppercase())));
        shaped.then_some(Self { token, lane })
    }
}

struct Cluster<'a> {
    origin: &'a ClusterRef,
    placeholders: Vec<Placeholder<'a>>,
    /// Hex source ids: the lane the projection prompt adds when two sources
    /// share a placeholder.
    sources: BTreeSet<String>,
    /// Start of the cluster's first span.
    from: f64,
    /// The one label an identity edit gave every span of this cluster.
    named: Option<&'a str>,
}

/// Overlay current speaker names on `notes`, in place. Changes nothing while
/// the three belong to different sessions, or before any identity edit.
pub(crate) fn resolve_note_speakers(
    notes: &mut MaterializedNotes,
    ledger: &TranscriptLedger,
    speakers: &SpeakerTimeline,
) {
    if notes.session_id != ledger.session_id
        || ledger.session_id != speakers.session_id
        || !speakers.latest_spans.iter().any(|s| s.identity.is_some())
        || !notes.notes.iter().any(mentions_placeholder)
    {
        return;
    }
    let index = SpeakerIndex::new(ledger, speakers);
    for note in notes.notes.iter_mut().filter(|n| mentions_placeholder(n)) {
        // A note whose basis this ledger cannot place cannot be resolved.
        let Some(until) = index.covered_until(note) else {
            continue;
        };
        let texts = [&mut note.title, &mut note.body]
            .into_iter()
            .chain(note.tags.iter_mut())
            .chain(note.blocks.iter_mut().map(|block| &mut block.text));
        for text in texts {
            if let Some(named) = index.overlay(text, until) {
                *text = named;
            }
        }
    }
}

fn mentions_placeholder(note: &MaterializedNote) -> bool {
    [&note.title, &note.body]
        .into_iter()
        .chain(&note.tags)
        .chain(note.blocks.iter().map(|block| &block.text))
        .any(|text| text.contains(PREFIX))
}

struct SpeakerIndex<'a> {
    clusters: Vec<Cluster<'a>>,
    /// Placeholders on transcript events that no cluster accounts for, with
    /// the event's start.
    unattributed: Vec<(f64, &'a str)>,
    /// Lower-case placeholder tokens spoken in the transcript, with the start.
    spoken: Vec<(f64, String)>,
    span_ends: HashMap<&'a str, f64>,
}

impl<'a> SpeakerIndex<'a> {
    fn new(ledger: &'a TranscriptLedger, speakers: &'a SpeakerTimeline) -> Self {
        let mut spans: BTreeMap<ClusterRef, Vec<&'a DiarizationSpanRevision>> = BTreeMap::new();
        for span in &speakers.latest_spans {
            if let Some(origin) = ClusterRef::origin(span) {
                spans.entry(origin).or_default().push(span);
            }
        }
        let clusters: Vec<Cluster<'a>> = speakers
            .displayed_placeholders
            .0
            .iter()
            .map(|(origin, labels)| {
                let spans = spans.get(origin).map_or(&[][..], Vec::as_slice);
                let label = |s: &'a DiarizationSpanRevision| {
                    s.identity.as_ref().and(s.speaker_label.as_deref())
                };
                Cluster {
                    origin,
                    placeholders: labels
                        .iter()
                        .filter_map(|l| Placeholder::parse(l))
                        .collect(),
                    sources: spans
                        .iter()
                        .filter_map(|s| s.source_id.as_deref())
                        .map(hex::encode)
                        .collect(),
                    // A cluster whose spans were all corrected away could have
                    // been displayed at any time.
                    from: spans
                        .iter()
                        .map(|s| s.start_time)
                        .reduce(f64::min)
                        .unwrap_or(f64::NEG_INFINITY),
                    named: spans
                        .first()
                        .and_then(|s| label(s))
                        .filter(|first| spans.iter().all(|s| label(s) == Some(*first))),
                }
            })
            .collect();

        let winners = speaker_attribution_index(speakers);
        let mut unattributed = Vec::new();
        let mut spoken = Vec::new();
        let mut span_ends = HashMap::new();
        for event in &ledger.latest_spans {
            span_ends.insert(event.span_id.as_str(), event.end_time);
            spoken.extend(
                spoken_tokens(&event.text)
                    .into_iter()
                    .map(|token| (event.start_time, token)),
            );
            let Some(inline) = event.speaker_label.as_deref().and_then(Placeholder::parse) else {
                continue;
            };
            let winner = resolve_speaker(
                &event.source_id,
                event.transcript_segment_id.as_deref(),
                &event.span_id,
                &winners,
            )
            .and_then(ClusterRef::origin);
            let accounted = clusters.iter().any(|cluster| {
                cluster.placeholders.contains(&inline)
                    && (winner.as_ref() == Some(cluster.origin)
                        || (cluster.origin.timeline_id == event.source_id
                            && event.speaker_id.as_ref() == Some(&cluster.origin.speaker_id)))
            });
            if !accounted {
                unattributed.push((event.start_time, inline.token));
            }
        }
        Self {
            clusters,
            unattributed,
            spoken,
            span_ends,
        }
    }

    /// The end of the last transcript span `note`'s basis pins. The pinned tail
    /// is the chronologically last part of what the note covers, so everything
    /// the note could have read starts no later than this.
    fn covered_until(&self, note: &MaterializedNote) -> Option<f64> {
        let mut until = None;
        for span in &note.basis.span_revisions {
            let end = *self.span_ends.get(span.span_id.as_str())?;
            until = Some(until.map_or(end, |latest: f64| latest.max(end)));
        }
        until
    }

    /// `text` with every resolvable reference named, or `None` without one.
    fn overlay(&self, text: &str, until: f64) -> Option<String> {
        let mut named = String::new();
        let mut copied = 0;
        let mut from = 0;
        while let Some(found) = text[from..].find(PREFIX) {
            let start = from + found;
            from = start + PREFIX.len();
            if text[..start].chars().next_back().is_some_and(is_word) {
                continue;
            }
            let token = leading_word(&text[from..]);
            let mut end = from + token.len();
            let lane = text[end..]
                .strip_prefix(" [")
                .and_then(|rest| rest.split_once(']'))
                .map(|(lane, _)| lane)
                .filter(|lane| self.knows_lane(lane));
            if let Some(lane) = lane {
                end += " [".len() + lane.len() + "]".len();
            }
            if self.continues_list(&text[end..]) {
                continue;
            }
            if let Some(name) = self.resolve(Placeholder { token, lane }, until) {
                named.push_str(&text[copied..start]);
                named.push_str(name);
                copied = end;
                from = end;
            }
        }
        (copied > 0).then(|| named + &text[copied..])
    }

    fn resolve(&self, reference: Placeholder<'_>, until: f64) -> Option<&'a str> {
        let Placeholder { token, lane } = reference;
        let spoken =
            |(start, said): &(f64, String)| *start <= until && said.eq_ignore_ascii_case(token);
        let unattributed = |(start, other): &(f64, &str)| *start <= until && *other == token;
        if self.spoken.iter().any(spoken) || self.unattributed.iter().any(unattributed) {
            return None;
        }
        let mut name = None;
        for cluster in &self.clusters {
            let displayed = cluster.placeholders.iter().any(|own| {
                own.token == token
                    && match (lane, own.lane) {
                        (None, _) => true,
                        (Some(lane), Some(own)) => lane == own,
                        (Some(lane), None) => cluster.sources.contains(lane),
                    }
            });
            if !displayed || cluster.from > until {
                continue;
            }
            let label = cluster.named?;
            if *name.get_or_insert(label) != label {
                return None;
            }
        }
        // An unbind restores the placeholder, which the stored words already say.
        name.filter(|label| Placeholder::parse(label).is_none_or(|p| p.token != token))
    }

    fn knows_lane(&self, lane: &str) -> bool {
        self.clusters.iter().any(|cluster| {
            cluster.sources.contains(lane)
                || cluster.placeholders.iter().any(|p| p.lane == Some(lane))
        })
    }

    /// Whether `rest` continues a list or a range (`Speaker 1 and 2`,
    /// `Speaker 1-3`, `Speaker 1.5`), whose other half has no `Speaker` of its
    /// own.
    fn continues_list(&self, rest: &str) -> bool {
        const JOINERS: [&str; 16] = [
            ", and ",
            ", or ",
            " and ",
            " or ",
            " & ",
            " + ",
            " to ",
            " through ",
            " - ",
            " – ",
            " — ",
            " / ",
            ", ",
            "-",
            "–",
            "/",
        ];
        let starts_with_token = |after: &str| {
            let word = leading_word(after);
            !word.is_empty()
                && (word.bytes().all(|b| b.is_ascii_digit())
                    || self
                        .clusters
                        .iter()
                        .flat_map(|cluster| &cluster.placeholders)
                        .any(|p| p.token == word))
        };
        JOINERS
            .iter()
            .any(|joiner| rest.strip_prefix(joiner).is_some_and(starts_with_token))
            || rest
                .strip_prefix(['.', ',', ':', '—', '&', '+', '#'])
                .is_some_and(|after| after.starts_with(|c: char| c.is_ascii_digit()))
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn leading_word(text: &str) -> &str {
    &text[..text.find(|c| !is_word(c)).unwrap_or(text.len())]
}

/// The words said after the word "speaker", in the form a placeholder's token
/// has: `speaker one`, `Speaker 1` and `speaker number 1` all give `1`.
fn spoken_tokens(text: &str) -> Vec<String> {
    const NUMBERS: [&str; 11] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ];
    let mut words = text
        .split_whitespace()
        .map(|word| word.trim_start_matches(|c| !is_word(c)))
        .peekable();
    let mut tokens = Vec::new();
    while let Some(word) = words.next() {
        if !word.eq_ignore_ascii_case("speaker") && !word.eq_ignore_ascii_case("speakers") {
            continue;
        }
        words.next_if(|next| next.eq_ignore_ascii_case("number"));
        let next = leading_word(words.peek().copied().unwrap_or_default()).to_lowercase();
        match NUMBERS.iter().position(|number| *number == next) {
            Some(n) => tokens.push(n.to_string()),
            None if !next.is_empty() => tokens.push(next),
            None => {}
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ManualEdit;
    use crate::projections::{NoteBlock, ProjectionBasis, ProjectionProvenance, TranscriptEvent};
    use crate::timeline::test_support::{anonymous_turn, rename};
    use std::sync::Arc;

    const SESSION: &str = "session";

    /// A session of final turns, `(source, speaker, text)`, two seconds apart.
    struct Session {
        events: Vec<TranscriptEvent>,
        spans: Vec<DiarizationSpanRevision>,
        speakers: SpeakerTimeline,
    }

    impl Session {
        fn new(turns: &[(&str, &str, &str)]) -> Self {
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
                spans,
                speakers,
            }
        }

        fn two_speakers() -> Self {
            Self::new(&[("system", "1", "Welcome."), ("system", "2", "Thanks.")])
        }

        fn rename(&mut self, turn: usize, name: &str) {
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

        /// A note whose basis covers the first `covered` turns.
        fn note(&self, covered: usize, body: &str) -> MaterializedNote {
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
                basis: Arc::new(ProjectionBasis::from_transcript_events(
                    &self.events[..covered],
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

        fn resolve(&self, note: MaterializedNote) -> MaterializedNote {
            let mut notes = MaterializedNotes::new(SESSION);
            notes.notes.push(note);
            let ledger = TranscriptLedger::replay(SESSION, self.events.clone()).unwrap();
            resolve_note_speakers(&mut notes, &ledger, &self.speakers);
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
    fn only_a_whole_placeholder_of_this_session_is_a_reference() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        for named in [
            "**Speaker 1:** hi",
            "(Speaker 1)",
            "Speaker 1-led",
            "Speaker 1",
        ] {
            assert_eq!(
                session.read(named),
                named.replace("Speaker 1", "E1 Host"),
                "{named}"
            );
        }
        for left in [
            "Speaker 10 spoke",
            "Speaker 3 spoke",
            "Speaker 1st",
            "Loudspeaker 1, speaker 1, SPEAKER 1",
            "KeynoteSpeaker 1",
            "Speakers 1 and 2",
            "Speaker 1 and 2 agreed",
            "Speaker 1, 2, and the rest",
            "Speaker 1/2",
            "Speaker 1-3",
            "Speaker 1.5",
            "Speaker 1:30",
            "Speaker  1",
            "Speaker",
            "Speaker ",
            "Speaker \u{e9}",
        ] {
            assert_eq!(session.read(left), left);
        }
        // Brackets that are no lane of this session are prose.
        assert_eq!(session.read("Speaker 1 [00:12]"), "E1 Host [00:12]");
        assert_eq!(session.read("Speaker 1 [unclosed"), "E1 Host [unclosed");
    }

    #[test]
    fn words_somebody_said_are_never_a_reference() {
        for said in [
            "The next one is speaker 1.",
            "Please welcome Speaker One!",
            "That is speaker number one, I think.",
        ] {
            let mut session = Session::new(&[
                ("system", "1", "Welcome."),
                ("system", "2", "Thanks."),
                ("system", "1", said),
            ]);
            session.rename(0, "E1 Host");
            session.rename(1, "E1 Guest");
            assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
            assert_eq!(session.read("Speaker 2 agreed."), "E1 Guest agreed.");
            assert_eq!(
                session.body(2, "Speaker 1 agreed."),
                "E1 Host agreed.",
                "a note written before the words were said cannot quote them"
            );
        }
    }

    #[test]
    fn a_placeholder_two_speakers_share_is_left_alone() {
        let mut session = Session::new(&[("mic", "1", "Welcome."), ("system", "1", "Thanks.")]);
        session.rename(0, "E1 Host");
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
        assert_eq!(
            session.body(1, "Speaker 1 agreed."),
            "E1 Host agreed.",
            "only one speaker had the placeholder when this note was written"
        );
        // The projection prompt tells the sources apart by their hex id.
        let lane = |source: &str| format!("Speaker 1 [{}] agreed.", hex::encode(source));
        assert_eq!(session.read(&lane("mic")), "E1 Host agreed.");
        assert_eq!(session.read(&lane("system")), lane("system"));
        session.rename(1, "E1 Guest");
        assert_eq!(session.read("Speaker 1 agreed."), "Speaker 1 agreed.");
        assert_eq!(session.read(&lane("mic")), "E1 Host agreed.");
        assert_eq!(session.read(&lane("system")), "E1 Guest agreed.");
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

    /// The turn's own cluster was named, and the provider then moved the turn
    /// to the other one: the placeholder still names its cluster, not the turn.
    #[test]
    fn a_corrected_turn_does_not_move_its_placeholder() {
        let mut session = Session::new(&[
            ("system", "1", "Welcome."),
            ("system", "1", "Thanks."),
            ("system", "2", "Sure."),
        ]);
        session.rename(0, "E1 Host");
        let old = session
            .speakers
            .latest_spans
            .iter()
            .find(|s| s.span_id == session.spans[1].span_id)
            .unwrap()
            .clone();
        let mut corrected = old.clone();
        corrected.revision_number += 1;
        corrected.supersedes = Some(format!("{}@rev{}", old.span_id, old.revision_number));
        corrected.speaker_id = Some("2".to_string());
        corrected.speaker_label = Some("Speaker 2".to_string());
        corrected.identity = None;
        session.speakers.apply_event(corrected).unwrap();
        assert_eq!(
            session.read("Speaker 1 asked, then Speaker 2 answered."),
            "E1 Host asked, then Speaker 2 answered."
        );
        session.rename(2, "E1 Guest");
        assert_eq!(
            session.read("Speaker 1 asked, then Speaker 2 answered."),
            "E1 Host asked, then E1 Guest answered."
        );
    }

    #[test]
    fn local_lane_labels_resolve_whole_and_bare() {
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
        assert_eq!(
            session.read("Speaker 1 asked, then Speaker 2 answered."),
            "E1 Host asked, then Speaker 2 answered."
        );
        session.edit(0, ManualEdit::Unbind);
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
        let ledger = TranscriptLedger::replay(SESSION, session.events.clone()).unwrap();
        resolve_note_speakers(&mut notes, &ledger, &session.speakers);
        assert_eq!(notes.notes[0].body, "Speaker 1 agreed.");
    }

    /// A person's name is prose: a note written between two renames keeps it.
    #[test]
    fn an_earlier_name_in_a_note_is_left_alone() {
        let mut session = Session::two_speakers();
        session.rename(0, "E1 Host");
        session.rename(0, "E1 Anchor");
        assert_eq!(session.read("E1 Host agreed."), "E1 Host agreed.");
    }
}
