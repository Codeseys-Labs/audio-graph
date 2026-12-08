//! Unit tests for `AudioAccumulator` — the speech-pipeline helper that
//! batches fixed-size `ProcessedAudioChunk`s (~32 ms each at 16 kHz) into
//! ~2 s `AccumulatedSegment`s suitable for Whisper transcription, while
//! retaining a 0.5 s overlap between consecutive segments so words that
//! straddle a segment boundary are captured twice.
//!
//! loop-15 A3 (closing loop-12 HIGH #2's open test gap — per loop-12 A3's
//! retrospective, this was the highest-ROI 2-hour test addition).
//!
//! API surface under test (all `struct`/`fn` items are module-private — these
//! tests are a child `#[cfg(test)] mod` so they can see them via `super::*`):
//!
//! - `AudioAccumulator::new() -> Self`
//! - `AudioAccumulator::feed(&mut self, &ProcessedAudioChunk) -> Option<AccumulatedSegment>`
//! - `AudioAccumulator::flush(self) -> Option<AccumulatedSegment>` — consumes `self`
//!
//! API observations (noted rather than changed — A3 brief is tests, not
//! refactors):
//!
//! - There is no public `reset` method. State is cleared by dropping the
//!   accumulator after `flush()`, or implicitly by `take()` (private) which
//!   `feed()` calls internally when `TARGET_FRAMES` is reached.
//! - There is no backpressure signal. `feed()` is always non-blocking and
//!   simply keeps extending `audio` — if downstream stalls, memory grows
//!   unbounded. Backpressure lives in the channel upstream of the
//!   accumulator, not in the accumulator itself.
//! - There is no silence-gap detector. Segment boundaries are driven purely
//!   by accumulated frame count (`>= TARGET_FRAMES`), not by gaps in the
//!   timestamp stream. These tests therefore do not exercise silence
//!   handling — there is nothing to exercise.
//! - `source_id` is captured on the first chunk and then pinned for the
//!   lifetime of the accumulator: subsequent chunks with a different
//!   `source_id` do **not** overwrite it. This is intentional (one
//!   accumulator per source in the real pipeline) and is pinned here as a
//!   test so a future refactor noticing the "unused" later `source_id`
//!   cannot silently change the behavior.

use std::time::Duration;

use super::*;
use crate::audio::pipeline::ProcessedAudioChunk;
use crate::diarization::bus::ClockStretch;

/// Build a `ProcessedAudioChunk` filled with `value` samples.
fn chunk(
    source_id: &str,
    frames: usize,
    value: f32,
    timestamp_ms: Option<u64>,
) -> ProcessedAudioChunk {
    ProcessedAudioChunk {
        source_id: source_id.into(),
        data: vec![value; frames],
        sample_rate: 16_000,
        num_frames: frames,
        timestamp: timestamp_ms.map(Duration::from_millis),
        metadata: Default::default(),
    }
}

/// Names each chunk's stretch of its source's clock the way the audio
/// pipeline, the producer of the chunks, does.
#[derive(Default)]
struct Producer(crate::diarization::bus::ClockStretchTracker);

impl Producer {
    fn stamp(&mut self, mut chunk: ProcessedAudioChunk) -> ProcessedAudioChunk {
        chunk.metadata.clock_restart = self.0.observe(&chunk).restart;
        chunk
    }
}

// ---------------------------------------------------------------------------
// Basic feed / no-emit below threshold
// ---------------------------------------------------------------------------

