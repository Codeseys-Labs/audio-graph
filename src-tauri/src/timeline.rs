//! Session-timeline read-model fold (epic 0d72 P1, ADR-0026 §4.1).
//!
//! A read-only derived projection — **no new events, no persistence, no schema
//! migration**. [`build_session_timeline`] folds the three already-event-sourced
//! in-memory structures the app maintains per session into an ordered,
//! speaker-attributed, provenance-linked [`TimelineEntry`] list answering
//! "who said what, when, and in relation to what":
//!
//! - [`TranscriptLedger`] — the surviving spans (latest revision per `span_id`,
//!   the ledger already collapses partials), the `text`/timing/turn backbone.
//! - [`SpeakerTimeline`] — the diarization latest-revision-wins attribution that
//!   overrides the untrusted inline ASR label (the same join the frontend
//!   `speakerTimeline.ts` does, done backend per ADR-0026 F3 so a *loaded*
//!   session resolves trustworthy speakers without the store-side gap).
//! - live [`TemporalKnowledgeGraph`] — the per-utterance "relates to" links,
//!   grouped by every contributing segment key, including folded relations.
//!
//! **Why the LIVE graph, not the materialized graph (ADR-0026 §4.1, sev4
//! critique).** Only the live `TemporalEdge` carries per-segment provenance;
//! `MaterializedGraphEdge` carries only the whole-window `basis`. Folding the
//! per-utterance edge join over the materialized graph would leave every
//! `related_edge_ids` silently empty. The materialized graph is reserved for the
//! Analysis as-of scrubber (a later phase), which needs the bitemporal
//! `valid_from_ms`/`valid_until_ms` the live graph lacks — it is *not* an input
//! to this fold.
//!
//! **Media-time sort** (by `start_time`) is the backbone: transcript and
//! diarization persist to separate JSONL logs with no merged wall-clock stream,
//! so media time is the only axis both share.
//!
//! **Privacy (ADR-0026 F2).** [`TimelineEntry`] carries raw `text` +
//! `speaker_label`, so — like [`TranscriptEvent`](crate::projections) and
//! [`DiarizationSpanRevision`](crate::projections) — it hand-implements a
//! redacting [`fmt::Debug`] (`text`/`speaker_label` → `<redacted>`) rather than
//! `derive(Debug)`, so a who-said-what join never lands in logs/telemetry. The
//! companion data-movement ledger event the design also calls for is *not* added
//! here: no production read command emits data-movement events today (every
//! `DataMovementLedgerBuilder` use is `#[cfg(test)]`), so wiring the first
//! read-path emitter is deferred rather than introduced ad hoc for one command
//! (see the PR body).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};

use crate::graph::temporal::TemporalKnowledgeGraph;
use crate::projections::{
    DiarizationSpanRevision, REDACTED_DEBUG_VALUE, SpeakerTimeline, TranscriptEvent,
    TranscriptLedger, millis,
};
use crate::state::TranscriptSegment;

/// One row of the session timeline: a surviving transcript span, resolved to its
/// latest-wins speaker and linked forward to the live graph edges it produced.
///
/// Carries raw `text` + `speaker_label`, so [`fmt::Debug`] is hand-implemented to
/// redact them (never `derive(Debug)`) — matching the enforced convention on
/// sibling content-bearing types.
#[derive(Clone, PartialEq, serde::Serialize)]
pub struct TimelineEntry {
    /// Stable, provider-neutral join key for the utterance.
    pub span_id: String,
    /// Media-clock start (milliseconds), the timeline axis.
    pub start_ms: i64,
    /// Media-clock end (milliseconds).
    pub end_ms: i64,
    /// Wall-clock arrival (milliseconds), for as-at ordering when needed.
    pub received_at_ms: u64,
    /// Turn grouping id, when the provider supplied one.
    pub turn_id: Option<String>,
    /// Resolved speaker id (diarization latest-wins override, else inline ASR).
    pub speaker_id: Option<String>,
    /// Resolved human-facing speaker label (redacted in `Debug`).
    pub speaker_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_provenance: Option<SpeakerProvenanceView>,
    /// Utterance text (redacted in `Debug`).
    pub text: String,
    /// Frontend-facing ids of the live graph edges this utterance produced
    /// (edges whose `source_segment_id` matches this span/segment id). Only live
    /// edges — a retconned/invalidated edge is excluded, matching the graph
    /// snapshot the UI renders.
    pub related_edge_ids: Vec<String>,
}

#[derive(Clone, PartialEq, serde::Serialize)]
pub struct SpeakerProvenanceView {
    pub label_source: crate::identity::LabelSource,
    pub state: crate::identity::BindingState,
    /// Ingestion-time attribution superseded by this view, if different.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_label: Option<String>,
}
impl fmt::Debug for TimelineEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `text` is raw transcript content and `speaker_label` is a human-facing
        // (PII-bearing) name; both are redacted while stable, non-content
        // identity fields surface for debugging — mirroring `TranscriptEvent` /
        // `DiarizationSpanRevision`.
        f.debug_struct("TimelineEntry")
            .field("span_id", &self.span_id)
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .field("received_at_ms", &self.received_at_ms)
            .field("turn_id", &self.turn_id)
            .field("speaker_id", &self.speaker_id)
            .field(
                "speaker_label",
                &self.speaker_label.as_ref().map(|_| REDACTED_DEBUG_VALUE),
            )
            .field("text", &REDACTED_DEBUG_VALUE)
            .field("related_edge_ids", &self.related_edge_ids)
            .finish()
    }
}

