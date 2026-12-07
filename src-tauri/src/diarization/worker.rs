//! Live (rolling-window) clustering-diarization worker (ADR-0017 / B16).
//!
//! Drives the already-built pure core ([`super::clustering::ClusteringDiarizer`]
//! + [`super::stabilize`]) over a *live* 16 kHz mono stream. The diarizer is
//! offline (whole-window), so we re-diarize a bounded rolling window on a fixed
//! cadence ([`super::stabilize::WindowSchedule`]), embed each within-window
//! cluster, map the permutation-arbitrary local ids onto stable global speaker
//! ids ([`super::stabilize::SpeakerRegistry`]), and emit only the freshly-covered
//! trailing hop.
//!
//! ## Threading / data flow
//!
//! ```text
//!   capture/pipeline 16k-mono tap          dedicated std::thread (this module)
//!   ─────────────────────────────          ─────────────────────────────────
//!   prod.push_slice(&samples) ──▶ ringbuf::HeapRb<f32> ──▶ cons.pop_slice
//!                                 (SPSC, lock-free)          │
//!                                                            ▼ rolling Vec<f32>
//!                                          WindowSchedule.ingest / poll
//!                                                            │ Some(take)
//!                                                            ▼
//!                       ClusteringDiarizer.diarize(trailing take samples)
//!                                                            │ ClusterSegment[]
//!                                                            ▼ per local cluster
//!                       SpeakerEmbeddingExtractor (stream API) → Vec<f32>
//!                                                            ▼
//!                       SpeakerRegistry.assign(locals) → stable global ids
//!                                                            ▼ trailing-hop only
//!                       SPEAKER_DETECTED segments out a crossbeam channel
//! ```
//!
//! The SPSC ring + dedicated thread mirror [`crate::playback`]; the audio tap is
//! never blocked (a full ring drops samples — counted, never blocks). The ONNX
//! work runs on this worker thread, never in the audio callback.
//!
//! This module is feature-gated behind `diarization-clustering` for the runtime
//! engine, but the **pure glue** (sample-range slicing, the trailing-hop emit
//! filter, rolling-buffer trim) is compiled and unit-tested in every build — it
//! needs no models, audio, or ONNX Runtime.

use std::collections::VecDeque;

use super::bus::{ClockInterval, ClockSpan, StreamClockMap};
use super::clustering::ClusterSegment;

/// One within-window local cluster reduced to what the worker needs to build its
/// embedding + register it: the concatenated sample ranges (window-local indices)
/// of every span attributed to this local speaker, and the total active speech
/// duration in seconds. `local_speaker` is the diarizer's permutation-arbitrary
/// id for *this* window only.
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterSamples {
    /// Diarizer-local speaker id (only meaningful within the window it came from).
    pub local_speaker: i32,
    /// `[start, end)` sample-index ranges into the window buffer, in order, that
    /// belong to this local speaker. Concatenate these to form the embedding
    /// input. Clamped to `window_len` and never empty (degenerate spans dropped).
    pub ranges: Vec<(usize, usize)>,
    /// Total active speech duration (s) = sum of span durations for this cluster.
    /// Feeds [`super::stabilize::LocalCluster::duration_secs`] (centroid gating).
    pub duration_secs: f32,
}

/// Group a window's diarizer segments by local speaker into per-cluster sample
/// ranges, ready for embedding. **Pure** — no ONNX, no audio.
///
/// `segments` are `[start,end]`-in-seconds spans from
/// [`ClusteringDiarizer::diarize`]; `sample_rate` is the window buffer's rate
/// (16 kHz); `window_len` is the buffer length in samples (ranges are clamped to
/// it so a segment ending fractionally past the buffer can't index out of
/// bounds). Returns one [`ClusterSamples`] per distinct local speaker, ordered by
/// first appearance (`sort_by_start_time` order from the diarizer), so the
/// resulting `LocalCluster` order is deterministic.
///
/// Per the research (§1.5): for each cluster slice `samples[(start*sr) ..
/// (end*sr)]`, concatenate, feed once. Spans that resolve to an empty range
/// (rounding, or start >= end after clamping) are dropped; a cluster left with no
/// ranges is omitted entirely (it would produce an empty embedding the registry
/// can only map to UNKNOWN).
pub fn cluster_sample_ranges(
    segments: &[ClusterSegment],
    sample_rate: u32,
    window_len: usize,
) -> Vec<ClusterSamples> {
    let sr = sample_rate as f32;
    // Preserve first-appearance order of local speaker ids.
    let mut order: Vec<i32> = Vec::new();
    let mut by_speaker: std::collections::HashMap<i32, (Vec<(usize, usize)>, f32)> =
        std::collections::HashMap::new();

    for seg in segments {
        // Clamp to the window and to non-negative; convert seconds → samples.
        let start_s = seg.start.max(0.0);
        let end_s = seg.end.max(0.0);
        if end_s <= start_s {
            continue;
        }
        let start_idx = (start_s * sr) as usize;
        let end_idx = ((end_s * sr) as usize).min(window_len);
        if start_idx >= end_idx {
            continue;
        }
        let entry = by_speaker.entry(seg.speaker).or_insert_with(|| {
            order.push(seg.speaker);
            (Vec::new(), 0.0)
        });
        entry.0.push((start_idx, end_idx));
        // Duration from the *clamped sample* range so it matches what we embed.
        entry.1 += (end_idx - start_idx) as f32 / sr;
    }

    order
        .into_iter()
        .filter_map(|spk| {
            let (ranges, duration_secs) = by_speaker.remove(&spk)?;
            if ranges.is_empty() {
                return None;
            }
            Some(ClusterSamples {
                local_speaker: spk,
                ranges,
                duration_secs,
            })
        })
        .collect()
}

