//! Per-source feed of the processed-audio bus into local diarization (#702).
//!
//! Local diarization is a consumer of the processed-audio bus
//! (`ProcessedAudioConsumerStage::Diarization`, per-source lanes only). This
//! module is the part of that consumer with no engine in it: it decides which
//! lane a bus chunk belongs to and where on the lane's clock the chunk sits.
//!
//! Each capture source gets one lane. A lane's clock is the source's own
//! capture timestamp, in samples at 16 kHz, so a diarization span and a
//! transcript segment of the same source are on one timeline. The clock moves
//! by exactly the samples fed: bus chunks are non-overlapping, unlike ASR
//! accumulation windows, which repeat their tail. Audio that never reaches the
//! lane — a capture gap, or chunks the consumer's bounded queue dropped — moves
//! the clock forward without being fed, so later spans stay aligned.
//!
//! Std-only and compiled in every build; the engines behind a lane are
//! feature-gated elsewhere.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use super::SessionSpeakerSpan;
use crate::audio::mixer::MIXED_SOURCE_ID;
use crate::audio::pipeline::{PROCESSED_AUDIO_SAMPLE_RATE_HZ, ProcessedAudioChunk};

/// Sample rate of every lane (the processed-audio bus rate).
pub const DIARIZATION_BUS_SAMPLE_RATE: u32 = PROCESSED_AUDIO_SAMPLE_RATE_HZ;

/// Timestamp slack, in samples (2 ms), within which a chunk still counts as
/// directly following the previous one. Matches the pipeline's own jitter
/// allowance, so a boundary the pipeline did not report is not invented here.
const CLOCK_TOLERANCE_SAMPLES: u64 = 32;

/// Most lanes one session opens. A lane owns a diarization engine, so the cap
/// bounds model memory and threads; chunks of further sources are counted and
/// left undiarized.
pub const MAX_DIARIZATION_LANES: usize = 8;

/// Recent spans kept per lane for transcript overlap labelling. A transcript
/// segment only ever overlaps very recent spans.
pub const SPAN_HISTORY: usize = 512;

/// Capture timestamp to a 16 kHz sample position, rounded to nearest.
pub fn timestamp_to_samples(timestamp: Duration) -> u64 {
    let samples = (timestamp.as_nanos() * u128::from(DIARIZATION_BUS_SAMPLE_RATE) + 500_000_000)
        / 1_000_000_000;
    u64::try_from(samples).unwrap_or(u64::MAX)
}

/// A 16 kHz sample position in seconds.
pub fn samples_to_seconds(samples: u64) -> f64 {
    samples as f64 / f64::from(DIARIZATION_BUS_SAMPLE_RATE)
}

/// How a chunk relates to the audio already fed to its lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedStep {
    /// The lane's first chunk: the clock starts at its capture position.
    Anchored,
    /// The chunk directly follows the previous one.
    Contiguous,
    /// Audio is missing before the chunk: the clock skips ahead over it.
    Gap { missing_samples: u64 },
    /// The source's clock changed: the lane's clock restarts at the chunk.
    ClockReset,
}

/// Where a chunk goes on its lane's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedAdvance {
    pub step: FeedStep,
    /// Clock position of the chunk's first sample.
    pub start: u64,
    /// The lane's clock must be moved to `start` before the chunk is pushed.
    pub reposition: bool,
}

/// One lane's clock: the capture position of the next sample to feed.
#[derive(Debug, Default, Clone)]
pub struct DiarizationFeedClock {
    next: Option<u64>,
    clock_generation: Option<u64>,
}

