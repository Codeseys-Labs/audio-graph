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
//! A source's capture clock can restart (a device change, a stream that
//! reopens). Times before and after a restart are not comparable, so every
//! stretch of a lane's clock carries a [`ClockInterval`]: spans are published,
//! kept and looked up by it, and a span never labels speech of another one.
//!
//! Which stretch of its source's clock a chunk is on ([`ClockStretch`]) is
//! decided once, where the chunk is produced, and travels on the chunk. Every
//! reader of the bus has a bounded queue of its own and may lose chunks the
//! others got, so a count each kept for itself could differ; the name on the
//! chunk cannot.
//!
//! The router is compiled in every build. The engines are feature-gated.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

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

/// One stretch of a lane's clock within which positions are comparable.
///
/// Two positions of one source mean the same capture time only inside one
/// interval: after the source's clock restarts, "5 s" is a different moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ClockInterval {
    /// The source's capture clock generation
    /// (`ProcessedAudioMetadata::clock_generation`), which transcript segments
    /// of the source carry too.
    pub generation: u64,
    /// Times the source's clock restarted within `generation` before this
    /// interval, as the chunks fed in it say
    /// (`ProcessedAudioMetadata::clock_restart`). With `generation` it is the
    /// [`ClockStretch`] of the transcripts the interval's spans may label.
    pub restart: u64,
    /// How many times the lane's clock has restarted. It tells apart every
    /// interval of one lane, including two of one stretch: a lane that
    /// started on audio with no timestamp restarts at the first one it is
    /// given, wherever in the stretch that is.
    pub epoch: u64,
}

impl ClockInterval {
    /// The stretch of the source's clock the interval lies in.
    pub fn stretch(&self) -> ClockStretch {
        ClockStretch {
            generation: self.generation,
            restart: self.restart,
        }
    }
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
    /// The source's clock changed: the lane's clock restarts at the chunk, in
    /// a new [`ClockInterval`].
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
    /// The clock interval the chunk belongs to.
    pub interval: ClockInterval,
}

/// One lane's clock: the capture position of the next sample to feed.
#[derive(Debug, Default, Clone)]
pub struct DiarizationFeedClock {
    next: Option<u64>,
    interval: ClockInterval,
    /// The clock is counting samples from a position no timestamp gave it
    /// (untimed audio at the start, or after a restart). The first timestamp
    /// that arrives re-anchors it.
    reanchor_pending: bool,
}

