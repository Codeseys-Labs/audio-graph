use audio_graph_local_compute::vad::{FRAME_SAMPLES, SpeechDetector, has_energy};
#[cfg(feature = "diarization-clustering")]
use std::path::Path;

pub(super) struct WindowVad {
    detector: Option<Box<dyn SpeechDetector>>,
}

impl WindowVad {
    #[cfg(feature = "diarization-clustering")]
    pub(super) fn load(models_dir: &Path) -> Self {
        #[cfg(feature = "vad-silero")]
        {
            let path =
                crate::storage_roots::model_path(models_dir, crate::models::SILERO_VAD_FILENAME);
            if crate::models::silero_vad_valid(&path) {
                match audio_graph_local_compute::vad::SileroVad::load(&path) {
                    Ok(vad) => {
                        log::info!("Diarization: Silero VAD window gate enabled");
                        return Self {
                            detector: Some(Box::new(vad)),
                        };
                    }
                    Err(error) => log::warn!("Diarization: Silero failed to load: {error}"),
                }
            }
        }
        #[cfg(not(feature = "vad-silero"))]
        let _ = models_dir;
        log::info!("Diarization: Silero unavailable; using energy-only silence gate");
        Self { detector: None }
    }

    /// A rolling window overlaps its predecessor; reset recurrent state before
    /// classifying it instead of advancing the same state over duplicate PCM.
    pub(super) fn run_if_speech<T>(
        &mut self,
        window: &[f32],
        run: impl FnOnce() -> T,
    ) -> Option<T> {
        if self.has_speech(window) {
            Some(run())
        } else {
            None
        }
    }

    fn has_speech(&mut self, window: &[f32]) -> bool {
        if let Some(detector) = &mut self.detector {
            detector.reset();
            let mut frames = window.chunks_exact(FRAME_SAMPLES);
            for frame in &mut frames {
                match detector.speech(frame.try_into().unwrap(), false) {
                    Ok(true) => return true,
                    Ok(false) => continue,
                    Err(error) => {
                        log::warn!(
                            "Diarization: Silero failed; using energy-only silence gate: {error}"
                        );
                        self.detector = None;
                        return window.chunks(FRAME_SAMPLES).any(has_energy);
                    }
                }
            }
            // Never discard energetic incomplete frames.
            has_energy(frames.remainder())
        } else {
            window.chunks(FRAME_SAMPLES).any(has_energy)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::stabilize::{LocalCluster, SpeakerRegistry};
    use super::*;

    #[test]
    fn silent_window_does_not_run_model_or_update_registry() {
        let mut gate = WindowVad { detector: None };
        let mut registry = SpeakerRegistry::with_defaults();
        let mut runs = 0;
        let mut run_model = || {
            runs += 1;
            registry.assign(&[LocalCluster {
                embedding: vec![1.0, 0.0],
                duration_secs: 3.0,
            }]);
        };
        assert!(
            gate.run_if_speech(&[0.0; FRAME_SAMPLES * 2], &mut run_model)
                .is_none()
        );
        assert!(
            gate.run_if_speech(&[0.1; FRAME_SAMPLES], run_model)
                .is_some()
        );
        assert_eq!(runs, 1);
        assert_eq!(registry.len(), 1);
    }

    struct ScriptedDetector {
        replies: Vec<Result<f32, String>>,
        cursor: usize,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SpeechDetector for ScriptedDetector {
        fn probability(&mut self, _: &[f32; FRAME_SAMPLES]) -> Result<f32, String> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let reply = self.replies.get(self.cursor).cloned().unwrap_or(Ok(0.0));
            self.cursor += 1;
            reply
        }

        fn reset(&mut self) {
            self.cursor = 0;
        }
    }

    fn scripted(
        replies: Vec<Result<f32, String>>,
    ) -> (WindowVad, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            WindowVad {
                detector: Some(Box::new(ScriptedDetector {
                    replies,
                    cursor: 0,
                    calls: calls.clone(),
                })),
            },
            calls,
        )
    }

    #[test]
    fn overlapping_windows_reset_detector() {
        let (mut gate, calls) = scripted(vec![Ok(0.4), Ok(0.8)]);
        let window = [0.1; FRAME_SAMPLES * 2];
        for _ in 0..2 {
            assert_eq!(gate.run_if_speech(&window, || 42), Some(42));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 4);
    }

    #[test]
    fn window_stops_inference_at_first_positive() {
        let (mut gate, calls) = scripted(vec![Ok(0.4), Ok(0.8), Ok(0.0)]);
        assert_eq!(
            gate.run_if_speech(&[0.1; FRAME_SAMPLES * 3], || 42),
            Some(42)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn inference_error_falls_back_for_current_and_following_windows() {
        let (mut gate, calls) = scripted(vec![Err("inference failed".into())]);
        assert_eq!(gate.run_if_speech(&[0.1; FRAME_SAMPLES], || 42), Some(42));
        assert_eq!(gate.run_if_speech(&[0.0; FRAME_SAMPLES], || 42), None);
        assert_eq!(gate.run_if_speech(&[0.1; FRAME_SAMPLES], || 42), Some(42));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}