impl DiarizationFeedClock {
    /// Place a chunk of `num_samples` on the clock and advance past it.
    ///
    /// `timestamp` is the capture position of the chunk's first sample,
    /// `clock_generation` its source clock generation, and `clock_changed`
    /// whether a boundary before it changed the source's clock.
    pub fn advance(
        &mut self,
        timestamp: Option<Duration>,
        clock_generation: u64,
        clock_changed: bool,
        num_samples: usize,
    ) -> FeedAdvance {
        let observed = timestamp.map(timestamp_to_samples);
        let new_generation = self
            .clock_generation
            .is_some_and(|previous| previous != clock_generation);
        self.clock_generation = Some(clock_generation);

        let (step, start, reposition) = match (self.next, observed) {
            (None, observed) => (FeedStep::Anchored, observed.unwrap_or(0), true),
            (Some(_), Some(observed)) if new_generation || clock_changed => {
                (FeedStep::ClockReset, observed, true)
            }
            (Some(expected), Some(observed))
                if observed > expected.saturating_add(CLOCK_TOLERANCE_SAMPLES) =>
            {
                let missing_samples = observed - expected;
                (FeedStep::Gap { missing_samples }, observed, true)
            }
            (Some(expected), Some(observed))
                if observed.saturating_add(CLOCK_TOLERANCE_SAMPLES) < expected =>
            {
                // The source stepped back without reporting why. Follow it:
                // transcript times of this source step back the same way.
                (FeedStep::ClockReset, observed, true)
            }
            // Untimed audio, or a timestamp within jitter: keep counting.
            (Some(expected), _) => (FeedStep::Contiguous, expected, false),
        };
        self.next = Some(start.saturating_add(num_samples as u64));
        FeedAdvance {
            step,
            start,
            reposition,
        }
    }

    /// Clock position of the next sample to feed (0 before the first chunk).
    pub fn position(&self) -> u64 {
        self.next.unwrap_or(0)
    }
}

/// The engine side of one lane.
pub trait DiarizationLane {
    /// Move the lane's clock so the next pushed sample sits at `position`
    /// (capture-clock samples at 16 kHz).
    fn set_clock(&mut self, position: u64);
    /// Feed samples that directly follow the lane's clock position.
    fn push(&mut self, samples: &[f32]);
}

/// Counters for one session of the bus consumer. Counts only: no source ids,
/// no audio.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiarizationBusStats {
    /// Chunks fed to a lane.
    pub fed_chunks: u64,
    /// Samples fed to a lane.
    pub fed_samples: u64,
    /// Times a lane's clock skipped ahead over missing audio.
    pub gap_events: u64,
    /// Samples skipped over that way.
    pub gap_samples: u64,
    /// Times a lane's clock restarted with its source's clock.
    pub clock_resets: u64,
    /// Chunks refused: the synthetic mixed stream, or not 16 kHz finite PCM.
    pub rejected_chunks: u64,
    /// Chunks of a source that has no lane (engine unavailable, or lane cap).
    pub unserved_chunks: u64,
}

/// What [`PerSourceDiarizationRouter::route`] did with a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteOutcome {
    Fed(FeedAdvance),
    /// Nothing to feed (no samples).
    Empty,
    Rejected,
    Unserved,
}

struct LaneSlot<L> {
    clock: DiarizationFeedClock,
    lane: L,
}

/// Routes bus chunks to one lane per capture source.
///
/// Two sources interleaved on the bus never share a lane, and a source's audio
/// reaches its lane once, in order, with no repeated samples.
pub struct PerSourceDiarizationRouter<L> {
    /// `None` records a source whose lane could not be opened, so opening is
    /// not retried on every chunk.
    lanes: HashMap<Arc<str>, Option<LaneSlot<L>>>,
    stats: DiarizationBusStats,
}

impl<L> Default for PerSourceDiarizationRouter<L> {
    fn default() -> Self {
        Self {
            lanes: HashMap::new(),
            stats: DiarizationBusStats::default(),
        }
    }
}

