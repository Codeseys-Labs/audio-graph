//! Session wiring of `DiarizationMode::SourceOnly` (#703).
//!
//! In `SourceOnly` a transcript's speaker is its capture source. The naming is
//! in `diarization::source_topology`; this is the part a speech session holds:
//! which mode is in force, and what each source's provenance is.
//!
//! A source's provenance is read from the capture manager, the one place that
//! knows what a source is, and is remembered for the session so a transcript
//! that arrives after its capture ended is attributed like the ones before it.
//! A source the capture manager does not know is `Unknown`, and is labelled as
//! unverified: nothing is inferred from a source id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use crate::audio::capture::AudioCaptureManager;
use crate::audio::mixer::MIXED_SOURCE_ID;
use crate::diarization::source_topology::{
    SourceTopologySpeaker, source_topology_color, source_topology_speaker,
};
use crate::settings::DiarizationMode;
use crate::state::{AudioChannelProvenanceKind, SpeakerInfo, TranscriptSegment};

/// How many times a provenance lookup tries the capture manager's lock, and
/// how long it waits between tries. The lock is held across a capture start or
/// stop; a transcript waits this long for it and no longer.
const LOOKUP_ATTEMPTS: u32 = 20;
const LOOKUP_BACKOFF: Duration = Duration::from_millis(1);

/// The session's source attribution. Inactive unless the diarization mode is
/// `SourceOnly`; cloning shares the session's state.
#[derive(Clone, Default)]
pub(crate) struct SourceAttribution {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    capture_manager: Option<Arc<Mutex<AudioCaptureManager>>>,
    lanes: Mutex<Lanes>,
}

#[derive(Default)]
struct Lanes {
    provenance: HashMap<String, AudioChannelProvenanceKind>,
    /// Speaking totals per source, in the order the sources were first heard.
    stats: Vec<LaneStats>,
}

struct LaneStats {
    source_id: String,
    total_speaking_time: f64,
    segment_count: u32,
}

/// What the sources capturing now are, or `None` when the capture manager
/// stays locked past the bounded wait.
pub(crate) fn capture_source_kinds(
    capture_manager: &Mutex<AudioCaptureManager>,
) -> Option<HashMap<String, AudioChannelProvenanceKind>> {
    let mut attempt = 0;
    loop {
        match capture_manager.try_lock() {
            Ok(manager) => return Some(manager.speaker_channel_kinds()),
            Err(TryLockError::Poisoned(poisoned)) => {
                return Some(poisoned.into_inner().speaker_channel_kinds());
            }
            Err(TryLockError::WouldBlock) => {
                attempt += 1;
                if attempt >= LOOKUP_ATTEMPTS {
                    return None;
                }
                std::thread::sleep(LOOKUP_BACKOFF);
            }
        }
    }
}

impl SourceAttribution {
    /// The attribution of a session under `mode`, reading provenance from
    /// `capture_manager`.
    pub(crate) fn for_mode(
        mode: DiarizationMode,
        capture_manager: &Arc<Mutex<AudioCaptureManager>>,
    ) -> Self {
        if mode != DiarizationMode::SourceOnly {
            return Self::default();
        }
        let attribution = Self {
            inner: Some(Arc::new(Inner {
                capture_manager: Some(Arc::clone(capture_manager)),
                lanes: Mutex::default(),
            })),
        };
        // The sources capturing now, before any of them can end.
        if let Some(inner) = &attribution.inner {
            inner.refresh();
        }
        attribution
    }

    /// A `SourceOnly` attribution over a fixed set of sources.
    #[cfg(test)]
    pub(crate) fn with_sources<I, S>(sources: I) -> Self
    where
        I: IntoIterator<Item = (S, AudioChannelProvenanceKind)>,
        S: Into<String>,
    {
        Self {
            inner: Some(Arc::new(Inner {
                capture_manager: None,
                lanes: Mutex::new(Lanes {
                    provenance: sources
                        .into_iter()
                        .map(|(source_id, kind)| (source_id.into(), kind))
                        .collect(),
                    stats: Vec::new(),
                }),
            })),
        }
    }