/// Concatenate a cluster's sample ranges out of the window buffer into one
/// contiguous `Vec<f32>` (the embedding input). **Pure.** Ranges are assumed
/// already clamped by [`cluster_sample_ranges`]; any that still overflow `buf`
/// are skipped defensively.
pub fn gather_cluster_samples(buf: &[f32], ranges: &[(usize, usize)]) -> Vec<f32> {
    let total: usize = ranges.iter().map(|&(s, e)| e.saturating_sub(s)).sum();
    let mut out = Vec::with_capacity(total);
    for &(s, e) in ranges {
        if s < e && e <= buf.len() {
            out.extend_from_slice(&buf[s..e]);
        }
    }
    out
}

/// Whether a diarizer segment overlaps the trailing hop of the window — i.e. the
/// newly-covered audio we should emit this run. **Pure.**
///
/// The window covers `[0, window_secs)` in window-local seconds; the trailing hop
/// is `[window_secs - hop_secs, window_secs)`. A segment is emitted iff it
/// overlaps that interval (`seg.end > hop_start` and `seg.start < window_secs`),
/// so each chunk of audio is emitted exactly once across successive overlapping
/// windows rather than re-emitting the whole (stable) context every run.
///
/// `window_secs` is `window_len / sample_rate` (the *actual* trailing length
/// passed to `diarize`, which may be < the configured window early in a session).
pub fn segment_in_trailing_hop(seg: &ClusterSegment, window_secs: f32, hop_secs: f32) -> bool {
    let hop_start = (window_secs - hop_secs).max(0.0);
    seg.end > hop_start && seg.start < window_secs
}

/// Filter a window's segments down to those overlapping the trailing hop, in
/// input order. **Pure.** Convenience over [`segment_in_trailing_hop`].
pub fn trailing_hop_segments(
    segments: &[ClusterSegment],
    window_secs: f32,
    hop_secs: f32,
) -> Vec<ClusterSegment> {
    segments
        .iter()
        .copied()
        .filter(|s| segment_in_trailing_hop(s, window_secs, hop_secs))
        .collect()
}

/// Number of leading samples to drop from a rolling buffer so it retains at most
/// `window_samples` trailing samples. **Pure.** Returns 0 when the buffer is
/// already within bound. Keeping the buffer bounded is what makes a long live
/// session O(window) rather than O(session).
pub fn rolling_trim_count(buf_len: usize, window_samples: u64) -> usize {
    let cap = window_samples as usize;
    buf_len.saturating_sub(cap)
}

/// Index, among the samples the worker has consumed, of a diarization window's
/// first sample: the window is the trailing `window_len` of the `consumed`
/// samples (saturating at 0 early in a session). **Pure.**
///
/// This is a position in the consumed PCM, not a capture time. The capture
/// time of any sample of the window comes from [`ConsumedClock`], which knows
/// where each consumed sample sits on the source's clock.
pub fn window_start_sample(consumed: u64, window_len: usize) -> u64 {
    consumed.saturating_sub(window_len as u64)
}

/// A move of the feed's clock, tied to the PCM it precedes (#702).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedMark {
    /// Samples the ring had accepted when the clock moved: the move applies
    /// from the ring sample with this index on.
    pub index: u64,
    /// Capture-clock position of that sample (samples at 16 kHz).
    pub position: u64,
    pub interval: ClockInterval,
}

/// The feed's side of the lane clock: where the next sample presented to the
/// feed sits on the source's capture clock, and which clock moves the worker
/// has not been told about yet. **Pure** (no ring, no ONNX).
///
/// The feed and the worker run on different threads with a ring of PCM
/// between them, so the worker cannot learn the capture position of a window
/// by reading a clock the feed keeps moving: by the time it reads, the clock
/// may describe audio that is not in the window. Instead every clock move is
/// sent to the worker as a [`FeedMark`] naming the ring sample it starts at,
/// before that sample is pushed, and the worker applies it when it consumes
/// that sample ([`ConsumedClock`]).
#[derive(Debug, Clone)]
pub struct FeedCursor {
    /// Samples the ring has accepted so far.
    accepted: u64,
    /// Capture-clock position of the next sample presented.
    position: u64,
    interval: ClockInterval,
    /// The next accepted sample does not directly follow the previous one.
    mark_due: bool,
}

impl Default for FeedCursor {
    /// A feed nobody positioned counts from zero.
    fn default() -> Self {
        Self {
            accepted: 0,
            position: 0,
            interval: ClockInterval::default(),
            mark_due: true,
        }
    }
}

impl FeedCursor {
    /// The next sample presented sits at `position`, in `interval`.
    pub fn set_clock(&mut self, position: u64, interval: ClockInterval) {
        self.position = position;
        self.interval = interval;
        self.mark_due = true;
    }

    /// Plan a push of `presented` samples into a ring that had `vacant` free
    /// slots when it was last looked at: how many samples to offer it, and
    /// the mark to send first, if one is due.
    ///
    /// Both answers come from the one `vacant` reading. The worker frees
    /// space while the feed runs, so a second look at the ring could find
    /// room the first did not: a push sized by it would be accepted with no
    /// mark sent for it, and the worker would place those samples on the
    /// clock from before the move. Offering no more than `vacant` means the
    /// ring takes exactly what the mark was sent for, and a ring seen full is
    /// offered nothing, whatever it has room for a moment later.
    pub fn plan_push(&mut self, presented: usize, vacant: usize) -> (usize, Option<FeedMark>) {
        let offered = presented.min(vacant);
        (offered, self.mark_before_push(offered > 0))
    }

    /// The mark to send before the next push, if one is due. `ring_has_room`
    /// says whether the push will be accepted at all; a mark is held back
    /// until it is, so a ring that stays full does not queue a mark per push.
    pub fn mark_before_push(&mut self, ring_has_room: bool) -> Option<FeedMark> {
        if !(self.mark_due && ring_has_room) {
            return None;
        }
        self.mark_due = false;
        Some(FeedMark {
            index: self.accepted,
            position: self.position,
            interval: self.interval,
        })
    }

    /// `presented` samples were pushed and the ring took the first `accepted`.
    /// The clock moves over all of them: samples the ring refused are still
    /// elapsed audio, so the next accepted sample needs a mark of its own.
    pub fn pushed(&mut self, presented: usize, accepted: usize) {
        self.accepted += accepted as u64;
        self.position = self.position.saturating_add(presented as u64);
        if accepted < presented {
            self.mark_due = true;
        }
    }
}