impl DiarizationFeedClock {
    /// Place a chunk of `num_samples` on the clock and advance past it.
    ///
    /// `timestamp` is the capture position of the chunk's first sample,
    /// `stretch` the stretch of the source's clock the chunk is on
    /// ([`ClockStretch::of`]), and `clock_changed` whether a boundary before
    /// it changed the source's clock.
    pub fn advance(
        &mut self,
        timestamp: Option<Duration>,
        stretch: ClockStretch,
        clock_changed: bool,
        num_samples: usize,
    ) -> FeedAdvance {
        let observed = timestamp.map(timestamp_to_samples);
        let restarted =
            self.next.is_some() && (self.interval.stretch() != stretch || clock_changed);
        self.interval.generation = stretch.generation;
        self.interval.restart = stretch.restart;

        let (step, start, reposition) = match (self.next, observed) {
            (None, observed) => (FeedStep::Anchored, observed.unwrap_or(0), true),
            // The source's clock restarted, but this chunk does not say where.
            // The lane is told now, so nothing from before the restart is
            // carried over; the clock counts on from where it was until a
            // timestamp arrives.
            (Some(expected), None) if restarted => (FeedStep::ClockReset, expected, true),
            (Some(_), Some(observed)) if restarted || self.reanchor_pending => {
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
        if step == FeedStep::ClockReset {
            self.interval.epoch += 1;
        }
        self.reanchor_pending = match observed {
            Some(_) => false,
            None => self.reanchor_pending || step != FeedStep::Contiguous,
        };
        self.next = Some(start.saturating_add(num_samples as u64));
        FeedAdvance {
            step,
            start,
            reposition,
            interval: self.interval,
        }
    }

    /// Clock position of the next sample to feed (0 before the first chunk).
    pub fn position(&self) -> u64 {
        self.next.unwrap_or(0)
    }
}

/// One stretch of a source's capture clock: the audio a transcript came from,
/// or the audio a lane's spans cover.
///
/// A lane's [`ClockInterval::epoch`] counts every restart the lane has seen
/// since it opened, so it means nothing to another reader of the bus. A
/// stretch is named the same for all of them: the source's clock generation
/// and the restarts within it, both read off the chunk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ClockStretch {
    /// The source's capture clock generation.
    pub generation: u64,
    /// Times the clock restarted within `generation` before this stretch.
    pub restart: u64,
}

impl ClockStretch {
    /// The stretch `chunk` is on, as its producer named it.
    pub fn of(chunk: &ProcessedAudioChunk) -> Self {
        Self {
            generation: chunk.metadata.clock_generation,
            restart: chunk.metadata.clock_restart,
        }
    }
}

/// Counts the restarts of one source's clock within each clock generation,
/// for the producer of the source's chunks, which writes the count on every
/// chunk (`ProcessedAudioMetadata::clock_restart`).
///
/// It sees every chunk of the source, in order, before any reader's queue.
/// It follows them with a lane's own clock rules, so a restart is counted
/// exactly where a lane fed the same chunks restarts its clock.
#[derive(Debug, Default, Clone)]
pub struct ClockStretchTracker {
    clock: DiarizationFeedClock,
}

impl ClockStretchTracker {
    /// The stretch `chunk` belongs to. A chunk a lane would not be fed (no
    /// samples, or not processed-audio PCM) does not move the clock. What the
    /// chunk itself says of its restarts is not read: this is where that is
    /// decided.
    pub fn observe(&mut self, chunk: &ProcessedAudioChunk) -> ClockStretch {
        if !chunk.data.is_empty() && chunk.matches_processed_audio_contract() {
            let generation = chunk.metadata.clock_generation;
            let continues =
                self.clock.next.is_some() && self.clock.interval.generation == generation;
            // The clock is told the stretch it is already in, so the only
            // restart it can report within a generation is one it finds.
            let current = ClockStretch {
                generation,
                restart: if continues {
                    self.clock.interval.restart
                } else {
                    0
                },
            };
            let advance = self.clock.advance(
                chunk.timestamp,
                current,
                chunk.metadata.has_clock_change(),
                chunk.data.len(),
            );
            if continues && advance.step == FeedStep::ClockReset {
                self.clock.interval.restart += 1;
            }
        }
        self.clock.interval.stretch()
    }
}

/// The engine side of one lane.
pub trait DiarizationLane {
    /// Move the lane's clock so the next pushed sample sits at `position`
    /// (capture-clock samples at 16 kHz) in `interval`.
    fn set_clock(&mut self, position: u64, interval: ClockInterval);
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

#[derive(Debug, thiserror::Error)]
pub enum LaneOpenError {
    #[error("runtime/{0}")]
    TransientBusy(audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode),
    #[error("{0}")]
    Permanent(&'static str),
    /// The shared ONNX Runtime could not be loaded. The remedy is the
    /// library, not a model download, and it holds for the whole process.
    #[cfg(any(feature = "diarization", feature = "diarization-clustering"))]
    #[error("{0}")]
    RuntimeUnavailable(&'static audio_graph_local_compute::OnnxRuntimeError),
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
    retry_at: HashMap<Arc<str>, (Instant, Duration)>,
    stats: DiarizationBusStats,
}

impl<L> Default for PerSourceDiarizationRouter<L> {
    fn default() -> Self {
        Self {
            lanes: HashMap::new(),
            retry_at: HashMap::new(),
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
        open_lane: impl FnOnce(&str) -> Result<L, LaneOpenError>,
    ) -> RouteOutcome {
        self.route_with_clock(chunk, open_lane, Instant::now)
    }

    fn route_with_clock(
        &mut self,
        chunk: &ProcessedAudioChunk,
        open_lane: impl FnOnce(&str) -> Result<L, LaneOpenError>,
        now: impl Fn() -> Instant,
    ) -> RouteOutcome {
        if chunk.source_id.as_ref() == MIXED_SOURCE_ID || !chunk.matches_processed_audio_contract()
        {
            self.stats.rejected_chunks += 1;
            return RouteOutcome::Rejected;
        }
        if chunk.data.is_empty() {
            return RouteOutcome::Empty;
        }
        let retry = self.retry_at.get(&chunk.source_id).copied();
        if (!self.lanes.contains_key(&chunk.source_id) && self.lanes.len() < MAX_DIARIZATION_LANES)
            || retry.is_some_and(|(deadline, _)| now() >= deadline)
        {
            let lane = match open_lane(&chunk.source_id) {
                Ok(lane) => {
                    self.retry_at.remove(&chunk.source_id);
                    Some(LaneSlot {
                        clock: Default::default(),
                        lane,
                    })
                }
                Err(LaneOpenError::TransientBusy(_)) => {
                    let delay = retry.map_or(Duration::from_millis(250), |(_, previous)| {
                        (previous * 2).min(Duration::from_secs(5))
                    });
                    self.retry_at
                        .insert(chunk.source_id.clone(), (now() + delay, delay));
                    None
                }
                Err(LaneOpenError::Permanent(reason)) => {
                    log::warn!("Local diarization unavailable: {reason}");
                    self.retry_at.remove(&chunk.source_id);
                    None
                }
                #[cfg(any(feature = "diarization", feature = "diarization-clustering"))]
                Err(LaneOpenError::RuntimeUnavailable(error)) => {
                    // The error's text names no path.
                    log::warn!(
                        "Local diarization unavailable: {error} ({}). Check ORT_DYLIB_PATH or \
                         the installed library, then restart.",
                        error.diagnostic()
                    );
                    self.retry_at.remove(&chunk.source_id);
                    None
                }
            };
            self.lanes.insert(chunk.source_id.clone(), lane);
        }
        let Some(Some(slot)) = self.lanes.get_mut(&chunk.source_id) else {
            self.stats.unserved_chunks += 1;
            return RouteOutcome::Unserved;
        };

        let advance = slot.clock.advance(
            chunk.timestamp,
            ClockStretch::of(chunk),
            chunk.metadata.has_clock_change(),
            chunk.data.len(),
        );
        if advance.reposition {
            slot.lane.set_clock(advance.start, advance.interval);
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

/// Part of an engine span placed on its lane's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSpan {
    /// `[start, end)` in capture-clock samples at 16 kHz.
    pub start: u64,
    pub end: u64,
    pub interval: ClockInterval,
}

#[derive(Debug, Clone, Copy)]
struct ClockAnchor {
    /// The engine sample the anchor starts at.
    engine: u64,
    /// Where that sample sits on the lane's clock.
    clock: u64,
    interval: ClockInterval,
}

/// Maps a streaming engine's own sample counter onto its lane's clock.
///
/// A streaming engine counts the samples it was fed and knows nothing of gaps
/// or clock restarts. Each clock move is recorded as an anchor — "engine sample
/// E sits at clock position C" — and covers the engine samples up to the next
/// anchor. A span is placed piece by piece with the anchors that cover it.
#[derive(Debug, Clone)]
pub struct StreamClockMap {
    engine_samples: u64,
    /// Oldest first.
    anchors: VecDeque<ClockAnchor>,
    /// How far behind the newest sample the engine can still report a span.
    retain_samples: u64,
}

impl StreamClockMap {
    /// Most anchors kept whatever the retention asks for. A clock move needs
    /// audio between it and the next one to make an anchor, so this is only
    /// reached by a stream of moves a few samples apart; the oldest audio then
    /// loses its anchor and its spans are not placed.
    const MAX_ANCHORS: usize = 2_048;

    /// A map for an engine that reports spans no further than
    /// `retain_samples` behind the newest sample it was fed.
    pub fn new(retain_samples: u64) -> Self {
        Self {
            engine_samples: 0,
            anchors: VecDeque::new(),
            retain_samples,
        }
    }

    /// The next sample pushed to the engine sits at `position` on the clock,
    /// in `interval`.
    pub fn set_clock(&mut self, position: u64, interval: ClockInterval) {
        match self.anchors.back_mut() {
            Some(last) if last.engine == self.engine_samples => {
                last.clock = position;
                last.interval = interval;
            }
            _ => self.anchors.push_back(ClockAnchor {
                engine: self.engine_samples,
                clock: position,
                interval,
            }),
        }
        self.evict();
    }

    /// `samples` more samples were pushed to the engine.
    pub fn advance(&mut self, samples: u64) {
        self.engine_samples = self.engine_samples.saturating_add(samples);
        self.evict();
    }

    /// Samples pushed to the engine so far.
    pub fn engine_samples(&self) -> u64 {
        self.engine_samples
    }

    /// Drop anchors that only cover audio the engine can no longer report: an
    /// anchor goes once the one after it starts at or before the oldest sample
    /// still retained.
    fn evict(&mut self) {
        while self.anchors.get(1).is_some_and(|next| {
            next.engine.saturating_add(self.retain_samples) <= self.engine_samples
        }) || self.anchors.len() > Self::MAX_ANCHORS
        {
            self.anchors.pop_front();
        }
    }

    /// Place the engine span `[start_sample, end_sample)` on the clock.
    ///
    /// The span is cut at every clock move it crosses, one piece per stretch
    /// the engine saw as contiguous, each with that stretch's interval. A part
    /// with no anchor (audio older than the retention, or past what was fed)
    /// gets no piece: a position is never guessed from another stretch.
    pub fn span_to_clock(&self, start_sample: u64, end_sample: u64) -> Vec<ClockSpan> {
        let end_sample = end_sample.min(self.engine_samples);
        let mut pieces = Vec::new();
        for (index, anchor) in self.anchors.iter().enumerate() {
            let covered_end = self
                .anchors
                .get(index + 1)
                .map_or(u64::MAX, |next| next.engine);
            let from = start_sample.max(anchor.engine);
            let to = end_sample.min(covered_end);
            if from >= to {
                continue;
            }
            pieces.push(ClockSpan {
                start: anchor.clock.saturating_add(from - anchor.engine),
                end: anchor.clock.saturating_add(to - anchor.engine),
                interval: anchor.interval,
            });
        }
        pieces
    }
}

/// Consecutive failed inference calls a streaming lane rides out before it
/// stops.
pub const MAX_CONSECUTIVE_FEED_FAILURES: u32 = 4;

/// Bounds a streaming lane's recovery from inference errors.
///
/// A streaming engine buffers the audio it is fed before it runs, and lets go
/// of it only after a run succeeds. One that keeps failing would buffer the
/// whole rest of the session, so a lane rides out a few failures in a row —
/// the next feed retries the audio already buffered — and then stops.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FeedFailureBudget {
    consecutive: u32,
    total: u64,
}

impl FeedFailureBudget {
    /// A feed succeeded: the engine recovered.
    pub fn succeeded(&mut self) {
        self.consecutive = 0;
    }

    /// A feed failed. Returns `true` when the lane must stop.
    pub fn failed(&mut self) -> bool {
        self.total += 1;
        self.consecutive += 1;
        self.consecutive >= MAX_CONSECUTIVE_FEED_FAILURES
    }

    /// Feeds that failed so far.
    pub fn total(&self) -> u64 {
        self.total
    }
}

/// Capture clock generations of one source whose spans are kept. A session
/// rarely sees more than one or two.
const GENERATION_HISTORY: usize = 8;

#[derive(Debug, Default)]
struct LaneSpans {
    /// The live interval of each recent generation, oldest first.
    live: VecDeque<ClockInterval>,
    /// Spans of the live intervals only, oldest first.
    spans: VecDeque<(ClockInterval, SessionSpeakerSpan)>,
}

impl LaneSpans {
    /// Make `interval` the live one of its generation, unless a later one
    /// already is. Returns whether spans of `interval` are kept.
    fn admit(&mut self, interval: ClockInterval) -> bool {
        match self
            .live
            .iter_mut()
            .find(|live| live.generation == interval.generation)
        {
            Some(live) if live.epoch > interval.epoch => return false,
            Some(live) if live.epoch == interval.epoch => return true,
            Some(live) => {
                *live = interval;
                self.spans.retain(|(kept, _)| {
                    kept.generation != interval.generation || kept.epoch == interval.epoch
                });
            }
            None => self.live.push_back(interval),
        }
        while self.live.len() > GENERATION_HISTORY {
            if let Some(dropped) = self.live.pop_front() {
                self.spans
                    .retain(|(kept, _)| kept.generation != dropped.generation);
            }
        }
        true
    }

    /// The interval whose spans may label a transcript of `stretch`: the live
    /// one of its generation, if it lies in that same stretch.
    fn interval_of(&self, stretch: ClockStretch) -> Option<ClockInterval> {
        self.live
            .iter()
            .find(|live| live.generation == stretch.generation)
            .filter(|live| live.stretch() == stretch)
            .copied()
    }
}

/// Recent speaker spans of every live lane, shared between the bus consumer
/// (which records them) and the ASR workers (which label transcripts by time
/// overlap). Cheap to clone; empty when no local lane is running.
///
/// Spans are kept by source and [`ClockInterval`]. A transcript is matched
/// only against spans of the stretch of the clock its own audio came from
/// ([`ClockStretch`]): the same capture clock generation and the same restart
/// within it, each as the chunks themselves say, so the lane and the
/// transcript's reader agree on it whatever either one's queue lost. A span
/// from before a clock restart never labels speech from
/// after it, and a span from after one never labels a transcript, still on
/// its way, of the speech before it.
#[derive(Debug, Clone, Default)]
pub struct LocalDiarizationSpans {
    lanes: Arc<RwLock<HashMap<String, LaneSpans>>>,
}

impl LocalDiarizationSpans {
    /// `source_id`'s lane restarted its clock in `interval`. Spans of an
    /// earlier stretch of the same generation stop labelling transcripts now,
    /// before the lane has anything new to say.
    pub fn begin_interval(&self, source_id: &str, interval: ClockInterval) {
        let mut lanes = self
            .lanes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lanes
            .entry(source_id.to_owned())
            .or_default()
            .admit(interval);
    }

    /// Record a span of `source_id`'s lane in `interval`, keeping the most
    /// recent [`SPAN_HISTORY`]. A span of a stretch the lane has since
    /// restarted from, within the same generation, is not kept.
    pub fn record(&self, source_id: &str, interval: ClockInterval, span: SessionSpeakerSpan) {
        let mut lanes = self
            .lanes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lane = lanes.entry(source_id.to_owned()).or_default();
        if !lane.admit(interval) {
            return;
        }
        lane.spans.push_back((interval, span));
        while lane.spans.len() > SPAN_HISTORY {
            lane.spans.pop_front();
        }
    }

    /// The speaker of `source_id`'s lane that overlaps `[start, end]` (seconds
    /// on the source's capture clock, in the stretch `stretch` of it) the
    /// most. `None` when the source has no lane, when the lane has not
    /// covered that time yet, or when the lane's spans are of another stretch
    /// of the clock: the lane has restarted since the transcript's audio (its
    /// spans of that stretch are gone), or has not reached it yet.
    pub fn overlap_speaker(
        &self,
        source_id: &str,
        stretch: ClockStretch,
        start: f64,
        end: f64,
    ) -> Option<u32> {
        self.overlap_speaker_in(source_id, stretch, &[(start, end)])
    }

    /// [`Self::overlap_speaker`] for a transcript whose audio was captured in
    /// several disjoint stretches of time: the speaker who overlaps
    /// `intervals` the most, summed over them. The capture time between two
    /// of them — audio the transcript's reader never had — counts for nobody.
    pub fn overlap_speaker_in(
        &self,
        source_id: &str,
        stretch: ClockStretch,
        intervals: &[(f64, f64)],
    ) -> Option<u32> {
        let spans: Vec<SessionSpeakerSpan> = {
            let lanes = self
                .lanes
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let lane = lanes.get(source_id)?;
            let interval = lane.interval_of(stretch)?;
            lane.spans
                .iter()
                .filter(|(kept, _)| *kept == interval)
                .map(|(_, span)| *span)
                .collect()
        };
        super::overlap_speaker_for_intervals(intervals, &spans)
    }

    /// Spans currently kept for `source_id`.
    pub fn span_count(&self, source_id: &str) -> usize {
        self.lanes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(source_id)
            .map_or(0, |lane| lane.spans.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::pipeline::{
        AudioDiscontinuity, AudioSegmentBoundary, PROCESSED_AUDIO_CHUNK_FRAMES,
    };

    const CHUNK: usize = PROCESSED_AUDIO_CHUNK_FRAMES;
    const SR: u64 = DIARIZATION_BUS_SAMPLE_RATE as u64;

    /// A lane that keeps its clock the way an engine does — moved when told,
    /// advanced by what it is fed — and nothing else.
    #[derive(Default)]
    struct RecordingLane {
        clock: u64,
        pushed: Vec<f32>,
        moves: Vec<u64>,
        intervals: Vec<ClockInterval>,
    }

    impl DiarizationLane for RecordingLane {
        fn set_clock(&mut self, position: u64, interval: ClockInterval) {
            self.clock = position;
            self.moves.push(position);
            self.intervals.push(interval);
        }

        fn push(&mut self, samples: &[f32]) {
            self.clock += samples.len() as u64;
            self.pushed.extend_from_slice(samples);
        }
    }

    /// An interval of the first stretch of `generation`.
    fn interval(generation: u64, epoch: u64) -> ClockInterval {
        interval_in(stretch(generation, 0), epoch)
    }

    fn interval_in(stretch: ClockStretch, epoch: u64) -> ClockInterval {
        ClockInterval {
            generation: stretch.generation,
            restart: stretch.restart,
            epoch,
        }
    }

    /// Stamps chunks the way their producer does.
    #[derive(Default)]
    struct Producer(ClockStretchTracker);

    impl Producer {
        fn stamp(
            &mut self,
            mut chunk: ProcessedAudioChunk,
            generation: u64,
        ) -> ProcessedAudioChunk {
            chunk.metadata.clock_generation = generation;
            chunk.metadata.clock_restart = self.0.observe(&chunk).restart;
            chunk
        }
    }

    fn stretch(generation: u64, restart: u64) -> ClockStretch {
        ClockStretch {
            generation,
            restart,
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
        router.route(chunk, |_| Ok(RecordingLane::default()))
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
            lane.clock,
            first * CHUNK as u64 + fed,
            "the clock moved by the audio fed, not by 1.33x of it"
        );
        assert_eq!(lane.moves, vec![first * CHUNK as u64]);
        assert_eq!(lane.intervals, vec![ClockInterval::default()]);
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
        assert_eq!(lane.clock, 4 * CHUNK as u64);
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
                interval: ClockInterval::default(),
            })
        );
        let lane = router.lane("mic").unwrap();
        assert_eq!(lane.pushed.len(), 3 * CHUNK, "only real audio is fed");
        assert_eq!(lane.clock, 6 * CHUNK as u64, "the clock kept time");
        let stats = router.stats();
        assert_eq!(stats.gap_events, 1);
        assert_eq!(stats.gap_samples, 3 * CHUNK as u64);
    }

    #[test]
    fn timestamp_jitter_is_not_a_gap() {
        let mut clock = DiarizationFeedClock::default();
        clock.advance(Some(Duration::ZERO), stretch(0, 0), false, CHUNK);
        let late = Duration::from_millis(32) + Duration::from_micros(1_500);
        let advance = clock.advance(Some(late), stretch(0, 0), false, CHUNK);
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
            contributor_only: false,
        });
        let outcome = route(&mut router, &reset);

        assert_eq!(
            outcome,
            RouteOutcome::Fed(FeedAdvance {
                step: FeedStep::ClockReset,
                start: 2 * CHUNK as u64,
                reposition: true,
                interval: interval(1, 1),
            })
        );
        assert_eq!(router.lane("mic").unwrap().clock, 3 * CHUNK as u64);
        assert_eq!(router.stats().clock_resets, 1);

        // A new generation alone, with no boundary on the chunk, also restarts.
        let mut later = chunk("mic", 500, 0.1);
        later.metadata.clock_generation = 2;
        let RouteOutcome::Fed(advance) = route(&mut router, &later) else {
            panic!("chunk was not fed");
        };
        assert_eq!(advance.step, FeedStep::ClockReset);
        assert_eq!(advance.interval, interval(2, 2));

        // An unexplained step back is followed too. The generation is the
        // same, so the epoch is what tells the two stretches apart.
        let mut back = chunk("mic", 10, 0.1);
        back.metadata.clock_generation = 2;
        let RouteOutcome::Fed(advance) = route(&mut router, &back) else {
            panic!("chunk was not fed");
        };
        assert_eq!(advance.step, FeedStep::ClockReset);
        assert_eq!(advance.start, 10 * CHUNK as u64);
        assert_eq!(advance.interval, interval(2, 3));
        assert_eq!(
            router.lane("mic").unwrap().intervals,
            vec![
                interval(0, 0),
                interval(1, 1),
                interval(2, 2),
                interval(2, 3)
            ],
            "the lane is told the interval of every restart"
        );
    }

    #[test]
    fn a_clock_change_on_an_untimed_chunk_is_not_lost() {
        let mut clock = DiarizationFeedClock::default();
        clock.advance(Some(Duration::ZERO), stretch(7, 0), false, CHUNK);

        // Generation 8 starts with a chunk that carries no timestamp. The lane
        // is told at once; the position counts on until a timestamp arrives.
        let untimed = clock.advance(None, stretch(8, 0), false, CHUNK);
        assert_eq!(untimed.step, FeedStep::ClockReset);
        assert_eq!(untimed.start, CHUNK as u64);
        assert!(untimed.reposition);
        assert_eq!(untimed.interval, interval(8, 1));

        // More untimed audio of the same generation advances by its length.
        let counted = clock.advance(None, stretch(8, 0), false, CHUNK);
        assert_eq!(counted.step, FeedStep::Contiguous);
        assert_eq!(counted.start, 2 * CHUNK as u64);
        assert_eq!(counted.interval, interval(8, 1));

        // The first timestamp re-anchors, even one that happens to sit exactly
        // where the count predicted.
        let timed = clock.advance(Some(Duration::from_millis(96)), stretch(8, 0), false, CHUNK);
        assert_eq!(timed.step, FeedStep::ClockReset);
        assert_eq!(timed.start, 3 * CHUNK as u64);
        assert!(timed.reposition);
        assert_eq!(timed.interval, interval(8, 2));

        // And only the first.
        let next = clock.advance(
            Some(Duration::from_millis(128)),
            stretch(8, 0),
            false,
            CHUNK,
        );
        assert_eq!(next.step, FeedStep::Contiguous);
        assert_eq!(next.interval, interval(8, 2));
    }

    #[test]
    fn a_lane_that_started_untimed_is_anchored_by_its_first_timestamp() {
        let mut clock = DiarizationFeedClock::default();
        assert_eq!(
            clock.advance(None, stretch(0, 0), false, CHUNK).step,
            FeedStep::Anchored
        );
        assert_eq!(
            clock.advance(None, stretch(0, 0), false, CHUNK).step,
            FeedStep::Contiguous
        );

        // Not a gap of 12 s: the count from zero was never a capture time.
        let timed = clock.advance(Some(Duration::from_secs(12)), stretch(0, 0), false, CHUNK);
        assert_eq!(timed.step, FeedStep::ClockReset);
        assert_eq!(timed.start, 12 * SR);
        assert_eq!(timed.interval, interval(0, 1));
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
        assert_eq!(mic.clock, 50 * CHUNK as u64);
        assert_eq!(system.clock, 9_050 * CHUNK as u64);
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
                Err(LaneOpenError::Permanent("model unavailable"))
            });
            assert_eq!(outcome, RouteOutcome::Unserved);
        }
        assert_eq!(attempts, 1, "a failed lane is not retried per chunk");
        assert_eq!(router.stats().unserved_chunks, 3);
        assert_eq!(router.lane_count(), 0);
        assert!(router.into_lanes().is_empty());
    }

