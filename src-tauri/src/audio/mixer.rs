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
//! Pacing: a frame is due as soon as every active source has one. When a
//! source has none, the others wait `FLUSH_AFTER` for it once and are then
//! mixed without it at the rate they arrive, until it has audio again. The
//! wait is kept per source: a source that returns is waited for afresh and
//! waits for the others in turn, so sources whose chunks arrive out of step
//! are still summed into one frame per period. Less than a frame left over
//! when every source goes quiet is flushed as a short chunk, and everything
//! buffered is flushed when the input closes while transcription is still on.
//!
//! Provenance (#702): a mixed chunk keeps the capture timestamp and the
//! discontinuity/drop provenance of the audio it was made from.
//!
//! - **Timestamp.** The mixed stream follows the clock of one *reference*
//!   source: the longest-lived contributing source that carries timestamps. A
//!   mixed frame is stamped with the capture position of the reference's first
//!   sample in it. While the reference lags, the stamp is extrapolated from the
//!   frames already emitted. The clock advances by the samples a frame
//!   actually holds. Within one mixed clock generation the stamp never moves
//!   backwards.
//! - **Clock generation.** It advances when the reference's own clock changes
//!   or when a source with timestamps takes over as the reference (the old one
//!   went quiet and was evicted); that takeover is reported as a `ClockReset`
//!   boundary. When the reference's clock changes on audio with no timestamp,
//!   the new generation is unstamped until the reference's first timestamp:
//!   the old clock is not counted on into it. The frame that holds the change
//!   is unstamped even when another source in it has a timestamp; that source
//!   takes over as the reference from the next frame, if the reference still
//!   has none. A takeover by a source with no
//!   timestamps keeps the clock, counted on from the frames emitted, and is
//!   reported as a `ClockReferenceReplaced` boundary.
//! - **Discontinuities and drops.** Each source's boundaries and capture-drop
//!   counts are delivered once, on the mixed frame that holds the first sample
//!   after them. A frame ends at a source discontinuity: every source is cut
//!   at that length and the frame is emitted short, so audio from either side
//!   of one never shares a frame and no source falls behind the others there.
//!   A boundary of a source other than the reference is marked
//!   `contributor_only`: it is provenance, not a change of the mixed clock.
//!   Samples the mixer itself discards from an overfull source buffer are
//!   reported as a `Gap`.
//! - **Boundaries that never arrived.** The mixer reads a bounded queue that
//!   drops its oldest chunk when full, and that chunk may be the one carrying
//!   a boundary. Every chunk carries its source's clock generation, stream
//!   generation, timestamp origin and timestamp, so a clock change or a gap
//!   with no boundary on the first chunk after it is noticed from those and
//!   reported the same way. A chunk that does carry a gap boundary reports
//!   what the pipeline saw missing before it; when the timestamps show a
//!   longer hole (chunks dropped on the way), the rest is added as a gap.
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
use super::mix_math::{FRAME, mix_frame_of, take_up_to};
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
/// Anti-stall: how long a ready frame waits for a source that has none, and
/// how long the mixer waits with no input before it flushes a short remainder.
const FLUSH_AFTER: Duration = Duration::from_millis(80);
/// Capacity of the mixed (or guarded) output channel, in chunks.
const OUTPUT_CAPACITY: usize = 1024;
/// Timestamp slack within which a chunk still directly follows the previous
/// one. Matches the pipeline's own jitter allowance, so a gap the pipeline
/// would not report is not invented here.
const TIMESTAMP_JITTER: Duration = Duration::from_millis(2);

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
    /// The source's clock changed before this chunk: a boundary on it says so,
    /// or its clock generation is not the previous chunk's.
    clock_changed: bool,
}

impl ChunkMark {
    /// A frame must end before this chunk's first sample.
    fn starts_after_discontinuity(&self) -> bool {
        self.clock_changed || !self.boundaries.is_empty()
    }
}

/// What the last ingested chunk says the next one looks like when nothing
/// happened in between.
#[derive(Clone, Copy)]
struct IngestedTail {
    clock_generation: u64,
    stream_generation: u64,
    timestamp_origin: CaptureTimestampOrigin,
    /// Capture position right after the chunk's last sample.
    end: Option<Duration>,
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
    /// The last ingested chunk, to notice a discontinuity whose boundary never
    /// arrived.
    previous: Option<IngestedTail>,
    last_seen: Instant,
}