/// The worker's side of the lane clock: the capture position of every sample
/// it has consumed from the ring and can still put in a window. **Pure.**
#[derive(Debug, Clone)]
pub struct ConsumedClock {
    map: StreamClockMap,
    /// Marks for samples not consumed yet, in index order.
    pending: VecDeque<FeedMark>,
}

impl ConsumedClock {
    /// A clock for a worker whose windows reach no further back than
    /// `retain_samples` behind the newest consumed sample.
    pub fn new(retain_samples: u64) -> Self {
        Self {
            map: StreamClockMap::new(retain_samples),
            pending: VecDeque::new(),
        }
    }

    /// A mark arrived from the feed. Read the marks after popping samples and
    /// before [`Self::consume`]: a mark is sent before its sample is pushed,
    /// so every mark for a popped sample has arrived by then.
    pub fn mark(&mut self, mark: FeedMark) {
        self.pending.push_back(mark);
    }

    /// `samples` more samples were popped from the ring.
    pub fn consume(&mut self, samples: usize) {
        let mut remaining = samples as u64;
        loop {
            while let Some(mark) = self.pending.front().copied()
                && mark.index <= self.map.engine_samples()
            {
                let late = self.map.engine_samples() - mark.index;
                self.map
                    .set_clock(mark.position.saturating_add(late), mark.interval);
                self.pending.pop_front();
            }
            if remaining == 0 {
                break;
            }
            let step = self.pending.front().map_or(remaining, |mark| {
                (mark.index - self.map.engine_samples()).min(remaining)
            });
            self.map.advance(step);
            remaining -= step;
        }
    }

    /// Samples consumed so far.
    pub fn consumed(&self) -> u64 {
        self.map.engine_samples()
    }

    /// Place `[start, end)` — indices among the consumed samples — on the
    /// source's capture clock, one piece per stretch of contiguous audio.
    pub fn span_to_clock(&self, start: u64, end: u64) -> Vec<ClockSpan> {
        self.map.span_to_clock(start, end)
    }
}

/// Default rolling-window length (s) of context handed to `diarize` each run.
/// 10 s gives the offline clusterer enough material to separate a few speakers
/// while bounding per-run cost; the buffer is trimmed to this.
pub const DEFAULT_WINDOW_SECS: f32 = 10.0;
/// Default hop (s) — how much fresh audio between re-diarizations, and the
/// trailing slice actually emitted. 3 s balances label latency against CPU.
pub const DEFAULT_HOP_SECS: f32 = 3.0;
/// Default minimum audio (s) before the first window runs.
pub const DEFAULT_MIN_START_SECS: f32 = 4.0;
/// Ring-buffer capacity in samples (~4 s @ 16 kHz) — comfortably ≥ one hop plus
/// jitter, matching the research §2.4 sizing (`16000 * 4`).
pub const RING_CAPACITY_SAMPLES: usize = 16_000 * 4;