    #[test]
    fn busy_lane_retries_after_backoff_and_anchors_at_recovery() {
        use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode::LocalResourceBusy;
        let mut router = PerSourceDiarizationRouter::<RecordingLane>::new();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(250);
        assert_eq!(
            router.route_with_clock(
                &chunk("mic", 0, 0.1),
                |_| Err(LaneOpenError::TransientBusy(LocalResourceBusy)),
                || start
            ),
            RouteOutcome::Unserved
        );
        assert_eq!(
            router.route_with_clock(
                &chunk("mic", 1, 0.1),
                |_| panic!("retry too early"),
                || deadline - Duration::from_nanos(1)
            ),
            RouteOutcome::Unserved
        );
        assert!(matches!(
            router.route_with_clock(
                &chunk("mic", 2, 0.1),
                |_| Ok(RecordingLane::default()),
                || deadline
            ),
            RouteOutcome::Fed(FeedAdvance {
                step: FeedStep::Anchored,
                ..
            })
        ));
        assert_eq!(router.lane_count(), 1);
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

    fn piece(start: u64, end: u64, interval: ClockInterval) -> ClockSpan {
        ClockSpan {
            start,
            end,
            interval,
        }
    }

    #[test]
    fn stream_clock_map_places_spans_across_clock_moves() {
        let first = interval(0, 0);
        let mut map = StreamClockMap::new(60 * SR);
        assert_eq!(map.span_to_clock(10, 20), vec![], "no anchor yet");

        // The stream starts 10 s into the capture.
        map.set_clock(10 * SR, first);
        map.advance(2 * SR);
        assert_eq!(
            map.span_to_clock(0, SR),
            vec![piece(10 * SR, 11 * SR, first)]
        );

        // One second of audio is missing after the first two.
        map.set_clock(13 * SR, first);
        map.advance(2 * SR);
        assert_eq!(
            map.span_to_clock(2 * SR, 3 * SR),
            vec![piece(13 * SR, 14 * SR, first)],
            "after the gap, spans sit a second later"
        );
        assert_eq!(
            map.span_to_clock(SR, 3 * SR),
            vec![
                piece(11 * SR, 12 * SR, first),
                piece(13 * SR, 14 * SR, first)
            ],
            "a span across the gap keeps both of its parts"
        );

        // The source's clock restarts.
        let second = interval(1, 1);
        map.set_clock(SR / 2, second);
        map.advance(SR);
        assert_eq!(
            map.span_to_clock(4 * SR, 5 * SR),
            vec![piece(SR / 2, SR / 2 + SR, second)]
        );
        assert_eq!(
            map.span_to_clock(SR, 5 * SR),
            vec![
                piece(11 * SR, 12 * SR, first),
                piece(13 * SR, 15 * SR, first),
                piece(SR / 2, SR / 2 + SR, second),
            ],
            "one piece per stretch, each in its own interval"
        );
        assert_eq!(
            map.span_to_clock(4 * SR, 9 * SR),
            vec![piece(SR / 2, SR / 2 + SR, second)],
            "a span does not reach past the audio that was fed"
        );
    }

    #[test]
    fn stream_clock_map_coalesces_moves_with_no_audio_between() {
        let mut map = StreamClockMap::new(SR);
        map.set_clock(100, interval(0, 0));
        map.set_clock(200, interval(0, 1));
        assert_eq!(map.anchors.len(), 1);
        map.advance(10);
        assert_eq!(
            map.span_to_clock(0, 10),
            vec![piece(200, 210, interval(0, 1))]
        );
    }

    /// CodeRabbit's case: sixteen gaps in the first five seconds, before a
    /// 10 s engine has reported anything. The first span must still be placed
    /// from the stream's first anchor, not from a later one.
    #[test]
    fn stream_clock_map_keeps_every_anchor_the_engine_can_still_report() {
        const FED: u64 = 4_096;
        const GAP: u64 = 512;
        let window = 10 * SR;
        let mut map = StreamClockMap::new(window);
        let live = interval(0, 0);
        let stretches = 60u64;
        for index in 0..stretches {
            map.set_clock(index * (FED + GAP), live);
            map.advance(FED);
        }
        assert!(map.engine_samples() >= window);

        // Everything within the engine's window is still anchored.
        let oldest_reportable = map.engine_samples() - window;
        let stretch = oldest_reportable / FED;
        assert_eq!(
            map.span_to_clock(stretch * FED, stretch * FED + 100),
            vec![piece(
                stretch * (FED + GAP),
                stretch * (FED + GAP) + 100,
                live
            )]
        );
        // A span across three stretches is cut at both gaps.
        let start = (stretch + 1) * FED;
        assert_eq!(
            map.span_to_clock(start, start + 2 * FED + 7),
            vec![
                piece(
                    (stretch + 1) * (FED + GAP),
                    (stretch + 1) * (FED + GAP) + FED,
                    live
                ),
                piece(
                    (stretch + 2) * (FED + GAP),
                    (stretch + 2) * (FED + GAP) + FED,
                    live
                ),
                piece(
                    (stretch + 3) * (FED + GAP),
                    (stretch + 3) * (FED + GAP) + 7,
                    live
                ),
            ]
        );

        // Audio older than the window has no anchor left, and is not placed
        // from one that belongs to later audio.
        assert!(stretch >= 2, "the test needs evicted stretches");
        assert_eq!(map.span_to_clock(0, FED), vec![]);
        assert!(
            map.anchors.len() as u64 <= window / FED + 2,
            "anchors are bounded by the window, not by the session"
        );

        // With the early anchors still in reach — the engine has not run yet —
        // sample 0 sits at capture sample 0, not 512.
        let mut early = StreamClockMap::new(window);
        for index in 0..16 {
            early.set_clock(index * (FED + GAP), live);
            early.advance(FED);
        }
        assert_eq!(early.anchors.len(), 16);
        assert_eq!(early.span_to_clock(0, 10), vec![piece(0, 10, live)]);
    }

    #[test]
    fn stream_clock_map_caps_its_anchors() {
        let mut map = StreamClockMap::new(u64::MAX);
        for index in 0..(StreamClockMap::MAX_ANCHORS as u64 + 100) {
            map.set_clock(1_000_000 * (index + 1), interval(0, 0));
            map.advance(1);
        }
        assert_eq!(map.anchors.len(), StreamClockMap::MAX_ANCHORS);
        assert_eq!(
            map.span_to_clock(0, 1),
            vec![],
            "audio whose anchor was dropped is not placed"
        );
    }

    #[test]
    fn a_failing_engine_is_given_a_few_feeds_to_recover_and_then_stopped() {
        let mut budget = FeedFailureBudget::default();
        // A transient failure: the retry succeeds and the count starts over.
        for _ in 0..3 {
            for _ in 0..MAX_CONSECUTIVE_FEED_FAILURES - 1 {
                assert!(!budget.failed());
            }
            budget.succeeded();
        }
        // A persistent one: the lane stops at the limit.
        for _ in 0..MAX_CONSECUTIVE_FEED_FAILURES - 1 {
            assert!(!budget.failed());
        }
        assert!(budget.failed());
        assert_eq!(
            budget.total(),
            u64::from(4 * MAX_CONSECUTIVE_FEED_FAILURES - 3)
        );
    }

    fn span(start: f64, speaker: u32) -> SessionSpeakerSpan {
        SessionSpeakerSpan {
            start,
            end: start + 1.0,
            global_speaker: speaker,
        }
    }

    #[test]
    fn spans_are_kept_per_lane_and_bounded() {
        let spans = LocalDiarizationSpans::default();
        let live = ClockInterval::default();
        spans.record("mic", live, span(10.0, 0));
        spans.record("system", live, span(10.0, 3));

        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 10.2, 10.8),
            Some(0)
        );
        assert_eq!(
            spans.overlap_speaker("system", stretch(0, 0), 10.2, 10.8),
            Some(3)
        );
        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 20.0, 21.0),
            None
        );
        assert_eq!(
            spans.overlap_speaker("other", stretch(0, 0), 10.2, 10.8),
            None
        );

        let shared = spans.clone();
        for index in 0..SPAN_HISTORY + 10 {
            shared.record("mic", live, span(100.0 + index as f64, 1));
        }
        assert_eq!(spans.span_count("mic"), SPAN_HISTORY);
        assert_eq!(spans.span_count("system"), 1);
        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 10.2, 10.8),
            None,
            "the oldest spans were dropped"
        );
    }

    /// The review's case: `mic` has a span at 5–7 s, its capture clock resets,
    /// and a transcript of the new clock lands at 5.5–6.5 s.
    #[test]
    fn a_span_from_before_a_clock_reset_does_not_label_speech_after_it() {
        let spans = LocalDiarizationSpans::default();
        let before = interval(0, 0);
        let after = interval(1, 1);
        spans.record("mic", before, span(5.0, 4));
        spans.record("mic", before, span(6.0, 4));

        // The lane restarted; it has nothing to say about the new clock yet.
        spans.begin_interval("mic", after);
        assert_eq!(
            spans.overlap_speaker("mic", stretch(1, 0), 5.5, 6.5),
            None,
            "the caller keeps its fallback label instead of a stale speaker"
        );
        // A transcript of the old clock that is still in flight is matched
        // with the old clock's spans.
        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 5.5, 6.5),
            Some(4)
        );

        // The new clock's spans label the new clock's speech only, even
        // against an equal overlap from the old one.
        spans.record("mic", after, span(5.0, 9));
        spans.record("mic", after, span(6.0, 9));
        assert_eq!(
            spans.overlap_speaker("mic", stretch(1, 0), 5.5, 6.5),
            Some(9)
        );
        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 5.5, 6.5),
            Some(4)
        );

        // A delayed result of the old clock is still recorded under it.
        spans.record("mic", before, span(7.0, 5));
        assert_eq!(
            spans.overlap_speaker("mic", stretch(0, 0), 7.2, 7.8),
            Some(5)
        );
        assert_eq!(spans.overlap_speaker("mic", stretch(1, 0), 7.2, 7.8), None);
    }

    #[test]
    fn a_restart_within_one_generation_retires_the_earlier_spans() {
        let spans = LocalDiarizationSpans::default();
        // The source stepped back without changing its generation.
        spans.record("mic", interval(3, 0), span(5.0, 4));
        spans.record("system", interval(3, 0), span(5.0, 6));
        let restarted = interval_in(stretch(3, 1), 1);
        spans.begin_interval("mic", restarted);

        assert_eq!(spans.overlap_speaker("mic", stretch(3, 0), 5.2, 5.8), None);
        assert_eq!(spans.overlap_speaker("mic", stretch(3, 1), 5.2, 5.8), None);
        assert_eq!(spans.span_count("mic"), 0);
        assert_eq!(
            spans.overlap_speaker("system", stretch(3, 0), 5.2, 5.8),
            Some(6),
            "another source's lane is untouched"
        );

        // A result the engine still held for the earlier stretch is not kept.
        spans.record("mic", interval(3, 0), span(5.0, 4));
        assert_eq!(spans.overlap_speaker("mic", stretch(3, 0), 5.2, 5.8), None);
        assert_eq!(spans.overlap_speaker("mic", stretch(3, 1), 5.2, 5.8), None);

        spans.record("mic", restarted, span(5.0, 8));
        assert_eq!(
            spans.overlap_speaker("mic", stretch(3, 1), 5.2, 5.8),
            Some(8),
            "a transcript of the new stretch is labelled from it"
        );
        assert_eq!(
            spans.overlap_speaker("mic", stretch(3, 0), 5.2, 5.8),
            None,
            "a transcript of the earlier stretch, still in flight, is not"
        );
    }

    /// CodeRabbit bus.rs:588. A `mic` transcript at 5.2-5.8 s is queued while
    /// the lane is in generation 3. The source then steps back within that
    /// generation and the lane publishes speaker 8 over 5-6 s of the new
    /// stretch. The queued transcript is looked up only after that.
    #[test]
    fn a_transcript_is_matched_by_the_stretch_its_audio_came_from() {
        let spans = LocalDiarizationSpans::default();
        let mut producer = Producer::default();
        let mut lane = DiarizationFeedClock::default();
        // Both read the same chunks off the bus, each from a queue of its
        // own. The transcript's reader names a chunk's stretch by its stamp.
        let mut feed = |index: u64| {
            let chunk = producer.stamp(chunk("mic", index, 0.1), 3);
            let advance = lane.advance(chunk.timestamp, ClockStretch::of(&chunk), false, CHUNK);
            if advance.reposition {
                spans.begin_interval("mic", advance.interval);
            }
            (advance.interval, ClockStretch::of(&chunk))
        };

        // 5.2 s into the capture, in the lane's first stretch.
        let (first, queued) = feed(162);
        assert_eq!((first, queued), (interval(3, 0), stretch(3, 0)));
        feed(163);
        // The source steps back to 1 s without changing its generation.
        let (second, _) = feed(31);
        assert_eq!(second, interval_in(stretch(3, 1), 1));
        // It runs on to 5.2 s again: later speech, at the same clock times.
        let mut current = stretch(3, 0);
        for index in 32..=163 {
            current = feed(index).1;
        }
        assert_eq!(current, stretch(3, 1), "one restart, counted once");
        spans.record("mic", second, span(5.0, 8));

        assert_eq!(
            spans.overlap_speaker("mic", queued, 5.2, 5.8),
            None,
            "the queued transcript keeps its fallback label"
        );
        assert_eq!(
            spans.overlap_speaker("mic", current, 5.2, 5.8),
            Some(8),
            "a transcript of the new stretch is labelled"
        );
    }

    /// CodeRabbit bus.rs:222. Generation 8 of `mic` starts with a chunk that
    /// has no timestamp. The diarization lane is fed it; the ASR reader's
    /// queue dropped it, so the first chunk of generation 8 that reader gets
    /// is the timed one. Counting restarts each for itself, the lane would be
    /// one restart into the generation and the ASR reader none, and no
    /// transcript of the generation would find the lane's spans.
    #[test]
    fn readers_agree_on_a_stretch_when_one_missed_the_start_of_its_generation() {
        let spans = LocalDiarizationSpans::default();
        let mut producer = Producer::default();
        let before = producer.stamp(chunk("mic", 0, 0.1), 7);
        let untimed = producer.stamp(chunk_at("mic", None, CHUNK, 0.1), 8);
        let timed = producer.stamp(chunk("mic", 3, 0.1), 8);
        let next = producer.stamp(chunk("mic", 4, 0.1), 8);
        assert_eq!(ClockStretch::of(&untimed), stretch(8, 0));
        assert_eq!(ClockStretch::of(&timed), stretch(8, 1));
        assert_eq!(ClockStretch::of(&next), stretch(8, 1));

        // The lane gets every chunk.
        let mut router = PerSourceDiarizationRouter::new();
        let mut live = ClockInterval::default();
        for chunk in [&before, &untimed, &timed, &next] {
            let RouteOutcome::Fed(advance) = route(&mut router, chunk) else {
                panic!("the lane was not fed");
            };
            if advance.reposition {
                spans.begin_interval("mic", advance.interval);
            }
            live = advance.interval;
        }
        assert_eq!(live.stretch(), stretch(8, 1));
        spans.record("mic", live, span(0.0, 4));

        // The ASR reader gets `before`, loses `untimed`, and names the audio
        // of `timed` by what the chunk says.
        let asr = ClockStretch::of(&timed);
        assert_eq!(asr, live.stretch(), "one name for the stretch in both");
        assert_eq!(spans.overlap_speaker("mic", asr, 0.2, 0.8), Some(4));

        // A count of its own over the chunks it did get comes out one short.
        let mut own_count = ClockStretchTracker::default();
        own_count.observe(&before);
        let diverged = own_count.observe(&timed);
        assert_eq!(diverged, stretch(8, 0));
        assert_eq!(spans.overlap_speaker("mic", diverged, 0.2, 0.8), None);

        // The same holds the other way round: a lane that lost `untimed`
        // still files its spans under the stretch the ASR reader asks for.
        let late_spans = LocalDiarizationSpans::default();
        let mut late_router = PerSourceDiarizationRouter::new();
        for chunk in [&before, &timed, &next] {
            if let RouteOutcome::Fed(advance) = route(&mut late_router, chunk) {
                late_spans.record("mic", advance.interval, span(0.0, 6));
            }
        }
        assert_eq!(late_spans.overlap_speaker("mic", asr, 0.2, 0.8), Some(6));
    }

    #[test]
    fn the_producer_counts_restarts_within_a_generation_only() {
        // A generation's count starts at 0 whatever the ones before it saw.
        let generations = |seen: &[u64]| {
            let mut tracker = ClockStretchTracker::default();
            let mut last = ClockStretch::default();
            for (index, generation) in seen.iter().enumerate() {
                let mut chunk = chunk("mic", 100 * index as u64, 0.1);
                chunk.metadata.clock_generation = *generation;
                last = tracker.observe(&chunk);
            }
            last
        };
        assert_eq!(generations(&[0, 1, 2, 3]), stretch(3, 0));
        assert_eq!(generations(&[0, 1, 3]), stretch(3, 0));

        // Untimed audio at the start of a generation, then its first
        // timestamp: a lane re-anchors there, so that is a restart.
        let mut tracker = ClockStretchTracker::default();
        tracker.observe(&chunk("mic", 0, 0.1));
        let mut untimed = chunk_at("mic", None, CHUNK, 0.1);
        untimed.metadata.clock_generation = 8;
        assert_eq!(tracker.observe(&untimed), stretch(8, 0));
        let mut timed = chunk("mic", 3, 0.1);
        timed.metadata.clock_generation = 8;
        assert_eq!(tracker.observe(&timed), stretch(8, 1));
        // A chunk no lane is fed does not move the clock.
        let empty = chunk_at("mic", Some(Duration::ZERO), 0, 0.0);
        assert_eq!(tracker.observe(&empty), stretch(8, 1));
    }

    #[test]
    fn only_recent_generations_are_kept() {
        let spans = LocalDiarizationSpans::default();
        for generation in 0..GENERATION_HISTORY as u64 + 3 {
            spans.record("mic", interval(generation, generation), span(1.0, 1));
        }
        assert_eq!(spans.span_count("mic"), GENERATION_HISTORY);
        assert_eq!(spans.overlap_speaker("mic", stretch(0, 0), 1.2, 1.8), None);
        assert_eq!(
            spans.overlap_speaker("mic", stretch(GENERATION_HISTORY as u64 + 2, 0), 1.2, 1.8),
            Some(1)
        );
    }
}