impl<L: DiarizationLane> PerSourceDiarizationRouter<L> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one bus chunk to its source's lane, opening the lane with
    /// `open_lane` the first time the source is seen.
    pub fn route(
        &mut self,
        chunk: &ProcessedAudioChunk,
        open_lane: impl FnOnce(&str) -> Option<L>,
    ) -> RouteOutcome {
        if chunk.source_id.as_ref() == MIXED_SOURCE_ID || !chunk.matches_processed_audio_contract()
        {
            self.stats.rejected_chunks += 1;
            return RouteOutcome::Rejected;
        }
        if chunk.data.is_empty() {
            return RouteOutcome::Empty;
        }
        if !self.lanes.contains_key(&chunk.source_id) {
            let lane = if self.lanes.len() < MAX_DIARIZATION_LANES {
                open_lane(&chunk.source_id)
            } else {
                None
            };
            self.lanes.insert(
                Arc::clone(&chunk.source_id),
                lane.map(|lane| LaneSlot {
                    clock: DiarizationFeedClock::default(),
                    lane,
                }),
            );
        }
        let Some(Some(slot)) = self.lanes.get_mut(&chunk.source_id) else {
            self.stats.unserved_chunks += 1;
            return RouteOutcome::Unserved;
        };

        let advance = slot.clock.advance(
            chunk.timestamp,
            chunk.metadata.clock_generation,
            chunk.metadata.has_clock_change(),
            chunk.data.len(),
        );
        if advance.reposition {
            slot.lane.set_clock(advance.start);
        }
        slot.lane.push(&chunk.data);

        self.stats.fed_chunks += 1;
        self.stats.fed_samples += chunk.data.len() as u64;
        match advance.step {
            FeedStep::Gap { missing_samples } => {
                self.stats.gap_events += 1;
                self.stats.gap_samples += missing_samples;
            }
            FeedStep::ClockReset => self.stats.clock_resets += 1,
            FeedStep::Anchored | FeedStep::Contiguous => {}
        }
        RouteOutcome::Fed(advance)
    }

    pub fn stats(&self) -> DiarizationBusStats {
        self.stats
    }

    /// Lanes that were opened.
    pub fn lane_count(&self) -> usize {
        self.lanes.values().flatten().count()
    }

    pub fn lane(&self, source_id: &str) -> Option<&L> {
        self.lanes.get(source_id)?.as_ref().map(|slot| &slot.lane)
    }

    /// End the session: hand every opened lane back for shutdown.
    pub fn into_lanes(self) -> Vec<L> {
        self.lanes
            .into_values()
            .flatten()
            .map(|slot| slot.lane)
            .collect()
    }
}

/// A speaker span on a streaming engine's own sample counter (samples at
/// 16 kHz since the engine's first sample).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSpeakerSpan {
    pub start_sample: u64,
    pub end_sample: u64,
    pub speaker: u32,
}

/// Maps a streaming engine's own sample counter onto its lane's clock.
///
/// A streaming engine counts the samples it was fed and knows nothing of gaps
/// or clock restarts. Each clock move is recorded as an anchor — "engine sample
/// E sits at clock position C" — and a span is placed with the anchor that
/// covers its start.
#[derive(Debug, Default, Clone)]
pub struct StreamClockMap {
    engine_samples: u64,
    /// `(engine sample, clock position)`, oldest first.
    anchors: VecDeque<(u64, u64)>,
}

impl StreamClockMap {
    /// Anchors kept. Spans arrive within a few seconds of their audio, so
    /// only the most recent clock moves can still be referenced.
    const MAX_ANCHORS: usize = 16;

    /// The next sample pushed to the engine sits at `position` on the clock.
    pub fn set_clock(&mut self, position: u64) {
        match self.anchors.back_mut() {
            Some(last) if last.0 == self.engine_samples => last.1 = position,
            _ => self.anchors.push_back((self.engine_samples, position)),
        }
        while self.anchors.len() > Self::MAX_ANCHORS {
            self.anchors.pop_front();
        }
    }

    /// `samples` more samples were pushed to the engine.
    pub fn advance(&mut self, samples: usize) {
        self.engine_samples += samples as u64;
    }

    /// Place an engine span on the clock, as `[start, end)` clock positions.
    /// A span is cut at the next clock move, so it never covers audio the
    /// engine did not see as contiguous.
    pub fn span_to_clock(&self, start_sample: u64, end_sample: u64) -> (u64, u64) {
        let index = self
            .anchors
            .iter()
            .rposition(|(engine, _)| *engine <= start_sample);
        let Some((engine, clock)) = index
            .and_then(|index| self.anchors.get(index))
            .or(self.anchors.front())
            .copied()
        else {
            return (start_sample, end_sample.max(start_sample));
        };
        let end_sample = index
            .and_then(|index| self.anchors.get(index + 1))
            .map_or(end_sample, |(next_engine, _)| end_sample.min(*next_engine))
            .max(start_sample);
        let place = |sample: u64| {
            if sample >= engine {
                clock.saturating_add(sample - engine)
            } else {
                clock.saturating_sub(engine - sample)
            }
        };
        (place(start_sample), place(end_sample))
    }
}

