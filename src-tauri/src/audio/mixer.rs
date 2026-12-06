//! Audio mixer — sums multiple per-source 16 kHz-mono streams into ONE stream
//! so a single-WebSocket streaming ASR (Deepgram/AssemblyAI/…) can consume
//! several selected sources at once.
//!
//! Placement: it runs *after* the pipeline's resample/downmix stage, where
//! every source is already a common format (16 kHz mono f32), so the mixer only
//! does time-alignment + summing — no resampling, no channel logic. It sits in
//! front of a streaming ASR worker, replacing the per-source receiver with a
//! single "mixed" stream.
//!
//! Strategy: per-source ring buffers absorb arrival jitter; on a fixed frame
//! cadence we pull `FRAME` samples from each active source (silence-padding any
//! laggard), sum them, scale by 1/sqrt(active) to preserve loudness without
//! letting a dominant source vanish, then hard-clamp to [-1, 1]. Sources that
//! go quiet for `SILENCE_EVICT` are dropped so they stop contributing.
//!
//! Provenance (#702): a mixed chunk keeps the capture timestamp and the
//! discontinuity/drop provenance of the audio it was made from.
//!
//! - **Timestamp.** The mixed stream follows the clock of one *reference*
//!   source: the longest-lived contributing source that carries timestamps. A
//!   mixed frame is stamped with the capture position of the reference's first
//!   sample in it. While the reference lags, the stamp is extrapolated from the
//!   frames already emitted. Within one mixed clock generation the stamp never
//!   moves backwards.
//! - **Clock generation.** It advances when the reference's own clock changes
//!   or when the reference is replaced (it went quiet and was evicted). A
//!   replacement is reported as a `ClockReset` boundary.
//! - **Discontinuities and drops.** Each source's boundaries and capture-drop
//!   counts are delivered once, on the mixed frame that holds the first sample
//!   after them. A frame ends at a source discontinuity (silence-padded), so
//!   audio from either side of one never shares a frame. Samples the mixer
//!   itself discards from an overfull source buffer are reported as a `Gap`.
//!
//! [`spawn_single_session_guard`] is the adaptive form for single-session
//! providers that used to read the per-source bus directly: one source passes
//! through untouched, and a second source switches the stream to the mix
//! instead of interleaving raw PCM from both onto one socket.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};

use super::capture::{CaptureBufferDrops, CaptureTimestampOrigin};
use super::mix_math::{FRAME, mix_frame, take_frame_up_to};
use super::pipeline::{
    AudioDiscontinuity, AudioSegmentBoundary, ProcessedAudioChunk, ProcessedAudioMetadata,
    processed_audio_duration,
};

/// Mixed-stream synthetic source id (attribution collapses to one stream).
pub const MIXED_SOURCE_ID: &str = "mixed";

const TARGET_SAMPLE_RATE: u32 = 16000;
/// Drop a source that hasn't produced audio for this long.
const SILENCE_EVICT: Duration = Duration::from_secs(2);
/// Cap per-source buffering so a runaway source can't grow unbounded (~2 s).
const MAX_BUFFERED: usize = TARGET_SAMPLE_RATE as usize * 2;
/// Anti-stall: if one source backs up while another lags, flush a
/// (silence-padded) mixed frame rather than waiting forever.
const FLUSH_AFTER: Duration = Duration::from_millis(80);
/// Capacity of the mixed (or guarded) output channel, in chunks.
const OUTPUT_CAPACITY: usize = 1024;

/// Provenance of one ingested chunk, kept beside the buffered samples until the
/// frame that holds its first sample is pulled.
struct ChunkMark {
    /// Index of the chunk's first sample, counted over everything this source
    /// has ingested.
    start: u64,
    timestamp: Option<Duration>,
    stream_generation: u64,
    timestamp_origin: CaptureTimestampOrigin,
    drops: CaptureBufferDrops,
    boundaries: Vec<AudioSegmentBoundary>,
}

struct SourceBuffer {
    /// First-seen rank, so frames are composed in a stable order.
    order: u64,
    samples: VecDeque<f32>,
    /// One mark per buffered chunk, oldest first. The front mark covers the
    /// front sample.
    marks: VecDeque<ChunkMark>,
    /// Samples ingested so far (index of the next ingested sample).
    ingested: u64,
    /// Index of `samples.front()`.
    consumed: u64,
    /// Samples discarded from an overfull buffer and not yet reported.
    overflow_dropped: u64,
    last_seen: Instant,
}

/// One source's contribution to a mixed frame.
struct SourceFrame {
    order: u64,
    samples: Vec<f32>,
    /// Capture position of the frame's first sample.
    timestamp: Option<Duration>,
    stream_generation: u64,
    timestamp_origin: CaptureTimestampOrigin,
    drops: CaptureBufferDrops,
    boundaries: Vec<AudioSegmentBoundary>,
}

impl SourceBuffer {
    fn new(order: u64) -> Self {
        Self {
            order,
            samples: VecDeque::new(),
            marks: VecDeque::new(),
            ingested: 0,
            consumed: 0,
            overflow_dropped: 0,
            last_seen: Instant::now(),
        }
    }

