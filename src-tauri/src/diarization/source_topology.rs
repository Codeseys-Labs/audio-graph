//! Zero-ML speaker attribution from capture topology (#703).
//!
//! `DiarizationMode::SourceOnly` attributes a transcript to the capture source
//! it came from. A headset microphone and a call application's audio are
//! already separate streams when the OS hands them over, so which of them a
//! transcript belongs to needs no model: it is the transcript's `source_id`.
//!
//! What a source *is* comes from its [`AudioChannelProvenanceKind`] and from
//! nothing else, and the attribution never says more than that kind supports:
//!
//! - A `Physical` input, an `AppProcessDerived` stream and a
//!   `VirtualMeetingLane` are lanes the OS (or the meeting client) keeps
//!   apart. Each is one lane of the conversation.
//! - A `Mixed` source (system loopback, an output device) is a lane too, but
//!   of unknown content: any number of people may be in it. It is labelled as
//!   mixed audio and never as one speaker.
//! - `Unknown` and `GeneratedSourceSeparation` are not capture topology at
//!   all. They are labelled as unverified.
//!
//! The speaker id of a lane depends on the source id alone, so it is the same
//! for every transcript of the source and across restarts of the capture. The
//! provenance travels beside it, in the label and in the revision's `channel`.
//!
//! Std-only and free of any model: compiled and tested in every build,
//! including cloud-only ones.

use crate::state::AudioChannelProvenanceKind;

/// `provider` of every speaker revision this module attributes.
pub const SOURCE_TOPOLOGY_PROVIDER: &str = "source_topology";

/// Prefix of a source-topology speaker id. The rest is the hex-encoded source
/// id, as in the local-cluster ids (`identity::local_cluster_key`): ASCII, so
/// two sources stay distinct in the case-insensitive graph name index.
const SPEAKER_ID_PREFIX: &str = "source-topology:";

/// Timeline of a transcript that names no capture source.
const SESSION_TIMELINE: &str = "session";

/// How much a source's provenance says about who is in its audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLaneClaim {
    /// The capture topology keeps this lane apart from the others: a physical
    /// input, one application's audio, or a meeting client's own lane.
    TopologySeparated,
    /// A real capture lane whose content is a mix of unknown speakers.
    UnverifiedMix,
    /// Nothing about the capture topology vouches for this lane.
    Unverified,
}

/// The attribution of one capture source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTopologySpeaker {
    /// Stable for the source: derived from the source id alone.
    pub speaker_id: String,
    pub speaker_label: String,
    pub provenance: AudioChannelProvenanceKind,
    pub claim: SourceLaneClaim,
}

impl SourceTopologySpeaker {
    /// `true` when the lane is the local side of the conversation: a physical
    /// input. It is a suggestion of who speaks there, not proof (see
    /// `identity::channel`): a room microphone hears everyone in the room.
    pub fn is_local_input(&self) -> bool {
        self.provenance == AudioChannelProvenanceKind::Physical
    }

    /// The revision's `channel`: the provenance the attribution rests on.
    pub fn channel_label(&self) -> String {
        provenance_tag(self.provenance).to_owned()
    }
}

/// How much `provenance` says about who is in a source's audio.
pub fn lane_claim(provenance: AudioChannelProvenanceKind) -> SourceLaneClaim {
    match provenance {
        AudioChannelProvenanceKind::Physical
        | AudioChannelProvenanceKind::AppProcessDerived
        | AudioChannelProvenanceKind::VirtualMeetingLane => SourceLaneClaim::TopologySeparated,
        AudioChannelProvenanceKind::Mixed => SourceLaneClaim::UnverifiedMix,
        AudioChannelProvenanceKind::Unknown
        | AudioChannelProvenanceKind::GeneratedSourceSeparation => SourceLaneClaim::Unverified,
    }
}

/// Stable snake_case name of a provenance kind, for persisted channel labels.
pub fn provenance_tag(provenance: AudioChannelProvenanceKind) -> &'static str {
    match provenance {
        AudioChannelProvenanceKind::Unknown => "unknown",
        AudioChannelProvenanceKind::Physical => "physical",
        AudioChannelProvenanceKind::AppProcessDerived => "app_process_derived",
        AudioChannelProvenanceKind::VirtualMeetingLane => "virtual_meeting_lane",
        AudioChannelProvenanceKind::GeneratedSourceSeparation => "generated_source_separation",
        AudioChannelProvenanceKind::Mixed => "mixed",
    }
}

/// [`provenance_tag`] read back.
pub fn provenance_from_tag(tag: &str) -> Option<AudioChannelProvenanceKind> {
    Some(match tag {
        "unknown" => AudioChannelProvenanceKind::Unknown,
        "physical" => AudioChannelProvenanceKind::Physical,
        "app_process_derived" => AudioChannelProvenanceKind::AppProcessDerived,
        "virtual_meeting_lane" => AudioChannelProvenanceKind::VirtualMeetingLane,
        "generated_source_separation" => AudioChannelProvenanceKind::GeneratedSourceSeparation,
        "mixed" => AudioChannelProvenanceKind::Mixed,
        _ => return None,
    })
}