/// Recent speaker spans of every live lane, shared between the bus consumer
/// (which records them) and the ASR workers (which label transcripts by time
/// overlap). Cheap to clone; empty when no local lane is running.
#[derive(Debug, Clone, Default)]
pub struct LocalDiarizationSpans {
    lanes: Arc<RwLock<HashMap<String, VecDeque<SessionSpeakerSpan>>>>,
}

impl LocalDiarizationSpans {
    /// Record a span of `source_id`'s lane, keeping the most recent
    /// [`SPAN_HISTORY`].
    pub fn record(&self, source_id: &str, span: SessionSpeakerSpan) {
        let mut lanes = self
            .lanes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let spans = lanes.entry(source_id.to_owned()).or_default();
        spans.push_back(span);
        while spans.len() > SPAN_HISTORY {
            spans.pop_front();
        }
    }

    /// The speaker of `source_id`'s lane that overlaps `[start, end]` (seconds
    /// on the source's capture clock) the most, or `None` when the lane has not
    /// covered that time yet or the source has no lane.
    pub fn overlap_speaker(&self, source_id: &str, start: f64, end: f64) -> Option<u32> {
        let spans: Vec<SessionSpeakerSpan> = {
            let lanes = self
                .lanes
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            lanes.get(source_id)?.iter().copied().collect()
        };
        super::overlap_speaker_for_segment(start, end, &spans)
    }