#[test]
fn feed_below_target_returns_none_and_preserves_order() {
    let mut acc = AudioAccumulator::new();

    // Three chunks, each 512 frames → 1536 frames total, well under TARGET_FRAMES (32_000).
    // Distinct sample values so we can check concatenation order after a later flush.
    assert!(acc.feed(&chunk("src", 512, 0.1, Some(0))).is_none());
    assert!(acc.feed(&chunk("src", 512, 0.2, Some(32))).is_none());
    assert!(acc.feed(&chunk("src", 512, 0.3, Some(64))).is_none());

    let seg = acc.flush().expect("partial audio must flush as a segment");
    assert_eq!(seg.num_frames, 1536);
    assert_eq!(seg.audio.len(), 1536);
    // Order preserved: first 512 are 0.1, next 512 are 0.2, last 512 are 0.3.
    assert!((seg.audio[0] - 0.1).abs() < 1e-6);
    assert!((seg.audio[512] - 0.2).abs() < 1e-6);
    assert!((seg.audio[1024] - 0.3).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// Target reached → emit; overlap retained for next segment
// ---------------------------------------------------------------------------

#[test]
fn feed_reaching_target_emits_segment_with_full_audio_and_timing() {
    let mut acc = AudioAccumulator::new();

    // Push exactly TARGET_FRAMES in one chunk. This must trigger emission.
    let seg = acc
        .feed(&chunk("src-a", TARGET_FRAMES, 0.25, Some(0)))
        .expect("reaching TARGET_FRAMES must emit a segment");

    assert_eq!(seg.source_id, "src-a");
    assert_eq!(seg.num_frames, TARGET_FRAMES);
    assert_eq!(seg.audio.len(), TARGET_FRAMES);
    assert_eq!(seg.start_time, Duration::from_millis(0));
    assert_eq!(seg.end_time, Duration::from_millis(2_000));
}

#[test]
fn emit_retains_overlap_for_next_segment() {
    let mut acc = AudioAccumulator::new();

    // First segment: TARGET_FRAMES of value 0.5, timestamp at end = 2000 ms.
    let seg1 = acc
        .feed(&chunk("src", TARGET_FRAMES, 0.5, Some(2_000)))
        .expect("first segment emitted");
    assert_eq!(seg1.num_frames, TARGET_FRAMES);

    // After emission, the accumulator should hold exactly OVERLAP_FRAMES
    // samples from the tail of seg1 (all 0.5). Feeding just enough new
    // frames to reach TARGET_FRAMES again should trigger a second emission.
    let remaining = TARGET_FRAMES - OVERLAP_FRAMES;
    let seg2 = acc
        .feed(&chunk("src", remaining, 0.9, Some(4_000)))
        .expect("second segment emitted once target reached again");

    assert_eq!(seg2.num_frames, TARGET_FRAMES);
    // Overlap region (first OVERLAP_FRAMES samples) comes from seg1's tail = 0.5.
    assert!((seg2.audio[0] - 0.5).abs() < 1e-6);
    assert!((seg2.audio[OVERLAP_FRAMES - 1] - 0.5).abs() < 1e-6);
    // New samples start right after the overlap = 0.9.
    assert!((seg2.audio[OVERLAP_FRAMES] - 0.9).abs() < 1e-6);
    assert!((seg2.audio[TARGET_FRAMES - 1] - 0.9).abs() < 1e-6);
}

#[test]
fn second_segment_start_time_backdates_by_overlap_duration() {
    let mut acc = AudioAccumulator::new();

    // seg1 covers 2,000–4,000 ms. Its retained overlap begins at 3,500 ms.
    let _ = acc
        .feed(&chunk("src", TARGET_FRAMES, 0.5, Some(2_000)))
        .expect("seg1 emitted");

    let remaining = TARGET_FRAMES - OVERLAP_FRAMES;
    let seg2 = acc
        .feed(&chunk("src", remaining, 0.9, Some(4_000)))
        .expect("seg2 emitted");

    assert_eq!(seg2.start_time, Duration::from_millis(3_500));
    assert_eq!(seg2.end_time, Duration::from_millis(5_500));
}

// ---------------------------------------------------------------------------
// source_id pinning on first chunk
// ---------------------------------------------------------------------------

#[test]
fn source_id_is_captured_from_first_chunk_and_pinned() {
    let mut acc = AudioAccumulator::new();

    // First chunk sets source_id = "mic".
    assert!(acc.feed(&chunk("mic", 1_000, 0.1, Some(0))).is_none());
    // Second chunk with a DIFFERENT source_id must NOT overwrite.
    assert!(acc.feed(&chunk("system", 1_000, 0.2, Some(32))).is_none());

    let seg = acc.flush().expect("flush emits segment");
    assert_eq!(
        seg.source_id, "mic",
        "source_id must be pinned to the first chunk's value"
    );
}

#[test]
fn source_accumulator_map_keeps_interleaved_sources_separate() {
    let mut accumulators = std::collections::HashMap::new();

    // Source A starts but has not reached a full segment yet.
    assert!(
        feed_source_accumulator(
            &mut accumulators,
            &chunk("src-a", TARGET_FRAMES / 2, 0.1, Some(0))
        )
        .is_none()
    );

    // Source B interleaves and reaches the target. It must emit a B-only
    // segment, not consume A's half segment.
    let b = feed_source_accumulator(
        &mut accumulators,
        &chunk("src-b", TARGET_FRAMES, 0.8, Some(10)),
    )
    .expect("source B should emit independently");
    assert_eq!(b.source_id, "src-b");
    assert!(b.audio.iter().all(|sample| (*sample - 0.8).abs() < 1e-6));

    // Source A completes after B. Its segment must contain only A samples.
    let a = feed_source_accumulator(
        &mut accumulators,
        &chunk("src-a", TARGET_FRAMES / 2, 0.2, Some(20)),
    )
    .expect("source A should emit independently after its own second chunk");
    assert_eq!(a.source_id, "src-a");
    assert!(
        a.audio[..TARGET_FRAMES / 2]
            .iter()
            .all(|sample| (*sample - 0.1).abs() < 1e-6)
    );
    assert!(
        a.audio[TARGET_FRAMES / 2..]
            .iter()
            .all(|sample| (*sample - 0.2).abs() < 1e-6)
    );
}

// ---------------------------------------------------------------------------
// flush semantics
// ---------------------------------------------------------------------------

#[test]
fn flush_on_empty_accumulator_returns_none() {
    let acc = AudioAccumulator::new();
    assert!(
        acc.flush().is_none(),
        "flushing a fresh accumulator must return None"
    );
}

#[test]
fn flush_after_partial_feed_returns_segment_with_remaining_audio() {
    let mut acc = AudioAccumulator::new();
    assert!(acc.feed(&chunk("src", 4_096, 0.7, Some(100))).is_none());

    let seg = acc.flush().expect("partial audio must flush");
    assert_eq!(seg.num_frames, 4_096);
    assert_eq!(seg.source_id, "src");
    assert_eq!(seg.start_time, Duration::from_millis(100));
    assert_eq!(seg.end_time, Duration::from_millis(356));
}

#[test]
fn flush_after_emit_still_returns_overlap_tail() {
    // After an emission, the accumulator retains OVERLAP_FRAMES of tail audio.
    // If the caller then flushes without feeding more, those retained frames
    // should come back as a trailing segment — otherwise the last 0.5 s of
    // the stream would be silently dropped.
    let mut acc = AudioAccumulator::new();
    let _ = acc
        .feed(&chunk("src", TARGET_FRAMES, 0.4, Some(2_000)))
        .expect("first emission");

    let tail = acc
        .flush()
        .expect("overlap tail must flush, not be dropped");
    assert_eq!(tail.num_frames, OVERLAP_FRAMES);
    assert!((tail.audio[0] - 0.4).abs() < 1e-6);
}

// ---------------------------------------------------------------------------
// Timestamp handling: None timestamps are coerced to ZERO without panicking
// ---------------------------------------------------------------------------

#[test]
fn none_timestamps_are_treated_as_zero_without_panic() {
    let mut acc = AudioAccumulator::new();

    // First chunk has no timestamp → segment_start stays None until the
    // *current* code-path pulls it. Feed a second with a timestamp to cover
    // both branches.
    assert!(acc.feed(&chunk("src", 1_000, 0.1, None)).is_none());
    assert!(acc.feed(&chunk("src", 1_000, 0.2, None)).is_none());

    let seg = acc.flush().expect("flush works with None timestamps");
    // Both start and end default to ZERO when no timestamp is ever seen.
    assert_eq!(seg.start_time, Duration::ZERO);
    assert_eq!(seg.end_time, Duration::ZERO);
    assert_eq!(seg.num_frames, 2_000);
}

// ---------------------------------------------------------------------------
// Overflow: one oversized chunk exceeds TARGET_FRAMES
// ---------------------------------------------------------------------------

#[test]
fn single_oversize_chunk_emits_whole_chunk_as_one_segment() {
    // The accumulator does NOT split oversize chunks — it just lets them
    // through and emits when `len >= TARGET_FRAMES`. A chunk of 3x
    // TARGET_FRAMES therefore produces ONE segment of 3x TARGET_FRAMES, not
    // three separate segments. Pinning this behavior so future "split large
    // inputs" optimizations are forced through code review.
    let mut acc = AudioAccumulator::new();
    let big = TARGET_FRAMES * 3;
    let seg = acc
        .feed(&chunk("src", big, 0.5, Some(0)))
        .expect("oversize chunk must still emit");
    assert_eq!(seg.num_frames, big);

    // Overlap retained is still only OVERLAP_FRAMES — not proportional to
    // the oversize chunk.
    let tail = acc.flush().expect("overlap tail");
    assert_eq!(tail.num_frames, OVERLAP_FRAMES);
}

// ---------------------------------------------------------------------------
// Multi-segment invariant: total frames emitted == total fed + overlap per emission
// ---------------------------------------------------------------------------

#[test]
fn multi_segment_invariant_total_frames_match_fed_plus_overlap() {
    // Property: after N emissions, sum(segment.num_frames) ==
    // total_fed + (N-1) * OVERLAP_FRAMES  — each subsequent segment re-emits
    // OVERLAP_FRAMES of the previous tail, so those frames are counted once
    // extra per boundary.
    //
    // We drive three full emissions by feeding TARGET_FRAMES + 2*(TARGET_FRAMES - OVERLAP_FRAMES)
    // fresh samples across a series of 1_000-frame chunks.
    let mut acc = AudioAccumulator::new();
    let fresh_per_emit_after_first = TARGET_FRAMES - OVERLAP_FRAMES;
    let total_fresh = TARGET_FRAMES + 2 * fresh_per_emit_after_first;

    let chunk_size = 1_000;
    let num_chunks = total_fresh / chunk_size;
    assert_eq!(
        total_fresh % chunk_size,
        0,
        "test arithmetic: total_fresh must be a clean multiple of chunk_size"
    );

    let mut segments = Vec::new();
    for i in 0..num_chunks {
        segments.extend(acc.feed(&chunk("src", chunk_size, 0.5, Some((i * 60) as u64))));
    }
    if let Some(seg) = acc.flush() {
        segments.push(seg);
    }

    assert!(
        segments.len() >= 3,
        "expected at least 3 segments, got {}",
        segments.len()
    );

    let total_emitted: usize = segments.iter().map(|s| s.num_frames).sum();
    let n = segments.len();
    let expected = total_fresh + (n - 1) * OVERLAP_FRAMES;
    assert_eq!(
        total_emitted, expected,
        "total emitted frames must equal fed frames plus (N-1)*OVERLAP for N segments"
    );
}

// ---------------------------------------------------------------------------
// Feed exactly TARGET_FRAMES in many small chunks → triggers on the last
// ---------------------------------------------------------------------------

#[test]
fn emission_triggers_only_on_the_chunk_that_crosses_the_threshold() {
    let mut acc = AudioAccumulator::new();
    let chunk_size = 512;
    let needed = TARGET_FRAMES / chunk_size; // 62.5 → 62 full chunks < target, 63rd crosses

    // Feed exactly `needed - 1` = 62 chunks (31_744 frames) — below target.
    for i in 0..(needed) {
        let out = acc.feed(&chunk("src", chunk_size, 0.1, Some((i * 32) as u64)));
        assert!(
            out.is_none(),
            "chunk {} of {} must not emit (still below target)",
            i + 1,
            needed
        );
    }

    // One more chunk crosses the threshold and emits.
    let seg = acc
        .feed(&chunk("src", chunk_size, 0.2, Some(9_999)))
        .expect("crossing-threshold chunk must emit");
    // Emitted segment contains every frame fed so far: needed*chunk_size + chunk_size.
    assert_eq!(seg.num_frames, (needed + 1) * chunk_size);
    assert!(seg.num_frames >= TARGET_FRAMES);
    assert_eq!(seg.end_time, Duration::from_millis(10_031));
}

#[test]
fn clock_reset_flushes_pending_window_without_overlap_or_reversed_timestamps() {
    use crate::audio::pipeline::{AudioDiscontinuity, AudioSegmentBoundary};

    let mut acc = AudioAccumulator::new();
    assert!(acc.feed(&chunk("src", 1_024, 0.25, Some(1_000))).is_none());
    assert!(acc.feed(&chunk("src", 1_024, 0.25, Some(1_064))).is_none());

    let mut post_reset = chunk("src", 512, 0.75, Some(5));
    post_reset.metadata.clock_generation = 1;
    post_reset.metadata.boundaries.push(AudioSegmentBoundary {
        clock_generation: 1,
        timestamp: post_reset.timestamp,
        discontinuities: vec![AudioDiscontinuity::ClockReset {
            previous_expected: Duration::from_millis(1_128),
            observed: Duration::from_millis(5),
        }],
        previous_input_rate_hz: Some(16_000),
        discarded_input_frames: 0,
        contributor_only: false,
    });

    let flushed = acc
        .feed(&post_reset)
        .expect("pending pre-reset window must flush before new clock generation");
    assert_eq!(flushed.num_frames, 2_048);
    assert_eq!(flushed.start_time, Duration::from_millis(1_000));
    assert_eq!(flushed.end_time, Duration::from_millis(1_128));
    assert!(flushed.end_time >= flushed.start_time);
    assert!(flushed.audio.iter().all(|s| (*s - 0.25).abs() < 1e-6));
    assert_eq!(
        flushed.clock_stretch,
        Some(ClockStretch {
            generation: 0,
            restart: 0
        }),
        "the flushed window is labelled with the clock it was captured on"
    );

    // New generation starts cleanly with zero retained overlap from generation 0.
    let next = acc
        .flush()
        .expect("post-reset chunk remains buffered in new clock window");
    assert_eq!(next.num_frames, 512);
    assert_eq!(next.start_time, Duration::from_millis(5));
    assert_eq!(next.end_time, Duration::from_millis(37));
    assert!(next.audio.iter().all(|s| (*s - 0.75).abs() < 1e-6));
    // Local diarization spans are looked up by this stretch, so a span of
    // the old clock at the same seconds cannot label this segment (#702).
    assert_eq!(
        next.clock_stretch,
        Some(ClockStretch {
            generation: 1,
            restart: 0
        })
    );
}

/// CodeRabbit bus.rs:588. A source steps back without changing its clock
/// generation. The window before it and the window after it are at the same
/// seconds of two different stretches of the clock, and each says which.
#[test]
fn a_step_back_within_one_generation_gives_each_window_its_own_stretch() {
    let mut acc = AudioAccumulator::new();
    let mut producer = Producer::default();
    let mut bus = |chunk| producer.stamp(chunk);
    assert!(
        acc.feed(&bus(chunk("src", 1_024, 0.25, Some(5_200))))
            .is_none()
    );
    assert!(
        acc.feed(&bus(chunk("src", 1_024, 0.25, Some(5_264))))
            .is_none()
    );

    // Same generation, four seconds of capture clock earlier.
    let before = acc
        .feed(&bus(chunk("src", 512, 0.75, Some(1_000))))
        .expect("the window of the earlier stretch is flushed on its own");
    assert_eq!(before.num_frames, 2_048);
    assert_eq!(
        before.clock_stretch,
        Some(ClockStretch {
            generation: 0,
            restart: 0
        })
    );

    let after = acc.flush().expect("the audio after the step back");
    assert_eq!(after.num_frames, 512);
    assert_eq!(
        after.clock_stretch,
        Some(ClockStretch {
            generation: 0,
            restart: 1
        }),
        "a span of this stretch cannot label the window queued before it"
    );
}

#[test]
fn a_window_that_spans_a_restart_names_no_stretch() {
    // Audio with no timestamp, then the source's first timestamp: the clock
    // re-anchors there, inside one window. The window has no time on either
    // stretch, so it names none and keeps its fallback speaker label.
    let mut acc = AudioAccumulator::new();
    let mut producer = Producer::default();
    let mut bus = |chunk| producer.stamp(chunk);
    assert!(acc.feed(&bus(chunk("src", 1_024, 0.1, None))).is_none());
    assert!(
        acc.feed(&bus(chunk("src", 1_024, 0.2, Some(9_000))))
            .is_none()
    );
    let remaining = TARGET_FRAMES - 2_048;
    let mixed = acc
        .feed(&bus(chunk("src", remaining, 0.2, Some(9_064))))
        .expect("the window fills");
    assert_eq!(mixed.clock_stretch, None);

    // The overlap kept for the next window is all from after the restart.
    let next = acc.flush().expect("retained overlap");
    assert_eq!(next.num_frames, OVERLAP_FRAMES);
    assert_eq!(
        next.clock_stretch,
        Some(ClockStretch {
            generation: 0,
            restart: 1
        })
    );
}

#[test]
fn clock_reset_after_emit_discards_retained_overlap_and_can_emit_both_windows() {
    let mut acc = AudioAccumulator::new();
    let _ = acc
        .feed(&chunk("src", TARGET_FRAMES, 0.4, Some(2_000)))
        .expect("initial full segment emitted");

    // Immediately reset the clock with only retained overlap buffered: must NOT
    // re-emit the 0.5 s overlap stub, and must clear it before accumulating new PCM.
    let mut reset_small = chunk("src", 1_000, 0.8, Some(10));
    reset_small.metadata.clock_generation = 1;
    assert!(acc.feed(&reset_small).is_none());

    // Now reset again into an oversized chunk so both the pending 1_000-frame
    // generation-1 window AND the full generation-2 window emit in order.
    let mut reset_full = chunk("src", TARGET_FRAMES, 0.9, Some(3));
    reset_full.metadata.clock_generation = 2;
    let emitted: Vec<_> = acc.feed(&reset_full).into_iter().collect();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].num_frames, 1_000);
    assert_eq!(emitted[0].start_time, Duration::from_millis(10));
    assert_eq!(emitted[0].end_time, Duration::from_micros(72_500));
    assert!(emitted[0].audio.iter().all(|s| (*s - 0.8).abs() < 1e-6));

    assert_eq!(emitted[1].num_frames, TARGET_FRAMES);
    assert_eq!(emitted[1].start_time, Duration::from_millis(3));
    assert_eq!(emitted[1].end_time, Duration::from_millis(2_003));
    assert!(emitted[1].audio.iter().all(|s| (*s - 0.9).abs() < 1e-6));
}