    /// `true` when the session attributes speakers from capture topology.
    pub(crate) fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// The attribution of `source_id`'s lane, or `None` outside `SourceOnly`.
    pub(crate) fn speaker(&self, source_id: &str) -> Option<SourceTopologySpeaker> {
        let inner = self.inner.as_ref()?;
        Some(source_topology_speaker(
            source_id,
            inner.provenance(source_id),
        ))
    }

    /// Attributes `segment` to its capture source. Whatever speaker it carried
    /// is replaced: in `SourceOnly` no other attribution stands. `None`, and
    /// the segment untouched, outside `SourceOnly`.
    pub(crate) fn attribute(
        &self,
        segment: &mut TranscriptSegment,
    ) -> Option<SourceTopologySpeaker> {
        let speaker = self.speaker(&segment.source_id)?;
        segment.speaker_id = Some(speaker.speaker_id.clone());
        segment.speaker_label = Some(speaker.speaker_label.clone());
        Some(speaker)
    }

    /// Counts `segment` towards its lane and returns the lane's totals for the
    /// speaker list. Call once per final transcript.
    pub(crate) fn record(
        &self,
        speaker: &SourceTopologySpeaker,
        segment: &TranscriptSegment,
    ) -> Option<SpeakerInfo> {
        let inner = self.inner.as_ref()?;
        let mut lanes = inner.lanes.lock().unwrap_or_else(|p| p.into_inner());
        let index = match lanes
            .stats
            .iter()
            .position(|lane| lane.source_id == segment.source_id)
        {
            Some(index) => index,
            None => {
                lanes.stats.push(LaneStats {
                    source_id: segment.source_id.clone(),
                    total_speaking_time: 0.0,
                    segment_count: 0,
                });
                lanes.stats.len() - 1
            }
        };
        let lane = &mut lanes.stats[index];
        let duration = segment.end_time - segment.start_time;
        if duration.is_finite() && duration > 0.0 {
            lane.total_speaking_time += duration;
        }
        lane.segment_count = lane.segment_count.saturating_add(1);
        Some(SpeakerInfo {
            id: speaker.speaker_id.clone(),
            label: speaker.speaker_label.clone(),
            color: source_topology_color(index).to_string(),
            total_speaking_time: lane.total_speaking_time,
            segment_count: lane.segment_count,
        })
    }
}

impl Inner {
    fn provenance(&self, source_id: &str) -> AudioChannelProvenanceKind {
        // The mixer's stream is the sum of the sources, whatever they are.
        if source_id == MIXED_SOURCE_ID {
            return AudioChannelProvenanceKind::Mixed;
        }
        if let Some(kind) = self.known(source_id) {
            return kind;
        }
        self.refresh();
        self.known(source_id)
            .unwrap_or(AudioChannelProvenanceKind::Unknown)
    }

    fn known(&self, source_id: &str) -> Option<AudioChannelProvenanceKind> {
        self.lanes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .provenance
            .get(source_id)
            .copied()
    }