    fn ingest(&mut self, chunk: ProcessedAudioChunk) {
        self.last_seen = Instant::now();
        self.marks.push_back(ChunkMark {
            start: self.ingested,
            timestamp: chunk.timestamp,
            stream_generation: chunk.metadata.stream_generation,
            timestamp_origin: chunk.metadata.timestamp_origin,
            drops: chunk.metadata.drops,
            boundaries: chunk.metadata.boundaries,
        });
        self.ingested += chunk.data.len() as u64;
        self.samples.extend(chunk.data);
        // Bound memory: drop oldest if a source outruns the consumer. The loss
        // is remembered and reported as a gap on the next frame.
        let excess = self.samples.len().saturating_sub(MAX_BUFFERED);
        if excess > 0 {
            self.samples.drain(..excess);
            self.consumed += excess as u64;
            self.overflow_dropped += excess as u64;
        }
        self.prune_marks();
    }

    /// Fold every mark that no longer covers a buffered sample into its
    /// successor, so its provenance is still delivered and the mark list stays
    /// as bounded as the samples are.
    fn prune_marks(&mut self) {
        while self.marks.len() >= 2 && self.marks[1].start <= self.consumed {
            let Some(mut passed) = self.marks.pop_front() else {
                break;
            };
            let Some(front) = self.marks.front_mut() else {
                break;
            };
            passed.drops.saturating_accumulate(front.drops);
            front.drops = passed.drops;
            passed.boundaries.append(&mut front.boundaries);
            front.boundaries = passed.boundaries;
        }
    }

    /// Pull one frame, with the provenance of everything it covers.
    fn take(&mut self) -> Option<SourceFrame> {
        self.prune_marks();
        if self.samples.is_empty() {
            return None;
        }
        let frame_start = self.consumed;
        // End the frame at the next discontinuity, so the audio after it
        // starts a frame of its own and carries its boundary and timestamp.
        let limit = self
            .marks
            .iter()
            .skip(1)
            .find(|mark| !mark.boundaries.is_empty())
            .map_or(FRAME, |mark| {
                usize::try_from(mark.start - frame_start).unwrap_or(FRAME)
            })
            .min(FRAME)
            .min(self.samples.len());
        let samples = take_frame_up_to(&mut self.samples, limit)?;
        let frame_end = frame_start + limit as u64;
        self.consumed = frame_end;

        let front = self.marks.front()?;
        let timestamp = front.timestamp.map(|at| {
            let offset = usize::try_from(frame_start.saturating_sub(front.start)).unwrap_or(0);
            at.saturating_add(processed_audio_duration(offset))
        });
        let stream_generation = front.stream_generation;
        let timestamp_origin = front.timestamp_origin;

        let mut drops = CaptureBufferDrops::default();
        let mut boundaries = Vec::new();
        if self.overflow_dropped > 0 {
            let dropped = usize::try_from(self.overflow_dropped).unwrap_or(usize::MAX);
            self.overflow_dropped = 0;
            boundaries.push(AudioSegmentBoundary {
                clock_generation: 0,
                timestamp,
                discontinuities: vec![AudioDiscontinuity::Gap {
                    missing_duration: processed_audio_duration(dropped),
                }],
                previous_input_rate_hz: Some(TARGET_SAMPLE_RATE),
                discarded_input_frames: dropped,
            });
        }
        for mark in self
            .marks
            .iter_mut()
            .take_while(|mark| mark.start < frame_end)
        {
            drops.saturating_accumulate(std::mem::take(&mut mark.drops));
            boundaries.append(&mut mark.boundaries);
        }

        Some(SourceFrame {
            order: self.order,
            samples,
            timestamp,
            stream_generation,
            timestamp_origin,
            drops,
            boundaries,
        })
    }
}

/// The mixed stream's own clock, derived from the reference source.
#[derive(Default)]
struct MixedTimeline {
    reference: Option<Arc<str>>,
    /// Capture position the next mixed frame is expected to start at.
    next_timestamp: Option<Duration>,
    clock_generation: u64,
    stream_generation: u64,
    timestamp_origin: CaptureTimestampOrigin,
}