/// CodeRabbit bus.rs:222. Generation 8 starts with a chunk that has no
/// timestamp, and this reader's queue dropped it. A reader counting restarts
/// over the chunks it got would call the timed audio the generation's first
/// stretch; the source's lane, which got the untimed chunk, calls it the
/// second. The window names what its chunks carry.
#[test]
fn a_window_names_the_stretch_its_chunks_carry_whatever_the_queue_dropped() {
    let mut producer = Producer::default();
    let mut generation_8 = |mut chunk: ProcessedAudioChunk| {
        chunk.metadata.clock_generation = 8;
        producer.stamp(chunk)
    };
    let untimed = generation_8(chunk("src", 512, 0.2, None));
    let timed = generation_8(chunk("src", 512, 0.3, Some(96)));
    assert_eq!(untimed.metadata.clock_restart, 0);
    assert_eq!(timed.metadata.clock_restart, 1);

    // `untimed` never reaches the accumulator.
    let mut acc = AudioAccumulator::new();
    assert!(acc.feed(&chunk("src", 512, 0.1, Some(0))).is_none());
    let before = acc
        .feed(&timed)
        .expect("the window of the old generation is flushed");
    assert_eq!(
        before.clock_stretch,
        Some(ClockStretch {
            generation: 0,
            restart: 0
        })
    );
    let window = acc.flush().expect("the timed audio of generation 8");
    assert_eq!(
        window.clock_stretch,
        Some(ClockStretch {
            generation: 8,
            restart: 1
        }),
        "the restart the dropped chunk began is still counted"
    );
}