// ===========================================================================
// Runtime worker — feature-gated (needs sherpa-onnx + ONNX Runtime).
// ===========================================================================
#[cfg(feature = "diarization-clustering")]
mod imp {
    use super::{
        ConsumedClock, FeedCursor, FeedMark, RING_CAPACITY_SAMPLES, cluster_sample_ranges,
        gather_cluster_samples, rolling_trim_count, trailing_hop_segments, window_start_sample,
    };
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use ringbuf::traits::{Consumer, Observer, Producer, Split};
    use ringbuf::{HeapCons, HeapProd, HeapRb};
    use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};

    use super::super::bus::ClockInterval;
    use super::super::clustering::{CLUSTERING_SAMPLE_RATE, ClusterSegment, ClusteringDiarizer};
    use super::super::stabilize::{LocalCluster, SpeakerRegistry, WindowSchedule};

    /// A relabeled, stabilized diarization span emitted by the live worker, on
    /// the source's capture clock, carrying the *global* speaker id from the
    /// cross-window registry. `UNKNOWN_SPEAKER` (`u32::MAX`) means the cluster
    /// embedding was degenerate/too-short to identify (see `stabilize`).
    ///
    /// `[start_sample, end_sample)` are capture-clock samples at 16 kHz in
    /// `interval`. They are derived from the PCM the window contains (#702):
    /// each consumed sample's capture position is known from the feed's marks,
    /// so a clock move after the window was drained does not shift it, and a
    /// span of a window that straddles a move is cut there, one segment per
    /// side.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct StableSegment {
        pub start_sample: u64,
        pub end_sample: u64,
        pub interval: ClockInterval,
        pub global_speaker: u32,
        /// Index of the window's first sample among the samples the worker
        /// consumed. Names the window; not a capture time.
        pub window_start_sample: u64,
    }

    /// Producer handle for the capture/pipeline 16 kHz-mono tap. Cheaply held by
    /// the audio side; `push` never blocks (drops + counts on a full ring).
    pub struct DiarizationFeed {
        prod: HeapProd<f32>,
        dropped: Arc<AtomicU64>,
        /// Capture position of the next sample presented, and the clock moves
        /// the worker has not been told about.
        cursor: FeedCursor,
        marks: crossbeam_channel::Sender<FeedMark>,
    }

    impl DiarizationFeed {
        /// Move the lane clock so the next pushed sample sits at `position`
        /// (capture-clock samples) in `interval`. Used when the audio skips
        /// ahead (a capture gap, or chunks dropped before they reached this
        /// feed) or its source clock restarts, so later spans stay on the
        /// transcript timeline (#702).
        ///
        /// The move reaches the worker with the PCM it precedes, so windows
        /// drained before it keep their own positions.
        pub fn set_clock(&mut self, position: u64, interval: ClockInterval) {
            self.cursor.set_clock(position, interval);
        }

        /// Push 16 kHz mono f32 samples into the worker's ring. Returns the count
        /// actually accepted (`< samples.len()` when the ring is full); the
        /// shortfall is added to the dropped-sample counter and never blocks the
        /// audio thread.
        pub fn push(&mut self, samples: &[f32]) -> usize {
            // One reading of the ring's free space decides both whether a
            // mark is sent and how much PCM is offered (`plan_push`). The
            // worker only ever frees space, so the ring takes all of it.
            let (offered, mark) = self.cursor.plan_push(samples.len(), self.prod.vacant_len());
            // The mark goes out before the sample it names, so the worker has
            // it by the time it pops that sample. Marks are bounded by the
            // ring: each precedes at least one accepted sample.
            if let Some(mark) = mark {
                // A closed channel means the worker is gone, and with it
                // anyone who would stamp a window.
                let _ = self.marks.send(mark);
            }
            let wrote = if offered == 0 {
                0
            } else {
                self.prod.push_slice(&samples[..offered])
            };
            // The clock moves over EVERY sample presented, even ones the ring
            // can't accept — they still occupy real audio time.
            self.cursor.pushed(samples.len(), wrote);
            if wrote < samples.len() {
                self.dropped
                    .fetch_add((samples.len() - wrote) as u64, Ordering::Relaxed);
            }
            wrote
        }

        /// Total samples dropped so far because the ring was full (observability).
        pub fn dropped_samples(&self) -> u64 {
            self.dropped.load(Ordering::Relaxed)
        }
    }

    /// Live rolling-window clustering diarizer. Owns exactly one
    /// [`ClusteringDiarizer`], one [`SpeakerEmbeddingExtractor`] (pointed at the
    /// **same** embedding model), one [`SpeakerRegistry`], and one
    /// [`WindowSchedule`]; runs the diarization loop on a dedicated thread.
    pub struct LiveDiarizationWorker {
        diarizer: ClusteringDiarizer,
        embedder: SpeakerEmbeddingExtractor,
        registry: SpeakerRegistry,
        schedule: WindowSchedule,
        cons: HeapCons<f32>,
        dropped: Arc<AtomicU64>,
        rolling: Vec<f32>,
        sample_rate: u32,
        hop_secs: f32,
        /// Clock moves the feed made, each naming the ring sample it starts at.
        marks: crossbeam_channel::Receiver<FeedMark>,
        /// Capture position of every consumed sample a window can still hold.
        /// Window stamps come from here — from the PCM in the window — so
        /// audio the ring dropped, a capture gap or a clock restart moves
        /// exactly the samples after it.
        clock: ConsumedClock,
    }

    impl LiveDiarizationWorker {
        /// Build the worker + its audio feed.
        ///
        /// `segmentation_model` / `embedding_model` are the pyannote + embedding
        /// ONNX paths (`models::DIAR_*`); `threshold` is the within-window
        /// clustering cosine distance. `window_secs` / `hop_secs` /
        /// `min_start_secs` set the rolling cadence (use the `DEFAULT_*` consts).
        ///
        /// Returns `(worker, feed)`: keep `feed` on the capture side, move
        /// `worker` into [`LiveDiarizationWorker::spawn`].
        #[allow(clippy::too_many_arguments)]
        pub fn new(
            segmentation_model: &Path,
            embedding_model: &Path,
            threshold: f32,
            window_secs: f32,
            hop_secs: f32,
            min_start_secs: f32,
        ) -> Result<(Self, DiarizationFeed), String> {
            let diarizer = ClusteringDiarizer::new(segmentation_model, embedding_model, threshold)?;
            let sample_rate = diarizer.sample_rate();
            if sample_rate != CLUSTERING_SAMPLE_RATE {
                return Err(format!(
                    "diarizer expects {CLUSTERING_SAMPLE_RATE} Hz, model reports {sample_rate}"
                ));
            }

            // A second sherpa object on the SAME embedding model — the diarizer
            // doesn't expose per-cluster embeddings (research §1.5).
            let emb_config = SpeakerEmbeddingExtractorConfig {
                model: Some(embedding_model.display().to_string()),
                ..Default::default()
            };
            let embedder = SpeakerEmbeddingExtractor::create(&emb_config).ok_or_else(|| {
                "failed to create sherpa-onnx SpeakerEmbeddingExtractor (bad/missing model?)"
                    .to_string()
            })?;

            let rb = HeapRb::<f32>::new(RING_CAPACITY_SAMPLES);
            let (prod, cons) = rb.split();
            let dropped = Arc::new(AtomicU64::new(0));
            let (marks_tx, marks_rx) = crossbeam_channel::unbounded();

            let sr = sample_rate as u32;
            let schedule = WindowSchedule::new(sr, window_secs, hop_secs, min_start_secs);
            // A window is the trailing `window_samples` of what was consumed;
            // the ring's worth of slack covers what is popped between runs.
            let clock = ConsumedClock::new(
                schedule
                    .window_samples()
                    .saturating_add(RING_CAPACITY_SAMPLES as u64),
            );

            let worker = Self {
                diarizer,
                embedder,
                registry: SpeakerRegistry::with_defaults(),
                schedule,
                cons,
                dropped: dropped.clone(),
                rolling: Vec::with_capacity(schedule_window_capacity(sr, window_secs)),
                sample_rate: sr,
                hop_secs,
                marks: marks_rx,
                clock,
            };
            let feed = DiarizationFeed {
                prod,
                dropped,
                cursor: FeedCursor::default(),
                marks: marks_tx,
            };
            Ok((worker, feed))
        }

        /// Spawn the worker on a dedicated `std::thread` (mirrors
        /// [`crate::playback`]). The thread runs until `stop` is set (then drains
        /// once more and exits) or the producer side is dropped and the ring
        /// empties. Each window emits its trailing-hop [`StableSegment`]s on
        /// `out`; the caller maps those to `SPEAKER_DETECTED` / transcript times.
        pub fn spawn(
            mut self,
            out: crossbeam_channel::Sender<StableSegment>,
            stop: Arc<AtomicBool>,
        ) -> std::thread::JoinHandle<()> {
            std::thread::Builder::new()
                .name("diarization-clustering".into())
                .spawn(move || {
                    let hop_sleep =
                        std::time::Duration::from_secs_f32((self.hop_secs / 4.0).max(0.05));
                    let mut scratch = vec![0.0f32; RING_CAPACITY_SAMPLES];
                    loop {
                        // Drain everything currently available into the rolling buf.
                        let mut got_any = false;
                        loop {
                            let n = self.cons.pop_slice(&mut scratch);
                            if n == 0 {
                                break;
                            }
                            got_any = true;
                            // Marks for these samples were sent before the
                            // samples were pushed, so they are all here.
                            while let Ok(mark) = self.marks.try_recv() {
                                self.clock.mark(mark);
                            }
                            self.clock.consume(n);
                            self.rolling.extend_from_slice(&scratch[..n]);
                            self.schedule.ingest(n as u64);
                        }

                        // Run as many due windows as the schedule reports.
                        while let Some(take) = self.schedule.poll() {
                            let take = take as usize;
                            let segs = self.run_window(take, &out);
                            if segs.is_err() {
                                // diarize failure already logged; keep the loop alive.
                            }
                        }

                        // Bound the rolling buffer to one window.
                        let trim =
                            rolling_trim_count(self.rolling.len(), self.schedule.window_samples());
                        if trim > 0 {
                            self.rolling.drain(0..trim);
                        }

                        if stop.load(Ordering::Relaxed) {
                            // Final drain pass already happened above; exit.
                            break;
                        }
                        // Producer dropped AND the ring is fully drained → the
                        // capture side is gone for good; exit instead of sleeping
                        // forever on an empty ring (CodeRabbit worker.rs:404).
                        // `write_is_held()` is ringbuf's "a producer still exists"
                        // signal; we only break once we've also consumed everything.
                        if !self.cons.write_is_held() && self.cons.is_empty() {
                            log::info!(
                                "diarization-clustering: producer dropped + ring drained, exiting"
                            );
                            break;
                        }
                        if !got_any {
                            std::thread::sleep(hop_sleep);
                        }
                    }
                    let dropped = self.dropped.load(Ordering::Relaxed);
                    if dropped > 0 {
                        log::warn!(
                            "diarization-clustering: dropped {dropped} sample(s) on a full ring"
                        );
                    }
                    log::info!(
                        "diarization-clustering worker exiting (tracked {} global speaker(s))",
                        self.registry.len()
                    );
                })
                .expect("diarization-clustering worker thread spawn")
        }

        /// Run one window: diarize the trailing `take` samples, embed each local
        /// cluster, stabilize ids, emit only the trailing-hop segments. Returns
        /// the emitted segments (also sent on `out`) for testing/inspection.
        fn run_window(
            &mut self,
            take: usize,
            out: &crossbeam_channel::Sender<StableSegment>,
        ) -> Result<Vec<StableSegment>, String> {
            if take == 0 || self.rolling.is_empty() {
                return Ok(Vec::new());
            }
            let start = self.rolling.len().saturating_sub(take);
            let window: &[f32] = &self.rolling[start..];
            let window_len = window.len();
            let window_secs = window_len as f32 / self.sample_rate as f32;
            // The window is the newest `window_len` consumed samples. Its
            // capture times come from those samples' own positions
            // (`self.clock`), never from where the feed's clock is now: the
            // feed may already have moved on to audio that is not in here.
            let window_start = window_start_sample(self.clock.consumed(), window_len);
            let sample_rate = f64::from(self.sample_rate);

            let segments: Vec<ClusterSegment> = match self.diarizer.diarize(window) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("diarization-clustering: diarize failed: {e}");
                    return Err(e);
                }
            };
            if segments.is_empty() {
                return Ok(Vec::new());
            }

            // Per local cluster: concatenated samples → embedding stream → Vec<f32>.
            let cluster_ranges = cluster_sample_ranges(&segments, self.sample_rate, window_len);
            let mut locals: Vec<LocalCluster> = Vec::with_capacity(cluster_ranges.len());
            let mut local_ids: Vec<i32> = Vec::with_capacity(cluster_ranges.len());
            for cluster in &cluster_ranges {
                let samples = gather_cluster_samples(window, &cluster.ranges);
                let embedding = self.embed(&samples).unwrap_or_default();
                locals.push(LocalCluster {
                    embedding,
                    duration_secs: cluster.duration_secs,
                });
                local_ids.push(cluster.local_speaker);
            }

            // Stabilize: local → global ids (same order as `locals`).
            let globals = self.registry.assign(&locals);
            let local_to_global: std::collections::HashMap<i32, u32> =
                local_ids.into_iter().zip(globals).collect();

            // Emit ONLY the freshly-covered trailing hop, relabeled to globals.
            let emit_segs = trailing_hop_segments(&segments, window_secs, self.hop_secs);
            let mut out_segs = Vec::with_capacity(emit_segs.len());
            'emit: for seg in emit_segs {
                // A local id with no embedding produced no `locals` entry only if
                // its ranges were empty; otherwise it always has a global. Fall
                // back to UNKNOWN for the (rare) empty-range case.
                let global = local_to_global
                    .get(&seg.speaker)
                    .copied()
                    .unwrap_or(super::super::stabilize::UNKNOWN_SPEAKER);
                // Window-local seconds to consumed-sample indices, then to
                // the capture clock: one piece per stretch of contiguous
                // audio, so a span across a gap or a clock restart is cut
                // there and each side keeps its own position and interval.
                let local = |seconds: f32| {
                    ((f64::from(seconds.max(0.0)) * sample_rate).round() as u64)
                        .min(window_len as u64)
                };
                let from = window_start + local(seg.start);
                let to = window_start + local(seg.end);
                for piece in self.clock.span_to_clock(from, to) {
                    let stable = StableSegment {
                        start_sample: piece.start,
                        end_sample: piece.end,
                        interval: piece.interval,
                        global_speaker: global,
                        window_start_sample: window_start,
                    };
                    out_segs.push(stable);
                    if out.send(stable).is_err() {
                        // Consumer gone — stop bothering for this window.
                        break 'emit;
                    }
                }
            }
            Ok(out_segs)
        }

        /// Run the sherpa embedding stream over one cluster's concatenated
        /// samples. Returns `None` (skip — too short / not ready) per research
        /// §1.5; `compute()` is raw, un-normalized (stabilize normalizes).
        fn embed(&self, samples: &[f32]) -> Option<Vec<f32>> {
            if samples.is_empty() {
                return None;
            }
            let stream = self.embedder.create_stream()?;
            stream.accept_waveform(self.sample_rate as i32, samples);
            stream.input_finished();
            if !self.embedder.is_ready(&stream) {
                return None;
            }
            self.embedder.compute(&stream)
        }

        /// Number of global speakers identified so far.
        pub fn speaker_count(&self) -> usize {
            self.registry.len()
        }
    }

    /// Pre-size the rolling buffer to one window plus a hop of slack.
    fn schedule_window_capacity(sample_rate: u32, window_secs: f32) -> usize {
        ((window_secs + 1.0) * sample_rate as f32) as usize
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The feed against a real ring (no models): a full ring takes
        /// nothing and gets no mark, and the PCM that fits after the worker
        /// frees space is preceded by the mark for its own position.
        #[test]
        fn a_full_ring_gets_neither_pcm_nor_a_mark() {
            let (prod, mut cons) = HeapRb::<f32>::new(1_024).split();
            let (marks_tx, marks_rx) = crossbeam_channel::unbounded();
            let mut feed = DiarizationFeed {
                prod,
                dropped: Arc::new(AtomicU64::new(0)),
                cursor: FeedCursor::default(),
                marks: marks_tx,
            };
            let live = ClockInterval::default();
            feed.set_clock(0, live);
            assert_eq!(feed.push(&[0.1; 1_024]), 1_024);
            assert_eq!(
                marks_rx.try_iter().collect::<Vec<_>>(),
                vec![FeedMark {
                    index: 0,
                    position: 0,
                    interval: live,
                }]
            );

            // The ring is full: the chunk is dropped whole, with no mark.
            assert_eq!(feed.push(&[0.2; 512]), 0);
            assert_eq!(feed.dropped_samples(), 512);
            assert!(marks_rx.try_recv().is_err());

            // The worker frees 200 samples. The next chunk's first 200 fit,
            // and their mark says where they sit: after the dropped chunk.
            let mut popped = [0.0f32; 200];
            assert_eq!(cons.pop_slice(&mut popped), 200);
            assert_eq!(feed.push(&[0.3; 512]), 200);
            assert_eq!(feed.dropped_samples(), 512 + 312);
            assert_eq!(
                marks_rx.try_iter().collect::<Vec<_>>(),
                vec![FeedMark {
                    index: 1_024,
                    position: 1_024 + 512,
                    interval: live,
                }]
            );
            let mut rest = vec![0.0f32; 2_048];
            let n = cons.pop_slice(&mut rest);
            assert_eq!(n, 1_024);
            assert!(rest[..824].iter().all(|sample| *sample == 0.1));
            assert!(rest[824..n].iter().all(|sample| *sample == 0.3));
        }
    }
}