/// One source's contribution to a mixed frame.
struct SourceFrame {
    order: u64,
    /// As many samples as the source had for the frame, unpadded.
    samples: Vec<f32>,
    /// Capture position of the frame's first sample.
    timestamp: Option<Duration>,
    stream_generation: u64,
    timestamp_origin: CaptureTimestampOrigin,
    drops: CaptureBufferDrops,
    boundaries: Vec<AudioSegmentBoundary>,
    /// The source's clock changed before the frame's first sample.
    clock_changed: bool,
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
            previous: None,
            last_seen: Instant::now(),
        }
    }

    fn ingest(&mut self, chunk: ProcessedAudioChunk) {
        self.last_seen = Instant::now();
        let mut clock_changed = chunk.metadata.has_clock_change();
        let metadata = chunk.metadata;
        let mut boundaries = metadata.boundaries;
        let tail = IngestedTail {
            clock_generation: metadata.clock_generation,
            stream_generation: metadata.stream_generation,
            timestamp_origin: metadata.timestamp_origin,
            end: chunk
                .timestamp
                .map(|at| at.saturating_add(processed_audio_duration(chunk.data.len()))),
        };
        if let Some(previous) = self.previous.replace(tail) {
            let reported_gap = boundaries
                .iter()
                .flat_map(|boundary| &boundary.discontinuities)
                .filter_map(|discontinuity| match discontinuity {
                    AudioDiscontinuity::Gap { missing_duration } => Some(*missing_duration),
                    _ => None,
                })
                .fold(Duration::ZERO, Duration::saturating_add);
            let lost = Self::unreported_discontinuities(
                previous,
                tail,
                chunk.timestamp,
                clock_changed,
                reported_gap,
            );
            if previous.clock_generation != tail.clock_generation {
                clock_changed = true;
            }
            if !lost.is_empty() {
                boundaries.insert(
                    0,
                    AudioSegmentBoundary {
                        clock_generation: tail.clock_generation,
                        timestamp: chunk.timestamp,
                        discontinuities: lost,
                        previous_input_rate_hz: None,
                        discarded_input_frames: 0,
                        contributor_only: false,
                    },
                );
            }
        }
        self.marks.push_back(ChunkMark {
            start: self.ingested,
            timestamp: chunk.timestamp,
            stream_generation: metadata.stream_generation,
            timestamp_origin: metadata.timestamp_origin,
            drops: metadata.drops,
            boundaries,
            clock_changed,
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

    /// What must have happened between `previous` and a chunk that says
    /// `current` at `timestamp`, when the chunk's own boundaries do not say it.
    ///
    /// The chunk that carried the boundary was dropped from the full queue the
    /// mixer reads, so the boundary is rebuilt from what every chunk carries.
    ///
    /// `reported_gap` is the missing audio the chunk's own boundaries already
    /// account for. The pipeline measured it against its own previous input,
    /// which may be one of the dropped chunks, so the hole the mixer received
    /// can be longer: only the part of it that is not reported yet is added.
    fn unreported_discontinuities(
        previous: IngestedTail,
        current: IngestedTail,
        timestamp: Option<Duration>,
        clock_change_reported: bool,
        reported_gap: Duration,
    ) -> Vec<AudioDiscontinuity> {
        let mut lost = Vec::new();
        if previous.clock_generation != current.clock_generation {
            if clock_change_reported {
                return lost;
            }
            if previous.stream_generation != current.stream_generation {
                lost.push(AudioDiscontinuity::StreamGenerationChange {
                    previous: previous.stream_generation,
                    current: current.stream_generation,
                });
            }
            if previous.timestamp_origin != current.timestamp_origin {
                lost.push(AudioDiscontinuity::TimestampOriginChange {
                    previous: previous.timestamp_origin,
                    current: current.timestamp_origin,
                });
            }
            if lost.is_empty()
                && let (Some(previous_expected), Some(observed)) = (previous.end, timestamp)
            {
                lost.push(AudioDiscontinuity::ClockReset {
                    previous_expected,
                    observed,
                });
            }
        } else if let (Some(expected), Some(observed)) = (previous.end, timestamp) {
            let uncovered = observed
                .saturating_sub(expected)
                .saturating_sub(reported_gap);
            if uncovered > TIMESTAMP_JITTER {
                lost.push(AudioDiscontinuity::Gap {
                    missing_duration: uncovered,
                });
            }
        }
        lost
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
            front.clock_changed |= passed.clock_changed;
        }
    }

    /// Buffered samples that come before the next discontinuity, when one is
    /// buffered: the frame holding them ends there, so the audio after it
    /// starts a frame of its own and carries its boundary and timestamp.
    fn samples_before_discontinuity(&self) -> Option<usize> {
        self.marks
            .iter()
            .skip(1)
            .find(|mark| mark.starts_after_discontinuity())
            .map(|mark| usize::try_from(mark.start.saturating_sub(self.consumed)).unwrap_or(FRAME))
            .filter(|samples| *samples > 0)
    }

    /// Pull up to `len` samples, with the provenance of everything they cover.
    /// `len` never reaches past the source's next discontinuity
    /// ([`AudioMixer::next_frame_len`]).
    fn take(&mut self, len: usize) -> Option<SourceFrame> {
        let frame_start = self.consumed;
        let samples = take_up_to(&mut self.samples, len)?;
        let frame_end = frame_start + samples.len() as u64;
        self.consumed = frame_end;

        let (timestamp, stream_generation, timestamp_origin) =
            self.marks.front().map_or_else(Default::default, |front| {
                let offset = usize::try_from(frame_start.saturating_sub(front.start)).unwrap_or(0);
                (
                    front
                        .timestamp
                        .map(|at| at.saturating_add(processed_audio_duration(offset))),
                    front.stream_generation,
                    front.timestamp_origin,
                )
            });

        let mut drops = CaptureBufferDrops::default();
        let mut boundaries = Vec::new();
        let mut clock_changed = false;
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
                contributor_only: false,
            });
        }
        for mark in self
            .marks
            .iter_mut()
            .take_while(|mark| mark.start < frame_end)
        {
            drops.saturating_accumulate(std::mem::take(&mut mark.drops));
            boundaries.append(&mut mark.boundaries);
            clock_changed |= std::mem::take(&mut mark.clock_changed);
        }
        self.prune_marks();

        Some(SourceFrame {
            order: self.order,
            samples,
            timestamp,
            stream_generation,
            timestamp_origin,
            drops,
            boundaries,
            clock_changed,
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
    /// The clock is carried on from a reference that is gone: the source that
    /// took its place has no timestamps, so the stamps are counted from the
    /// frames emitted and still belong to the old reference's clock.
    carried: bool,
}

impl MixedTimeline {
    /// Stamp one mixed frame of `len` samples and collect its provenance.
    /// `frames` are the contributing sources in first-seen order;
    /// `reference_alive` says whether the current reference is still buffered
    /// by the mixer.
    fn advance(
        &mut self,
        frames: &mut [(Arc<str>, SourceFrame)],
        reference_alive: bool,
        len: usize,
    ) -> (Option<Duration>, ProcessedAudioMetadata) {
        let any_timed = frames.iter().any(|(_, frame)| frame.timestamp.is_some());
        let contributing = self
            .reference
            .as_ref()
            .and_then(|id| frames.iter().find(|(source, _)| source == id));
        let keep = match contributing {
            // The reference's own clock changed on audio with no timestamp.
            // That frame belongs to the reference's new generation and stays
            // unstamped: stamping it from a timed peer would put the peer's
            // clock on it. The peer takes over on a later frame, if the
            // reference is still untimed then. A stand-in for a carried clock
            // is not the clock's source, so its reset is not one of the
            // mixed clock.
            Some((_, frame)) => {
                frame.timestamp.is_some() || !any_timed || (frame.clock_changed && !self.carried)
            }
            // A lagging reference keeps the clock while there is one to
            // extrapolate. With none, a timed contributor establishes it.
            None => {
                reference_alive
                    && self.reference.is_some()
                    && (self.next_timestamp.is_some() || !any_timed)
            }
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
        // The stand-in for a carried clock started carrying timestamps: its
        // clock takes over, as a timed replacement's would have.
        let adopted = self.carried && !replaced && observed.is_some();

        let mut synthesized = Vec::new();
        if replaced || adopted {
            match (self.next_timestamp, observed) {
                (Some(previous_expected), Some(observed)) => {
                    synthesized.push(AudioDiscontinuity::ClockReset {
                        previous_expected,
                        observed,
                    });
                }
                (None, Some(_)) => synthesized.push(AudioDiscontinuity::TimestampEstablished),
                // No timestamp is invented for the newcomer: the old clock is
                // counted on, and the handoff is reported as what it is.
                (Some(_), None) => synthesized.push(AudioDiscontinuity::ClockReferenceReplaced),
                (None, None) => {}
            }
            self.carried = observed.is_none() && self.next_timestamp.is_some();
        }
        // While the clock is carried it has no live source: the reference's
        // own events are a contributor's, and the published stream generation
        // and timestamp origin stay those of the clock the stamps come from.
        let clock_source = if self.carried { None } else { reference };
        let reference_clock_changed = clock_source.is_some_and(|frame| frame.clock_changed);
        if let Some(frame) = clock_source {
            self.stream_generation = frame.stream_generation;
            self.timestamp_origin = frame.timestamp_origin;
        }

        let reanchor = ((replaced || adopted) && observed.is_some()) || reference_clock_changed;
        let timestamp = match (observed, self.next_timestamp) {
            // Same clock: follow the reference, but never step backwards over
            // audio the mixed stream has already emitted.
            (Some(observed), Some(expected)) if !reanchor => Some(observed.max(expected)),
            (Some(observed), _) => Some(observed),
            // The reference's clock changed and this frame does not say where
            // the new one stands. The old clock is not counted on into the
            // new generation: it stays unstamped until its first timestamp,
            // which is then followed as it is, not held to the old clock.
            (None, _) if reanchor => None,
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
                contributor_only: false,
            });
        }
        let clock_source_id = if self.carried {
            None
        } else {
            self.reference.clone()
        };
        for (source, frame) in frames.iter_mut() {
            drops.saturating_accumulate(frame.drops);
            let contributor_only = clock_source_id.as_ref() != Some(&*source);
            // A source boundary keeps what happened (its discontinuities and
            // discarded frames) and is re-keyed onto the mixed clock.
            for boundary in frame.boundaries.drain(..) {
                boundaries.push(AudioSegmentBoundary {
                    clock_generation: self.clock_generation,
                    timestamp,
                    contributor_only,
                    ..boundary
                });
            }
        }
        // The clock advances by the audio emitted: a frame cut short at a
        // discontinuity does not push the next stamp a full frame ahead.
        self.next_timestamp = timestamp.map(|at| at.saturating_add(processed_audio_duration(len)));

        (
            timestamp,
            ProcessedAudioMetadata {
                clock_generation: self.clock_generation,
                // No diarization lane reads the mix, so restarts within one
                // of its generations are not counted.
                clock_restart: 0,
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

    /// Make `source` an active source, with nothing buffered if it is new.
    fn register(&mut self, source: &Arc<str>) -> &mut SourceBuffer {
        let next_order = &mut self.next_order;
        self.sources.entry(Arc::clone(source)).or_insert_with(|| {
            let order = *next_order;
            *next_order += 1;
            SourceBuffer::new(order)
        })
    }

    fn ingest(&mut self, chunk: ProcessedAudioChunk) {
        let source = Arc::clone(&chunk.source_id);
        self.register(&source).ingest(chunk);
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

    /// How long ago the newest chunk of any active source arrived.
    fn idle_for(&self) -> Option<Duration> {
        let newest = self.sources.values().map(|b| b.last_seen).max()?;
        Some(Instant::now().duration_since(newest))
    }

    /// Length of the next mixed frame: `FRAME`, or the samples left before the
    /// nearest source discontinuity when that is sooner. Every source is cut
    /// at this one length, so a boundary on one source never leaves it a
    /// partial frame behind the others.
    fn next_frame_len(&self) -> usize {
        self.sources
            .values()
            .filter_map(SourceBuffer::samples_before_discontinuity)
            .min()
            .map_or(FRAME, |samples| samples.min(FRAME))
    }

    /// True when every active source has the next frame buffered, so we can
    /// pull one frame from each and actually SUM them (rather than emitting
    /// a single source's frame alone, which would just re-interleave sources).
    fn aligned_for_mix(&self) -> bool {
        let len = self.next_frame_len();
        !self.sources.is_empty() && self.sources.values().all(|b| b.samples.len() >= len)
    }

    /// Emit the next mixed frame by taking it from each source that has data
    /// (a source with less is silence-padded). Returns `None` if no source had
    /// any samples.
    fn pull_mixed_frame(&mut self) -> Option<ProcessedAudioChunk> {
        self.pull(self.next_frame_len())
    }

    /// Emit what is buffered when no source has a whole frame: one chunk as
    /// long as the longest remainder, ending at a discontinuity if there is
    /// one in it.
    fn pull_remainder(&mut self) -> Option<ProcessedAudioChunk> {
        self.pull(self.next_frame_len().min(self.max_buffered()))
    }

    fn pull(&mut self, len: usize) -> Option<ProcessedAudioChunk> {
        let mut frames: Vec<(Arc<str>, SourceFrame)> = self
            .sources
            .iter_mut()
            .filter_map(|(source, buffer)| {
                buffer.take(len).map(|frame| (Arc::clone(source), frame))
            })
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
        let (timestamp, metadata) = self.timeline.advance(&mut frames, reference_alive, len);
        let pcm: Vec<Vec<f32>> = frames.into_iter().map(|(_, frame)| frame.samples).collect();
        let data = mix_frame_of(&pcm, len);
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

/// Where the pump stands with a source that has no frame while another does.
#[derive(Clone, Copy)]
enum Lag {
    /// A ready frame has been waiting for the source since then.
    Waiting(Instant),
    /// The wait ran out: frames are mixed without the source, with no further
    /// wait, until it has audio again.
    Absent,
}

/// A mixer plus the pacing state that decides when a frame is due.
struct MixPump {
    mixer: AudioMixer,
    /// The sources a ready frame is waiting for, or has stopped waiting for.
    /// The wait is kept per source: a source that returns is waited for
    /// afresh, and waits for its peers in turn, so two sources whose chunks
    /// arrive out of step are still summed, one frame per period. A single
    /// wait shared by all of them, once run out, would let each arrival leave
    /// alone the moment it came.
    lagging: HashMap<Arc<str>, Lag>,
    /// How long a ready frame waits for a source that has none, and how long
    /// the mixer waits with no input before it flushes a short remainder:
    /// [`FLUSH_AFTER`], except in a test that must not depend on the time
    /// its threads are given.
    flush_after: Duration,
}

impl MixPump {
    fn new() -> Self {
        Self::with_flush_after(FLUSH_AFTER)
    }

    fn with_flush_after(flush_after: Duration) -> Self {
        Self {
            mixer: AudioMixer::new(),
            lagging: HashMap::new(),
            flush_after,
        }
    }

    /// Emit every frame that is due. Returns `false` once `emit` reports that
    /// the output is closed.
    fn pump(&mut self, emit: &mut impl FnMut(ProcessedAudioChunk) -> bool) -> bool {
        self.mixer.evict_stale();
        self.forget_returned();
        loop {
            // Normal path: every source has the next frame → sum aligned
            // frames.
            let due = self.mixer.aligned_for_mix()
                // Anti-stall path: a source has a frame ready but another has
                // none. Each laggard is waited for once, then every ready
                // frame is drained (silence-filling the laggards) at the rate
                // the audio arrives. Emitting one frame per wait would run
                // slower than real time and overflow the ready source's
                // buffer.
                || (self.mixer.max_buffered() >= FRAME && self.laggards_waited_out());
            if !due {
                break;
            }
            let Some(chunk) = self.mixer.pull_mixed_frame() else {
                break;
            };
            if !emit(chunk) {
                return false;
            }
        }
        if self.mixer.max_buffered() < FRAME
            && self
                .mixer
                .idle_for()
                .is_some_and(|idle| idle > self.flush_after)
        {
            // Every source went quiet with less than a frame buffered (the
            // audio after a discontinuity, cut from the frame before it).
            // Nothing more may come to fill the frame, so flush it short.
            return self.drain(emit);
        }
        true
    }

    /// Emit everything buffered, without waiting for a full frame or for a
    /// lagging source: nothing more is coming. A frame still ends at a
    /// discontinuity, so the audio on either side keeps its own chunk and its
    /// boundary. Returns `false` once `emit` reports that the output is closed.
    fn drain(&mut self, emit: &mut impl FnMut(ProcessedAudioChunk) -> bool) -> bool {
        while let Some(chunk) = self.mixer.pull_remainder() {
            if !emit(chunk) {
                return false;
            }
        }
        true
    }

    /// Stop tracking the sources that are no longer behind: one that was
    /// evicted, one that was waited for and has its frame now, and one that
    /// was given up on and has audio again. The last is back among its peers:
    /// they wait for it if it falls behind again, and it waits for them.
    fn forget_returned(&mut self) {
        let len = self.mixer.next_frame_len();
        let sources = &self.mixer.sources;
        self.lagging.retain(|source, lag| {
            sources.get(source).is_some_and(|buffer| match lag {
                Lag::Waiting(_) => buffer.samples.len() < len,
                Lag::Absent => buffer.samples.is_empty(),
            })
        });
    }

    /// Whether the next frame may leave without the sources that do not have
    /// it: each of them has been waited for, for `flush_after`. A source seen
    /// behind for the first time starts its own wait here.
    fn laggards_waited_out(&mut self) -> bool {
        let len = self.mixer.next_frame_len();
        let now = Instant::now();
        let mut waited_out = true;
        for (source, buffer) in &self.mixer.sources {
            if buffer.samples.len() >= len {
                self.lagging.remove(source);
                continue;
            }
            let lag = self
                .lagging
                .entry(Arc::clone(source))
                .or_insert(Lag::Waiting(now));
            if let Lag::Waiting(since) = *lag {
                if now.duration_since(since) > self.flush_after {
                    *lag = Lag::Absent;
                } else {
                    waited_out = false;
                }
            }
        }
        waited_out
    }
}

/// Spawn the mixer thread. Consumes the per-source `input_rx` and returns a
/// receiver of a single mixed 16 kHz-mono stream (all chunks tagged
/// [`MIXED_SOURCE_ID`]). Exits when transcription stops or the input closes.
pub fn spawn_mixer(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
) -> Receiver<ProcessedAudioChunk> {
    spawn_session_mixer(
        crate::worker_group::process_workers(),
        input_rx,
        is_transcribing,
    )
}

pub(crate) fn spawn_session_mixer(
    workers: &crate::worker_group::SessionWorkerGroup,
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
) -> Receiver<ProcessedAudioChunk> {
    spawn_mixer_flushing_after(workers, input_rx, is_transcribing, FLUSH_AFTER)
}

fn spawn_mixer_flushing_after(
    workers: &crate::worker_group::SessionWorkerGroup,
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
    flush_after: Duration,
) -> Receiver<ProcessedAudioChunk> {
    let (out_tx, out_rx) = crossbeam_channel::bounded::<ProcessedAudioChunk>(OUTPUT_CAPACITY);
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = stop.clone();
    let spawned = workers.spawn_service(
        "audio-mixer",
        move || {
            let stopped =
                || stop.load(Ordering::Acquire) || !is_transcribing.load(Ordering::Relaxed);
            let mut pump = MixPump::with_flush_after(flush_after);
            let mut emit = |chunk| send_until_stopped(&out_tx, chunk, &stopped);
            log::info!("Audio mixer: started");
            while !stopped() {
                match input_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(chunk) => pump.mixer.ingest(chunk),
                    Err(RecvTimeoutError::Timeout) => {
                        if !is_transcribing.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        // The input closed with transcription still on:
                        // nothing more is coming, so what is buffered leaves
                        // now instead of being dropped with the worker. A
                        // stopped transcription discards it, as before.
                        if is_transcribing.load(Ordering::Relaxed) && !pump.drain(&mut emit) {
                            log::info!("Audio mixer: output closed, exiting");
                            return;
                        }
                        break;
                    }
                }
                // Drain everything immediately available so all sources are
                // caught up before we decide whether they're aligned to mix.
                while !stopped()
                    && let Ok(chunk) = input_rx.try_recv()
                {
                    pump.mixer.ingest(chunk);
                }
                if !pump.pump(&mut emit) {
                    log::info!("Audio mixer: output closed, exiting");
                    return;
                }
            }
            log::info!("Audio mixer: stopped");
        },
        move || cancel.store(true, Ordering::Release),
    );
    if spawned.is_err() {
        log::warn!("audio.mixer_start_failed");
    }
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
            let first = source.get_or_insert_with(|| Arc::clone(&chunk.source_id));
            if first.as_ref() == chunk.source_id.as_ref() {
                return emit(chunk);
            }
            // No source ids here: they are the user's device and app names.
            log::warn!(
                "Audio session guard: a second capture source joined a single-session ASR \
                 stream; its sources are mixed into one mono stream from here on"
            );
            // The first source stays an active source of the mix, with nothing
            // buffered: what it delivered was already forwarded. The second
            // source's first frame then waits for it like any other frame,
            // instead of going out alone under the mixed id.
            let mut pump = Box::new(MixPump::new());
            pump.mixer.register(first);
            self.mode = GuardMode::Mixed(pump);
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

    /// Emit everything the mix has buffered: the input closed and nothing
    /// more is coming. A no-op while passing through, which buffers nothing.
    fn drain(&mut self, emit: &mut impl FnMut(ProcessedAudioChunk) -> bool) -> bool {
        match &mut self.mode {
            GuardMode::PassThrough { .. } => true,
            GuardMode::Mixed(pump) => pump.drain(emit),
        }
    }
}

/// How often the guard thread looks at its stop flags while it waits, for
/// input or for room in its output.
const GUARD_POLL: Duration = Duration::from_millis(20);

/// The thread behind one session's single-session guard.
///
/// The guard reads the speech queue, which outlives the session: the next
/// session reads the same one. `is_transcribing` is shared across sessions
/// too, so a guard that only watched it could miss a stop that is followed at
/// once by a start, and take the new session's first chunk before it noticed
/// its own output was gone. The session that started the guard holds this
/// handle and drops it when it ends. Dropping stops the thread and waits for
/// it, so the guard has let go of the queue before the session is over.
#[must_use = "dropping the handle stops the guard"]
pub struct SingleSessionGuardHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SingleSessionGuardHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::error!("Audio session guard: the guard thread panicked");
        }
    }
}

/// Spawn the single-session guard thread (see [`SingleSessionGuard`]).
///
/// Consumes the per-source `input_rx` and returns the stream a single-session
/// ASR provider may read in arrival order: one source's chunks untouched, or
/// the [`MIXED_SOURCE_ID`] mix once more than one source is live. The thread
/// exits when transcription stops, when the input closes, or when the returned
/// handle is dropped, which also waits for it.
pub fn spawn_single_session_guard(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
) -> (Receiver<ProcessedAudioChunk>, SingleSessionGuardHandle) {
    let (out_tx, out_rx) = crossbeam_channel::bounded::<ProcessedAudioChunk>(OUTPUT_CAPACITY);
    let stop = Arc::new(AtomicBool::new(false));
    let spawned = std::thread::Builder::new()
        .name("audio-session-guard".to_string())
        .spawn({
            let stop = stop.clone();
            move || run_single_session_guard(&input_rx, &out_tx, &is_transcribing, &stop)
        });
    let thread = match spawned {
        Ok(thread) => Some(thread),
        Err(error) => {
            // The output's sender went with the closure: the provider sees a
            // closed stream and ends.
            log::error!("Audio session guard: failed to start the guard thread: {error}");
            None
        }
    };
    (out_rx, SingleSessionGuardHandle { stop, thread })
}

fn send_until_stopped(
    out_tx: &crossbeam_channel::Sender<ProcessedAudioChunk>,
    mut chunk: ProcessedAudioChunk,
    stopped: &impl Fn() -> bool,
) -> bool {
    loop {
        match out_tx.send_timeout(chunk, GUARD_POLL) {
            Ok(()) => return true,
            Err(crossbeam_channel::SendTimeoutError::Timeout(refused)) => {
                if stopped() {
                    return false;
                }
                chunk = refused;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

fn run_single_session_guard(
    input_rx: &Receiver<ProcessedAudioChunk>,
    out_tx: &crossbeam_channel::Sender<ProcessedAudioChunk>,
    is_transcribing: &AtomicBool,
    stop: &AtomicBool,
) {
    let mut guard = SingleSessionGuard::new();
    // Either ends the guard: the session dropped its handle, or transcription
    // was turned off. Both are looked at wherever the guard could otherwise
    // keep going: with input ready, and with a chunk its output has no room
    // for.
    let stopped = || stop.load(Ordering::Acquire) || !is_transcribing.load(Ordering::Relaxed);
    // A full output is waited on in steps, so a stop is noticed even when the
    // provider has stopped reading and its receiver is still held.
    let mut emit = |chunk| send_until_stopped(out_tx, chunk, &stopped);
    // Nothing is taken off the queue once the guard has been stopped.
    while !stopped() {
        match input_rx.recv_timeout(GUARD_POLL) {
            Ok(chunk) => {
                if !guard.route(chunk, &mut emit) {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // As in the mixer: a closed input with transcription
                // still on flushes what the mix has buffered.
                if is_transcribing.load(Ordering::Relaxed) {
                    guard.drain(&mut emit);
                }
                break;
            }
        }
        while !stopped()
            && let Ok(chunk) = input_rx.try_recv()
        {
            if !guard.route(chunk, &mut emit) {
                return;
            }
        }
        if !guard.pump(&mut emit) {
            return;
        }
    }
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
            contributor_only: false,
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
                contributor_only: false,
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
        let mut later = chunk("mic", 0.2, 232);
        later.metadata.clock_generation = 1;
        mixer.ingest(later);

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
        assert_eq!(
            tail.num_frames, 100,
            "cut at the gap, not padded to a frame"
        );
        assert!(tail.matches_processed_audio_contract());
        assert!(tail.data.iter().all(|sample| (sample - 0.3).abs() < 1e-6));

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
        assert!(
            mixed.metadata.boundaries[0].contributor_only,
            "the system source is not the clock reference"
        );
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
        assert!(mixed.metadata.boundaries[0].contributor_only);
        assert!(
            !mixed.metadata.has_clock_change(),
            "the mixed clock did not change"
        );
        assert!(
            mixed.metadata.has_contributor_clock_change(),
            "the contributor's event is still there to read"
        );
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
                contributor_only: false,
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
    fn app_exit_releases_mixer_with_input_and_output_still_open() {
        let group = crate::worker_group::SessionWorkerGroup::default();
        let (tx, rx) = crossbeam_channel::bounded(8);
        let active = Arc::new(AtomicBool::new(true));
        let mixed = spawn_session_mixer(&group, rx, active);
        tx.send(chunk("mic", 0.25, 0)).unwrap();
        mixed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(group.drain_on_exit(Instant::now() + Duration::from_secs(2)));
        assert!(matches!(
            mixed.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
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
        assert!(
            matches!(
                mixed_rx.recv_timeout(Duration::from_secs(5)),
                Err(RecvTimeoutError::Disconnected)
            ),
            "the worker exits and drops its sender"
        );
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
        // Ten chunks from two live sources: each pair is summed into one frame.
        // Ten raw chunks interleaved onto one stream would be ten frames.
        assert_eq!(out.len() - 1, 5);
        for mixed in &out[1..] {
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
        let (guarded_rx, _guard) = spawn_single_session_guard(rx, is_transcribing.clone());
        tx.send(chunk("mic", 0.25, 7_000)).unwrap();

        let forwarded = guarded_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(forwarded.source_id.as_ref(), "mic");
        assert_eq!(forwarded.timestamp, Some(Duration::from_millis(7_000)));

        is_transcribing.store(false, Ordering::Relaxed);
        drop(tx);
        assert!(
            matches!(
                guarded_rx.recv_timeout(Duration::from_secs(5)),
                Err(RecvTimeoutError::Disconnected)
            ),
            "the worker exits and drops its sender"
        );
    }

    fn pump_all(pump: &mut MixPump) -> Vec<ProcessedAudioChunk> {
        let mut out = Vec::new();
        assert!(pump.pump(&mut |chunk| {
            out.push(chunk);
            true
        }));
        out
    }

    fn buffered(mixer: &AudioMixer, source: &str) -> usize {
        mixer.sources[source].samples.len()
    }

    /// Age every wait in progress past `FLUSH_AFTER`.
    fn expire_waits(pump: &mut MixPump) {
        for lag in pump.lagging.values_mut() {
            if matches!(lag, Lag::Waiting(_)) {
                *lag = Lag::Waiting(Instant::now() - 3 * FLUSH_AFTER);
            }
        }
    }

    #[test]
    fn a_boundary_on_one_source_cuts_every_source_at_the_same_length() {
        let mut mixer = AudioMixer::new();
        // The mic has 100 samples before a gap; the system source has full
        // frames throughout.
        mixer.ingest(chunk_of(
            "mic",
            100,
            0.5,
            Some(Duration::from_millis(1_000)),
        ));
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_secs(1),
        };
        let mut after = chunk("mic", 0.5, 2_000);
        after.metadata.boundaries.push(boundary(gap, 2_000));
        mixer.ingest(after);
        mixer.ingest(chunk("system", 0.5, 70_000));
        mixer.ingest(chunk("system", 0.5, 70_032));

        let cut = pull(&mut mixer);
        assert_eq!(cut.num_frames, 100, "one short frame, not a padded one");
        assert!(cut.matches_processed_audio_contract());
        assert!(
            cut.data
                .iter()
                .all(|sample| (sample - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4),
            "both sources are in every sample of it"
        );
        assert_eq!(buffered(&mixer, "mic"), FRAME);
        assert_eq!(
            buffered(&mixer, "system"),
            2 * FRAME - 100,
            "the other source gave 100 samples too, so neither is behind"
        );

        let next = pull(&mut mixer);
        assert_eq!(next.num_frames, FRAME);
        assert_eq!(next.timestamp, Some(Duration::from_millis(2_000)));
        assert_eq!(next.metadata.boundaries.len(), 1);
        assert_eq!(buffered(&mixer, "mic"), 0);
        assert_eq!(buffered(&mixer, "system"), FRAME - 100);
    }

    #[test]
    fn a_short_frame_advances_the_clock_by_its_own_length() {
        let mut mixer = AudioMixer::new();
        // A 100-sample tail at 1.032 s ends at 1.03825 s. After a 4 ms gap the
        // next audio starts at 1.04225 s.
        mixer.ingest(chunk_of(
            "mic",
            100,
            0.1,
            Some(Duration::from_millis(1_032)),
        ));
        let resume = Duration::from_micros(1_042_250);
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(4),
        };
        let mut after = chunk_of("mic", FRAME, 0.2, Some(resume));
        after.metadata.boundaries.push(AudioSegmentBoundary {
            timestamp: Some(resume),
            ..boundary(gap, 0)
        });
        mixer.ingest(after);
        mixer.ingest(chunk_of("mic", FRAME, 0.2, Some(resume + FRAME_DURATION)));

        let tail = pull(&mut mixer);
        assert_eq!(tail.timestamp, Some(Duration::from_millis(1_032)));
        assert_eq!(tail.num_frames, 100);
        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(resume),
            "not pushed a padded frame late"
        );
        assert_eq!(pull(&mut mixer).timestamp, Some(resume + FRAME_DURATION));
    }

    #[test]
    fn a_short_remainder_after_a_boundary_is_flushed_when_the_source_goes_quiet() {
        let mut pump = MixPump::new();
        pump.mixer.ingest(chunk_of(
            "mic",
            100,
            0.3,
            Some(Duration::from_millis(1_000)),
        ));
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_secs(4),
        };
        let mut after = chunk_of("mic", FRAME - 100, 0.5, Some(Duration::from_millis(5_000)));
        after.metadata.boundaries.push(boundary(gap, 5_000));
        pump.mixer.ingest(after);

        let out = pump_all(&mut pump);
        assert_eq!(out.len(), 1, "the audio before the gap leaves at once");
        assert_eq!(out[0].num_frames, 100);
        assert_eq!(
            buffered(&pump.mixer, "mic"),
            FRAME - 100,
            "less than a frame waits for more audio"
        );

        // The source stops: nothing arrives to complete the frame.
        if let Some(buffer) = pump.mixer.sources.get_mut("mic") {
            buffer.last_seen = Instant::now() - 3 * FLUSH_AFTER;
        }
        let out = pump_all(&mut pump);
        assert_eq!(out.len(), 1);
        let rest = &out[0];
        assert_eq!(rest.num_frames, FRAME - 100);
        assert_eq!(rest.timestamp, Some(Duration::from_millis(5_000)));
        assert_eq!(rest.metadata.boundaries.len(), 1);
        assert!(rest.data.iter().all(|sample| (sample - 0.5).abs() < 1e-6));
        assert_eq!(buffered(&pump.mixer, "mic"), 0);
        assert!(pump_all(&mut pump).is_empty());
    }

    #[test]
    fn a_lagging_source_is_waited_for_once_then_the_rest_drain_at_audio_rate() {
        let mut pump = MixPump::new();
        pump.mixer.ingest(chunk("mic", 0.5, 0));
        pump.mixer.ingest(chunk("system", 0.5, 90_000));
        assert_eq!(pump_all(&mut pump).len(), 1);

        // The system source goes quiet without being evicted. The mic's next
        // frames wait for it.
        pump.mixer.ingest(chunk("mic", 0.5, 32));
        assert!(pump_all(&mut pump).is_empty(), "still inside the wait");
        pump.mixer.ingest(chunk("mic", 0.5, 64));

        // The wait is over: everything ready leaves.
        expire_waits(&mut pump);
        assert_eq!(pump_all(&mut pump).len(), 2);

        // From here the mic is mixed alone as fast as it arrives: one frame
        // in, one frame out, with no second wait and nothing piling up.
        for index in 3..40u64 {
            pump.mixer.ingest(chunk("mic", 0.5, index * 32));
            let out = pump_all(&mut pump);
            assert_eq!(out.len(), 1, "frame {index} left as it arrived");
            assert!((out[0].data[0] - 0.5).abs() < 1e-6);
            assert_eq!(buffered(&pump.mixer, "mic"), 0);
        }

        // The system source has a frame again: both are summed, and the next
        // stall gets its own wait.
        pump.mixer.ingest(chunk("mic", 0.5, 40 * 32));
        pump.mixer.ingest(chunk("system", 0.5, 90_032));
        let out = pump_all(&mut pump);
        assert_eq!(out.len(), 1);
        assert!((out[0].data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4);
        assert!(pump.lagging.is_empty());
    }

    #[test]
    fn guard_keeps_the_first_source_active_at_the_switch_to_mixing() {
        let mut guard = SingleSessionGuard::new();
        assert_eq!(collect(&mut guard, vec![chunk("mic", 0.5, 1_000)]).len(), 1);

        // The second source's first frame arrives before the mic's next one.
        // It must not go out alone under the mixed id.
        let out = collect(&mut guard, vec![chunk("system", 0.5, 90_000)]);
        assert!(guard.is_mixing());
        assert!(out.is_empty(), "the frame waits for the first source");

        let out = collect(&mut guard, vec![chunk("mic", 0.5, 1_032)]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source_id.as_ref(), MIXED_SOURCE_ID);
        assert_eq!(out[0].timestamp, Some(Duration::from_millis(1_032)));
        assert!(
            (out[0].data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4,
            "both sources are summed into the first mixed frame"
        );

        // If the first source goes quiet instead, the wait still ends.
        let out = collect(&mut guard, vec![chunk("system", 0.5, 90_032)]);
        assert!(out.is_empty());
        if let GuardMode::Mixed(pump) = &mut guard.mode {
            expire_waits(pump);
        }
        let mut out = Vec::new();
        assert!(guard.pump(&mut |chunk| {
            out.push(chunk);
            true
        }));
        assert_eq!(out.len(), 1);
        assert!((out[0].data[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn a_timed_source_establishes_the_clock_when_the_untimed_reference_lags() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk_of("mic", FRAME, 0.1, None));
        assert_eq!(pull(&mut mixer).timestamp, None);

        // The untimed mic is still registered but has nothing buffered. There
        // is no clock to extrapolate, so the timed source's stamp is used.
        mixer.ingest(chunk("system", 0.2, 700_000));
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(700_000)));
        assert_eq!(mixed.metadata.clock_generation, 1);
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 1,
                timestamp: Some(Duration::from_millis(700_000)),
                discontinuities: vec![AudioDiscontinuity::TimestampEstablished],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            }]
        );

        mixer.ingest(chunk("system", 0.2, 700_032));
        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(700_032)));
        assert_eq!(next.metadata.clock_generation, 1);
        assert!(next.metadata.boundaries.is_empty());
    }

    #[test]
    fn an_untimed_replacement_is_reported_and_keeps_the_carried_clock() {
        let mut mixer = AudioMixer::new();
        let mut mic = chunk("mic", 0.5, 10_000);
        mic.metadata.stream_generation = 3;
        mixer.ingest(mic);
        let untimed = || {
            let mut system = chunk_of("system", FRAME, 0.5, None);
            system.metadata.stream_generation = 9;
            system.metadata.timestamp_origin = CaptureTimestampOrigin::ElapsedFallback;
            system
        };
        mixer.ingest(untimed());
        assert_eq!(
            pull(&mut mixer).timestamp,
            Some(Duration::from_millis(10_000))
        );

        if let Some(buffer) = mixer.sources.get_mut("mic") {
            buffer.last_seen = Instant::now() - Duration::from_secs(5);
        }
        mixer.evict_stale();
        assert!(!mixer.sources.contains_key("mic"));

        // The only source left has no timestamps. The handoff is reported, no
        // timestamp is invented for it, and the stamps stay on the mic's
        // clock with the mic's provenance.
        mixer.ingest(untimed());
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(10_032)));
        assert_eq!(mixed.metadata.clock_generation, 0);
        assert_eq!(mixed.metadata.stream_generation, 3);
        assert_eq!(
            mixed.metadata.timestamp_origin,
            CaptureTimestampOrigin::Rsac
        );
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 0,
                timestamp: Some(Duration::from_millis(10_032)),
                discontinuities: vec![AudioDiscontinuity::ClockReferenceReplaced],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            }]
        );
        assert!(!mixed.metadata.has_clock_change());

        mixer.ingest(untimed());
        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(10_064)));
        assert_eq!(next.metadata.stream_generation, 3);
        assert!(next.metadata.boundaries.is_empty(), "reported once");

        // A timed source coming back takes the clock over, as a reset.
        mixer.ingest(untimed());
        mixer.ingest(chunk("mic", 0.5, 50_000));
        let back = pull(&mut mixer);
        assert_eq!(back.timestamp, Some(Duration::from_millis(50_000)));
        assert_eq!(back.metadata.clock_generation, 1);
        assert_eq!(back.metadata.stream_generation, 0);
        assert_eq!(
            back.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::ClockReset {
                previous_expected: Duration::from_millis(10_096),
                observed: Duration::from_millis(50_000),
            }]
        );
    }

    #[test]
    fn a_clock_reset_whose_boundary_chunk_was_dropped_is_still_followed() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 90_000));
        // The chunk that carried the reset boundary was dropped from the full
        // queue the mixer reads. The next one only shows the new generation.
        for at_ms in [200, 232] {
            let mut after = chunk("mic", 0.2, at_ms);
            after.metadata.clock_generation = 1;
            mixer.ingest(after);
        }

        assert_eq!(pull(&mut mixer).metadata.clock_generation, 0);
        let mixed = pull(&mut mixer);
        assert_eq!(
            mixed.timestamp,
            Some(Duration::from_millis(200)),
            "the new clock is followed backwards"
        );
        assert_eq!(mixed.metadata.clock_generation, 1);
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 1,
                timestamp: Some(Duration::from_millis(200)),
                discontinuities: vec![AudioDiscontinuity::ClockReset {
                    previous_expected: Duration::from_millis(90_032),
                    observed: Duration::from_millis(200),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            }]
        );
        assert!(mixed.metadata.has_clock_change());

        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(232)));
        assert_eq!(next.metadata.clock_generation, 1);
        assert!(next.metadata.boundaries.is_empty());
    }

    #[test]
    fn a_dropped_reset_inside_a_frame_still_ends_the_frame_there() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk_of(
            "mic",
            100,
            0.1,
            Some(Duration::from_millis(90_000)),
        ));
        let mut after = chunk("mic", 0.2, 200);
        after.metadata.clock_generation = 1;
        after.metadata.stream_generation = 4;
        mixer.ingest(after);

        let before = pull(&mut mixer);
        assert_eq!(before.num_frames, 100, "old-clock audio stays on its own");
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(200)));
        assert_eq!(mixed.metadata.clock_generation, 1);
        assert_eq!(
            mixed.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::StreamGenerationChange {
                previous: 0,
                current: 4,
            }]
        );
    }

    #[test]
    fn chunks_missing_with_no_boundary_are_reported_as_a_gap() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        // Nine chunks were dropped from the queue; this one has no boundary.
        mixer.ingest(chunk("mic", 0.2, 1_320));
        // Jitter inside the pipeline's own allowance is not a gap.
        mixer.ingest(chunk_of(
            "mic",
            FRAME,
            0.2,
            Some(Duration::from_micros(1_353_500)),
        ));

        assert!(pull(&mut mixer).metadata.boundaries.is_empty());
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(1_320)));
        assert_eq!(mixed.metadata.clock_generation, 0, "a gap keeps the clock");
        assert_eq!(
            mixed.metadata.boundaries,
            vec![AudioSegmentBoundary {
                clock_generation: 0,
                timestamp: Some(Duration::from_millis(1_320)),
                discontinuities: vec![AudioDiscontinuity::Gap {
                    missing_duration: Duration::from_millis(288),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            }]
        );
        assert!(pull(&mut mixer).metadata.boundaries.is_empty());
    }

    /// CodeRabbit mixer.rs:274. The last delivered chunk ends at 1,032 ms,
    /// nine chunks are dropped from the queue, and the next one starts at
    /// 1,328 ms carrying the 8 ms capture gap the pipeline saw before it.
    #[test]
    fn a_reported_gap_shorter_than_the_hole_received_is_topped_up() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        let reported = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(8),
        };
        let mut after = chunk("mic", 0.2, 1_328);
        after.metadata.boundaries.push(boundary(reported, 1_328));
        mixer.ingest(after);

        assert!(pull(&mut mixer).metadata.boundaries.is_empty());
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.timestamp, Some(Duration::from_millis(1_328)));
        assert_eq!(mixed.metadata.clock_generation, 0, "a gap keeps the clock");
        let gaps: Vec<_> = mixed
            .metadata
            .boundaries
            .iter()
            .flat_map(|boundary| boundary.discontinuities.iter().copied())
            .collect();
        assert_eq!(
            gaps,
            vec![
                AudioDiscontinuity::Gap {
                    missing_duration: Duration::from_millis(288),
                },
                reported,
            ],
            "the 296 ms hole is reported once: 8 ms by the pipeline, the rest here"
        );
        assert_eq!(
            mixed.metadata.boundaries[1].discarded_input_frames, 3,
            "the pipeline's own boundary is kept as it was"
        );
    }

    #[test]
    fn a_reported_gap_that_covers_the_hole_is_not_counted_twice() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        let reported = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(296),
        };
        let mut after = chunk("mic", 0.2, 1_328);
        after.metadata.boundaries.push(boundary(reported, 1_328));
        mixer.ingest(after);
        // Within the jitter allowance of what was reported: nothing to add.
        let nearly = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_millis(100),
        };
        let mut later = chunk_of("mic", FRAME, 0.2, Some(Duration::from_micros(1_461_500)));
        later.metadata.boundaries.push(boundary(nearly, 1_461));
        mixer.ingest(later);

        let _ = pull(&mut mixer);
        let mixed = pull(&mut mixer);
        assert_eq!(mixed.metadata.boundaries.len(), 1);
        assert_eq!(mixed.metadata.boundaries[0].discontinuities, vec![reported]);
        let next = pull(&mut mixer);
        assert_eq!(next.metadata.boundaries.len(), 1);
        assert_eq!(next.metadata.boundaries[0].discontinuities, vec![nearly]);
    }

    /// CodeRabbit mixer.rs:464. The mic's stream generation changes on a chunk
    /// with no timestamp, after 90 s of audio. Its next chunk is timed at
    /// 200 ms and only says `TimestampEstablished`, which is not a clock
    /// change, so it must not be held to the old clock's 90 s.
    #[test]
    fn an_untimed_reference_reset_leaves_the_new_generation_unstamped() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 90_000));
        let reset = AudioDiscontinuity::StreamGenerationChange {
            previous: 0,
            current: 1,
        };
        let mut untimed = chunk_of("mic", FRAME, 0.2, None);
        untimed.metadata.clock_generation = 1;
        untimed.metadata.stream_generation = 1;
        untimed.metadata.boundaries.push(AudioSegmentBoundary {
            timestamp: None,
            ..boundary(reset, 0)
        });
        mixer.ingest(untimed);
        for (at_ms, established) in [(200, true), (232, false)] {
            let mut timed = chunk("mic", 0.3, at_ms);
            timed.metadata.clock_generation = 1;
            timed.metadata.stream_generation = 1;
            if established {
                timed
                    .metadata
                    .boundaries
                    .push(boundary(AudioDiscontinuity::TimestampEstablished, at_ms));
            }
            mixer.ingest(timed);
        }

        let before = pull(&mut mixer);
        assert_eq!(before.timestamp, Some(Duration::from_millis(90_000)));
        assert_eq!(before.metadata.clock_generation, 0);

        let unstamped = pull(&mut mixer);
        assert_eq!(
            unstamped.timestamp, None,
            "the old clock is not carried into the new generation"
        );
        assert_eq!(unstamped.metadata.clock_generation, 1);
        assert_eq!(unstamped.metadata.stream_generation, 1);
        assert_eq!(unstamped.metadata.boundaries.len(), 1);
        assert_eq!(unstamped.metadata.boundaries[0].timestamp, None);
        assert_eq!(
            unstamped.metadata.boundaries[0].discontinuities,
            vec![reset]
        );
        assert!(unstamped.metadata.has_clock_change());

        let established = pull(&mut mixer);
        assert_eq!(
            established.timestamp,
            Some(Duration::from_millis(200)),
            "the first timestamp is followed, not clamped to 90 s"
        );
        assert_eq!(established.metadata.clock_generation, 1);
        assert_eq!(
            established.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::TimestampEstablished]
        );
        assert!(!established.metadata.has_clock_change());

        let next = pull(&mut mixer);
        assert_eq!(next.timestamp, Some(Duration::from_millis(232)));
        assert_eq!(next.metadata.clock_generation, 1);
        assert!(next.metadata.boundaries.is_empty());
    }

    /// CodeRabbit mixer.rs:678. After the mic waited the system source out,
    /// the two run at the same rate half a period apart: each chunk arrives
    /// while the other source has none. Each pair is still one summed frame.
    #[test]
    fn sources_arriving_out_of_step_after_an_expired_wait_are_still_summed() {
        let mut pump = MixPump::new();
        pump.mixer.ingest(chunk("mic", 0.5, 0));
        pump.mixer.ingest(chunk("system", 0.5, 90_000));
        assert_eq!(pump_all(&mut pump).len(), 1);

        // The system source stalls; the mic waits it out and leaves alone.
        pump.mixer.ingest(chunk("mic", 0.5, 32));
        assert!(pump_all(&mut pump).is_empty());
        expire_waits(&mut pump);
        let alone = pump_all(&mut pump);
        assert_eq!(alone.len(), 1);
        assert!((alone[0].data[0] - 0.5).abs() < 1e-6);

        let periods = 20u64;
        let mut emitted = 0;
        for index in 0..periods {
            // The system source is back, and the mic has nothing right now.
            pump.mixer.ingest(chunk("system", 0.5, 90_032 + index * 32));
            assert!(
                pump_all(&mut pump).is_empty(),
                "period {index}: the returning source waits for its peer"
            );
            // Half a period later the mic's chunk arrives.
            pump.mixer.ingest(chunk("mic", 0.5, 64 + index * 32));
            let out = pump_all(&mut pump);
            assert_eq!(out.len(), 1, "period {index}: one frame, not two");
            assert!(
                (out[0].data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4,
                "period {index}: both sources are in it"
            );
            emitted += out.len() as u64;
        }
        assert_eq!(emitted, periods, "the output runs at the audio rate");
        assert_eq!(buffered(&pump.mixer, "mic"), 0);
        assert_eq!(buffered(&pump.mixer, "system"), 0);
    }

    #[test]
    fn a_second_source_falling_behind_gets_a_wait_of_its_own() {
        let mut pump = MixPump::new();
        for source in ["mic", "system", "app"] {
            pump.mixer.ingest(chunk(source, 0.5, 0));
        }
        assert_eq!(pump_all(&mut pump).len(), 1);

        // The system source is waited out; the other two carry on without it.
        pump.mixer.ingest(chunk("mic", 0.5, 32));
        pump.mixer.ingest(chunk("app", 0.5, 32));
        assert!(pump_all(&mut pump).is_empty());
        expire_waits(&mut pump);
        assert_eq!(pump_all(&mut pump).len(), 1);
        pump.mixer.ingest(chunk("mic", 0.5, 64));
        pump.mixer.ingest(chunk("app", 0.5, 64));
        assert_eq!(pump_all(&mut pump).len(), 1, "no second wait for it");

        // Now the app source has no frame. The wait that ran out was the
        // system source's, not its own.
        pump.mixer.ingest(chunk("mic", 0.5, 96));
        assert!(
            pump_all(&mut pump).is_empty(),
            "the mic's frame waits for the app source"
        );
        pump.mixer.ingest(chunk("app", 0.5, 96));
        let out = pump_all(&mut pump);
        assert_eq!(out.len(), 1);
        assert!(
            (out[0].data[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4,
            "mic and app are summed; the absent system source adds nothing"
        );
    }

    /// CodeRabbit mixer.rs:700. 100 samples before a gap and 412 after it:
    /// the first 100 leave at once and the 412 wait for the idle flush. The
    /// input then closes before that flush is due.
    #[test]
    fn spawned_mixer_flushes_buffered_audio_when_the_input_closes() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let mixed_rx = spawn_mixer(rx, is_transcribing);
        tx.send(chunk_of(
            "mic",
            100,
            0.3,
            Some(Duration::from_millis(1_000)),
        ))
        .unwrap();
        let gap = AudioDiscontinuity::Gap {
            missing_duration: Duration::from_secs(4),
        };
        let mut after = chunk_of("mic", 412, 0.5, Some(Duration::from_millis(5_000)));
        after.metadata.boundaries.push(boundary(gap, 5_000));
        tx.send(after).unwrap();
        // A normal close: transcription is still on.
        drop(tx);

        let out: Vec<_> = mixed_rx.iter().collect();
        assert_eq!(out.len(), 2, "the audio after the gap is not lost");
        assert_eq!(out[0].num_frames, 100);
        assert_eq!(out[0].timestamp, Some(Duration::from_millis(1_000)));
        assert!(out[0].metadata.boundaries.is_empty());
        assert_eq!(out[1].num_frames, 412);
        assert_eq!(out[1].timestamp, Some(Duration::from_millis(5_000)));
        assert_eq!(out[1].metadata.boundaries.len(), 1);
        assert_eq!(out[1].metadata.boundaries[0].discontinuities, vec![gap]);
        assert!(out[1].data.iter().all(|sample| (sample - 0.5).abs() < 1e-6));
        assert!(
            out.iter()
                .all(|mixed| mixed.matches_processed_audio_contract())
        );
    }

    /// The 100 samples can only leave on the idle flush or on the flush at
    /// input close. The idle flush is on a wall clock: a mixer thread held up
    /// past it between reading the samples and pumping would flush them
    /// whatever the cancellation did. It is turned off here, so the only
    /// flush left is the one this test is about.
    #[test]
    fn a_stopped_transcription_does_not_flush_on_input_close() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let mixed_rx = spawn_mixer_flushing_after(
            crate::worker_group::process_workers(),
            rx,
            is_transcribing.clone(),
            Duration::MAX,
        );
        tx.send(chunk("mic", 0.25, 4_000)).unwrap();
        assert_eq!(
            mixed_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .num_frames,
            FRAME
        );

        // A partial frame, sent while the worker is certain to be reading:
        // transcription is on, so only a closed input ends it. A send after
        // the cancellation could find the worker gone on its receive timeout
        // and the input's receiver with it.
        tx.send(chunk_of(
            "mic",
            100,
            0.25,
            Some(Duration::from_millis(4_032)),
        ))
        .unwrap();
        // Off the queue means buffered: the worker reads its flags again only
        // after it has ingested what it took, and with the idle flush off the
        // 100 samples stay in the mixer.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !tx.is_empty() {
            assert!(Instant::now() < deadline, "the mixer never read the tail");
            std::thread::sleep(Duration::from_millis(1));
        }

        // Cancelled, then closed, with the partial frame buffered.
        is_transcribing.store(false, Ordering::Relaxed);
        drop(tx);
        assert!(
            mixed_rx.iter().all(|mixed| mixed.num_frames != 100),
            "cancellation still discards what was buffered"
        );
    }

    #[test]
    fn spawned_guard_flushes_the_mix_when_the_input_closes() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let (guarded_rx, _guard) = spawn_single_session_guard(rx, is_transcribing);
        tx.send(chunk("mic", 0.5, 1_000)).unwrap();
        // The second source's frame waits for the first, which never comes.
        tx.send(chunk("system", 0.5, 90_000)).unwrap();
        drop(tx);

        let out: Vec<_> = guarded_rx.iter().collect();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].source_id.as_ref(), "mic");
        assert_eq!(out[1].source_id.as_ref(), MIXED_SOURCE_ID);
        assert_eq!(out[1].num_frames, FRAME);
        assert_eq!(out[1].timestamp, Some(Duration::from_millis(90_000)));
        assert!((out[1].data[0] - 0.5).abs() < 1e-6);
    }

    /// CodeRabbit speech/mod.rs:6192. A session's guard reads the speech
    /// queue the next session reads too, and `is_transcribing` is shared
    /// between them: it is still set here, as it is when a stop is followed at
    /// once by a start. Dropping the handle, which the session does when it
    /// ends, is what stops the guard.
    #[test]
    fn a_dropped_guard_handle_joins_the_guard_before_the_queue_is_read_again() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let (guarded_rx, handle) = spawn_single_session_guard(rx.clone(), is_transcribing.clone());
        tx.send(chunk("mic", 0.5, 1_000)).unwrap();
        assert_eq!(
            guarded_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .timestamp,
            Some(Duration::from_millis(1_000))
        );

        // The session ends: its provider stops reading, then the guard goes.
        drop(guarded_rx);
        drop(handle);

        // The join is over, so the old guard is not reading the queue: the
        // next session's first chunk stays where that session will find it.
        tx.send(chunk("mic", 0.75, 0)).unwrap();
        let (next_rx, _next) = spawn_single_session_guard(rx, is_transcribing);
        let first = next_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.timestamp, Some(Duration::ZERO));
        assert!((first.data[0] - 0.75).abs() < 1e-6);
    }

    /// The provider stopped reading with the guard's output full and its
    /// receiver still held. The guard is waiting for room; the stop reaches it
    /// all the same, and it takes nothing more off the queue.
    #[test]
    fn a_guard_blocked_on_a_full_output_still_stops_and_joins() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let (guarded_rx, handle) = spawn_single_session_guard(rx.clone(), is_transcribing);
        let sent = OUTPUT_CAPACITY + 8;
        for index in 0..sent as u64 {
            tx.send(chunk("mic", 0.5, index * 32)).unwrap();
        }
        // The output fills and the guard holds the chunk that did not fit.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rx.len() > sent - OUTPUT_CAPACITY - 1 {
            assert!(
                Instant::now() < deadline,
                "the guard never filled its output"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(guarded_rx.len(), OUTPUT_CAPACITY);

        drop(handle);

        assert_eq!(
            rx.len(),
            sent - OUTPUT_CAPACITY - 1,
            "nothing was taken off the queue after the stop"
        );
        assert_eq!(guarded_rx.len(), OUTPUT_CAPACITY);
    }

    /// CodeRabbit mixer.rs:1035. The same full output, and input still
    /// queued, but the session keeps its handle: transcription is turned off
    /// instead. The guard watched that flag only when a receive timed out, so
    /// with input ready and a chunk it could not send it never looked.
    #[test]
    fn a_guard_blocked_on_a_full_output_stops_when_transcription_does() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let (guarded_rx, mut handle) =
            spawn_single_session_guard(rx.clone(), is_transcribing.clone());
        let sent = OUTPUT_CAPACITY + 8;
        for index in 0..sent as u64 {
            tx.send(chunk("mic", 0.5, index * 32)).unwrap();
        }
        // The output fills and the guard holds the chunk that did not fit.
        let deadline = Instant::now() + Duration::from_secs(5);
        while rx.len() > sent - OUTPUT_CAPACITY - 1 {
            assert!(
                Instant::now() < deadline,
                "the guard never filled its output"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(guarded_rx.len(), OUTPUT_CAPACITY);

        is_transcribing.store(false, Ordering::Relaxed);

        // The thread ends by itself: the handle is not dropped, and its stop
        // flag is never set.
        let thread = handle.thread.take().expect("the guard thread started");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !thread.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the guard kept retrying its send with transcription off"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        thread.join().unwrap();
        assert!(!handle.stop.load(Ordering::Acquire));
        assert_eq!(
            rx.len(),
            sent - OUTPUT_CAPACITY - 1,
            "nothing was taken off the queue once transcription was off"
        );
        assert_eq!(guarded_rx.len(), OUTPUT_CAPACITY);
    }

    /// CodeRabbit mixer.rs:41. The mic is the clock reference. Its stream
    /// generation changes on a chunk with no timestamp while the system source
    /// contributes a timed one. The frame of the reset is the mic's new
    /// generation and is unstamped: it does not take the system source's
    /// clock. The system source takes over on the frame after it.
    #[test]
    fn an_untimed_reference_reset_is_unstamped_even_beside_a_timed_peer() {
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        mixer.ingest(chunk("system", 0.1, 90_000));
        let before = pull(&mut mixer);
        assert_eq!(before.timestamp, Some(Duration::from_millis(1_000)));
        assert_eq!(before.metadata.clock_generation, 0);

        let reset = AudioDiscontinuity::StreamGenerationChange {
            previous: 0,
            current: 1,
        };
        let mut untimed = chunk_of("mic", FRAME, 0.2, None);
        untimed.metadata.clock_generation = 1;
        untimed.metadata.stream_generation = 1;
        untimed.metadata.boundaries.push(AudioSegmentBoundary {
            timestamp: None,
            ..boundary(reset, 0)
        });
        mixer.ingest(untimed);
        mixer.ingest(chunk("system", 0.1, 90_032));

        let unstamped = pull(&mut mixer);
        assert_eq!(
            unstamped.timestamp, None,
            "the reset frame is not stamped on the system source's clock"
        );
        assert_eq!(unstamped.metadata.clock_generation, 1);
        assert_eq!(unstamped.metadata.stream_generation, 1);
        assert_eq!(unstamped.metadata.boundaries.len(), 1);
        assert_eq!(
            unstamped.metadata.boundaries[0].discontinuities,
            vec![reset]
        );
        assert!(!unstamped.metadata.boundaries[0].contributor_only);
        assert!(unstamped.metadata.has_clock_change());

        // The mic is still untimed on the next frame: now the timed source
        // takes over, as a clock of its own.
        let mut still_untimed = chunk_of("mic", FRAME, 0.2, None);
        still_untimed.metadata.clock_generation = 1;
        still_untimed.metadata.stream_generation = 1;
        mixer.ingest(still_untimed);
        mixer.ingest(chunk("system", 0.1, 90_064));
        let taken_over = pull(&mut mixer);
        assert_eq!(taken_over.timestamp, Some(Duration::from_millis(90_064)));
        assert_eq!(taken_over.metadata.clock_generation, 2);
        assert_eq!(
            taken_over.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::TimestampEstablished]
        );
    }

    /// The two cases the change above leaves alone.
    #[test]
    fn a_timed_reference_reset_and_an_untimed_reference_without_one_are_as_before() {
        // A reset the reference reports with a timestamp is followed at once.
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        mixer.ingest(chunk("system", 0.1, 90_000));
        let _ = pull(&mut mixer);
        let mut timed = chunk("mic", 0.2, 200);
        timed.metadata.clock_generation = 1;
        timed.metadata.stream_generation = 1;
        timed.metadata.boundaries.push(boundary(
            AudioDiscontinuity::StreamGenerationChange {
                previous: 0,
                current: 1,
            },
            200,
        ));
        mixer.ingest(timed);
        mixer.ingest(chunk("system", 0.1, 90_032));
        let reset = pull(&mut mixer);
        assert_eq!(reset.timestamp, Some(Duration::from_millis(200)));
        assert_eq!(reset.metadata.clock_generation, 1);

        // A reference that merely has no timestamp, with no clock change, is
        // replaced by the timed source on that same frame.
        let mut mixer = AudioMixer::new();
        mixer.ingest(chunk("mic", 0.1, 1_000));
        mixer.ingest(chunk("system", 0.1, 90_000));
        let _ = pull(&mut mixer);
        mixer.ingest(chunk_of("mic", FRAME, 0.2, None));
        mixer.ingest(chunk("system", 0.1, 90_032));
        let replaced = pull(&mut mixer);
        assert_eq!(replaced.timestamp, Some(Duration::from_millis(90_032)));
        assert_eq!(replaced.metadata.clock_generation, 1);
        assert_eq!(
            replaced.metadata.boundaries[0].discontinuities,
            vec![AudioDiscontinuity::ClockReset {
                previous_expected: Duration::from_millis(1_032),
                observed: Duration::from_millis(90_032),
            }]
        );
    }
}
