//! CPU voice activity detection over canonical 16 kHz mono PCM.

pub const FRAME_SAMPLES: usize = 512;
pub const SAMPLE_RATE: usize = 16_000;

/// Conservative pre-gate: reject only frames below -60 dBFS RMS.
/// This dependency-free operation can move to audio-spine independently.
pub fn has_energy(samples: &[f32]) -> bool {
    !samples.is_empty() && samples.iter().map(|s| s * s).sum::<f32>() >= samples.len() as f32 * 1e-6
}

pub trait SpeechDetector: Send {
    fn probability(&mut self, frame: &[f32; FRAME_SAMPLES]) -> Result<f32, String>;

    /// Silero's onset threshold is 0.5; while triggered its negative
    /// threshold is 0.35. The caller owns the silence duration and trigger.
    fn speech(&mut self, frame: &[f32; FRAME_SAMPLES], active: bool) -> Result<bool, String> {
        self.probability(frame)
            .map(|p| p >= if active { 0.35 } else { 0.5 })
    }
    fn reset(&mut self);
}

#[cfg(feature = "vad-silero")]
mod silero {
    use super::*;
    use std::path::Path;
    use tract_onnx::prelude::*;

    const CONTEXT: usize = 64;
    const INPUT_LEN: usize = FRAME_SAMPLES + CONTEXT;

    pub struct SileroVad {
        runner: TypedSimpleState,
        state: TValue,
        zero: TValue,
        rate: TValue,
        input: [f32; INPUT_LEN],
    }

    impl SileroVad {
        pub fn load(path: &Path) -> TractResult<Self> {
            let model = tract_onnx::onnx()
                .model_for_path(path)?
                .with_input_fact(0, f32::fact([1, INPUT_LEN]).into())?
                .with_input_fact(1, f32::fact([2, 1, 128]).into())?
                .with_input_fact(2, i64::fact([0usize; 0]).into())?
                .into_optimized()?
                .into_runnable()?;
            let zero: TValue = Tensor::zero::<f32>(&[2, 1, 128])?.into();
            Ok(Self {
                runner: model.spawn()?,
                state: zero.clone(),
                zero,
                rate: tensor0(SAMPLE_RATE as i64).into(),
                input: [0.0; INPUT_LEN],
            })
        }

        /// Invoke the pinned ONNX graph for one frame, without the energy gate.
        /// tract's default single-threaded matrix multiplication runs on the
        /// calling worker; graph scratch/output allocations are internal to tract.
        pub fn probability(&mut self, frame: &[f32; FRAME_SAMPLES]) -> TractResult<f32> {
            self.input[CONTEXT..].copy_from_slice(frame);
            let out = self.runner.run(tvec!(
                Tensor::from_shape(&[1, INPUT_LEN], &self.input)?.into(),
                self.state.clone(),
                self.rate.clone()
            ))?;
            let probability = *out[0].to_plain_array_view::<f32>()?.iter().next().unwrap();
            self.state = out[1].clone();
            self.input.copy_within(FRAME_SAMPLES..INPUT_LEN, 0);
            Ok(probability)
        }
    }

    impl SpeechDetector for SileroVad {
        fn probability(&mut self, frame: &[f32; FRAME_SAMPLES]) -> Result<f32, String> {
            if !has_energy(frame) {
                // Skip compute without destroying the recurrent speech state.
                // The next inference still receives the real trailing context.
                self.input[..CONTEXT].copy_from_slice(&frame[FRAME_SAMPLES - CONTEXT..]);
                return Ok(0.0);
            }
            SileroVad::probability(self, frame).map_err(|e| e.to_string())
        }

        fn reset(&mut self) {
            self.state = self.zero.clone();
            self.input.fill(0.0);
        }
    }

    #[cfg(test)]
    #[test]
    #[ignore = "requires the SHA-256-verified pinned Silero model (AG_SILERO_VAD_MODEL)"]
    fn silent_frame_preserves_recurrent_state() {
        let path = std::env::var_os("AG_SILERO_VAD_MODEL").expect("verified model required");
        let mut vad = SileroVad::load(Path::new(&path)).unwrap();
        vad.probability(&[0.1; FRAME_SAMPLES]).unwrap();
        let before = vad.state.clone();
        assert!(!vad.speech(&[0.0; FRAME_SAMPLES], true).unwrap());
        assert_eq!(
            vad.state.to_plain_array_view::<f32>().unwrap(),
            before.to_plain_array_view::<f32>().unwrap()
        );
        assert_eq!(&vad.input[..CONTEXT], &[0.0; CONTEXT]);
        vad.reset();
        assert_eq!(
            vad.state.to_plain_array_view::<f32>().unwrap(),
            vad.zero.to_plain_array_view::<f32>().unwrap()
        );
    }
}

#[cfg(feature = "vad-silero")]
pub use silero::SileroVad;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_gate_preserves_quiet_audio_and_rejects_silence() {
        assert!(!has_energy(&[0.0; FRAME_SAMPLES]));
        assert!(!has_energy(&[0.0001; FRAME_SAMPLES]));
        assert!(has_energy(&[0.002; FRAME_SAMPLES]));
    }

    #[cfg(feature = "vad-silero")]
    #[test]
    #[ignore = "requires the SHA-256-verified pinned Silero model (AG_SILERO_VAD_MODEL)"]
    fn silero_fixture_parity_and_reset() {
        let path = std::env::var_os("AG_SILERO_VAD_MODEL")
            .expect("AG_SILERO_VAD_MODEL must name the verified pinned model");
        let mut vad = SileroVad::load(std::path::Path::new(&path)).unwrap();
        let wav = include_bytes!(
            "../../../fixtures/source_separation/audio/librispeech-1320-122617-0022-3s.wav"
        );
        let data_start = wav.windows(4).position(|tag| tag == b"data").unwrap() + 8;
        let samples: Vec<f32> = wav[data_start..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        // The reference runtime's values to eight places. They are compared as
        // f64 so the recorded digits are the ones tested: several of them are
        // not exact f32 values.
        let expected: [f64; 20] = [
            0.08451709, 0.05652577, 0.07536104, 0.10424688, 0.38995951, 0.32440633, 0.70259941,
            0.99470496, 0.98101985, 0.98685759, 0.99770260, 0.99868214, 0.99949884, 0.99973071,
            0.99989831, 0.99989140, 0.99965572, 0.99978471, 0.99966240, 0.99964505,
        ];
        for _ in 0..2 {
            for (frame, reference) in samples.chunks_exact(FRAME_SAMPLES).zip(expected) {
                let probability = f64::from(vad.probability(frame.try_into().unwrap()).unwrap());
                assert!(
                    (probability - reference).abs() < 1e-6,
                    "{probability} != {reference}"
                );
            }
            vad.reset();
        }
    }
}