#[test]
fn contiguous_audio_has_no_capture_gaps() {
    let mut acc = AudioAccumulator::new();
    let mut segments = Vec::new();
    for index in 0..80u64 {
        segments.extend(acc.feed(&chunk("src", 512, 0.1, Some(index * 32))));
    }
    segments.extend(acc.flush());
    assert_eq!(segments.len(), 2);
    for segment in &segments {
        assert!(segment.capture_gaps.is_empty());
        assert_eq!(segment.capture_intervals(1.2, 1.4), vec![(1.2, 1.4)]);
        let start = segment.start_time.as_secs_f64();
        assert_eq!(
            segment.capture_coverage(),
            vec![(start, start + segment.num_frames as f64 / 16_000.0)]
        );
    }
}

/// A forward gap inside a window: the audio on either side of it is joined
/// end to end in the PCM, and the segment says where the join is.
#[test]
fn a_capture_gap_inside_a_window_is_recorded_and_carried_into_the_overlap() {
    let mut acc = AudioAccumulator::new();
    // 62 chunks up to 1.984 s, then one more a second later than it is due.
    for index in 0..62u64 {
        assert!(
            acc.feed(&chunk("src", 512, 0.1, Some(index * 32)))
                .is_none()
        );
    }
    let first = acc
        .feed(&chunk("src", 512, 0.2, Some(2_984)))
        .expect("the window fills");
    assert_eq!(first.num_frames, 63 * 512);
    assert_eq!(first.start_time, Duration::ZERO);
    assert_eq!(
        first.capture_gaps,
        vec![CaptureGap {
            at: 62 * 512,
            missing: 16_000
        }]
    );
    let close = |got: Vec<(f64, f64)>, want: &[(f64, f64)]| {
        assert_eq!(got.len(), want.len(), "{got:?} is not {want:?}");
        for (got, want) in got.iter().zip(want) {
            assert!(
                (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
                "{got:?} is not {want:?}"
            );
        }
    };
    // Before the gap a PCM offset is the capture time; after it, a second on.
    close(first.capture_intervals(1.0, 1.5), &[(1.0, 1.5)]);
    close(first.capture_intervals(1.99, 2.01), &[(2.99, 3.01)]);
    // A range across the gap is the audio on either side of it. The second
    // the gap skips is not part of it.
    let edge = (62 * 512) as f64 / 16_000.0;
    close(
        first.capture_intervals(1.9, 2.0),
        &[(1.9, edge), (edge + 1.0, 3.0)],
    );
    // On the gap's edge, a start is after it and an end before it.
    close(first.capture_intervals(1.9, edge), &[(1.9, edge)]);
    close(first.capture_intervals(edge, 2.0), &[(edge + 1.0, 3.0)]);
    // No audio, no capture time.
    close(first.capture_intervals(edge, edge), &[]);
    // All of the window's audio: 62 chunks, the gap, then the last one.
    close(
        first.capture_coverage(),
        &[(0.0, edge), (edge + 1.0, edge + 1.0 + 0.032)],
    );

    // The gap is 512 samples before the end, inside the retained overlap:
    // the next window has it too, and starts the gap's length earlier.
    let next = acc.flush().expect("retained overlap");
    assert_eq!(next.num_frames, OVERLAP_FRAMES);
    assert_eq!(
        next.capture_gaps,
        vec![CaptureGap {
            at: OVERLAP_FRAMES - 512,
            missing: 16_000
        }]
    );
    assert_eq!(next.start_time, Duration::from_millis(3_016 - 500 - 1_000));
}

/// A gap that ends a window (the clock moved on with nothing buffered) is
/// not inside any segment's audio.
#[test]
fn a_gap_before_a_windows_first_audio_is_not_a_gap_inside_it() {
    let mut acc = AudioAccumulator::new();
    let first = acc
        .feed(&chunk("src", TARGET_FRAMES, 0.1, Some(0)))
        .expect("a full window");
    assert!(first.capture_gaps.is_empty());

    // A clock change drops the retained overlap; the new window starts on
    // audio that is ten seconds on.
    let mut reset = chunk("src", 512, 0.2, Some(10_000));
    reset.metadata.clock_generation = 1;
    assert!(acc.feed(&reset).is_none());
    let window = acc.flush().expect("the new generation's audio");
    assert_eq!(window.start_time, Duration::from_millis(10_000));
    assert!(window.capture_gaps.is_empty());
}

struct EnergyDetector;

impl audio_graph_local_compute::vad::SpeechDetector for EnergyDetector {
    fn probability(&mut self, frame: &[f32; 512]) -> Result<f32, String> {
        Ok(if audio_graph_local_compute::vad::has_energy(frame) {
            1.0
        } else {
            0.0
        })
    }

    fn reset(&mut self) {}
}

#[test]
fn vad_pause_emits_exact_end_and_retains_one_second_preroll() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..40 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    for i in 40..50 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    for i in 50..59 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    let segment = acc
        .feed(&chunk("mic", 512, 0.0, Some(59 * 32)))
        .expect("pause ended");
    assert_eq!(segment.start_time, Duration::from_millis(280));
    assert_eq!(segment.end_time, Duration::from_millis(1920));
    assert_eq!(segment.num_frames, 16_000 + 20 * 512);
    assert!(acc.flush().is_none());
}