impl MixedTimeline {
    /// Stamp one mixed frame and collect its provenance. `frames` are the
    /// contributing sources in first-seen order; `reference_alive` says whether
    /// the current reference is still buffered by the mixer.
    fn advance(
        &mut self,
        frames: &mut [(Arc<str>, SourceFrame)],
        reference_alive: bool,
    ) -> (Option<Duration>, ProcessedAudioMetadata) {
        let any_timed = frames.iter().any(|(_, frame)| frame.timestamp.is_some());
        let contributing = self
            .reference
            .as_ref()
            .and_then(|id| frames.iter().find(|(source, _)| source == id));
        let keep = match contributing {
            Some((_, frame)) => frame.timestamp.is_some() || !any_timed,
            // A lagging reference keeps the clock; the stamp is extrapolated.
            None => reference_alive && self.reference.is_some(),
        };
        let mut replaced = false;
        if !keep {
            let pick = frames
                .iter()
                .position(|(_, frame)| frame.timestamp.is_some())
                .unwrap_or(0);
            replaced = self.reference.is_some();
            self.reference = frames.get(pick).map(|(source, _)| Arc::clone(source));
        }

        let reference = self
            .reference
            .as_ref()
            .and_then(|id| frames.iter().find(|(source, _)| source == id))
            .map(|(_, frame)| frame);
        let observed = reference.and_then(|frame| frame.timestamp);
        let reference_clock_changed = reference.is_some_and(|frame| {
            frame
                .boundaries
                .iter()
                .flat_map(|boundary| &boundary.discontinuities)
                .any(AudioDiscontinuity::changes_clock)
        });
        if let Some(frame) = reference {
            self.stream_generation = frame.stream_generation;
            self.timestamp_origin = frame.timestamp_origin;
        }

        let reanchor = (replaced && observed.is_some()) || reference_clock_changed;
        let mut synthesized = Vec::new();
        if replaced {
            match (self.next_timestamp, observed) {
                (Some(previous_expected), Some(observed)) => {
                    synthesized.push(AudioDiscontinuity::ClockReset {
                        previous_expected,
                        observed,
                    });
                }
                (None, Some(_)) => synthesized.push(AudioDiscontinuity::TimestampEstablished),
                _ => {}
            }
        }
        let timestamp = match (observed, self.next_timestamp) {
            // Same clock: follow the reference, but never step backwards over
            // audio the mixed stream has already emitted.
            (Some(observed), Some(expected)) if !reanchor => Some(observed.max(expected)),
            (Some(observed), _) => Some(observed),
            (None, expected) => expected,
        };
        if reanchor {
            self.clock_generation += 1;
        }

        let mut drops = CaptureBufferDrops::default();
        let mut boundaries = Vec::new();
        if !synthesized.is_empty() {
            boundaries.push(AudioSegmentBoundary {
                clock_generation: self.clock_generation,
                timestamp,
                discontinuities: synthesized,
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
            });
        }
        for (_, frame) in frames.iter_mut() {
            drops.saturating_accumulate(frame.drops);
            // A source boundary keeps what happened (its discontinuities and
            // discarded frames) and is re-keyed onto the mixed clock.
            for boundary in frame.boundaries.drain(..) {
                boundaries.push(AudioSegmentBoundary {
                    clock_generation: self.clock_generation,
                    timestamp,
                    ..boundary
                });
            }
        }
        self.next_timestamp =
            timestamp.map(|at| at.saturating_add(processed_audio_duration(FRAME)));

        (
            timestamp,
            ProcessedAudioMetadata {
                clock_generation: self.clock_generation,
                stream_generation: self.stream_generation,
                timestamp_origin: self.timestamp_origin,
                drops,
                boundaries,
            },
        )
    }
}

struct AudioMixer {
    sources: HashMap<Arc<str>, SourceBuffer>,
    next_order: u64,
    mixed_source_id: Arc<str>,
    timeline: MixedTimeline,
}

impl AudioMixer {
    fn new() -> Self {
        Self {
            sources: HashMap::new(),
            next_order: 0,
            mixed_source_id: Arc::from(MIXED_SOURCE_ID),
            timeline: MixedTimeline::default(),
        }
    }

    fn ingest(&mut self, chunk: ProcessedAudioChunk) {
        let next_order = &mut self.next_order;
        self.sources
            .entry(Arc::clone(&chunk.source_id))
            .or_insert_with(|| {
                let order = *next_order;
                *next_order += 1;
                SourceBuffer::new(order)
            })
            .ingest(chunk);
    }

    fn evict_stale(&mut self) {
        let now = Instant::now();
        self.sources.retain(|_, b| {
            now.duration_since(b.last_seen) < SILENCE_EVICT || !b.samples.is_empty()
        });
    }

    /// The largest number of buffered samples across active sources.
    fn max_buffered(&self) -> usize {
        self.sources
            .values()
            .map(|b| b.samples.len())
            .max()
            .unwrap_or(0)
    }

    /// True when every active source has at least a full frame buffered, so we
    /// can pull one frame from each and actually SUM them (rather than emitting
    /// a single source's frame alone, which would just re-interleave sources).
    fn aligned_for_mix(&self) -> bool {
        !self.sources.is_empty() && self.sources.values().all(|b| b.samples.len() >= FRAME)
    }

    /// Emit one mixed `FRAME` by taking a frame from each source that has data.
    /// Returns `None` if no source had any samples.
    fn pull_mixed_frame(&mut self) -> Option<ProcessedAudioChunk> {
        let mut frames: Vec<(Arc<str>, SourceFrame)> = self
            .sources
            .iter_mut()
            .filter_map(|(source, buffer)| buffer.take().map(|frame| (Arc::clone(source), frame)))
            .collect();
        if frames.is_empty() {
            return None;
        }
        frames.sort_by_key(|(_, frame)| frame.order);
        let reference_alive = self
            .timeline
            .reference
            .as_ref()
            .is_some_and(|source| self.sources.contains_key(source));
        let (timestamp, metadata) = self.timeline.advance(&mut frames, reference_alive);
        let pcm: Vec<Vec<f32>> = frames.into_iter().map(|(_, frame)| frame.samples).collect();
        let data = mix_frame(&pcm);
        Some(ProcessedAudioChunk {
            source_id: Arc::clone(&self.mixed_source_id),
            num_frames: data.len(),
            data,
            sample_rate: TARGET_SAMPLE_RATE,
            timestamp,
            metadata,
        })
    }
}

