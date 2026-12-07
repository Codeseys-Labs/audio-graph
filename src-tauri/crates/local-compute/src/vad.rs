//! CPU voice activity detection over canonical 16 kHz mono PCM.

pub const FRAME_SAMPLES: usize = 512;
pub const SAMPLE_RATE: usize = 16_000;

/// Conservative pre-gate: reject only frames below -60 dBFS RMS.
/// This dependency-free operation can move to audio-spine independently.
pub fn has_energy(samples: &[f32]) -> bool {
    !samples.is_empty() && samples.iter().map(|s| s * s).sum::<f32>() >= samples.len() as f32 * 1e-6
}

pub trait SpeechDetector: Send {
    fn speech(&mut self, frame: &[f32; FRAME_SAMPLES]) -> Result<bool, String>;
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
        fn speech(&mut self, frame: &[f32; FRAME_SAMPLES]) -> Result<bool, String> {
            if !has_energy(frame) {
                self.reset();
                return Ok(false);
            }
            self.probability(frame)
                .map(|p| p >= 0.5)
                .map_err(|e| e.to_string())
        }

        fn reset(&mut self) {
            self.state = self.zero.clone();
            self.input.fill(0.0);
        }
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
    fn silero_fixture_parity_and_reset() {
        let Some(path) = std::env::var_os("AG_SILERO_VAD_MODEL") else {
            eprintln!("Set AG_SILERO_VAD_MODEL to the pinned model for parity verification");
            return;
        };
        let mut vad = SileroVad::load(std::path::Path::new(&path)).unwrap();
        let wav = include_bytes!(
            "../../../fixtures/source_separation/audio/librispeech-1320-122617-0022-3s.wav"
        );
        let data_start = wav.windows(4).position(|tag| tag == b"data").unwrap() + 8;
        let samples: Vec<f32> = wav[data_start..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect();
        let expected = [
            0.08451709, 0.05652577, 0.07536104, 0.10424688, 0.38995951, 0.32440633, 0.70259941,
            0.99470496, 0.98101985, 0.98685759,
        ];
        for _ in 0..2 {
            for (frame, reference) in samples.chunks_exact(FRAME_SAMPLES).zip(expected) {
                let probability = vad.probability(frame.try_into().unwrap()).unwrap();
                assert!(
                    (probability - reference).abs() < 1e-5,
                    "{probability} != {reference}"
                );
            }
            vad.reset();
        }
    }
}