/// The speaker id of `source_id`'s lane.
pub fn source_topology_speaker_id(source_id: &str) -> String {
    format!("{SPEAKER_ID_PREFIX}{}", hex::encode(source_id))
}

/// `true` for a speaker id this module issued.
pub fn is_source_topology_speaker_id(speaker_id: &str) -> bool {
    speaker_id.starts_with(SPEAKER_ID_PREFIX)
}

/// The speaker timeline a source's revisions are on: the source itself.
pub fn source_topology_timeline_id(source_id: &str) -> &str {
    if source_id.is_empty() {
        SESSION_TIMELINE
    } else {
        source_id
    }
}

/// The attribution of the capture source `source_id`, whose provenance is
/// `provenance`.
pub fn source_topology_speaker(
    source_id: &str,
    provenance: AudioChannelProvenanceKind,
) -> SourceTopologySpeaker {
    let lane = hex::encode(source_id);
    let lane = if lane.is_empty() {
        SESSION_TIMELINE
    } else {
        &lane
    };
    // The name says what the lane is, never who is in it.
    let name = match provenance {
        AudioChannelProvenanceKind::Physical => "Local input",
        AudioChannelProvenanceKind::AppProcessDerived => "Remote app audio",
        AudioChannelProvenanceKind::VirtualMeetingLane => "Meeting lane",
        AudioChannelProvenanceKind::Mixed => "Mixed audio",
        AudioChannelProvenanceKind::GeneratedSourceSeparation => "Unverified generated lane",
        AudioChannelProvenanceKind::Unknown => "Unverified source",
    };
    SourceTopologySpeaker {
        speaker_id: source_topology_speaker_id(source_id),
        speaker_label: format!("{name} [{lane}]"),
        provenance,
        claim: lane_claim(provenance),
    }
}

/// The colour of the `lane_index`-th lane heard in a session, from the palette
/// every other speaker list uses.
pub fn source_topology_color(lane_index: usize) -> &'static str {
    super::SPEAKER_COLORS[lane_index % super::SPEAKER_COLORS.len()]
}

/// The id of the speaker revision that attributes `[start_time, end_time]`
/// (seconds) of `source_id`'s lane to the transcript `asr_span_id`.
///
/// A lane has one speaker entry, so the id needs no speaker in it. It does
/// need the transcript it attributes: the times are rounded to a millisecond,
/// and two transcripts of one source can round to the same stretch (two
/// OpenAI Realtime items finalized within a millisecond). They are two
/// transcripts with two ASR span ids, and each revision's basis is its own
/// transcript, so they must be two speaker spans: with one id the second
/// would be the first span's revision 1 again on another basis, and the
/// speaker timeline refuses that. With its ASR span id in it, the id is the
/// same when the same transcript is attributed again (the same revision, not
/// a second span) and different for any other transcript.
///
/// `asr_span_id` is `None` only for a stretch that no transcript stands
/// behind; such a stretch is identified by its source and times alone.
pub fn source_topology_span_id(
    source_id: &str,
    start_time: f64,
    end_time: f64,
    asr_span_id: Option<&str>,
) -> String {
    let stretch = format!(
        "{SOURCE_TOPOLOGY_PROVIDER}:{}:{}-{}",
        source_topology_timeline_id(source_id),
        millis(start_time),
        millis(end_time)
    );
    match asr_span_id.filter(|asr_span_id| !asr_span_id.is_empty()) {
        // Last, and after the fixed-shape times: an ASR span id has colons of
        // its own, and nothing after it has to be told apart from it.
        Some(asr_span_id) => format!("{stretch}:{asr_span_id}"),
        None => stretch,
    }
}