/// Build the ordered, duplicate-free session timeline from the three
/// event-sourced structures. See the module docs for the design rationale
/// (ADR-0026 §4.1); in particular `live_graph` MUST be the live
/// [`TemporalKnowledgeGraph`] (the only structure carrying per-utterance
/// provenance), never a materialized graph.
///
/// - One entry per surviving span (the ledger already collapses each span to its
///   latest accepted revision), ordered by media-clock `start_ms`
///   (ties: `end_ms`, then `span_id`), so the output is deterministic and
///   duplicate-free.
/// - `speaker_id`/`speaker_label` are resolved via the [`SpeakerTimeline`]
///   latest-revision-wins attribution index; a span the timeline does not
///   attribute keeps its inline ASR label.
/// - `related_edge_ids` are the live edges with a contribution matching the
///   span's segment/span id, using the seek hint only on legacy edges.
pub fn build_session_timeline(
    ledger: &TranscriptLedger,
    speakers: &SpeakerTimeline,
    live_graph: &TemporalKnowledgeGraph,
) -> Vec<TimelineEntry> {
    let attribution = speaker_attribution_index(speakers);
    let edges_by_segment = live_graph.live_edges_by_source_segment();

    let mut entries: Vec<TimelineEntry> = ledger
        .latest_spans
        .iter()
        .map(|event| {
            // Candidate join keys, mirroring the frontend `resolveSegmentAttribution`
            // (segment id = `transcript_segment_id` when present, else `span_id`)
            // plus the raw `span_id` as a fallback — diarization/graph provenance
            // may cite either the transcript-segment id or the ASR span id.
            let keys = candidate_keys(
                event.transcript_segment_id.as_deref(),
                event.span_id.as_str(),
            );

            // Speaker: latest-wins diarization attribution overrides the inline
            // ASR label; an unattributed span keeps its inline speaker. The
            // winner is filtered by source (`timeline::resolve_speaker`, #498)
            // so a shared display segment id (`turn-0@final` reused across mic
            // and system) cannot pull in another source's correction.
            let attribution = resolve_speaker(
                event.source_id.as_str(),
                event.transcript_segment_id.as_deref(),
                event.span_id.as_str(),
                &attribution,
            );
            let (speaker_id, speaker_label) = attribution
                .map(|s| (s.speaker_id.clone(), s.speaker_label.clone()))
                .unwrap_or_else(|| (event.speaker_id.clone(), event.speaker_label.clone()));
            let speaker_provenance =
                attribution
                    .and_then(|s| s.identity.as_ref())
                    .map(|stamp| SpeakerProvenanceView {
                        state: stamp.state,
                        label_source: stamp.label_source,
                        previous_label: event
                            .speaker_label
                            .as_ref()
                            .filter(|label| Some(*label) != speaker_label.as_ref())
                            .cloned(),
                    });

            // Forward "relates to" links: live edges grouped by source segment.
            let mut related_edge_ids: Vec<String> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();
            for key in &keys {
                if let Some(ids) = edges_by_segment.get(key.as_str()) {
                    for id in ids {
                        if seen.insert(id.as_str()) {
                            related_edge_ids.push(id.clone());
                        }
                    }
                }
            }

            TimelineEntry {
                span_id: event.span_id.clone(),
                start_ms: millis(event.start_time),
                end_ms: millis(event.end_time),
                received_at_ms: event.received_at_ms,
                turn_id: event.turn_id.clone(),
                speaker_id,
                speaker_label,
                speaker_provenance,
                text: event.text.clone(),
                related_edge_ids,
            }
        })
        .collect();

    // Media-time backbone. The ledger already keeps `latest_spans` in this order,
    // but sort explicitly so the read-model contract does not depend on the
    // ledger's internal invariant.
    entries.sort_by(|a, b| {
        a.start_ms
            .cmp(&b.start_ms)
            .then(a.end_ms.cmp(&b.end_ms))
            .then(a.span_id.cmp(&b.span_id))
    });

    entries
}

/// Unique join keys for a span: its segment id (the provider's
/// `transcript_segment_id` when present, else the immutable `span_id`) followed
/// by the raw `span_id`. Order is significant (segment id preferred); duplicates
/// are dropped so an equal pair collapses to one key.
pub(crate) fn candidate_keys(transcript_segment_id: Option<&str>, span_id: &str) -> Vec<String> {
    let segment_key = transcript_segment_id.unwrap_or(span_id);
    let mut keys = vec![segment_key.to_string()];
    if span_id != segment_key {
        keys.push(span_id.to_string());
    }
    keys
}

/// Build the transcript-id → winning-speaker-span index from the speaker
/// timeline, mirroring the frontend `speakerAttributionIndex`.
///
/// A diarization span attributes every transcript id it lists in
/// `basis_transcript_segment_ids` / `basis_asr_span_ids`. When two spans claim
/// the same transcript id, the higher `revision_number` wins (ties broken by
/// later `received_at_ms`), so the most recent retconned attribution prevails —
/// matching the ledger's per-span latest-wins rule. `SpeakerTimeline::latest_spans`
/// is already the materialized (latest-per-`span_id`) set, so no prior
/// materialization pass is needed.
///
/// `pub(crate)` so `projections::resolve_claim_evidence_basis_events` (ADR-0037
/// per-item claim evidence) can reuse the SAME latest-wins join this module's
/// own `build_session_timeline` uses, instead of re-deriving a second,
/// possibly-divergent notion of "the canonical speaker for this span".
pub(crate) fn speaker_attribution_index(
    speakers: &SpeakerTimeline,
) -> HashMap<String, &DiarizationSpanRevision> {
    attribution_winners(speakers, |_| true)
}

/// [`speaker_attribution_index`], restricted to the transcript ids `wanted`
/// accepts.
fn attribution_winners(
    speakers: &SpeakerTimeline,
    wanted: impl Fn(&str) -> bool,
) -> HashMap<String, &DiarizationSpanRevision> {
    let mut winners: HashMap<String, &DiarizationSpanRevision> = HashMap::new();
    for span in &speakers.latest_spans {
        for key in span
            .basis_transcript_segment_ids
            .iter()
            .chain(span.basis_asr_span_ids.iter())
        {
            if !wanted(key) {
                continue;
            }
            let wins = match winners.get(key.as_str()) {
                None => true,
                Some(current) => {
                    span.revision_number > current.revision_number
                        || (span.revision_number == current.revision_number
                            && span.received_at_ms > current.received_at_ms)
                }
            };
            if wins {
                winners.insert(key.clone(), span);
            }
        }
    }
    winners
}

