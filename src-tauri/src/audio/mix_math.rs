//! Pure mixing math for the audio mixer, isolated with **zero non-std deps** so
//! it can be unit-tested standalone (`rustc --test src/audio/mix_math.rs`) even
//! though the full crate's test harness can't launch on this Windows box (the
//! ML libs link a mismatched MSVC runtime — see seeds 9f6e). `mixer.rs` uses
//! these directly, so the tests exercise the real code.

use std::collections::VecDeque;

/// Frame size pulled per mix step (~32 ms at 16 kHz; matches the pipeline).
pub const FRAME: usize = 512;

/// Sum one `FRAME` from each source (each slice is silence-padded to `FRAME`),
/// scale by `1/sqrt(active)` to preserve loudness without letting a dominant
/// source vanish, then hard-clamp to `[-1, 1]`.
pub fn mix_frame(frames: &[Vec<f32>]) -> Vec<f32> {
    mix_frame_of(frames, FRAME)
}

/// [`mix_frame`] for a frame of `len` samples. The mixer uses a `len` below
/// `FRAME` to end a mixed frame at a source discontinuity: every source is cut
/// at the same length, so none of them is silence-padded behind the others.
/// A slice shorter than `len` is silence-padded; one longer is cut.
pub fn mix_frame_of(frames: &[Vec<f32>], len: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; len];
    if frames.is_empty() {
        return out;
    }
    for frame in frames {
        for (o, &s) in out.iter_mut().zip(frame.iter()) {
            *o += s;
        }
    }
    let scale = 1.0 / (frames.len() as f32).sqrt();
    for o in out.iter_mut() {
        *o = (*o * scale).clamp(-1.0, 1.0);
    }
    out
}

/// Pull up to `FRAME` samples from a buffer, silence-padding the tail when the
/// source is short (jitter / just-stopped). Returns `None` when fully empty.
pub fn take_frame(buf: &mut VecDeque<f32>) -> Option<Vec<f32>> {
    let mut frame = take_up_to(buf, FRAME)?;
    frame.resize(FRAME, 0.0);
    Some(frame)
}

/// Pull at most `limit` samples, with no padding: the result is as long as
/// what was taken. Returns `None` when the buffer is empty or `limit` is zero.
pub fn take_up_to(buf: &mut VecDeque<f32>, limit: usize) -> Option<Vec<f32>> {
    let take = limit.min(buf.len());
    if take == 0 {
        return None;
    }
    Some(buf.drain(..take).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_source_passes_through_scaled() {
        let out = mix_frame(&[vec![0.5f32; FRAME]]);
        assert_eq!(out.len(), FRAME);
        assert!((out[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn two_sources_sum_and_scale() {
        let out = mix_frame(&[vec![0.5f32; FRAME], vec![0.5f32; FRAME]]);
        assert!((out[0] - (1.0 / 2.0_f32.sqrt())).abs() < 1e-4);
    }

    #[test]
    fn loud_sum_is_clamped() {
        let out = mix_frame(&[vec![1.0; FRAME], vec![1.0; FRAME], vec![1.0; FRAME]]);
        assert!(out.iter().all(|&s| (-1.0..=1.0).contains(&s)));
    }

    #[test]
    fn empty_frames_is_silence() {
        let out = mix_frame(&[]);
        assert_eq!(out.len(), FRAME);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn take_frame_silence_pads_short_source() {
        let mut buf: VecDeque<f32> = VecDeque::from(vec![1.0f32; 10]);
        let f = take_frame(&mut buf).unwrap();
        assert_eq!(f.len(), FRAME);
        assert_eq!(f[0], 1.0);
        assert_eq!(f[FRAME - 1], 0.0);
        assert!(buf.is_empty());
    }

    #[test]
    fn take_frame_consumes_exactly_one_frame() {
        let mut buf: VecDeque<f32> = VecDeque::from(vec![0.2f32; FRAME + 100]);
        let f = take_frame(&mut buf).unwrap();
        assert_eq!(f.len(), FRAME);
        assert_eq!(buf.len(), 100);
    }

    #[test]
    fn take_up_to_stops_at_the_limit_and_does_not_pad() {
        let mut buf: VecDeque<f32> = VecDeque::from(vec![0.4f32; FRAME]);
        let f = take_up_to(&mut buf, 100).unwrap();
        assert_eq!(f, vec![0.4f32; 100]);
        assert_eq!(buf.len(), FRAME - 100);
        assert!(take_up_to(&mut buf, 0).is_none());
        assert_eq!(buf.len(), FRAME - 100);
        assert_eq!(take_up_to(&mut buf, FRAME).unwrap().len(), FRAME - 100);
        assert!(take_up_to(&mut buf, FRAME).is_none());
    }

    #[test]
    fn a_short_mixed_frame_pads_and_cuts_its_sources_to_one_length() {
        let out = mix_frame_of(
            &[vec![0.5f32; 100], vec![0.5f32; 40], vec![0.5f32; 300]],
            100,
        );
        assert_eq!(out.len(), 100);
        let three = 1.5 / 3.0_f32.sqrt();
        let two = 1.0 / 3.0_f32.sqrt();
        assert!((out[0] - three).abs() < 1e-4);
        assert!((out[39] - three).abs() < 1e-4);
        assert!(
            (out[40] - two).abs() < 1e-4,
            "the short source is silence there"
        );
        assert!((out[99] - two).abs() < 1e-4);
    }

    #[test]
    fn empty_buffer_yields_no_frame() {
        let mut buf: VecDeque<f32> = VecDeque::new();
        assert!(take_frame(&mut buf).is_none());
    }
}