#[test]
fn vad_cuts_long_utterance_at_frame_boundary_before_maximum() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..30 {
        assert!(
            acc.feed(&chunk("mic", 512, i as f32 / 32.0 + 0.1, Some(i * 32)))
                .is_none()
        );
    }
    let segment = acc
        .feed(&chunk("mic", 512, 0.9, Some(30 * 32)))
        .expect("max reached");
    assert_eq!(segment.num_frames, 31 * 512);
    assert_eq!(segment.end_time, Duration::from_millis(992));
    assert!(acc.feed(&chunk("mic", 512, 0.2, Some(31 * 32))).is_none());
    let next = acc.flush().unwrap();
    assert_eq!(next.start_time, Duration::from_millis(492));
    assert_eq!(next.end_time, Duration::from_millis(1024));
    assert_eq!(next.num_frames, OVERLAP_FRAMES + 512);
    assert_eq!(
        &next.audio[..OVERLAP_FRAMES],
        &segment.audio[segment.num_frames - OVERLAP_FRAMES..]
    );
    assert_eq!(&next.audio[OVERLAP_FRAMES..], &[0.2; 512]);
}

struct ScriptedProbability;

impl audio_graph_local_compute::vad::SpeechDetector for ScriptedProbability {
    fn probability(&mut self, frame: &[f32; 512]) -> Result<f32, String> {
        Ok(frame[0])
    }