/// Resolve ONE transcript event's winning diarization attribution from
/// `winners` ([`speaker_attribution_index`]'s latest-wins map) — the ONE
/// source-aware speaker join shared by every backend consumer that overlays
/// a [`SpeakerTimeline`] onto transcript events (#498):
/// - `build_session_timeline` (this module — session timeline reconstruction,
///   the join the reloaded-session fold exercises), and
/// - `projections::resolve_claim_evidence_basis_events` (apply-time
///   claim-evidence speaker resolution, ADR-0037), and
/// - `projection_llm::resolve_prompt_speakers` (generation-prompt speaker
///   resolution, PR #495).
///
/// Keys are tried in [`candidate_keys`]' order: the provider
/// `transcript_segment_id` (the DISPLAY id, e.g. `turn-0@final`) first, then
/// the immutable ASR `span_id`. A winner is only accepted when BOTH of these
/// hold:
///
/// 1. **Same source.** The winning diarization span's `source_id` is `None`
///    (legacy session-level attribution, source-agnostic) or equals the
///    event's `source_id`. THIS is the fix: multiple sources reuse the same
///    display segment id (`turn-0@final` on mic AND system — providers like
///    AssemblyAI qualify their ASR span ids by source but NOT their segment
///    ids), so an unfiltered `winners.get(display_id)` happily returns
///    ANOTHER source's speaker and a correction on one source bleeds onto a
///    different source's turn.
/// 2. **Exact span, but only for a source-scoped winner.** A winner that
///    carries a `source_id` is the multi-source capture shape, and its
///    `basis_asr_span_ids` are the source-qualified ASR span ids
///    (`assemblyai:mic:turn-0`, globally unique) — when such a span cites
///    any, the event's `span_id` must be one of them, so a span citing ONLY
///    `basis_transcript_segment_ids` (the reuse-prone display id) cannot
///    claim the key. A session-level (`source_id: None`) LEGACY span skips
///    this pin: its segment/display key has always been authoritative on
///    its own (pre-#498 behavior in every consumer), and legacy logs carry
///    provider-local ASR-basis id conventions (`{span}-asr`) that never
///    equal the ASR span id — pinning those would silently drop every
///    legacy attribution (`apply_validated_patch_stamps_the_canonical_
///    speaker_not_the_inline_asr_label`'s fixture pins exactly this).
///
/// Falls back to `None` — caller policy then keeps the event's inline ASR
/// speaker — when the timeline attributes nothing matching this event.
pub(crate) fn resolve_speaker<'a>(
    event_source_id: &str,
    event_transcript_segment_id: Option<&str>,
    event_span_id: &str,
    winners: &HashMap<String, &'a DiarizationSpanRevision>,
) -> Option<&'a DiarizationSpanRevision> {
    candidate_keys(event_transcript_segment_id, event_span_id)
        .into_iter()
        .filter_map(|key| winners.get(key.as_str()).copied())
        .find(|span| {
            span.source_id
                .as_deref()
                .is_none_or(|source| source == event_source_id)
                && (span.source_id.is_none()
                    || span.basis_asr_span_ids.is_empty()
                    || span.basis_asr_span_ids.iter().any(|id| id == event_span_id))
        })
}

/// Resolve display transcript segments' speakers through the speaker timeline,
/// in place.
///
/// A stored segment keeps the label it was ingested with. After a speaker is
/// named, every reader resolves through the timeline instead (lazy speaker
/// identification §5.3), so each backend reader that shows or sends a
/// segment's speaker calls this first. A segment is matched to its ledger
/// event by source, display id and start, then joined exactly as
/// [`build_session_timeline`] joins that event, through [`resolve_speaker`].
/// Display ids can repeat (a provider reconnect restarts its turn numbers),
/// so a segment whose display id matches only other turns' events, and a
/// segment the timeline does not attribute, keep their inline speaker.
pub(crate) fn resolve_segment_speakers(
    segments: &mut [TranscriptSegment],
    events: &[TranscriptEvent],
    speakers: &SpeakerTimeline,
) {
    if segments.is_empty() || speakers.latest_spans.is_empty() {
        return;
    }
    let resolved: Vec<Option<&DiarizationSpanRevision>> = {
        let wanted: HashSet<(&str, &str)> = segments
            .iter()
            .map(|segment| (segment.source_id.as_str(), segment.id.as_str()))
            .collect();
        let mut span_ids: HashMap<(&str, &str), Vec<(i64, &str)>> = HashMap::new();
        for event in events {
            let display = event
                .transcript_segment_id
                .as_deref()
                .unwrap_or(&event.span_id);
            let key = (event.source_id.as_str(), display);
            if wanted.contains(&key) {
                span_ids
                    .entry(key)
                    .or_default()
                    .push((millis(event.start_time), event.span_id.as_str()));
            }
        }
        let ledger_span_ids: Vec<Option<&str>> = segments
            .iter()
            .map(
                |segment| match span_ids.get(&(segment.source_id.as_str(), segment.id.as_str())) {
                    Some(spans) => {
                        let start = millis(segment.start_time);
                        spans.iter().find(|(s, _)| *s == start).map(|&(_, id)| id)
                    }
                    None => Some(segment.id.as_str()),
                },
            )
            .collect();
        let keys: HashSet<&str> = segments
            .iter()
            .map(|segment| segment.id.as_str())
            .chain(ledger_span_ids.iter().flatten().copied())
            .collect();
        let winners = attribution_winners(speakers, |key| keys.contains(key));
        segments
            .iter()
            .zip(&ledger_span_ids)
            .map(|(segment, &span_id)| {
                span_id.and_then(|span_id| {
                    resolve_speaker(&segment.source_id, Some(&segment.id), span_id, &winners)
                })
            })
            .collect()
    };
    for (segment, winner) in segments.iter_mut().zip(resolved) {
        if let Some(winner) = winner {
            segment.speaker_id = winner.speaker_id.clone();
            segment.speaker_label = winner.speaker_label.clone();
        }
    }
}