    /// Spans currently kept for `source_id`.
    pub fn span_count(&self, source_id: &str) -> usize {
        self.lanes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(source_id)
            .map_or(0, VecDeque::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::pipeline::{
        AudioDiscontinuity, AudioSegmentBoundary, PROCESSED_AUDIO_CHUNK_FRAMES,
    };
    use crate::diarization::worker::{FedClock, window_start_sample};

    const CHUNK: usize = PROCESSED_AUDIO_CHUNK_FRAMES;
    const SR: u64 = DIARIZATION_BUS_SAMPLE_RATE as u64;

    /// A lane with the live worker's own clock arithmetic and nothing else.
    #[derive(Default)]
    struct RecordingLane {
        clock: FedClock,
        pushed: Vec<f32>,
        moves: Vec<u64>,
    }

    impl DiarizationLane for RecordingLane {
        fn set_clock(&mut self, position: u64) {
            self.clock.set(position);
            self.moves.push(position);
        }

        fn push(&mut self, samples: &[f32]) {
            self.clock.advance(samples.len());
            self.pushed.extend_from_slice(samples);
        }
    }

    fn chunk(source: &str, index: u64, sample: f32) -> ProcessedAudioChunk {
        chunk_at(
            source,
            Some(Duration::from_millis(index * 32)),
            CHUNK,
            sample,
        )
    }

    fn chunk_at(
        source: &str,
        timestamp: Option<Duration>,
        len: usize,
        sample: f32,
    ) -> ProcessedAudioChunk {
        ProcessedAudioChunk {
            source_id: source.into(),
            data: vec![sample; len],
            sample_rate: DIARIZATION_BUS_SAMPLE_RATE,
            num_frames: len,
            timestamp,
            metadata: Default::default(),
        }
    }

    fn route(
        router: &mut PerSourceDiarizationRouter<RecordingLane>,
        chunk: &ProcessedAudioChunk,
    ) -> RouteOutcome {
        router.route(chunk, |_| Some(RecordingLane::default()))
    }

    #[test]
    fn timestamps_map_to_sample_positions() {
        assert_eq!(timestamp_to_samples(Duration::ZERO), 0);
        assert_eq!(timestamp_to_samples(Duration::from_millis(32)), 512);
        assert_eq!(timestamp_to_samples(Duration::from_secs(3_600)), 3_600 * SR);
        // 31.25 µs is half a sample: rounds to the nearest.
        assert_eq!(timestamp_to_samples(Duration::from_nanos(31_249)), 0);
        assert_eq!(timestamp_to_samples(Duration::from_nanos(31_250)), 1);
        assert_eq!(samples_to_seconds(24_000), 1.5);
    }

    #[test]
    fn continuous_audio_advances_the_clock_by_exactly_its_duration() {
        let mut router = PerSourceDiarizationRouter::new();
        // 30 s of bus audio starting 12.8 s into the capture.
        let first = 400u64;
        let chunks = 30 * SR as usize / CHUNK + 1;
        for index in 0..chunks as u64 {
            let outcome = route(&mut router, &chunk("mic", first + index, 0.1));
            let RouteOutcome::Fed(advance) = outcome else {
                panic!("chunk was not fed: {outcome:?}");
            };
            assert_eq!(advance.start, (first + index) * CHUNK as u64);
            assert_eq!(advance.reposition, index == 0, "one anchor, no later moves");
        }

        let lane = router.lane("mic").unwrap();
        let fed = (chunks * CHUNK) as u64;
        assert_eq!(lane.pushed.len() as u64, fed);
        assert_eq!(
            lane.clock.get(),
            first * CHUNK as u64 + fed,
            "the clock moved by the audio fed, not by 1.33x of it"
        );
        assert_eq!(lane.moves, vec![first * CHUNK as u64]);
        // The live worker stamps a window from this clock: a 10 s window ends
        // at the capture position of the newest sample.
        let window = 10 * SR as usize;
        assert_eq!(
            window_start_sample(lane.clock.get(), window),
            first * CHUNK as u64 + fed - window as u64
        );
        let stats = router.stats();
        assert_eq!(stats.fed_samples, fed);
        assert_eq!(stats.gap_events, 0);
        assert_eq!(stats.clock_resets, 0);
    }

    #[test]
    fn untimed_audio_counts_from_zero() {
        let mut router = PerSourceDiarizationRouter::new();
        for _ in 0..4 {
            route(&mut router, &chunk_at("mic", None, CHUNK, 0.1));
        }
        let lane = router.lane("mic").unwrap();
        assert_eq!(lane.moves, vec![0]);
        assert_eq!(lane.clock.get(), 4 * CHUNK as u64);
    }

    #[test]
    fn missing_audio_moves_the_clock_without_being_fed() {
        let mut router = PerSourceDiarizationRouter::new();
        route(&mut router, &chunk("mic", 0, 0.1));
        route(&mut router, &chunk("mic", 1, 0.1));
        // Chunks 2..=4 never arrive (dropped from the consumer's full queue).
        let outcome = route(&mut router, &chunk("mic", 5, 0.2));

        assert_eq!(
            outcome,
            RouteOutcome::Fed(FeedAdvance {
                step: FeedStep::Gap {
                    missing_samples: 3 * CHUNK as u64
                },
                start: 5 * CHUNK as u64,
                reposition: true,
            })
        );
        let lane = router.lane("mic").unwrap();
        assert_eq!(lane.pushed.len(), 3 * CHUNK, "only real audio is fed");
        assert_eq!(lane.clock.get(), 6 * CHUNK as u64, "the clock kept time");
        let stats = router.stats();
        assert_eq!(stats.gap_events, 1);
        assert_eq!(stats.gap_samples, 3 * CHUNK as u64);
    }

    #[test]
    fn timestamp_jitter_is_not_a_gap() {
        let mut clock = DiarizationFeedClock::default();
        clock.advance(Some(Duration::ZERO), 0, false, CHUNK);
        let late = Duration::from_millis(32) + Duration::from_micros(1_500);
        let advance = clock.advance(Some(late), 0, false, CHUNK);
        assert_eq!(advance.step, FeedStep::Contiguous);
        assert_eq!(advance.start, CHUNK as u64);
        assert!(!advance.reposition);
        assert_eq!(clock.position(), 2 * CHUNK as u64);
    }

    #[test]
    fn a_source_clock_change_restarts_the_lane_clock() {
        let mut router = PerSourceDiarizationRouter::new();
        route(&mut router, &chunk("mic", 1_000, 0.1));

        let mut reset = chunk("mic", 2, 0.1);
        reset.metadata.clock_generation = 1;
        reset.metadata.boundaries.push(AudioSegmentBoundary {
            clock_generation: 1,
            timestamp: reset.timestamp,
            discontinuities: vec![AudioDiscontinuity::ClockReset {
                previous_expected: Duration::from_millis(32_032),
                observed: Duration::from_millis(64),
            }],
            previous_input_rate_hz: Some(48_000),
            discarded_input_frames: 0,
        });
        let outcome = route(&mut router, &reset);

        assert_eq!(
            outcome,
            RouteOutcome::Fed(FeedAdvance {
                step: FeedStep::ClockReset,
                start: 2 * CHUNK as u64,
                reposition: true,
            })
        );
        assert_eq!(router.lane("mic").unwrap().clock.get(), 3 * CHUNK as u64);
        assert_eq!(router.stats().clock_resets, 1);

        // A new generation alone, with no boundary on the chunk, also restarts.
        let mut later = chunk("mic", 500, 0.1);
        later.metadata.clock_generation = 2;
        let RouteOutcome::Fed(advance) = route(&mut router, &later) else {
            panic!("chunk was not fed");
        };
        assert_eq!(advance.step, FeedStep::ClockReset);

        // An unexplained step back is followed too.
        let mut back = chunk("mic", 10, 0.1);
        back.metadata.clock_generation = 2;
        let RouteOutcome::Fed(advance) = route(&mut router, &back) else {
            panic!("chunk was not fed");
        };
        assert_eq!(advance.step, FeedStep::ClockReset);
        assert_eq!(advance.start, 10 * CHUNK as u64);
    }

    #[test]
    fn interleaved_sources_feed_separate_lanes() {
        let mut router = PerSourceDiarizationRouter::new();
        // The bus delivers the two sources interleaved, on unrelated clocks.
        for index in 0..50u64 {
            route(&mut router, &chunk("mic", index, 0.25));
            route(&mut router, &chunk("system", 9_000 + index, -0.5));
        }

        assert_eq!(router.lane_count(), 2);
        let mic = router.lane("mic").unwrap();
        let system = router.lane("system").unwrap();
        assert_eq!(mic.pushed.len(), 50 * CHUNK);
        assert_eq!(system.pushed.len(), 50 * CHUNK);
        assert!(mic.pushed.iter().all(|sample| *sample == 0.25));
        assert!(system.pushed.iter().all(|sample| *sample == -0.5));
        assert_eq!(mic.clock.get(), 50 * CHUNK as u64);
        assert_eq!(system.clock.get(), 9_050 * CHUNK as u64);
        assert_eq!(mic.moves.len(), 1);
        assert_eq!(system.moves.len(), 1);
        assert_eq!(router.stats().gap_events, 0);
    }

    #[test]
    fn the_mixed_stream_and_malformed_chunks_are_refused() {
        let mut router = PerSourceDiarizationRouter::new();
        let mixed = chunk(MIXED_SOURCE_ID, 0, 0.1);
        assert_eq!(route(&mut router, &mixed), RouteOutcome::Rejected);

        let mut wrong_rate = chunk("mic", 0, 0.1);
        wrong_rate.sample_rate = 48_000;
        assert_eq!(route(&mut router, &wrong_rate), RouteOutcome::Rejected);

        let mut not_finite = chunk("mic", 0, 0.1);
        not_finite.data[3] = f32::NAN;
        assert_eq!(route(&mut router, &not_finite), RouteOutcome::Rejected);

        let empty = chunk_at("mic", Some(Duration::ZERO), 0, 0.0);
        assert_eq!(route(&mut router, &empty), RouteOutcome::Empty);

        assert_eq!(router.lane_count(), 0);
        assert_eq!(router.stats().rejected_chunks, 3);
        assert_eq!(router.stats().fed_chunks, 0);
    }

    #[test]
    fn a_source_without_a_lane_is_counted_and_not_reopened() {
        let mut router = PerSourceDiarizationRouter::<RecordingLane>::new();
        let mut attempts = 0;
        for index in 0..3 {
            let outcome = router.route(&chunk("mic", index, 0.1), |_| {
                attempts += 1;
                None
            });
            assert_eq!(outcome, RouteOutcome::Unserved);
        }
        assert_eq!(attempts, 1, "a failed lane is not retried per chunk");
        assert_eq!(router.stats().unserved_chunks, 3);
        assert_eq!(router.lane_count(), 0);
        assert!(router.into_lanes().is_empty());
    }

    #[test]
    fn lanes_are_capped() {
        let mut router = PerSourceDiarizationRouter::new();
        for index in 0..MAX_DIARIZATION_LANES + 2 {
            route(&mut router, &chunk(&format!("source-{index}"), 0, 0.1));
        }
        assert_eq!(router.lane_count(), MAX_DIARIZATION_LANES);
        assert_eq!(router.stats().unserved_chunks, 2);
        assert_eq!(router.into_lanes().len(), MAX_DIARIZATION_LANES);
    }

    #[test]
    fn stream_clock_map_places_spans_across_clock_moves() {
        let mut map = StreamClockMap::default();
        assert_eq!(map.span_to_clock(10, 20), (10, 20), "no anchor yet");

        // The stream starts 10 s into the capture.
        map.set_clock(10 * SR);
        map.advance(2 * SR as usize);
        assert_eq!(map.span_to_clock(0, SR), (10 * SR, 11 * SR));

        // One second of audio is missing after the first two.
        map.set_clock(13 * SR);
        map.advance(2 * SR as usize);
        assert_eq!(
            map.span_to_clock(2 * SR, 3 * SR),
            (13 * SR, 14 * SR),
            "after the gap, spans sit a second later"
        );
        assert_eq!(
            map.span_to_clock(SR, 3 * SR),
            (11 * SR, 12 * SR),
            "a span is cut at the clock move"
        );

        // The source's clock restarts.
        map.set_clock(SR / 2);
        map.advance(SR as usize);
        assert_eq!(map.span_to_clock(4 * SR, 5 * SR), (SR / 2, SR / 2 + SR));
    }

    #[test]
    fn stream_clock_map_coalesces_moves_and_bounds_its_anchors() {
        let mut map = StreamClockMap::default();
        map.set_clock(100);
        map.set_clock(200);
        assert_eq!(map.anchors.len(), 1, "two moves with no audio between");
        assert_eq!(map.span_to_clock(0, 10), (200, 210));

        for index in 0..100u64 {
            map.advance(10);
            map.set_clock(1_000 * (index + 1));
        }
        assert_eq!(map.anchors.len(), StreamClockMap::MAX_ANCHORS);
        // A span older than every kept anchor is placed from the oldest one.
        let (start, end) = map.span_to_clock(0, 5);
        assert!(start <= end);
    }

    #[test]
    fn spans_are_kept_per_lane_and_bounded() {
        let spans = LocalDiarizationSpans::default();
        let span = |start: f64, speaker: u32| SessionSpeakerSpan {
            start,
            end: start + 1.0,
            global_speaker: speaker,
        };
        spans.record("mic", span(10.0, 0));
        spans.record("system", span(10.0, 3));

        assert_eq!(spans.overlap_speaker("mic", 10.2, 10.8), Some(0));
        assert_eq!(spans.overlap_speaker("system", 10.2, 10.8), Some(3));
        assert_eq!(spans.overlap_speaker("mic", 20.0, 21.0), None);
        assert_eq!(spans.overlap_speaker("other", 10.2, 10.8), None);

        let shared = spans.clone();
        for index in 0..SPAN_HISTORY + 10 {
            shared.record("mic", span(100.0 + index as f64, 1));
        }
        assert_eq!(spans.span_count("mic"), SPAN_HISTORY);
        assert_eq!(spans.span_count("system"), 1);
        assert_eq!(
            spans.overlap_speaker("mic", 10.2, 10.8),
            None,
            "the oldest spans were dropped"
        );
    }
}