    fn reset(&mut self) {}
}

#[test]
fn quiet_continuation_after_onset_is_not_discarded() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    let mut expected = vec![0.5; 512];
    assert!(acc.feed(&chunk("mic", 512, 0.5, Some(0))).is_none());
    for i in 1..=125 {
        let probability = if i % 2 == 0 { 0.35 } else { 0.49 };
        expected.extend([probability; 512]);
        assert!(
            acc.feed(&chunk("mic", 512, probability, Some(i * 32)))
                .is_none()
        );
    }
    let segment = acc
        .flush()
        .expect("four seconds of quiet speech must reach ASR");
    assert_eq!(segment.audio, expected);
    assert_eq!(segment.start_time, Duration::ZERO);
    assert_eq!(segment.end_time, Duration::from_millis(126 * 32));
}

#[test]
fn quiet_probabilities_alone_do_not_trigger_speech() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..125 {
        assert!(acc.feed(&chunk("mic", 512, 0.49, Some(i * 32))).is_none());
    }
    assert!(acc.flush().is_none());
}

#[test]
fn missing_vad_keeps_fixed_windows() {
    let dir = crate::storage_roots::test_root::process_root().join("missing-silero-vad");
    let mut acc = AudioAccumulator::with_endpoint(vad_endpoint::VadEndpoint::load(&dir, 300, 15));
    for i in 0..62 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    assert_eq!(
        acc.feed(&chunk("mic", 512, 0.0, Some(62 * 32)))
            .expect("fixed window")
            .num_frames,
        63 * 512
    );
}