/// [`resolve_segment_speakers`] for transcript events, which carry their own
/// ASR span id: the join [`build_session_timeline`] makes, in place.
pub(crate) fn resolve_event_speakers(events: &mut [TranscriptEvent], speakers: &SpeakerTimeline) {
    if events.is_empty() || speakers.latest_spans.is_empty() {
        return;
    }
    let resolved: Vec<Option<&DiarizationSpanRevision>> = {
        let keys: HashSet<&str> = events
            .iter()
            .flat_map(|event| {
                [
                    event
                        .transcript_segment_id
                        .as_deref()
                        .unwrap_or(&event.span_id),
                    event.span_id.as_str(),
                ]
            })
            .collect();
        let winners = attribution_winners(speakers, |key| keys.contains(key));
        events
            .iter()
            .map(|event| {
                resolve_speaker(
                    &event.source_id,
                    event.transcript_segment_id.as_deref(),
                    &event.span_id,
                    &winners,
                )
            })
            .collect()
    };
    for (event, winner) in events.iter_mut().zip(resolved) {
        if let Some(winner) = winner {
            event.speaker_id = winner.speaker_id.clone();
            event.speaker_label = winner.speaker_label.clone();
        }
    }
}

/// [`resolve_segment_speakers`] against the live ledger and speaker timeline.
/// Locks the ledger, then the timeline (the documented order), so the caller
/// must hold neither, nor the knowledge graph. Resolves nothing while the two
/// belong to different sessions, as during a rotation.
pub(crate) fn resolve_live_segment_speakers(
    segments: &mut [TranscriptSegment],
    transcript_ledger: &Mutex<TranscriptLedger>,
    speaker_timeline: &Mutex<SpeakerTimeline>,
) {
    if segments.is_empty() {
        return;
    }
    let ledger = transcript_ledger
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let speakers = speaker_timeline
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if ledger.session_id == speakers.session_id {
        resolve_segment_speakers(segments, &ledger.latest_spans, &speakers);
    }
}