/// A mixer plus the pacing state that decides when a frame is due.
struct MixPump {
    mixer: AudioMixer,
    last_emit: Instant,
}

impl MixPump {
    fn new() -> Self {
        Self {
            mixer: AudioMixer::new(),
            last_emit: Instant::now(),
        }
    }

    /// Emit every frame that is due. Returns `false` once `emit` reports that
    /// the output is closed.
    fn pump(&mut self, emit: &mut impl FnMut(ProcessedAudioChunk) -> bool) -> bool {
        self.mixer.evict_stale();
        // Normal path: every source has a full frame → sum aligned frames.
        while self.mixer.aligned_for_mix() {
            let Some(chunk) = self.mixer.pull_mixed_frame() else {
                break;
            };
            if !emit(chunk) {
                return false;
            }
            self.last_emit = Instant::now();
        }
        // Anti-stall path: a source is backing up but others lag — flush with
        // silence-fill so we don't fall behind real time.
        if self.mixer.max_buffered() >= FRAME
            && self.last_emit.elapsed() > FLUSH_AFTER
            && let Some(chunk) = self.mixer.pull_mixed_frame()
        {
            if !emit(chunk) {
                return false;
            }
            self.last_emit = Instant::now();
        }
        true
    }
}

/// Spawn the mixer thread. Consumes the per-source `input_rx` and returns a
/// receiver of a single mixed 16 kHz-mono stream (all chunks tagged
/// [`MIXED_SOURCE_ID`]). Exits when transcription stops or the input closes.
pub fn spawn_mixer(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
) -> Receiver<ProcessedAudioChunk> {
    let (out_tx, out_rx) = crossbeam_channel::bounded::<ProcessedAudioChunk>(OUTPUT_CAPACITY);
    let _ = std::thread::Builder::new()
        .name("audio-mixer".to_string())
        .spawn(move || {
            let mut pump = MixPump::new();
            let mut emit = |chunk: ProcessedAudioChunk| out_tx.send(chunk).is_ok();
            log::info!("Audio mixer: started");
            loop {
                match input_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(chunk) => pump.mixer.ingest(chunk),
                    Err(RecvTimeoutError::Timeout) => {
                        if !is_transcribing.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                // Drain everything immediately available so all sources are
                // caught up before we decide whether they're aligned to mix.
                while let Ok(chunk) = input_rx.try_recv() {
                    pump.mixer.ingest(chunk);
                }
                if !pump.pump(&mut emit) {
                    log::info!("Audio mixer: output closed, exiting");
                    return;
                }
            }
            log::info!("Audio mixer: stopped");
        });
    out_rx
}

enum GuardMode {
    /// At most one source has been seen: its chunks are forwarded as they are.
    PassThrough { source: Option<Arc<str>> },
    /// A second source joined: everything is mixed from here on.
    Mixed(Box<MixPump>),
}

/// Keeps a single-session ASR stream coherent when the per-source bus carries
/// more than one source.
///
/// A provider with one recognizer or one socket per session reads its audio in
/// arrival order. Fed straight from the per-source bus, two capture sources
/// would reach it as alternating 32 ms slices of unrelated audio. The guard
/// forwards a lone source untouched — same id, timestamp and provenance, no
/// buffering — and switches to the mono mix the moment a second source appears.
/// The switch is one-way for the session, so attribution does not flap between
/// a real source id and [`MIXED_SOURCE_ID`].
struct SingleSessionGuard {
    mode: GuardMode,
}

impl SingleSessionGuard {
    fn new() -> Self {
        Self {
            mode: GuardMode::PassThrough { source: None },
        }
    }

    #[cfg(test)]
    fn is_mixing(&self) -> bool {
        matches!(self.mode, GuardMode::Mixed(_))
    }

    /// Route one chunk. Returns `false` once `emit` reports a closed output.
    fn route(
        &mut self,
        chunk: ProcessedAudioChunk,
        emit: &mut impl FnMut(ProcessedAudioChunk) -> bool,
    ) -> bool {
        if let GuardMode::PassThrough { source } = &mut self.mode {
            let same_source = source
                .get_or_insert_with(|| Arc::clone(&chunk.source_id))
                .as_ref()
                == chunk.source_id.as_ref();
            if same_source {
                return emit(chunk);
            }
            // No source ids here: they are the user's device and app names.
            log::warn!(
                "Audio session guard: a second capture source joined a single-session ASR \
                 stream; its sources are mixed into one mono stream from here on"
            );
            self.mode = GuardMode::Mixed(Box::new(MixPump::new()));
        }
        if let GuardMode::Mixed(pump) = &mut self.mode {
            pump.mixer.ingest(chunk);
        }
        true
    }

    /// Emit every mixed frame that is due. A no-op while passing through.
    fn pump(&mut self, emit: &mut impl FnMut(ProcessedAudioChunk) -> bool) -> bool {
        match &mut self.mode {
            GuardMode::PassThrough { .. } => true,
            GuardMode::Mixed(pump) => pump.pump(emit),
        }
    }
}

/// Spawn the single-session guard thread (see [`SingleSessionGuard`]).
///
/// Consumes the per-source `input_rx` and returns the stream a single-session
/// ASR provider may read in arrival order: one source's chunks untouched, or
/// the [`MIXED_SOURCE_ID`] mix once more than one source is live. Exits when
/// transcription stops or the input closes.
pub fn spawn_single_session_guard(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
) -> Receiver<ProcessedAudioChunk> {
    let (out_tx, out_rx) = crossbeam_channel::bounded::<ProcessedAudioChunk>(OUTPUT_CAPACITY);
    let _ = std::thread::Builder::new()
        .name("audio-session-guard".to_string())
        .spawn(move || {
            let mut guard = SingleSessionGuard::new();
            let mut emit = |chunk: ProcessedAudioChunk| out_tx.send(chunk).is_ok();
            loop {
                match input_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(chunk) => {
                        if !guard.route(chunk, &mut emit) {
                            return;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if !is_transcribing.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                while let Ok(chunk) = input_rx.try_recv() {
                    if !guard.route(chunk, &mut emit) {
                        return;
                    }
                }
                if !guard.pump(&mut emit) {
                    return;
                }
            }
        });
    out_rx
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_DURATION: Duration = Duration::from_millis(32);

    fn chunk_of(
        source: &str,
        len: usize,
        sample: f32,
        at: Option<Duration>,
    ) -> ProcessedAudioChunk {
        ProcessedAudioChunk {
            source_id: source.into(),
            data: vec![sample; len],
            sample_rate: TARGET_SAMPLE_RATE,
            num_frames: len,
            timestamp: at,
            metadata: Default::default(),
        }
    }

    fn chunk(source: &str, sample: f32, at_ms: u64) -> ProcessedAudioChunk {
        chunk_of(source, FRAME, sample, Some(Duration::from_millis(at_ms)))
    }

    fn boundary(discontinuity: AudioDiscontinuity, at_ms: u64) -> AudioSegmentBoundary {
        AudioSegmentBoundary {
            clock_generation: 7,
            timestamp: Some(Duration::from_millis(at_ms)),
            discontinuities: vec![discontinuity],
            previous_input_rate_hz: Some(48_000),
            discarded_input_frames: 3,
        }
    }

    fn pull(mixer: &mut AudioMixer) -> ProcessedAudioChunk {
        mixer.pull_mixed_frame().expect("a mixed frame")
    }

    fn collect(
        guard: &mut SingleSessionGuard,
        chunks: impl IntoIterator<Item = ProcessedAudioChunk>,
    ) -> Vec<ProcessedAudioChunk> {
        let mut out = Vec::new();
        for chunk in chunks {
            let mut emit = |chunk: ProcessedAudioChunk| {
                out.push(chunk);
                true
            };
            assert!(guard.route(chunk, &mut emit));
            assert!(guard.pump(&mut emit));
        }
        out
    }

    #[test]
    fn mixer_evicts_stale_sources() {
        let mut m = AudioMixer::new();
        m.ingest(chunk_of("a", FRAME, 0.1, None));
        assert_eq!(m.sources.len(), 1);
        // Force last_seen into the past and empty the buffer → evicted.
        if let Some(b) = m.sources.get_mut("a") {
            b.samples.clear();
            b.last_seen = Instant::now() - Duration::from_secs(5);
        }
        m.evict_stale();
        assert_eq!(m.sources.len(), 0);
    }

    #[test]
    fn single_source_mix_keeps_each_chunk_timestamp() {
        let mut mixer = AudioMixer::new();
        for index in 0..4u64 {
            mixer.ingest(chunk("mic", 0.25, 1_000 + index * 32));
        }
        for index in 0..4u64 {
            let mixed = pull(&mut mixer);
            assert_eq!(mixed.source_id.as_ref(), MIXED_SOURCE_ID);
            assert_eq!(
                mixed.timestamp,
                Some(Duration::from_millis(1_000 + index * 32))
            );
            assert_eq!(mixed.num_frames, FRAME);
            assert!(mixed.matches_processed_audio_contract());
            assert!(mixed.metadata.boundaries.is_empty());
            assert_eq!(mixed.metadata.clock_generation, 0);
        }
        assert!(mixer.pull_mixed_frame().is_none());
    }

    #[test]
    fn mixed_timestamp_is_exact_when_frames_do_not_line_up_with_chunks() {
        let mut mixer = AudioMixer::new();
        // Three 384-frame chunks (24 ms each) make two full frames and a tail.
        for index in 0..3u64 {
            mixer.ingest(chunk_of(
                "mic",
                384,
                0.1,
                Some(Duration::from_millis(500 + index * 24)),
            ));
        }
        assert_eq!(pull(&mut mixer).timestamp, Some(Duration::from_millis(500)));
        // The second frame starts 128 frames (8 ms) into the second chunk.
        assert_eq!(pull(&mut mixer).timestamp, Some(Duration::from_millis(532)));
    }

    #[test]
    fn untimed_audio_stays_untimed() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk_of("mic", FRAME, 0.1, None));
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, None);
        assert_eq!(mixed.metadata, ProcessedAudioMetadata::default());
    }

    #[test]
    fn stream_generation_origin_and_drops_reach_the_mixed_chunk_once() {
        let mut mixer = AudioMixer::new();
        let drops = CaptureBufferDrops {
            ring_buffers: 2,
            subscriber_buffers: 1,
            pipeline_buffers: 4,
            pipeline_input_frames: 960,
        };
        let mut first = chunk("mic", 0.1, 0);
        first.metadata.stream_generation = 3;
        first.metadata.timestamp_origin = CaptureTimestampOrigin::ElapsedFallback;
        first.metadata.drops = drops;
        let mut second = chunk("mic", 0.1, 32);
        second.metadata.stream_generation = 3;
        second.metadata.timestamp_origin = CaptureTimestampOrigin::ElapsedFallback;
        mixer.ingest(first);
        mixer.ingest(second);

        let mixed = pull(&mut mixer);
        assert_eq!(mixed.metadata.stream_generation, 3);
        assert_eq!(
            mixed.metadata.timestamp_origin,
            CaptureTimestampOrigin::ElapsedFallback
        );
        assert_eq!(mixed.metadata.drops, drops);

        let next = pull(&mut mixer);
        assert_eq!(next.metadata.stream_generation, 3);
        assert!(next.metadata.drops.is_empty(), "drops are delivered once");
    }

    #[test]
    fn gap_boundary_reaches_the_frame_after_it_and_moves_the_timestamp() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(500),
        };
        let mut after = chunk("mic", 0.2, 1_532);
        after.metadata.boundaries.push(boundary(gap, 1_532));
        mixer.ingest(after);

        let before = pull(&mut mixer);
        assert_eq!(before.timestamp, Some(Duration::from_millis(1_000)));
        assert!(before.metadata.boundaries.is_empty());

        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(1_532)));
        assert_eq!(mixed.metadata.clock_generation, 0, "a gap keeps the clock");
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 0,
                timestamp: Some(Duration::from_millis(1_532)),
                discontinuities: vec![gap],
                previous_input_rate_hz: Some(48_000),
                discarded_input_frames: 3,
            }]
        );
        assert!((mixed.data[0] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn clock_reset_advances_the_mixed_generation_and_reanchors() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 90_000));
        let reset = AudioDiscontinuity::ClockReset {
            previous_expected: Duration::from_millis(90_032),
            observed: Duration::from_millis(200),
        };
        let mut after = chunk("mic", 0.2, 200);
        after.metadata.clock_generation = 1;
        after.metadata.boundaries.push(boundary(reset, 200));
        mixer.ingest(after);
        mixer.ingest(chunk("mic", 0.2, 232));

        assert_eq!(pull(&mut mixer).metadata.clock_generation, 0);
        let mixed = pull(&mut mixer);
        assert_eq!(
            mixed.timestamp,
            Some(Duration::from_millis(200)),
            "a reset clock is followed backwards"
        );
        assert_eq!(mixed.metadata.clock_generation, 1);
        assert_eq!(mixed.metadata.boundaries.len(), 1);
        assert_eq!(mixed.metadata.boundaries[0].clock_generation, 1);
        assert_eq!(mixed.metadata.boundaries[0].discontinuities, vec![reset]);
        assert!(mixed.metadata.has_clock_change());

        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(232)));
        assert_eq!(next.metadata.clock_generation, 1);
        assert!(next.metadata.boundaries.is_empty());
    }

    #[test]
    fn a_frame_ends_at_a_discontinuity() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        // The pipeline flushes a short remainder before a boundary.
        mixer.ingest(chunk_of(
            "mic",
            100,
            0.3,
            Some(Duration::from_millis(1_032)),
        ));
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_secs(4),
        };
        let mut after = chunk("mic", 0.5, 5_000);
        after.metadata.boundaries.push(boundary(gap, 5_000));
        mixer.ingest(after);

        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(Duration::from_millis(1_000))
        );
        let tail = pull(&mut mixer);
        assert_eq!(tail.timestamp, Some(Duration::from_millis(1_032)));
        assert!(tail.metadata.boundaries.is_empty());
        assert!((tail.data[99] - 0.3).abs() < 1e-6);
        assert_eq!(tail.data[100], 0.0, "the rest of the frame is silence");

        let after = pull(&mut mixer);
        assert_eq!(after.timestamp, Some(Duration::from_millis(5_000)));
        assert_eq!(after.metadata.boundaries.len(), 1);
        assert!(
            after.data.iter().all(|sample| (sample - 0.5).abs() < 1e-6),
            "audio after the gap starts its own frame"
        );
    }

    #[test]
    fn two_sources_follow_the_first_clock_and_merge_provenance() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.5, 10_000));
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(64),
        };
        let mut system = chunk("system", 0.5, 700_000);
        system.metadata.drops.ring_buffers = 5;
        system.metadata.stream_generation = 9;
        system.metadata.boundaries.push(boundary(gap, 700_000));
        mixer.ingest(system);
        mixer.ingest(chunk("mic", 0.5, 10_032));
        mixer.ingest(chunk("system", 0.5, 700_032));

        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(10_000)));
        assert_eq!(mixed.metadata.stream_generation, 0, "the reference's");
        assert_eq!(mixed.metadata.drops.ring_buffers, 5);
        assert_eq!(mixed.metadata.clock_generation, 0);
        assert_eq!(mixed.metadata.boundaries.len(), 1);
        assert_eq!(mixed.metadata.boundaries[0].discontinuities, vec![gap]);
        assert_eq!(
            mixed.metadata.boundaries[0].timestamp,
            Some(Duration::from_millis(10_000)),
            "re-keyed onto the mixed clock"
        );
        assert!((mixed.data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4);

        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(10_032)));
        assert!(next.metadata.drops.is_empty());
        assert!(next.metadata.boundaries.is_empty());
    }

    #[test]
    fn a_non_reference_clock_reset_is_reported_without_moving_the_mixed_clock() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.5, 10_000));
        mixer.ingest(chunk("system", 0.5, 700_000));
        let _ = pull(&mut mixer);

        mixer.ingest(chunk("mic", 0.5, 10_032));
        let reset = AudioDiscontinuity::StreamGenerationChange {
            previous: 1,
            current: 2,
        };
        let mut system = chunk("system", 0.5, 40);
        system.metadata.boundaries.push(boundary(reset, 40));
        mixer.ingest(system);

        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(10_032)));
        assert_eq!(mixed.metadata.clock_generation, 0);
        assert_eq!(mixed.metadata.boundaries[0].discontinuities, vec![reset]);
    }

    #[test]
    fn a_lagging_reference_never_moves_the_mixed_clock_backwards() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.5, 10_000));
        mixer.ingest(chunk("system", 0.5, 700_000));
        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(Duration::from_millis(10_000))
        );

        // Only the second source has audio: the stamp is extrapolated.
        mixer.ingest(chunk("system", 0.5, 700_032));
        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(Duration::from_millis(10_032))
        );
        mixer.ingest(chunk("system", 0.5, 700_064));
        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(Duration::from_millis(10_064))
        );

        // The reference catches up with audio captured at 10.032 s. The mixed
        // stream already emitted through 10.096 s, so it does not step back.
        mixer.ingest(chunk("mic", 0.5, 10_032));
        mixer.ingest(chunk("system", 0.5, 700_096));
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(10_096)));
        assert_eq!(mixed.metadata.clock_generation, 0);
        assert!(mixed.metadata.boundaries.is_empty());
    }

    #[test]
    fn replacing_an_evicted_reference_reports_a_clock_reset() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.5, 10_000));
        mixer.ingest(chunk("system", 0.5, 700_000));
        let _ = pull(&mut mixer);

        if let Some(buffer) = mixer.sources.get_mut("mic") {
            buffer.last_seen = Instant::now() - Duration::from_secs(5);
        }
        mixer.evict_stale();
        assert!(!mixer.sources.contains_key("mic"));

        mixer.ingest(chunk("system", 0.5, 700_032));
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(700_032)));
        assert_eq!(mixed.metadata.clock_generation, 1);
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 1,
                timestamp: Some(Duration::from_millis(700_032)),
                discontinuities: vec![AudioDiscontinuity::ClockReset {
                    previous_expected: Duration::from_millis(10_032),
                    observed: Duration::from_millis(700_032),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
            }]
        );

        mixer.ingest(chunk("system", 0.5, 700_064));
        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(700_064)));
        assert_eq!(next.metadata.clock_generation, 1);
        assert!(next.metadata.boundaries.is_empty());
    }

    #[test]
    fn samples_dropped_from_an_overfull_buffer_are_reported_as_a_gap() {
        let mut mixer = AudioMixer::new();
        let chunks = MAX_BUFFERED / FRAME + 4;
        let carried = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(1),
        };
        for index in 0..chunks {
            let mut next = chunk("mic", 0.1, index as u64 * 32);
            if index == 1 {
                // Provenance on a chunk that is dropped whole must survive.
                next.metadata.drops.subscriber_buffers = 6;
                next.metadata.boundaries.push(boundary(carried, 32));
            }
            mixer.ingest(next);
        }
        let dropped = chunks * FRAME - MAX_BUFFERED;
        let buffer = &mixer.sources["mic"];
        assert_eq!(buffer.samples.len(), MAX_BUFFERED);
        assert!(
            buffer.marks.len() <= MAX_BUFFERED / FRAME + 2,
            "marks are pruned with the samples they covered"
        );

        let mixed = pull(&mut mixer);
        assert_eq!(
            mixed.timestamp,
            Some(processed_audio_duration(dropped)),
            "the stamp is the surviving front sample's capture position"
        );
        assert_eq!(mixed.metadata.drops.subscriber_buffers, 6);
        assert_eq!(mixed.metadata.boundaries.len(), 2);
        assert_eq!(
            mixed.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::Gap {
                missing_duration: processed_audio_duration(dropped),
            }]
        );
        assert_eq!(mixed.metadata.boundaries[0].discarded_input_frames, dropped);
        assert_eq!(mixed.metadata.boundaries[1].discontinuities, vec![carried]);

        let next = pull(&mut mixer);
        assert!(next.metadata.boundaries.is_empty());
        assert_eq!(
            next.timestamp,
            Some(processed_audio_duration(dropped) + FRAME_DURATION)
        );
    }

    #[test]
    fn spawned_mixer_emits_timestamped_chunks() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let mixed_rx = spawn_mixer(rx, is_transcribing.clone());
        let mut first = chunk("mic", 0.25, 4_000);
        first.metadata.drops.pipeline_buffers = 1;
        tx.send(first).unwrap();
        tx.send(chunk("mic", 0.25, 4_032)).unwrap();

        let a = mixed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let b = mixed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(a.source_id.as_ref(), MIXED_SOURCE_ID);
        assert_eq!(a.timestamp, Some(Duration::from_millis(4_000)));
        assert_eq!(a.metadata.drops.pipeline_buffers, 1);
        assert_eq!(b.timestamp, Some(Duration::from_millis(4_032)));

        is_transcribing.store(false, Ordering::Relaxed);
        drop(tx);
        assert!(mixed_rx.recv_timeout(Duration::from_secs(5)).is_err());
    }

    #[test]
    fn guard_forwards_a_single_source_untouched() {
        let mut guard = SingleSessionGuard::new();
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(8),
        };
        let mut second = chunk_of("mic", 100, 0.2, Some(Duration::from_millis(1_040)));
        second.metadata.clock_generation = 2;
        second.metadata.drops.ring_buffers = 1;
        second.metadata.boundaries.push(boundary(gap, 1_040));
        let input = vec![chunk("mic", 0.1, 1_000), second];

        let out = collect(&mut guard, input.clone());

        assert!(!guard.is_mixing());
        assert_eq!(out.len(), input.len());
        for (forwarded, original) in out.iter().zip(&input) {
            assert_eq!(forwarded.source_id, original.source_id);
            assert_eq!(forwarded.data, original.data);
            assert_eq!(forwarded.num_frames, original.num_frames);
            assert_eq!(forwarded.timestamp, original.timestamp);
            assert_eq!(forwarded.metadata, original.metadata);
        }
    }

    #[test]
    fn guard_never_forwards_a_second_source_raw() {
        let mut guard = SingleSessionGuard::new();
        let mut input = vec![chunk("mic", 0.5, 1_000)];
        for index in 1..6u64 {
            input.push(chunk("system", 0.5, 90_000 + index * 32));
            input.push(chunk("mic", 0.5, 1_000 + index * 32));
        }

        let out = collect(&mut guard, input);

        assert!(guard.is_mixing());
        assert_eq!(out[0].source_id.as_ref(), "mic", "alone, it passed through");
        for mixed in &out[1..] {
            assert_eq!(
                mixed.source_id.as_ref(),
                MIXED_SOURCE_ID,
                "no raw chunk from either source once two are live"
            );
            assert!(mixed.matches_processed_audio_contract());
            assert!(mixed.timestamp.is_some());
        }
        // Ten chunks from two live sources: the second source's first chunk
        // has no partner yet, then each pair is summed into one frame. Ten raw
        // chunks interleaved onto one stream would be ten frames.
        assert_eq!(out.len() - 1, 5);
        for mixed in &out[2..] {
            assert!(
                (mixed.data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4,
                "both sources are summed into the frame"
            );
        }
    }

    #[test]
    fn guard_keeps_mixing_after_the_second_source_goes_quiet() {
        let mut guard = SingleSessionGuard::new();
        let _ = collect(
            &mut guard,
            vec![
                chunk("mic", 0.5, 0),
                chunk("system", 0.5, 0),
                chunk("mic", 0.5, 32),
            ],
        );
        assert!(guard.is_mixing());
        if let GuardMode::Mixed(pump) = &mut guard.mode {
            pump.mixer.sources.remove("system");
        }

        let out = collect(
            &mut guard,
            vec![chunk("mic", 0.5, 64), chunk("mic", 0.5, 96)],
        );

        assert!(guard.is_mixing());
        assert!(!out.is_empty());
        assert!(
            out.iter()
                .all(|mixed| mixed.source_id.as_ref() == MIXED_SOURCE_ID)
        );
    }

    #[test]
    fn spawned_guard_passes_one_source_through_and_stops() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let guarded_rx = spawn_single_session_guard(rx, is_transcribing.clone());
        tx.send(chunk("mic", 0.25, 7_000)).unwrap();

        let forwarded = guarded_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(forwarded.source_id.as_ref(), "mic");
        assert_eq!(forwarded.timestamp, Some(Duration::from_millis(7_000)));

        is_transcribing.store(false, Ordering::Relaxed);
        drop(tx);
        assert!(guarded_rx.recv_timeout(Duration::from_secs(5)).is_err());
    }
}