#[cfg(feature = "diarization-clustering")]
pub use imp::{DiarizationFeed, LiveDiarizationWorker, StableSegment};

// ===========================================================================
// Tests — PURE glue only (no models / ONNX / audio). The model-backed runtime
// path is exercised by the env-gated test in `clustering.rs` (`AG_DIAR_*`).
// ===========================================================================
#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f32, end: f32, speaker: i32) -> ClusterSegment {
        ClusterSegment {
            start,
            end,
            speaker,
        }
    }

    // -- cluster_sample_ranges --------------------------------------------

    #[test]
    fn groups_segments_by_local_speaker_into_sample_ranges() {
        // 1 kHz so seconds map cleanly to samples (1 s = 1000 samples).
        let segs = vec![
            seg(0.0, 1.0, 0), // spk0: [0,1000)
            seg(1.0, 2.0, 1), // spk1: [1000,2000)
            seg(2.0, 3.0, 0), // spk0: [2000,3000)
        ];
        let clusters = cluster_sample_ranges(&segs, 1_000, 4_000);
        assert_eq!(clusters.len(), 2);
        // First-appearance order: speaker 0, then speaker 1.
        assert_eq!(clusters[0].local_speaker, 0);
        assert_eq!(clusters[0].ranges, vec![(0, 1000), (2000, 3000)]);
        assert!((clusters[0].duration_secs - 2.0).abs() < 1e-4);
        assert_eq!(clusters[1].local_speaker, 1);
        assert_eq!(clusters[1].ranges, vec![(1000, 2000)]);
        assert!((clusters[1].duration_secs - 1.0).abs() < 1e-4);
    }

    #[test]
    fn clamps_ranges_to_window_len_and_drops_empty() {
        // A segment that runs past the buffer end is clamped; a zero/negative
        // span is dropped entirely.
        let segs = vec![
            seg(0.0, 5.0, 0), // clamps to [0, 4000)
            seg(2.0, 2.0, 1), // zero-length → dropped
            seg(3.0, 1.0, 2), // end < start → dropped
        ];
        let clusters = cluster_sample_ranges(&segs, 1_000, 4_000);
        assert_eq!(clusters.len(), 1, "only speaker 0 survives");
        assert_eq!(clusters[0].ranges, vec![(0, 4000)]);
        assert!((clusters[0].duration_secs - 4.0).abs() < 1e-4);
    }

    #[test]
    fn negative_start_is_clamped_to_zero() {
        let segs = vec![seg(-1.0, 1.0, 0)];
        let clusters = cluster_sample_ranges(&segs, 1_000, 4_000);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].ranges, vec![(0, 1000)]);
    }

    #[test]
    fn empty_segments_yield_no_clusters() {
        assert!(cluster_sample_ranges(&[], 16_000, 16_000).is_empty());
    }

    // -- gather_cluster_samples -------------------------------------------

    #[test]
    fn gathers_and_concatenates_ranges_in_order() {
        let buf: Vec<f32> = (0..10).map(|i| i as f32).collect();
        let out = gather_cluster_samples(&buf, &[(0, 3), (5, 7)]);
        assert_eq!(out, vec![0.0, 1.0, 2.0, 5.0, 6.0]);
    }

    #[test]
    fn gather_skips_out_of_bounds_ranges_defensively() {
        let buf: Vec<f32> = (0..5).map(|i| i as f32).collect();
        // (3,9) overflows; (4,2) is reversed → both skipped, (0,2) kept.
        let out = gather_cluster_samples(&buf, &[(0, 2), (3, 9), (4, 2)]);
        assert_eq!(out, vec![0.0, 1.0]);
    }

    // -- segment_in_trailing_hop / trailing_hop_segments ------------------

    #[test]
    fn trailing_hop_keeps_only_overlapping_segments() {
        // 10 s window, 3 s hop → hop interval [7, 10).
        let window = 10.0;
        let hop = 3.0;
        assert!(
            !segment_in_trailing_hop(&seg(0.0, 5.0, 0), window, hop),
            "fully before the hop → not emitted"
        );
        assert!(
            segment_in_trailing_hop(&seg(6.5, 7.5, 0), window, hop),
            "straddles hop_start=7 → emitted"
        );
        assert!(
            segment_in_trailing_hop(&seg(8.0, 9.5, 0), window, hop),
            "inside the hop → emitted"
        );
        assert!(
            !segment_in_trailing_hop(&seg(10.0, 11.0, 0), window, hop),
            "at/after window end → not emitted"
        );
    }

    #[test]
    fn trailing_hop_segments_filters_in_order() {
        let segs = vec![
            seg(0.0, 2.0, 0),  // before hop
            seg(7.5, 8.0, 1),  // in hop
            seg(6.0, 9.0, 2),  // straddles
            seg(9.5, 10.0, 0), // in hop
        ];
        let kept = trailing_hop_segments(&segs, 10.0, 3.0);
        assert_eq!(
            kept,
            vec![seg(7.5, 8.0, 1), seg(6.0, 9.0, 2), seg(9.5, 10.0, 0)]
        );
    }

    #[test]
    fn trailing_hop_handles_short_first_window() {
        // Early in a session the actual window (=take/sr) is < configured 10 s.
        // hop_start = max(window-hop, 0) clamps so a 2 s window with 3 s hop
        // emits everything (hop_start=0).
        let window = 2.0;
        let hop = 3.0;
        assert!(segment_in_trailing_hop(&seg(0.0, 1.0, 0), window, hop));
        assert!(segment_in_trailing_hop(&seg(1.5, 1.9, 1), window, hop));
    }

    // -- rolling_trim_count ------------------------------------------------

    #[test]
    fn rolling_trim_drops_only_the_overflow() {
        // Buffer 25 s @ 16 kHz, window 10 s → trim 15 s of leading samples.
        let sr = 16_000u64;
        assert_eq!(
            rolling_trim_count((25 * sr) as usize, 10 * sr),
            (15 * sr) as usize
        );
        // Already within bound → no trim.
        assert_eq!(rolling_trim_count((5 * sr) as usize, 10 * sr), 0);
        // Exactly at bound → no trim.
        assert_eq!(rolling_trim_count((10 * sr) as usize, 10 * sr), 0);
    }

    // -- FeedCursor / ConsumedClock (#702) ---------------------------------

    const SR: u64 = 16_000;

    fn interval(generation: u64, epoch: u64) -> ClockInterval {
        ClockInterval {
            generation,
            restart: 0,
            epoch,
        }
    }

    /// A feed and a worker with an unbounded "ring" between them: what the
    /// feed pushed is consumed only when the test says so, as on two threads.
    struct Lane {
        cursor: FeedCursor,
        clock: ConsumedClock,
        marks: VecDeque<FeedMark>,
        ring: u64,
    }

    impl Lane {
        fn new(window: u64) -> Self {
            Self {
                cursor: FeedCursor::default(),
                clock: ConsumedClock::new(window),
                marks: VecDeque::new(),
                ring: 0,
            }
        }

        /// The feed pushes `presented` samples into a ring with `vacant`
        /// free slots; the ring takes what it was offered.
        fn push(&mut self, presented: usize, vacant: usize) {
            let (accepted, mark) = self.cursor.plan_push(presented, vacant);
            if let Some(mark) = mark {
                self.marks.push_back(mark);
            }
            self.cursor.pushed(presented, accepted);
            self.ring += accepted as u64;
        }

        /// The worker pops everything in the ring, then reads its marks.
        fn drain(&mut self) {
            let popped = std::mem::take(&mut self.ring);
            while let Some(mark) = self.marks.pop_front() {
                self.clock.mark(mark);
            }
            self.clock.consume(popped as usize);
        }

        /// The trailing `len` consumed samples, on the capture clock.
        fn window(&self, len: u64) -> Vec<ClockSpan> {
            let start = window_start_sample(self.clock.consumed(), len as usize);
            self.clock.span_to_clock(start, self.clock.consumed())
        }
    }

    fn piece(start: u64, end: u64, interval: ClockInterval) -> ClockSpan {
        ClockSpan {
            start,
            end,
            interval,
        }
    }

    /// CodeRabbit worker.rs:510. The worker drains a window that ends at
    /// sample 160,000; the feed then moves its clock to 192,000 before any
    /// post-gap PCM is in the ring. The window must keep its own positions.
    #[test]
    fn a_window_is_stamped_from_the_pcm_it_contains_not_from_the_feed_clock() {
        let live = interval(0, 0);
        let mut lane = Lane::new(10 * SR);
        lane.cursor.set_clock(0, live);
        lane.push(10 * SR as usize, 10 * SR as usize);
        lane.drain();

        // The gap is known to the feed, but its PCM has not been pushed.
        lane.cursor.set_clock(12 * SR, live);
        assert_eq!(
            lane.window(10 * SR),
            vec![piece(0, 10 * SR, live)],
            "the drained window is not stamped two seconds late"
        );

        // Even with the post-gap PCM pushed but not yet consumed.
        lane.push(SR as usize, SR as usize);
        assert_eq!(lane.window(10 * SR), vec![piece(0, 10 * SR, live)]);

        // Once consumed, a window that straddles the move is cut at it.
        lane.drain();
        assert_eq!(
            lane.window(10 * SR),
            vec![piece(SR, 10 * SR, live), piece(12 * SR, 13 * SR, live)]
        );
    }

    #[test]
    fn a_clock_restart_inside_a_window_gives_each_side_its_own_interval() {
        let before = interval(0, 0);
        let after = interval(1, 1);
        let mut lane = Lane::new(10 * SR);
        lane.cursor.set_clock(100 * SR, before);
        lane.push(4 * SR as usize, 4 * SR as usize);
        // The source's clock restarts at 2 s; both stretches are consumed in
        // one drain.
        lane.cursor.set_clock(2 * SR, after);
        lane.push(3 * SR as usize, 3 * SR as usize);
        lane.drain();

        assert_eq!(
            lane.window(10 * SR),
            vec![
                piece(100 * SR, 104 * SR, before),
                piece(2 * SR, 5 * SR, after)
            ]
        );
        // A span of the diarizer that lies wholly after the restart.
        assert_eq!(
            lane.clock.span_to_clock(5 * SR, 6 * SR),
            vec![piece(3 * SR, 4 * SR, after)]
        );
    }

    #[test]
    fn samples_the_ring_refused_move_the_clock_of_what_follows() {
        let live = interval(0, 0);
        let mut lane = Lane::new(10 * SR);
        lane.cursor.set_clock(0, live);
        // The ring takes 100 of 512 samples, then nothing at all for a while.
        lane.push(512, 100);
        lane.push(512, 0);
        lane.push(512, 0);
        assert_eq!(
            lane.marks.len(),
            1,
            "a full ring does not queue a mark per push"
        );
        lane.push(512, 512);
        lane.drain();

        assert_eq!(lane.clock.consumed(), 612);
        assert_eq!(
            lane.window(612),
            vec![piece(0, 100, live), piece(3 * 512, 4 * 512, live)],
            "the accepted samples sit where they were captured"
        );
    }

    /// CodeRabbit worker.rs:422. The ring is full when the feed looks at it,
    /// so no mark is sent; the worker then frees space before the PCM is
    /// written. Nothing may be written on that later room: those samples
    /// would have no mark and sit on the clock from before the move.
    #[test]
    fn a_push_is_sized_by_the_same_vacancy_reading_that_sent_its_mark() {
        let live = interval(0, 0);
        let mut cursor = FeedCursor::default();
        cursor.set_clock(1_000, live);
        assert_eq!(
            cursor.plan_push(512, 512),
            (
                512,
                Some(FeedMark {
                    index: 0,
                    position: 1_000,
                    interval: live,
                })
            )
        );
        cursor.pushed(512, 512);

        // A gap moves the clock, and the ring is full at the reading.
        cursor.set_clock(9_000, live);
        assert_eq!(
            cursor.plan_push(512, 0),
            (0, None),
            "a ring seen full is offered nothing and gets no mark"
        );
        cursor.pushed(512, 0);

        // The next push finds room for part of a chunk: the mark goes out
        // first and names the position of the first sample actually written.
        assert_eq!(
            cursor.plan_push(512, 200),
            (
                200,
                Some(FeedMark {
                    index: 512,
                    position: 9_512,
                    interval: live,
                })
            ),
            "no more is offered than the reading had room for"
        );
        cursor.pushed(512, 200);

        // The samples that did not fit are elapsed audio: what follows needs
        // a mark of its own, even though the clock was not moved again.
        assert_eq!(
            cursor.plan_push(512, 512),
            (
                512,
                Some(FeedMark {
                    index: 712,
                    position: 10_024,
                    interval: live,
                })
            )
        );
        cursor.pushed(512, 512);
        assert_eq!(cursor.plan_push(512, 512), (512, None), "contiguous audio");
        assert_eq!(cursor.plan_push(0, 512), (0, None), "nothing to push");
    }

    #[test]
    fn a_mark_waits_for_the_sample_it_names() {
        let live = interval(0, 0);
        let mut clock = ConsumedClock::new(10 * SR);
        clock.mark(FeedMark {
            index: 0,
            position: 1_000,
            interval: live,
        });
        // The feed is ahead of the worker: this move starts at sample 300,
        // which the worker has not popped yet.
        clock.mark(FeedMark {
            index: 300,
            position: 9_000,
            interval: live,
        });
        clock.consume(200);
        assert_eq!(clock.span_to_clock(0, 200), vec![piece(1_000, 1_200, live)]);

        clock.consume(200);
        assert_eq!(
            clock.span_to_clock(0, 400),
            vec![piece(1_000, 1_300, live), piece(9_000, 9_100, live)]
        );
    }

    #[test]
    fn an_unpositioned_feed_counts_from_zero() {
        let mut lane = Lane::new(SR);
        lane.push(512, 512);
        lane.drain();
        assert_eq!(
            lane.window(512),
            vec![piece(0, 512, ClockInterval::default())]
        );
    }

    // -- window_start_sample (B16-offset) ----------------------------------

    #[test]
    fn window_start_sample_is_total_minus_window() {
        let sr = 16_000u64;
        // Steady state: 30 s consumed, last 10 s window → window begins at 20 s.
        assert_eq!(
            window_start_sample(30 * sr, (10 * sr) as usize),
            20 * sr,
            "window start = total - window_len"
        );
        // Early session: only 7 s consumed but a 7 s take → window begins at 0.
        assert_eq!(
            window_start_sample(7 * sr, (7 * sr) as usize),
            0,
            "first window anchors at sample 0"
        );
        // Degenerate: window_len > total (shouldn't happen) saturates at 0.
        assert_eq!(window_start_sample(5 * sr, (10 * sr) as usize), 0);
    }
}