    /// Learns the provenance of the sources capturing now. A source already
    /// known keeps what was learned first: a lane does not change kind
    /// part-way through a session.
    fn refresh(&self) {
        let Some(capture_manager) = &self.capture_manager else {
            return;
        };
        let Some(kinds) = capture_source_kinds(capture_manager) else {
            return;
        };
        let mut lanes = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        for (source_id, kind) in kinds {
            lanes.provenance.entry(source_id).or_insert(kind);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AudioChannelProvenanceKind::*;

    fn segment(source_id: &str, start_time: f64, end_time: f64) -> TranscriptSegment {
        TranscriptSegment {
            id: format!("{source_id}-{start_time}"),
            source_id: source_id.to_string(),
            speaker_id: Some("Speaker 7".into()),
            speaker_label: Some("Speaker 7".into()),
            text: "hello".into(),
            start_time,
            end_time,
            confidence: 0.9,
        }
    }

    #[test]
    fn outside_source_only_a_segment_is_left_alone() {
        let manager = Arc::new(Mutex::new(AudioCaptureManager::new()));
        for mode in [
            DiarizationMode::Off,
            DiarizationMode::Provider,
            DiarizationMode::Local,
            DiarizationMode::Hybrid,
        ] {
            let attribution = SourceAttribution::for_mode(mode, &manager);
            assert!(!attribution.is_active());
            let mut seg = segment("mic", 0.0, 1.0);
            assert_eq!(attribution.attribute(&mut seg), None);
            assert_eq!(seg.speaker_id.as_deref(), Some("Speaker 7"));
        }
        assert!(SourceAttribution::for_mode(DiarizationMode::SourceOnly, &manager).is_active());
    }

    #[test]
    fn a_segment_is_attributed_to_its_source_and_any_other_speaker_is_replaced() {
        let attribution =
            SourceAttribution::with_sources([("mic", Physical), ("zoom", AppProcessDerived)]);
        let mut mic = segment("mic", 0.0, 1.0);
        let mut zoom = segment("zoom", 0.5, 1.5);
        let mic_speaker = attribution.attribute(&mut mic).unwrap();
        let zoom_speaker = attribution.attribute(&mut zoom).unwrap();

        assert_eq!(mic.speaker_id.as_deref(), Some("source-topology:6d6963"));
        assert_eq!(mic.speaker_label.as_deref(), Some("Local input [6d6963]"));
        assert_eq!(zoom.speaker_id.as_deref(), Some("source-topology:7a6f6f6d"));
        assert_eq!(mic_speaker.provenance, Physical);
        assert_eq!(zoom_speaker.provenance, AppProcessDerived);
    }

    #[test]
    fn the_mixers_stream_and_an_unknown_source_are_never_one_verified_speaker() {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        let mixed = attribution.speaker(MIXED_SOURCE_ID).unwrap();
        assert_eq!(mixed.provenance, Mixed);
        assert!(mixed.speaker_label.starts_with("Mixed audio"));

        let stray = attribution.speaker("deepgram-stream").unwrap();
        assert_eq!(stray.provenance, Unknown);
        assert!(stray.speaker_label.starts_with("Unverified source"));
    }

    #[test]
    fn a_source_the_capture_manager_does_not_know_is_unknown() {
        let manager = Arc::new(Mutex::new(AudioCaptureManager::new()));
        let attribution = SourceAttribution::for_mode(DiarizationMode::SourceOnly, &manager);
        assert_eq!(attribution.speaker("mic").unwrap().provenance, Unknown);

        // A held lock bounds the wait; it does not block the transcript.
        let held = manager.lock().unwrap();
        assert_eq!(attribution.speaker("mic").unwrap().provenance, Unknown);
        drop(held);
    }

    #[test]
    fn lanes_are_counted_apart_in_the_order_they_were_heard() {
        let attribution =
            SourceAttribution::with_sources([("mic", Physical), ("zoom", AppProcessDerived)]);
        let record = |source: &str, start: f64, end: f64| {
            let mut seg = segment(source, start, end);
            let speaker = attribution.attribute(&mut seg).unwrap();
            attribution.record(&speaker, &seg).unwrap()
        };
        let zoom = record("zoom", 0.0, 2.0);
        let mic = record("mic", 0.5, 1.5);
        let zoom_again = record("zoom", 2.0, 3.0);

        assert_eq!(zoom.color, source_topology_color(0));
        assert_eq!(mic.color, source_topology_color(1));
        assert_eq!((mic.segment_count, mic.total_speaking_time), (1, 1.0));
        assert_eq!(zoom_again.id, zoom.id);
        assert_eq!(
            (zoom_again.segment_count, zoom_again.total_speaking_time),
            (2, 3.0)
        );
        // An inactive attribution records nothing.
        let inactive = SourceAttribution::default();
        let mut seg = segment("mic", 0.0, 1.0);
        let speaker = attribution.attribute(&mut seg).unwrap();
        assert!(inactive.record(&speaker, &seg).is_none());
    }
}