#[test]
fn local_asr_drain_accepts_a_late_flush_after_idle_and_reads_until_disconnect() {
    let (tx, rx) = crossbeam_channel::bounded(2);
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..250 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    let tail = acc.flush().expect("eight seconds pending at stop");
    let mut sender = Some((tx, tail));
    let segment = next_local_asr_segment(&rx, || {
        // The producer hasn't closed at Stop yet: its final segment arrives
        // after the receiver's first timeout.
        let (tx, tail) = sender.take().expect("only one idle timeout before final");
        tx.send(tail).unwrap();
    })
    .expect("pending final must be drained");
    assert_eq!(segment.num_frames, 250 * 512);
    assert_eq!(segment.end_time, Duration::from_secs(8));
    assert!(next_local_asr_segment(&rx, || panic!("sender is closed")).is_none());
}

#[test]
fn vad_one_second_cap_leaves_room_for_speech_after_preroll() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..40 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    for i in 40..54 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    let segment = acc
        .feed(&chunk("mic", 512, 0.1, Some(54 * 32)))
        .expect("cap reached after speech");
    assert_eq!(segment.start_time, Duration::from_millis(780));
    assert_eq!(segment.end_time, Duration::from_millis(1760));
    assert_eq!(segment.num_frames, 8000 + 15 * 512);
    assert!(segment.audio[..8000].iter().all(|&s| s == 0.0));
    assert!(segment.audio[8000..].iter().all(|&s| s == 0.1));
}

#[test]
fn vad_cap_during_pause_does_not_emit_an_overlap_only_segment() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..23 {
        assert!(acc.feed(&chunk("mic", 512, 0.6, Some(i * 32))).is_none());
    }
    for i in 23..30 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    let cap = acc.feed(&chunk("mic", 512, 0.0, Some(960))).expect("cap");
    assert_eq!(cap.end_time, Duration::from_millis(992));
    for i in 31..45 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    assert!(acc.flush().is_none());
}

#[test]
fn vad_cap_during_pause_preserves_quiet_continuation_without_overlap() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..23 {
        assert!(acc.feed(&chunk("mic", 512, 0.6, Some(i * 32))).is_none());
    }
    for i in 23..30 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    let cap = acc.feed(&chunk("mic", 512, 0.0, Some(960))).expect("cap");
    assert!(acc.feed(&chunk("mic", 512, 0.4, Some(992))).is_none());
    let next = acc.flush().expect("quiet continuation after cap");
    assert_eq!(next.start_time, cap.end_time);
    assert_eq!(next.end_time, Duration::from_millis(1024));
    assert_eq!(next.audio, vec![0.4; 512]);
}

#[test]
fn vad_speech_cap_followed_by_silence_does_not_emit_retained_overlap() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..30 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    assert_eq!(
        acc.feed(&chunk("mic", 512, 0.1, Some(960)))
            .expect("cap")
            .num_frames,
        31 * 512
    );
    for i in 31..41 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    assert!(acc.flush().is_none());
}

#[test]
fn vad_gap_flushes_the_old_utterance_and_resets_onset() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    assert!(acc.feed(&chunk("mic", 512, 0.6, Some(1000))).is_none());
    let old = acc
        .feed(&chunk("mic", 512, 0.4, Some(2000)))
        .expect("gap ends old utterance");
    assert_eq!(old.start_time, Duration::from_millis(1000));
    assert_eq!(old.end_time, Duration::from_millis(1032));
    assert_eq!(old.audio, vec![0.6; 512]);
    assert!(old.capture_gaps.is_empty());
    assert!(
        acc.flush().is_none(),
        "quiet frame cannot trigger after reset"
    );
}

#[test]
fn vad_short_remainder_flushes_only_after_detector_acceptance() {
    for value in [0.0, 0.05, 0.49, 0.6] {
        let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 15);
        let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
        for i in 0..40 {
            assert!(acc.feed(&chunk("mic", 512, 0.05, Some(i * 32))).is_none());
        }
        assert!(acc.feed(&chunk("mic", 256, value, Some(1280))).is_none());
        let tail = acc.flush();
        if value < 0.5 {
            assert!(
                tail.is_none(),
                "noise or unconfirmed onset must not reach ASR"
            );
        } else {
            let tail = tail.expect("detected speech in a partial frame");
            assert_eq!(tail.start_time, Duration::from_millis(296));
            assert_eq!(tail.end_time, Duration::from_millis(1296));
            assert_eq!(tail.audio.len(), 16_000);
            assert!(tail.audio[..16_000 - 256].iter().all(|&s| s == 0.05));
            assert_eq!(&tail.audio[16_000 - 256..], &[value; 256]);
        }
    }
}

