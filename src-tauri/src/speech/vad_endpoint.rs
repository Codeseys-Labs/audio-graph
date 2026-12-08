use audio_graph_local_compute::vad::{FRAME_SAMPLES, SAMPLE_RATE, SpeechDetector};
use std::path::Path;

pub(super) const PREROLL_SAMPLES: usize = SAMPLE_RATE;

/// Per-source endpointing state. Missing or failed Silero keeps the existing
/// fixed-window ASR behavior; the energy gate alone must not drop speech there.
pub(super) struct VadEndpoint {
    detector: Box<dyn SpeechDetector>,
    min_silence: usize,
    max_samples: usize,
    silent_samples: usize,
    active: bool,
    frame: [f32; FRAME_SAMPLES],
    pending: usize,
}

impl VadEndpoint {
    #[cfg(any(test, feature = "vad-silero"))]
    pub(super) fn new(detector: Box<dyn SpeechDetector>, silence_ms: u32, max_secs: u32) -> Self {
        let max_samples = max_secs.clamp(1, 60) as usize * SAMPLE_RATE;
        Self {
            detector,
            min_silence: (silence_ms.max(1) as usize).saturating_mul(SAMPLE_RATE / 1000),
            max_samples,
            silent_samples: 0,
            active: false,
            frame: [0.0; FRAME_SAMPLES],
            pending: 0,
        }
    }

    pub(super) fn load(models_dir: &Path, silence_ms: u32, max_secs: u32) -> Option<Self> {
        #[cfg(feature = "vad-silero")]
        {
            let path =
                crate::storage_roots::model_path(models_dir, crate::models::SILERO_VAD_FILENAME);
            if crate::models::silero_vad_valid(&path) {
                match audio_graph_local_compute::vad::SileroVad::load(&path) {
                    Ok(vad) => {
                        log::info!("Local ASR: Silero VAD endpointing enabled");
                        return Some(Self::new(Box::new(vad), silence_ms, max_secs));
                    }
                    Err(error) => log::warn!("Local ASR: Silero model failed to load: {error}"),
                }
            }
            log::info!("Local ASR: Silero missing or invalid; using fixed windows");
        }
        #[cfg(not(feature = "vad-silero"))]
        {
            let _ = (models_dir, silence_ms, max_secs);
            log::info!("Local ASR: Silero not compiled; using fixed windows");
        }
        None
    }

    pub(super) fn preroll_capacity(&self) -> usize {
        PREROLL_SAMPLES.min(self.max_samples.saturating_sub(FRAME_SAMPLES))
    }

    pub(super) fn capacity(&self) -> usize {
        self.max_samples + FRAME_SAMPLES
    }

    pub(super) fn observe(&mut self, mut samples: &[f32]) -> Result<(), String> {
        while !samples.is_empty() {
            let count = samples.len().min(FRAME_SAMPLES - self.pending);
            self.frame[self.pending..self.pending + count].copy_from_slice(&samples[..count]);
            self.pending += count;
            samples = &samples[count..];
            if self.pending == FRAME_SAMPLES {
                self.pending = 0;
                if self.detector.speech(&self.frame, self.active)? {
                    self.active = true;
                    self.silent_samples = 0;
                } else if self.active {
                    self.silent_samples += FRAME_SAMPLES;
                }
            }
        }
        Ok(())
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn pause_ended(&self) -> bool {
        self.active && self.silent_samples >= self.min_silence
    }

    pub(super) fn cap_reached(&self, buffered: usize) -> bool {
        self.active && buffered + FRAME_SAMPLES > self.max_samples
    }

    pub(super) fn finish(&mut self) {
        self.active = false;
        self.silent_samples = 0;
    }

    pub(super) fn reset(&mut self) {
        self.finish();
        self.pending = 0;
        self.detector.reset();
    }
}