fn millis(seconds: f64) -> i64 {
    if seconds.is_finite() {
        (seconds * 1000.0).round() as i64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioChannelProvenanceKind::*;

    const ALL: [AudioChannelProvenanceKind; 6] = [
        Unknown,
        Physical,
        AppProcessDerived,
        VirtualMeetingLane,
        GeneratedSourceSeparation,
        Mixed,
    ];

    #[test]
    fn a_microphone_and_a_remote_application_are_independent_speakers() {
        let mic = source_topology_speaker("mic", Physical);
        let remote = source_topology_speaker("zoom", AppProcessDerived);

        assert_ne!(mic.speaker_id, remote.speaker_id);
        assert_ne!(mic.speaker_label, remote.speaker_label);
        assert!(mic.is_local_input());
        assert!(!remote.is_local_input());
        assert_eq!(mic.claim, SourceLaneClaim::TopologySeparated);
        assert_eq!(remote.claim, SourceLaneClaim::TopologySeparated);
        assert_eq!(mic.channel_label(), "physical");
        assert_eq!(remote.channel_label(), "app_process_derived");
    }

    #[test]
    fn a_mixed_source_is_never_claimed_as_one_verified_speaker() {
        let loopback = source_topology_speaker("system", Mixed);

        assert_eq!(loopback.claim, SourceLaneClaim::UnverifiedMix);
        assert!(!loopback.is_local_input());
        assert_eq!(loopback.provenance, Mixed);
        assert_eq!(loopback.channel_label(), "mixed");
        assert!(loopback.speaker_label.starts_with("Mixed audio"));
        // Nothing in the label reads as a person.
        assert!(!loopback.speaker_label.contains("Speaker"));
    }

    #[test]
    fn unknown_and_generated_lanes_are_unverified() {
        for provenance in [Unknown, GeneratedSourceSeparation] {
            let speaker = source_topology_speaker("lane", provenance);
            assert_eq!(speaker.claim, SourceLaneClaim::Unverified);
            assert!(speaker.speaker_label.starts_with("Unverified"));
        }
    }

    #[test]
    fn the_speaker_id_depends_on_the_source_alone() {
        let ids: std::collections::BTreeSet<_> = ALL
            .iter()
            .map(|provenance| source_topology_speaker("mic", *provenance).speaker_id)
            .collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(
            ids.into_iter().next().unwrap(),
            source_topology_speaker_id("mic")
        );
        assert!(is_source_topology_speaker_id(&source_topology_speaker_id(
            "mic"
        )));
        assert!(!is_source_topology_speaker_id("local-cluster:6d6963:0"));
        assert!(!is_source_topology_speaker_id("Speaker 1"));
    }

    #[test]
    fn source_ids_that_differ_only_by_case_stay_distinct() {
        let lower = source_topology_speaker("mic", Physical);
        let upper = source_topology_speaker("MIC", Physical);
        assert_ne!(
            lower.speaker_id.to_lowercase(),
            upper.speaker_id.to_lowercase()
        );
        assert_ne!(
            lower.speaker_label.to_lowercase(),
            upper.speaker_label.to_lowercase()
        );
    }

    #[test]
    fn a_transcript_with_no_source_is_on_the_session_timeline() {
        assert_eq!(source_topology_timeline_id(""), "session");
        assert_eq!(source_topology_timeline_id("mic"), "mic");
        let speaker = source_topology_speaker("", Unknown);
        assert_eq!(speaker.speaker_label, "Unverified source [session]");
    }

    #[test]
    fn provenance_tags_round_trip() {
        for provenance in ALL {
            assert_eq!(
                provenance_from_tag(provenance_tag(provenance)),
                Some(provenance)
            );
        }
        assert_eq!(provenance_from_tag("left"), None);
    }

    #[test]
    fn the_span_id_of_a_stretch_is_deterministic() {
        let id = source_topology_span_id("mic", 0.0, 2.0004, None);
        assert_eq!(id, "source_topology:mic:0-2000");
        assert_eq!(id, source_topology_span_id("mic", 0.0, 2.0, None));
        // An empty ASR span id names no transcript.
        assert_eq!(id, source_topology_span_id("mic", 0.0, 2.0, Some("")));
        // The same stretch of another lane is another span: simultaneous
        // speech on two sources never shares an id.
        assert_ne!(id, source_topology_span_id("zoom", 0.0, 2.0, None));
        assert_ne!(id, source_topology_span_id("mic", 0.0, 2.5, None));
        assert_eq!(
            source_topology_span_id("", f64::NAN, 1.0, None),
            "source_topology:session:0-1000"
        );
    }

    /// CodeRabbit source_topology.rs:179. Two OpenAI Realtime items finalized
    /// within the same rounded millisecond are two transcripts.
    #[test]
    fn transcripts_of_the_same_millisecond_get_span_ids_of_their_own() {
        let first = "openai_realtime:mic:item_001";
        let second = "openai_realtime:mic:item_002";
        // Both round to [1.000 s, 1.000 s] of the same lane.
        let first_id = source_topology_span_id("mic", 1.0001, 1.0003, Some(first));
        let second_id = source_topology_span_id("mic", 1.0002, 1.0004, Some(second));
        assert_eq!(
            first_id,
            "source_topology:mic:1000-1000:openai_realtime:mic:item_001"
        );
        assert_ne!(first_id, second_id);

        // Attributing the same transcript again is the same span, not a
        // second one.
        assert_eq!(
            first_id,
            source_topology_span_id("mic", 1.0001, 1.0003, Some(first))
        );
        assert_eq!(
            first_id,
            source_topology_span_id("mic", 1.0, 1.0, Some(first))
        );
        // The lane and the stretch still tell spans apart.
        assert_ne!(
            first_id,
            source_topology_span_id("zoom", 1.0, 1.0, Some(first))
        );
        assert_ne!(
            first_id,
            source_topology_span_id("mic", 1.0, 2.0, Some(first))
        );
    }
}