#[test]
fn vad_noise_remainder_is_not_flushed_at_capture_boundary() {
    for reset in [false, true] {
        let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 15);
        let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
        assert!(acc.feed(&chunk("mic", 512, 0.05, Some(1000))).is_none());
        assert!(acc.feed(&chunk("mic", 256, 0.05, Some(1032))).is_none());
        let mut next = chunk("mic", 512, 0.6, Some(2000));
        if reset {
            next.metadata.clock_generation = 1;
        }
        assert!(acc.feed(&next).is_none());
        let tail = acc.flush().expect("new utterance");
        assert_eq!(tail.audio, vec![0.6; 512]);
        assert_eq!(tail.start_time, Duration::from_millis(2000));
        assert_eq!(tail.end_time, Duration::from_millis(2032));
    }
}

#[test]
fn vad_pending_inference_failure_preserves_pcm_in_fixed_window_fallback() {
    struct FailedDetector;
    impl audio_graph_local_compute::vad::SpeechDetector for FailedDetector {
        fn probability(&mut self, _: &[f32; 512]) -> Result<f32, String> {
            Err("detector failed".into())
        }
        fn reset(&mut self) {}
    }
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(FailedDetector), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    assert!(acc.feed(&chunk("mic", 256, 0.1, Some(1000))).is_none());
    assert_eq!(acc.flush().unwrap().audio, vec![0.1; 256]);
}

#[test]
fn vad_post_cap_partial_frames_require_fresh_speech() {
    for fresh_samples in [128, 256] {
        for probability in [0.05, 0.4] {
            let endpoint = vad_endpoint::VadEndpoint::new(Box::new(ScriptedProbability), 300, 1);
            let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
            for i in 0..30 {
                assert!(acc.feed(&chunk("mic", 512, 0.6, Some(i * 32))).is_none());
            }
            let cap = acc.feed(&chunk("mic", 256, 0.6, Some(960))).expect("cap");
            assert!(
                acc.feed(&chunk("mic", fresh_samples, probability, Some(976)))
                    .is_none()
            );
            let tail = acc.flush();
            if probability < 0.35 {
                assert!(
                    tail.is_none(),
                    "already emitted speech cannot trigger a noise-only tail"
                );
            } else {
                let tail = tail.expect("detected continuation");
                let retained = if fresh_samples == 128 {
                    OVERLAP_FRAMES - fresh_samples
                } else {
                    OVERLAP_FRAMES
                };
                assert_eq!(tail.num_frames, retained + fresh_samples);
                assert_eq!(
                    &tail.audio[..retained],
                    &cap.audio[cap.num_frames - retained..]
                );
                assert!(tail.audio[retained..].iter().all(|&s| s == probability));
                assert_eq!(
                    tail.start_time,
                    cap.end_time - Duration::from_secs_f64(retained as f64 / 16_000.0)
                );
                assert_eq!(
                    tail.end_time,
                    cap.end_time + Duration::from_secs_f64(fresh_samples as f64 / 16_000.0)
                );
            }
        }
    }
}

#[test]
fn vad_incomplete_frame_never_crosses_capture_discontinuity() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 15);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    assert!(acc.feed(&chunk("mic", 256, 0.1, Some(1000))).is_none());
    let mut reset = chunk("mic", 256, 0.0, Some(10));
    reset.metadata.clock_generation = 1;
    let old = acc.feed(&reset).expect("energetic old remainder");
    assert_eq!(old.audio, vec![0.1; 256]);
    assert_eq!(old.end_time, Duration::from_millis(1016));
    assert!(acc.feed(&chunk("mic", 256, 0.0, Some(26))).is_none());
    assert!(acc.flush().is_none());
}

#[test]
fn vad_remainder_in_emitted_cap_is_not_flushed_twice() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..30 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    // 15,360 + 256 leaves insufficient space for another full frame.
    let cap = acc.feed(&chunk("mic", 256, 0.1, Some(960))).expect("cap");
    assert_eq!(cap.num_frames, 15616);
    assert!(acc.flush().is_none());
}

#[test]
fn vad_confirmed_pause_discards_old_cap_overlap_before_new_onset() {
    let endpoint = vad_endpoint::VadEndpoint::new(Box::new(EnergyDetector), 300, 1);
    let mut acc = AudioAccumulator::with_endpoint(Some(endpoint));
    for i in 0..30 {
        assert!(acc.feed(&chunk("mic", 512, 0.1, Some(i * 32))).is_none());
    }
    let cap = acc.feed(&chunk("mic", 512, 0.1, Some(960))).expect("cap");
    for i in 31..41 {
        assert!(acc.feed(&chunk("mic", 512, 0.0, Some(i * 32))).is_none());
    }
    assert!(acc.feed(&chunk("mic", 512, 0.2, Some(1312))).is_none());
    let next = acc.flush().expect("new utterance");
    assert_eq!(next.start_time, cap.end_time);
    assert_eq!(next.end_time, Duration::from_millis(1344));
    assert_eq!(next.num_frames, 11 * 512);
    assert!(next.audio[..10 * 512].iter().all(|&s| s == 0.0));
    assert!(next.audio[10 * 512..].iter().all(|&s| s == 0.2));
}