/// Fixtures for the readers' tests: a turn as the live path stores it, and the
/// rename the Speaker identity panel makes.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::events::{
        AsrSpanRevisionPayload, AsrSpanStability, DiarizationSpanRevisionPayload,
        DiarizationSpanStability,
    };

    /// One final turn from provider diarization: its ledger event, its display
    /// segment and its diarization span, all with the anonymous label the
    /// provider gave (`Speaker 1`, speaker id `1`).
    pub(crate) fn anonymous_turn(
        id: &str,
        source: &str,
        start: f64,
    ) -> (TranscriptEvent, TranscriptSegment, DiarizationSpanRevision) {
        let span_id = format!("deepgram:{source}:{id}");
        let text = format!("turn {id}?");
        let event = TranscriptEvent::from(AsrSpanRevisionPayload {
            span_id: span_id.clone(),
            provider: "deepgram".to_string(),
            source_id: source.to_string(),
            provider_item_id: None,
            transcript_segment_id: Some(id.to_string()),
            speaker_id: Some("1".to_string()),
            speaker_label: Some("Speaker 1".to_string()),
            channel: None,
            text: text.clone(),
            start_time: start,
            end_time: start + 1.0,
            confidence: 0.9,
            is_final: true,
            stability: AsrSpanStability::Final,
            revision_number: 1,
            supersedes: None,
            turn_id: None,
            end_of_turn: true,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000,
        });
        let segment = TranscriptSegment {
            id: id.to_string(),
            source_id: source.to_string(),
            speaker_id: Some("1".to_string()),
            speaker_label: Some("Speaker 1".to_string()),
            text,
            start_time: start,
            end_time: start + 1.0,
            confidence: 0.9,
        };
        let span = DiarizationSpanRevision::from(DiarizationSpanRevisionPayload {
            identity: None,
            span_id: format!("deepgram:{source}:{}:1", millis(start)),
            provider: "deepgram".to_string(),
            timeline_id: source.to_string(),
            source_id: Some(source.to_string()),
            speaker_id: Some("1".to_string()),
            speaker_label: Some("Speaker 1".to_string()),
            channel: None,
            start_time: start,
            end_time: start + 1.0,
            confidence: Some(0.9),
            is_final: true,
            stability: DiarizationSpanStability::Final,
            revision_number: 1,
            supersedes: None,
            basis_asr_span_ids: vec![span_id],
            basis_transcript_segment_ids: vec![id.to_string()],
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000,
        });
        (event, segment, span)
    }

    /// Name `span`'s cluster `name`, as the Speaker identity panel's rename
    /// does. Returns the batch, for a test that persists it.
    pub(crate) fn rename(
        speakers: &mut SpeakerTimeline,
        span: &DiarizationSpanRevision,
        name: &str,
    ) -> crate::identity::relabel::SpeakerRelabelBatch {
        let cluster = crate::identity::ClusterRef::origin(span).expect("a cluster span");
        let batch = crate::identity::manual_batch(
            speakers,
            &cluster,
            crate::identity::ManualEdit::Name(name.to_string()),
            1_700_000_000_500,
            || unreachable!("a rename does not restore the original label"),
        )
        .expect("rename the cluster");
        speakers
            .admit_batch(&batch, || Ok(()))
            .expect("admit the rename");
        batch
    }

    /// Live state with `count` turns of one provider speaker (`turn-1`, …, on
    /// `system`), then the user's rename of that speaker to `name`. The buffer
    /// and the ledger keep the provider's `Speaker 1`. Returns the segments.
    pub(crate) fn seed_renamed_turns(
        state: &crate::state::AppState,
        count: usize,
        name: &str,
    ) -> Vec<TranscriptSegment> {
        let turns: Vec<_> = (1..=count)
            .map(|n| anonymous_turn(&format!("turn-{n}"), "system", (2 * n - 1) as f64))
            .collect();
        let session_id = state.transcript_ledger.lock().unwrap().session_id.clone();
        for (event, segment, _) in &turns {
            state
                .transcript_ledger
                .lock()
                .unwrap()
                .apply_event(event.clone())
                .expect("accept the turn");
            state.projection_runtime_handle().publish_transcript_row(
                &state.transcript_buffer,
                segment.clone(),
                event.clone(),
            );
        }
        let mut speakers =
            SpeakerTimeline::replay(session_id, turns.iter().map(|(_, _, span)| span.clone()))
                .expect("replay the speakers");
        rename(&mut speakers, &turns[0].2, name);
        *state.speaker_timeline.lock().unwrap() = speakers;
        turns.into_iter().map(|(_, segment, _)| segment).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{
        AsrSpanRevisionPayload, AsrSpanStability, DiarizationSpanRevisionPayload,
        DiarizationSpanStability,
    };
    use crate::graph::entities::{ExtractedEntity, ExtractedRelation, ExtractionResult};
    use crate::projections::{TranscriptEvent, TranscriptLedger};

    /// A transcript span revision. `segment_id` is the provider's
    /// `transcript_segment_id` (also the id the graph edge's `source_segment_id`
    /// carries and the diarization basis cites) — the join key across all three
    /// structures.
    #[allow(clippy::too_many_arguments)]
    fn transcript_event(
        span_id: &str,
        segment_id: &str,
        revision_number: u64,
        speaker_id: &str,
        speaker_label: &str,
        text: &str,
        start_time: f64,
        turn_id: &str,
    ) -> TranscriptEvent {
        let is_final = revision_number > 1;
        TranscriptEvent::from(AsrSpanRevisionPayload {
            span_id: span_id.to_string(),
            provider: "openai_realtime".to_string(),
            source_id: "system-default".to_string(),
            provider_item_id: Some(format!("{span_id}-item")),
            transcript_segment_id: Some(segment_id.to_string()),
            speaker_id: Some(speaker_id.to_string()),
            speaker_label: Some(speaker_label.to_string()),
            channel: Some("mixed".to_string()),
            text: text.to_string(),
            start_time,
            end_time: start_time + 1.0,
            confidence: 0.9,
            is_final,
            stability: if is_final {
                AsrSpanStability::Final
            } else {
                AsrSpanStability::Partial
            },
            revision_number,
            supersedes: (revision_number > 1)
                .then(|| format!("{span_id}@rev{}", revision_number - 1)),
            turn_id: Some(turn_id.to_string()),
            end_of_turn: is_final,
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000 + revision_number,
        })
    }

    /// A diarization span revision that attributes the transcript span whose
    /// segment id is `basis_segment_id`.
    fn diarization_event(
        span_id: &str,
        basis_segment_id: &str,
        revision_number: u64,
        speaker_id: &str,
        speaker_label: &str,
        stability: DiarizationSpanStability,
    ) -> DiarizationSpanRevision {
        let is_final = matches!(stability, DiarizationSpanStability::Final);
        DiarizationSpanRevision::from(DiarizationSpanRevisionPayload {
            identity: None,
            span_id: span_id.to_string(),
            provider: "local_clustering".to_string(),
            timeline_id: "session".to_string(),
            source_id: None,
            speaker_id: Some(speaker_id.to_string()),
            speaker_label: Some(speaker_label.to_string()),
            channel: None,
            start_time: 1.0,
            end_time: 2.0,
            confidence: Some(0.8),
            is_final,
            stability,
            revision_number,
            supersedes: (revision_number > 1)
                .then(|| format!("{span_id}@rev{}", revision_number - 1)),
            basis_asr_span_ids: Vec::new(),
            basis_transcript_segment_ids: vec![basis_segment_id.to_string()],
            raw_event_ref: None,
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_700_000_000_000 + revision_number,
        })
    }

    fn ledger_from(events: Vec<TranscriptEvent>) -> TranscriptLedger {
        TranscriptLedger::replay("session-timeline-test", events).expect("replay transcript ledger")
    }

    fn speakers_from(events: Vec<DiarizationSpanRevision>) -> SpeakerTimeline {
        SpeakerTimeline::replay("session-timeline-test", events).expect("replay speaker timeline")
    }

    fn extraction(source: &str, target: &str, relation: &str) -> ExtractionResult {
        ExtractionResult {
            entities: vec![
                ExtractedEntity {
                    name: source.to_string(),
                    entity_type: "Person".to_string(),
                    description: None,
                },
                ExtractedEntity {
                    name: target.to_string(),
                    entity_type: "Topic".to_string(),
                    description: None,
                },
            ],
            relations: vec![ExtractedRelation {
                source: source.to_string(),
                target: target.to_string(),
                relation_type: relation.to_string(),
                detail: None,
                speaker_endpoint_mask: crate::graph::entities::SpeakerEndpointMask::Source,
            }],
        }
    }

    #[test]
    fn folds_latest_revision_per_span_ordered_and_duplicate_free() {
        // span-b arrives first in the log but starts later in media time; span-a
        // has a partial superseded by its final revision.
        let ledger = ledger_from(vec![
            transcript_event(
                "span-b", "seg-b", 1, "spk-2", "Bob", "second", 10.0, "turn-2",
            ),
            transcript_event("span-a", "seg-a", 1, "spk-1", "Alice", "hi", 1.0, "turn-1"),
            transcript_event(
                "span-a",
                "seg-a",
                2,
                "spk-1",
                "Alice",
                "hello there",
                1.0,
                "turn-1",
            ),
        ]);
        let speakers = speakers_from(Vec::new());
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        // Duplicate-free: one entry per surviving span (span-a collapsed).
        assert_eq!(timeline.len(), 2);
        // Ordered by media-clock start_ms, not log arrival order.
        assert_eq!(timeline[0].span_id, "span-a");
        assert_eq!(timeline[1].span_id, "span-b");
        // Latest revision wins for the collapsed span.
        assert_eq!(timeline[0].text, "hello there");
        assert_eq!(timeline[0].start_ms, 1_000);
        assert_eq!(timeline[0].end_ms, 2_000);
        assert_eq!(timeline[0].turn_id.as_deref(), Some("turn-1"));
    }

    #[test]
    fn resolves_speaker_via_timeline_with_mid_session_relabel() {
        let ledger = ledger_from(vec![
            transcript_event(
                "span-a",
                "seg-a",
                2,
                "asr-x",
                "ASR Guess",
                "hi",
                1.0,
                "turn-1",
            ),
            transcript_event(
                "span-b",
                "seg-b",
                2,
                "asr-y",
                "ASR Guess",
                "bye",
                5.0,
                "turn-2",
            ),
        ]);
        // Diarization first attributes seg-a provisionally, then a corrected
        // (higher-revision) relabel wins latest-revision-wins.
        let speakers = speakers_from(vec![
            diarization_event(
                "dia-a",
                "seg-a",
                1,
                "spk-prov",
                "Speaker 2",
                DiarizationSpanStability::Provisional,
            ),
            diarization_event(
                "dia-a",
                "seg-a",
                2,
                "spk-alice",
                "Alice",
                DiarizationSpanStability::Final,
            ),
            diarization_event(
                "dia-b",
                "seg-b",
                1,
                "spk-bob",
                "Bob",
                DiarizationSpanStability::Final,
            ),
        ]);
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        // seg-a: the corrected (latest-revision) diarization attribution overrides
        // both the inline ASR label AND the earlier provisional attribution.
        assert_eq!(timeline[0].span_id, "span-a");
        assert_eq!(timeline[0].speaker_id.as_deref(), Some("spk-alice"));
        assert_eq!(timeline[0].speaker_label.as_deref(), Some("Alice"));
        // seg-b resolves to its (only) attribution.
        assert_eq!(timeline[1].speaker_id.as_deref(), Some("spk-bob"));
        assert_eq!(timeline[1].speaker_label.as_deref(), Some("Bob"));
    }

    #[test]
    fn unattributed_span_keeps_inline_speaker() {
        let ledger = ledger_from(vec![transcript_event(
            "span-a",
            "seg-a",
            2,
            "asr-inline",
            "Inline Label",
            "hi",
            1.0,
            "turn-1",
        )]);
        // Timeline attributes a different segment, so span-a is unresolved.
        let speakers = speakers_from(vec![diarization_event(
            "dia-z",
            "seg-other",
            1,
            "spk-z",
            "Zed",
            DiarizationSpanStability::Final,
        )]);
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        assert_eq!(timeline[0].speaker_id.as_deref(), Some("asr-inline"));
        assert_eq!(timeline[0].speaker_label.as_deref(), Some("Inline Label"));
    }

    #[test]
    fn groups_live_edges_by_source_segment_onto_the_right_entries() {
        let ledger = ledger_from(vec![
            transcript_event(
                "span-a",
                "seg-a",
                2,
                "spk-1",
                "Alice",
                "we ship friday",
                1.0,
                "t1",
            ),
            transcript_event(
                "span-b",
                "seg-b",
                2,
                "spk-2",
                "Bob",
                "sounds good",
                5.0,
                "t2",
            ),
        ]);
        let speakers = speakers_from(Vec::new());

        let mut graph = TemporalKnowledgeGraph::new();
        // Two edges cite seg-a; one cites seg-b.
        graph.process_extraction(
            &extraction("Alice", "Friday", "ships_on"),
            1.0,
            "Alice",
            "seg-a",
        );
        graph.process_extraction(
            &extraction("Alice", "Ship", "mentions"),
            1.0,
            "Alice",
            "seg-a",
        );
        graph.process_extraction(&extraction("Bob", "Plan", "approves"), 5.0, "Bob", "seg-b");

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        let entry_a = timeline.iter().find(|e| e.span_id == "span-a").unwrap();
        let entry_b = timeline.iter().find(|e| e.span_id == "span-b").unwrap();
        assert_eq!(
            entry_a.related_edge_ids.len(),
            2,
            "both seg-a edges land on span-a"
        );
        assert_eq!(
            entry_b.related_edge_ids.len(),
            1,
            "the seg-b edge lands on span-b"
        );
        // No cross-contamination.
        for id in &entry_b.related_edge_ids {
            assert!(!entry_a.related_edge_ids.contains(id));
        }
    }

    #[test]
    fn invalidated_edge_is_excluded_from_related_ids() {
        let ledger = ledger_from(vec![transcript_event(
            "span-a",
            "seg-a",
            2,
            "Speaker 2",
            "Speaker 2",
            "hello",
            1.0,
            "t1",
        )]);
        let speakers = speakers_from(Vec::new());

        let mut graph = TemporalKnowledgeGraph::new();
        // An edge attributed to the provisional "Speaker 2" entity on seg-a.
        graph.process_extraction(
            &extraction("Speaker 2", "Deadline", "mentions"),
            1.0,
            "Speaker 2",
            "seg-a",
        );
        let before = build_session_timeline(&ledger, &speakers, &graph);
        assert_eq!(
            before[0].related_edge_ids.len(),
            1,
            "live edge is linked pre-retcon"
        );

        // The old edge is hidden, but both contributing turns still link to
        // the live result of folding onto Alice's existing relation.
        graph.process_extraction(
            &extraction("Alice", "Deadline", "mentions"),
            2.0,
            "Alice",
            "seg-later",
        );
        let invalidated = graph.supersede_entity("Speaker 2", "Alice", 3.0, 1.0);
        assert!(invalidated > 0, "the retcon must invalidate the seg-a edge");

        let after = build_session_timeline(&ledger, &speakers, &graph);
        let live = graph.snapshot();
        assert_eq!(after[0].related_edge_ids, [live.links[0].id.clone()]);
        assert_ne!(after[0].related_edge_ids, before[0].related_edge_ids);
    }

    #[test]
    fn debug_redacts_text_and_speaker_label_but_keeps_identity() {
        let ledger = ledger_from(vec![transcript_event(
            "span-a",
            "seg-a",
            2,
            "spk-1",
            "SENSITIVE NAME",
            "SENSITIVE TRANSCRIPT CONTENT",
            1.0,
            "turn-1",
        )]);
        let speakers = speakers_from(Vec::new());
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);
        let debug = format!("{:?}", timeline[0]);

        // Content fields are redacted.
        assert!(!debug.contains("SENSITIVE TRANSCRIPT CONTENT"));
        assert!(!debug.contains("SENSITIVE NAME"));
        assert!(debug.contains("<redacted>"));
        // Stable, non-content identity fields still surface for debugging.
        assert!(debug.contains("span-a"));
        assert!(debug.contains("spk-1"));
    }

    /// A diarization span revision carrying source provenance and an ASR-span
    /// basis — the post-#498 capture shape (AssemblyAI-style source-qualified
    /// ASR ids). `source_id: None` / empty `basis_asr_span_ids` reproduce the
    /// legacy shapes directly.
    fn source_scoped_diarization_event(
        span_id: &str,
        source_id: Option<&str>,
        asr_span_id: &str,
        segment_id: &str,
        speaker_id: &str,
        speaker_label: &str,
    ) -> DiarizationSpanRevision {
        let mut revision = diarization_event(
            span_id,
            segment_id,
            1,
            speaker_id,
            speaker_label,
            DiarizationSpanStability::Final,
        );
        revision.source_id = source_id.map(str::to_string);
        revision.basis_asr_span_ids = vec![asr_span_id.to_string()];
        revision
    }

    /// #498: two sources reuse the SAME display segment id (`turn-0@final`)
    /// with distinct source-qualified ASR span ids (the AssemblyAI shape).
    /// A diarization correction on one source must NOT bleed onto the other
    /// source's turn: the pre-fix join (`winners.get(display_id)`, unfiltered)
    /// resolved BOTH entries to whichever span won the shared key.
    #[test]
    fn shared_display_segment_ids_do_not_bleed_speakers_across_sources() {
        let mut mic = transcript_event(
            "assemblyai:mic:turn-0",
            "turn-0@final",
            2,
            "asr-mic",
            "Mic Inline",
            "mic words",
            1.0,
            "turn-0",
        );
        mic.source_id = "mic".into();
        let mut system = transcript_event(
            "assemblyai:system:turn-0",
            "turn-0@final",
            2,
            "asr-system",
            "System Inline",
            "system words",
            5.0,
            "turn-0",
        );
        system.source_id = "system".into();
        let ledger = ledger_from(vec![mic, system]);
        let speakers = speakers_from(vec![
            source_scoped_diarization_event(
                "dia-mic",
                Some("mic"),
                "assemblyai:mic:turn-0",
                "turn-0@final",
                "spk-mic",
                "Mic Speaker",
            ),
            source_scoped_diarization_event(
                "dia-system",
                Some("system"),
                "assemblyai:system:turn-0",
                "turn-0@final",
                "spk-system",
                "System Speaker",
            ),
        ]);
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        let mic_entry = timeline
            .iter()
            .find(|e| e.span_id == "assemblyai:mic:turn-0")
            .expect("mic entry survives");
        let system_entry = timeline
            .iter()
            .find(|e| e.span_id == "assemblyai:system:turn-0")
            .expect("system entry survives");
        assert_eq!(mic_entry.speaker_id.as_deref(), Some("spk-mic"));
        assert_eq!(mic_entry.speaker_label.as_deref(), Some("Mic Speaker"));
        assert_eq!(system_entry.speaker_id.as_deref(), Some("spk-system"));
        assert_eq!(
            system_entry.speaker_label.as_deref(),
            Some("System Speaker"),
            "system's turn must resolve its OWN source's speaker, not the mic \
             correction sharing the display segment id `turn-0@final`"
        );
    }

    /// #498, the acceptance's "ONLY ONE source has a speaker correction"
    /// case: with the system attribution absent, the shared `turn-0@final`
    /// key maps to the mic span alone — the system event must keep its
    /// INLINE ASR speaker, never the mic correction. The pre-fix join bled
    /// the mic winner onto the system turn here too.
    #[test]
    fn a_correction_on_one_source_leaves_the_other_sources_inline_speaker_intact() {
        let mut mic = transcript_event(
            "assemblyai:mic:turn-0",
            "turn-0@final",
            2,
            "asr-mic",
            "Mic Inline",
            "mic words",
            1.0,
            "turn-0",
        );
        mic.source_id = "mic".into();
        let mut system = transcript_event(
            "assemblyai:system:turn-0",
            "turn-0@final",
            2,
            "asr-system",
            "System Inline",
            "system words",
            5.0,
            "turn-0",
        );
        system.source_id = "system".into();
        let ledger = ledger_from(vec![mic, system]);
        // ONLY the mic source is attributed.
        let speakers = speakers_from(vec![source_scoped_diarization_event(
            "dia-mic",
            Some("mic"),
            "assemblyai:mic:turn-0",
            "turn-0@final",
            "spk-mic",
            "Mic Speaker",
        )]);
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        let mic_entry = timeline
            .iter()
            .find(|e| e.span_id == "assemblyai:mic:turn-0")
            .expect("mic entry survives");
        let system_entry = timeline
            .iter()
            .find(|e| e.span_id == "assemblyai:system:turn-0")
            .expect("system entry survives");
        assert_eq!(mic_entry.speaker_id.as_deref(), Some("spk-mic"));
        assert_eq!(mic_entry.speaker_label.as_deref(), Some("Mic Speaker"));
        // Zero cross-source bleed: the system turn keeps its INLINE speaker.
        assert_eq!(system_entry.speaker_id.as_deref(), Some("asr-system"));
        assert_eq!(
            system_entry.speaker_label.as_deref(),
            Some("System Inline"),
            "the unattributed source must fall back to its inline ASR speaker, \
             not the mic source's correction on the shared display segment id"
        );
    }

    /// #498 legacy anchors: a session-level (`source_id: None`) diarization
    /// span with NO ASR-span basis — the pre-multi-source capture shape —
    /// still resolves by its segment id alone, and stays source-agnostic so
    /// a legacy single-source session replays exactly as before.
    #[test]
    fn legacy_segment_only_anchors_still_resolve_by_display_segment_id() {
        let mut legacy = transcript_event(
            "asr-span-legacy",
            "turn-0@final",
            2,
            "asr-inline",
            "Inline Speaker",
            "legacy words",
            1.0,
            "turn-0",
        );
        legacy.source_id = "mic".into();
        let ledger = ledger_from(vec![legacy]);
        let legacy_span = diarization_event(
            "dia-legacy",
            "turn-0@final",
            1,
            "spk-legacy",
            "Legacy Speaker",
            DiarizationSpanStability::Final,
        );
        // Legacy shape: no source provenance and no ASR-span pin — the
        // winner is accepted on the segment id alone.
        assert_eq!(legacy_span.source_id, None);
        assert!(legacy_span.basis_asr_span_ids.is_empty());
        let speakers = speakers_from(vec![legacy_span]);
        let graph = TemporalKnowledgeGraph::new();

        let timeline = build_session_timeline(&ledger, &speakers, &graph);

        assert_eq!(timeline[0].speaker_id.as_deref(), Some("spk-legacy"));
        assert_eq!(timeline[0].speaker_label.as_deref(), Some("Legacy Speaker"));
    }

    /// #498 latest-revision tie breaking on one basis key: the higher
    /// `revision_number` wins regardless of arrival order, and an exact
    /// revision tie is broken by the later `received_at_ms` — the same
    /// winner rule `speaker_attribution_index` has always applied.
    #[test]
    fn latest_revision_then_received_at_tie_break_on_a_shared_basis_key() {
        let mut event = transcript_event(
            "asr-span-tie",
            "turn-0@final",
            2,
            "asr-inline",
            "Inline Speaker",
            "tie words",
            1.0,
            "turn-0",
        );
        event.source_id = "mic".into();
        let ledger = ledger_from(vec![event]);
        let graph = TemporalKnowledgeGraph::new();

        // revision 2 beats revision 1 even though the older span is
        // iterated first (span_id "dia-a" sorts before "dia-b").
        let rev2 = diarization_event(
            "dia-a",
            "turn-0@final",
            2,
            "spk-two",
            "Latest Revision",
            DiarizationSpanStability::Final,
        );
        let rev1 = diarization_event(
            "dia-b",
            "turn-0@final",
            1,
            "spk-one",
            "Older Revision",
            DiarizationSpanStability::Final,
        );
        let speakers = speakers_from(vec![rev2, rev1]);
        let timeline = build_session_timeline(&ledger, &speakers, &graph);
        assert_eq!(
            timeline[0].speaker_label.as_deref(),
            Some("Latest Revision")
        );

        // Exact revision tie: the later `received_at_ms` wins ("dia-d"
        // sorts after "dia-c", so the loser is iterated and inserted first).
        let mut early = diarization_event(
            "dia-c",
            "turn-0@final",
            3,
            "spk-early",
            "Earlier Received",
            DiarizationSpanStability::Final,
        );
        early.received_at_ms = 100;
        let mut late = diarization_event(
            "dia-d",
            "turn-0@final",
            3,
            "spk-late",
            "Later Received",
            DiarizationSpanStability::Final,
        );
        late.received_at_ms = 200;
        let speakers = speakers_from(vec![early, late]);
        let timeline = build_session_timeline(&ledger, &speakers, &graph);
        assert_eq!(
            timeline[0].speaker_label.as_deref(),
            Some("Later Received"),
            "an exact revision tie must be broken by the later received_at_ms"
        );
    }

    #[test]
    fn a_named_speaker_reaches_display_segments_on_its_own_source_only() {
        use super::test_support::{anonymous_turn, rename};
        let (event, segment, span) = anonymous_turn("turn-1", "system", 1.0);
        // Another source reuses the display id; its speaker is not renamed.
        let (other_event, other_segment, other_span) = anonymous_turn("turn-1", "mic", 1.0);
        let (_, unattributed, _) = anonymous_turn("turn-2", "system", 3.0);
        let events = [event, other_event];
        let mut speakers =
            SpeakerTimeline::replay("session", [span.clone(), other_span]).expect("replay");
        let labels = |segments: &[TranscriptSegment]| {
            segments
                .iter()
                .map(|segment| segment.speaker_label.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let mut segments = [segment, other_segment, unattributed];
        resolve_segment_speakers(&mut segments, &events, &speakers);
        assert_eq!(labels(&segments), ["Speaker 1"; 3]);

        rename(&mut speakers, &span, "Ada");
        resolve_segment_speakers(&mut segments, &events, &speakers);
        assert_eq!(labels(&segments), ["Ada", "Speaker 1", "Speaker 1"]);
    }

    #[test]
    fn a_reused_display_id_leaves_the_earlier_turn_inline() {
        use super::test_support::{anonymous_turn, rename};
        // A reconnect restarted the provider's turn numbers: both turns are
        // `turn-1` with one ASR span id, so the ledger keeps only the later.
        let (_, earlier, _) = anonymous_turn("turn-1", "system", 1.0);
        let (event, later, span) = anonymous_turn("turn-1", "system", 9.0);
        let mut speakers = SpeakerTimeline::replay("session", [span.clone()]).expect("replay");
        rename(&mut speakers, &span, "Ada");
        let mut segments = [earlier, later];
        resolve_segment_speakers(&mut segments, &[event], &speakers);
        let labels: Vec<_> = segments
            .iter()
            .map(|segment| segment.speaker_label.as_deref())
            .collect();
        assert_eq!(labels, [Some("Speaker 1"), Some("Ada")]);
    }
}
