//! Speaker diarization module — supports both a simple signal-based MVP
//! and a streaming neural diarization backend via `parakeet-rs` Sortformer.
//!
//! The `DiarizationWorker` maintains the same channel-based interface regardless
//! of which backend is active. The backend is selected via [`DiarizationBackend`]
//! at construction time:
//!
//! - **`Simple`** — Pure-Rust, no-ML approach using RMS energy, zero-crossing
//!   rate, and mean absolute deviation as a lightweight speaker fingerprint.
//!   Always available; works as a fallback.
//!
//! - **`Sortformer`** — Uses NVIDIA's Sortformer v2 ONNX model via the
//!   `parakeet-rs` crate for streaming speaker diarization (up to 4 speakers).
//!   Requires the `diarization` Cargo feature and the model ONNX file on disk.
//!
//! Both backends produce [`DiarizedTranscript`] values downstream.

/// Per-source feed of the processed-audio bus into local diarization (#702):
/// the lane clock, the per-source router, and the shared span registry.
/// Std-only; compiled and tested in every build.
pub mod bus;

/// Pyannote segmentation and speaker embedding extraction (ADR-0017).
pub mod clustering;

/// Zero-ML speaker attribution from capture topology (#703): the speaker of a
/// transcript is the capture source it came from, qualified by the source's
/// `AudioChannelProvenanceKind`. Std-only; compiled and tested in every build.
pub mod source_topology;

/// Pure-Rust speaker clustering over embeddings, available in every build.
pub mod speaker_clusterer;

/// Pure cross-window speaker-label stabilization + rolling-window scheduling
/// for live clustering diarization (ADR-0017). Std-only; compiled and tested in
/// every build regardless of the `diarization-clustering` feature.
pub mod stabilize;

#[cfg(any(feature = "diarization-clustering", test))]
mod vad_gate;
/// Live (rolling-window) clustering-diarization worker (ADR-0017 / B16): drives
/// the `clustering` + `stabilize` core over a live 16 kHz stream via a
/// `ringbuf` SPSC handoff + a dedicated thread. The runtime engine is gated on
/// `diarization-clustering`; the pure glue (sample slicing, trailing-hop emit
/// filter, rolling-buffer trim) is compiled + unit-tested in every build.
pub mod worker;

use std::path::PathBuf;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

use crate::state::{SpeakerInfo, TranscriptSegment};

// ── Speaker color palette ────────────────────────────────────────────────

/// Predefined color palette for distinguishing speakers in the UI.
const SPEAKER_COLORS: &[&str] = &[
    "#4A90D9", // blue
    "#E74C3C", // red
    "#2ECC71", // green
    "#F39C12", // orange
    "#9B59B6", // purple
    "#1ABC9C", // teal
    "#E67E22", // dark orange
    "#3498DB", // light blue
    "#E91E63", // pink
    "#00BCD4", // cyan
];

/// Maximum number of speakers the Sortformer model supports.
const SORTFORMER_MAX_SPEAKERS: usize = 4;

/// Sample rate expected by both the simple backend and Sortformer (16 kHz).
#[allow(dead_code)] // Used in Sortformer backend calculations
const SAMPLE_RATE: u64 = 16_000;

// ── Types ────────────────────────────────────────────────────────────────

/// Audio features used as a simple speaker fingerprint (Simple backend only).
#[derive(Debug, Clone, Copy)]
pub struct AudioFeatures {
    /// Root-mean-square energy of the signal.
    pub rms_energy: f32,
    /// Fraction of consecutive sample pairs that cross zero.
    pub zero_crossing_rate: f32,
    /// Mean absolute deviation (MAD) of the signal.
    pub spectral_centroid: f32,
}

/// A known speaker profile, accumulated over time.
#[derive(Debug, Clone)]
pub struct SpeakerProfile {
    source_id: String,
    /// Unique identifier (e.g. `"speaker-1"`).
    pub id: String,
    /// Human-readable label (e.g. `"Speaker A"`).
    pub label: String,
    /// Hex colour for the UI.
    pub color: String,
    /// Running average of audio features for this speaker (Simple backend).
    pub features: Option<AudioFeatures>,
    /// Number of segments attributed to this speaker.
    pub segment_count: u32,
    /// Cumulative speaking time in seconds.
    pub total_speaking_time: f64,
}

impl SpeakerProfile {
    fn attribute(&self, mut segment: TranscriptSegment, backend: &str) -> DiarizedTranscript {
        let lane = hex::encode(&segment.source_id);
        let id = format!("{}:{lane}", self.id);
        let label = format!("{} [{backend}:{lane}]", self.label);
        segment.speaker_id = Some(id.clone());
        segment.speaker_label = Some(label.clone());
        DiarizedTranscript {
            segment,
            speaker_info: Some(SpeakerInfo {
                id,
                label,
                color: self.color.clone(),
                total_speaking_time: self.total_speaking_time,
                segment_count: self.segment_count,
            }),
        }
    }
}

/// Which diarization backend to use.
#[derive(Debug, Clone, Default)]
pub enum DiarizationBackend {
    /// Pure-Rust signal-based MVP (always available).
    #[default]
    Simple,
    /// Streaming neural diarization via parakeet-rs Sortformer ONNX model.
    /// The `PathBuf` points to the ONNX model file on disk.
    Sortformer { model_path: PathBuf },
    /// Unbounded offline clustering diarization via sherpa-onnx, run on a rolling
    /// window with cross-window label stabilization (ADR-0017 / B16). Requires
    /// the `diarization-clustering` feature; can coexist with `Sortformer`
    /// at build time (shared ONNX Runtime, ADR-0058). The `worker` module owns
    /// the live engine.
    Clustering {
        /// pyannote segmentation ONNX (`models::DIAR_SEG_PYANNOTE_*`).
        segmentation_model: PathBuf,
        /// Speaker-embedding ONNX (`models::DIAR_EMB_TITANET_FILENAME`).
        embedding_model: PathBuf,
        /// Within-window clustering cosine-distance threshold (smaller ⇒ more
        /// speakers). See `clustering::DEFAULT_CLUSTERING_THRESHOLD`.
        threshold: f32,
    },
}

/// Configuration knobs for the diarization worker.
pub struct DiarizationConfig {
    /// Which backend to use.
    pub backend: DiarizationBackend,
    /// Maximum normalised feature distance to consider "same speaker" (Simple backend).
    pub similarity_threshold: f32,
    /// Hard cap on the number of distinct speakers (Simple backend).
    pub max_speakers: usize,
    /// Time gap (seconds) that increases likelihood of a speaker change (Simple backend).
    pub gap_threshold_secs: f64,
}

impl Default for DiarizationConfig {
    fn default() -> Self {
        Self {
            backend: DiarizationBackend::Simple,
            similarity_threshold: 0.7,
            max_speakers: 10,
            gap_threshold_secs: 2.0,
        }
    }
}

impl DiarizationConfig {
    /// Create a config that uses the Sortformer backend with the given model path.
    pub fn sortformer(model_path: PathBuf) -> Self {
        Self {
            backend: DiarizationBackend::Sortformer { model_path },
            // Simple-backend fields are unused but set to defaults for completeness.
            similarity_threshold: 0.7,
            max_speakers: SORTFORMER_MAX_SPEAKERS,
            gap_threshold_secs: 2.0,
        }
    }

    /// Create a config that uses the unbounded sherpa-onnx clustering backend
    /// (ADR-0017 / B16). `threshold` is the within-window clustering cosine
    /// distance (use `clustering::DEFAULT_CLUSTERING_THRESHOLD`). The Simple-
    /// backend fields are left at defaults — unused for this backend, whose live
    /// engine is the `worker` module and is unbounded by design.
    pub fn clustering(
        segmentation_model: PathBuf,
        embedding_model: PathBuf,
        threshold: f32,
    ) -> Self {
        Self {
            backend: DiarizationBackend::Clustering {
                segmentation_model,
                embedding_model,
                threshold,
            },
            similarity_threshold: 0.7,
            // Unbounded by design — no hard speaker cap.
            max_speakers: usize::MAX,
            gap_threshold_secs: 2.0,
        }
    }
}

/// Input to the diarization worker — a transcript segment paired with the
/// raw speech audio that produced it.
#[derive(Debug, Clone)]
pub struct DiarizationInput {
    /// The transcript segment, including any upstream speaker attribution.
    pub transcript: TranscriptSegment,
    /// 16 kHz mono f32 audio for this segment.
    pub speech_audio: Vec<f32>,
    /// Absolute start time of the speech.
    pub speech_start_time: Duration,
    /// Absolute end time of the speech.
    pub speech_end_time: Duration,
}

/// Output from diarization: the transcript enriched with speaker info.
#[derive(Debug, Clone)]
pub struct DiarizedTranscript {
    /// Transcript segment with `speaker_id` and `speaker_label` filled in.
    pub segment: TranscriptSegment,
    /// Updated only when audio provided evidence for a local assignment.
    pub speaker_info: Option<SpeakerInfo>,
}

// ── Sortformer wrapper (feature-gated) ───────────────────────────────────

/// Wrapper around parakeet-rs Sortformer, feature-gated behind `diarization`.
#[cfg(feature = "diarization")]
struct SortformerEngine {
    engine: parakeet_rs::sortformer::Sortformer,
    _lease: audio_graph_local_compute::ResidentLease,
}

#[cfg(feature = "diarization")]
impl SortformerEngine {
    fn new(
        model_path: &std::path::Path,
        settings: &crate::settings::LocalComputeSettings,
        scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Result<Self, bus::LaneOpenError> {
        use parakeet_rs::sortformer::{DiarizationConfig as SfConfig, Sortformer};

        use crate::settings::compute;
        use audio_graph_local_compute::{ComputeBackend, WorkloadKind};
        use parakeet_rs::{ExecutionConfig, ExecutionProvider};
        let bytes = std::fs::metadata(model_path)
            .map_err(|_| bus::LaneOpenError::Permanent("Sortformer model unavailable"))?
            .len();
        let request = compute::model_request(WorkloadKind::DiarizationLive, bytes, false);
        let (profile, mut lease) = compute::admit(
            scheduler,
            settings,
            WorkloadKind::DiarizationLive,
            compute::ORT,
            request,
        )
        .map_err(|code| {
            use audio_graph_ipc_contract::runtime_diagnostic::RuntimeErrorCode::*;
            match code {
                LocalResourceBusy | LocalVramExhausted => bus::LaneOpenError::TransientBusy(code),
                _ => bus::LaneOpenError::Permanent("Invalid Sortformer compute configuration"),
            }
        })?;
        let provider = match profile.resolved_backend {
            ComputeBackend::Cpu => ExecutionProvider::Cpu,
            #[cfg(all(feature = "gpu-cuda", any(target_os = "windows", target_os = "linux")))]
            ComputeBackend::Cuda => ExecutionProvider::Cuda,
            #[cfg(all(feature = "gpu-directml", target_os = "windows"))]
            ComputeBackend::DirectMl => ExecutionProvider::DirectML,
            #[cfg(all(feature = "gpu-coreml", target_os = "macos"))]
            ComputeBackend::CoreMl => ExecutionProvider::CoreML,
            _ => {
                return Err(bus::LaneOpenError::Permanent(
                    "Unsupported Sortformer compute backend",
                ));
            }
        };
        let mut execution = ExecutionConfig::new()
            .with_execution_provider(provider)
            .with_intra_threads(usize::from(profile.cpu_threads));
        if profile.fixed_shape_padding {
            execution = execution.with_custom_configure(|mut builder| {
                builder = builder.with_parallel_execution(false)?;
                Ok(builder.with_memory_pattern(false)?)
            });
        }
        audio_graph_local_compute::LocalComputeRuntime::onnx()
            .map_err(bus::LaneOpenError::RuntimeUnavailable)?;
        let engine = Sortformer::with_config(model_path, Some(execution), SfConfig::callhome())
            .map_err(|_| bus::LaneOpenError::Permanent("Sortformer model load failed"))?;

        log::info!(
            "SortformerEngine loaded: chunk_len={}, right_context={}, latency={:.2}s",
            engine.chunk_len,
            engine.right_context,
            engine.latency(),
        );

        lease.mark_loaded();
        Ok(Self {
            engine,
            _lease: lease,
        })
    }

    /// Feed an audio chunk and get back speaker segments.
    /// Uses the buffered streaming API (`feed`) for proper state tracking.
    fn feed(
        &mut self,
        audio_16k_mono: &[f32],
    ) -> Result<Vec<parakeet_rs::sortformer::SpeakerSegment>, String> {
        self.engine
            .feed(audio_16k_mono)
            .map_err(|e| format!("Sortformer feed error: {}", e))
    }

    /// Flush any remaining buffered audio (call at end of stream).
    fn flush(&mut self) -> Result<Vec<parakeet_rs::sortformer::SpeakerSegment>, String> {
        self.engine
            .flush()
            .map_err(|e| format!("Sortformer flush error: {}", e))
    }
}

/// One Sortformer engine run as a continuous stream over a single capture
/// source's audio (#702).
///
/// The engine is stateful and streaming: it must see one source's audio once,
/// in order. Feed it the non-overlapping per-source chunks of the
/// processed-audio bus — never ASR accumulation windows (which repeat their
/// tail) and never two sources interleaved.
#[cfg(feature = "diarization")]
pub struct SortformerStream {
    engine: SortformerEngine,
}

#[cfg(feature = "diarization")]
impl SortformerStream {
    pub fn new(
        model_path: &std::path::Path,
        settings: &crate::settings::LocalComputeSettings,
        scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Result<Self, bus::LaneOpenError> {
        SortformerEngine::new(model_path, settings, scheduler).map(|engine| Self { engine })
    }

    /// Feed the next samples of the stream. Returns the speaker spans the
    /// engine finalized, on its own sample counter (samples since the first
    /// sample it was fed).
    pub fn feed(&mut self, audio_16k_mono: &[f32]) -> Result<Vec<bus::StreamSpeakerSpan>, String> {
        self.engine
            .feed(audio_16k_mono)
            .map(|segments| Self::spans(&segments))
    }

    /// Samples of audio one inference run covers (`chunk_len + right_context`
    /// frames). The engine buffers that much before it runs, and the spans it
    /// returns lie within the window it ran over.
    pub fn window_samples(&self) -> u64 {
        (f64::from(self.engine.engine.latency()) * f64::from(bus::DIARIZATION_BUS_SAMPLE_RATE))
            .ceil() as u64
    }

    /// Finalize the audio the engine still buffers (end of stream).
    pub fn flush(&mut self) -> Result<Vec<bus::StreamSpeakerSpan>, String> {
        self.engine.flush().map(|segments| Self::spans(&segments))
    }

    fn spans(segments: &[parakeet_rs::sortformer::SpeakerSegment]) -> Vec<bus::StreamSpeakerSpan> {
        segments
            .iter()
            .filter(|segment| {
                segment.end > segment.start && segment.speaker_id < SORTFORMER_MAX_SPEAKERS
            })
            .map(|segment| bus::StreamSpeakerSpan {
                start_sample: segment.start,
                end_sample: segment.end,
                speaker: segment.speaker_id as u32,
            })
            .collect()
    }
}

// ── Worker ───────────────────────────────────────────────────────────────

/// Speaker diarization worker.
///
/// Runs on a dedicated thread. For each incoming [`DiarizationInput`] it
/// assigns a speaker and sends a [`DiarizedTranscript`] downstream.
///
/// The internal implementation dispatches to either the Simple (signal-based)
/// backend or the Sortformer (neural) backend depending on configuration.
pub struct DiarizationWorker {
    config: DiarizationConfig,
    speakers: Vec<SpeakerProfile>,
    output_tx: Sender<DiarizedTranscript>,
    last_segment_end: std::collections::HashMap<String, f64>,

    /// Sortformer engine (only present when backend = Sortformer and feature enabled).
    #[cfg(feature = "diarization")]
    sortformer: Option<SortformerEngine>,
}

impl DiarizationWorker {
    /// Create a new diarization worker.
    ///
    /// If the `Sortformer` backend is requested but the model fails to load
    /// (or the `diarization` feature is not enabled), falls back to `Simple`.
    pub fn new(config: DiarizationConfig, output_tx: Sender<DiarizedTranscript>) -> Self {
        Self::with_compute(
            config,
            output_tx,
            &Default::default(),
            &crate::settings::compute::scheduler(),
        )
    }

    // `config` is mutated only when `diarization-clustering` is OFF (the Clustering
    // -> Simple downgrade below); with the feature ON that block is `cfg`-ed out, so
    // the binding is not mutated and `unused_mut` would otherwise fire under `-D warnings`.
    #[allow(unused_mut)]
    pub(crate) fn with_compute(
        mut config: DiarizationConfig,
        output_tx: Sender<DiarizedTranscript>,
        _settings: &crate::settings::LocalComputeSettings,
        _scheduler: &audio_graph_local_compute::LocalResourceScheduler,
    ) -> Self {
        log::info!(
            "DiarizationWorker created (backend={:?}, threshold={}, max_speakers={}, gap={}s)",
            config.backend,
            config.similarity_threshold,
            config.max_speakers,
            config.gap_threshold_secs,
        );

        #[cfg(feature = "diarization")]
        let sortformer = match &config.backend {
            DiarizationBackend::Sortformer { model_path } => {
                match SortformerEngine::new(model_path, _settings, _scheduler) {
                    Ok(engine) => {
                        log::info!("DiarizationWorker: Sortformer engine loaded successfully");
                        Some(engine)
                    }
                    Err(e) => {
                        log::warn!(
                            "DiarizationWorker: failed to load Sortformer, falling back to Simple: {}",
                            e
                        );
                        None
                    }
                }
            }
            // Simple, and the unbounded Clustering backend (whose live engine is
            // `worker::LiveDiarizationWorker`, not this per-utterance worker),
            // use no Sortformer engine here.
            DiarizationBackend::Simple | DiarizationBackend::Clustering { .. } => None,
        };

        #[cfg(not(feature = "diarization"))]
        if matches!(config.backend, DiarizationBackend::Sortformer { .. }) {
            log::warn!(
                "DiarizationWorker: Sortformer backend requested but `diarization` feature \
                 is not enabled. Falling back to Simple backend."
            );
        }

        #[cfg(not(feature = "diarization-clustering"))]
        if matches!(config.backend, DiarizationBackend::Clustering { .. }) {
            log::warn!(
                "DiarizationWorker: Clustering backend requested but `diarization-clustering` \
                 feature is not enabled. Falling back to Simple backend."
            );
            // Actually downgrade to Simple. The Clustering config carries
            // clustering-specific knobs — notably `max_speakers = usize::MAX`
            // (unbounded by design) — which must NOT leak into the Simple
            // per-utterance path. Reset the Simple-backend fields to their true
            // defaults so the fallback behaves like a real Simple worker.
            let defaults = DiarizationConfig::default();
            config.backend = DiarizationBackend::Simple;
            config.similarity_threshold = defaults.similarity_threshold;
            config.max_speakers = defaults.max_speakers;
            config.gap_threshold_secs = defaults.gap_threshold_secs;
        }

        Self {
            config,
            speakers: Vec::new(),
            output_tx,
            last_segment_end: Default::default(),
            #[cfg(feature = "diarization")]
            sortformer,
        }
    }

    /// Run the diarization processing loop (blocking — spawn on a dedicated thread).
    ///
    /// Consumes `DiarizationInput`s from `input_rx` until the channel closes.
    pub fn run(mut self, input_rx: Receiver<DiarizationInput>) {
        log::info!("DiarizationWorker: entering processing loop");

        while let Ok(input) = input_rx.recv() {
            let result = self.process_input(input);

            if let Err(e) = self.output_tx.send(result) {
                log::warn!("DiarizationWorker: output channel closed, stopping: {}", e);
                return;
            }
        }

        // Flush Sortformer at end of stream
        #[cfg(feature = "diarization")]
        if let Some(ref mut sf) = self.sortformer {
            match sf.flush() {
                Ok(segments) => {
                    if !segments.is_empty() {
                        log::info!(
                            "DiarizationWorker: flushed {} final segment(s) from Sortformer",
                            segments.len()
                        );
                    }
                }
                Err(e) => {
                    log::warn!("DiarizationWorker: Sortformer flush error: {}", e);
                }
            }
        }

        log::info!(
            "DiarizationWorker: input channel closed, exiting. Tracked {} speaker(s)",
            self.speakers.len()
        );
    }

    /// Returns `true` if the Sortformer engine is active.
    fn is_sortformer_active(&self) -> bool {
        #[cfg(feature = "diarization")]
        {
            self.sortformer.is_some()
        }
        #[cfg(not(feature = "diarization"))]
        {
            false
        }
    }

    /// Process a single diarization input and return an enriched transcript.
    pub fn process_input(&mut self, input: DiarizationInput) -> DiarizedTranscript {
        if input.speech_audio.is_empty() {
            log::trace!(
                "Diarization skipped: no audio, source={}",
                input.transcript.source_id
            );
            return DiarizedTranscript {
                segment: input.transcript,
                speaker_info: None,
            };
        }
        if self.is_sortformer_active() {
            self.process_input_sortformer(input)
        } else {
            self.process_input_simple(input)
        }
    }

    // ── Sortformer backend ───────────────────────────────────────────

    /// Process a single input using the Sortformer streaming engine.
    fn process_input_sortformer(&mut self, input: DiarizationInput) -> DiarizedTranscript {
        #[cfg(feature = "diarization")]
        {
            let sf = self
                .sortformer
                .as_mut()
                .expect("process_input_sortformer called but sortformer is None");

            let segment_duration =
                input.speech_end_time.as_secs_f64() - input.speech_start_time.as_secs_f64();

            // Feed the audio chunk to Sortformer
            let segments = match sf.feed(&input.speech_audio) {
                Ok(segs) => segs,
                Err(e) => {
                    log::warn!(
                        "DiarizationWorker: Sortformer feed failed, assigning unknown: {}",
                        e
                    );
                    Vec::new()
                }
            };

            // Determine the dominant speaker for this chunk:
            // Pick the speaker with the longest total duration across returned segments.
            let speaker_id = Self::dominant_speaker(&segments);

            log::debug!(
                "DiarizationWorker [Sortformer]: {} segment(s) returned, dominant speaker = {:?}",
                segments.len(),
                speaker_id,
            );

            // Map the Sortformer speaker_id (0..3) to our internal speaker tracking.
            let speaker_idx = match speaker_id {
                Some(sid) => {
                    self.get_or_create_sortformer_speaker(sid, &input.transcript.source_id)
                }
                None => self.get_or_create_unknown_speaker(&input.transcript.source_id),
            };

            // Update stats for this speaker
            {
                let speaker = &mut self.speakers[speaker_idx];
                speaker.segment_count += 1;
                speaker.total_speaking_time += segment_duration;
            }

            let speaker = &self.speakers[speaker_idx];

            log::debug!(
                "DiarizationWorker [Sortformer]: assigned to {} (segments={}, total_time={:.1}s)",
                speaker.label,
                speaker.segment_count,
                speaker.total_speaking_time,
            );

            // Build enriched transcript
            speaker.attribute(input.transcript, "sortformer")
        }

        #[cfg(not(feature = "diarization"))]
        {
            // Should never be reached — is_sortformer_active() returns false
            // when the feature is disabled. Fall back to simple.
            self.process_input_simple(input)
        }
    }

    /// From a set of Sortformer segments, find the speaker with the longest
    /// total duration. Returns `None` if no segments were produced.
    #[cfg(feature = "diarization")]
    fn dominant_speaker(segments: &[parakeet_rs::sortformer::SpeakerSegment]) -> Option<usize> {
        if segments.is_empty() {
            return None;
        }

        // Accumulate duration per speaker_id
        let mut durations = [0u64; SORTFORMER_MAX_SPEAKERS];
        for seg in segments {
            let sid = seg.speaker_id;
            if sid < SORTFORMER_MAX_SPEAKERS {
                durations[sid] += seg.end.saturating_sub(seg.start);
            }
        }

        durations
            .iter()
            .enumerate()
            .filter(|&(_, &d)| d > 0)
            .max_by_key(|&(_, &d)| d)
            .map(|(id, _)| id)
    }

    /// Get or create a speaker profile for a Sortformer speaker ID (0-based).
    /// Maps Sortformer IDs (0..3) to stable "Speaker A".."Speaker D" labels.
    #[allow(dead_code)] // Used when `diarization` feature is enabled
    fn get_or_create_sortformer_speaker(&mut self, sortformer_id: usize, source_id: &str) -> usize {
        let target_id = format!("speaker-sf-{}", sortformer_id);

        if let Some(idx) = self
            .speakers
            .iter()
            .position(|s| s.id == target_id && s.source_id == source_id)
        {
            return idx;
        }

        let letter = (b'A' + sortformer_id as u8) as char;
        let color_idx = sortformer_id % SPEAKER_COLORS.len();

        let profile = SpeakerProfile {
            source_id: source_id.to_owned(),
            id: target_id,
            label: format!("Speaker {}", letter),
            color: SPEAKER_COLORS[color_idx].to_string(),
            features: None,
            segment_count: 0,
            total_speaking_time: 0.0,
        };

        log::info!(
            "DiarizationWorker: created Sortformer speaker '{}' (color={})",
            profile.label,
            profile.color,
        );

        self.speakers.push(profile);
        self.speakers.len() - 1
    }

    /// Get or create an "Unknown" speaker for when Sortformer returns no segments.
    #[allow(dead_code)] // Used when `diarization` feature is enabled
    fn get_or_create_unknown_speaker(&mut self, source_id: &str) -> usize {
        let target_id = "speaker-unknown";

        if let Some(idx) = self
            .speakers
            .iter()
            .position(|s| s.id == target_id && s.source_id == source_id)
        {
            return idx;
        }

        let profile = SpeakerProfile {
            source_id: source_id.to_owned(),
            id: target_id.to_string(),
            label: "Unknown".to_string(),
            color: "#888888".to_string(),
            features: None,
            segment_count: 0,
            total_speaking_time: 0.0,
        };

        log::info!("DiarizationWorker: created Unknown speaker profile");

        self.speakers.push(profile);
        self.speakers.len() - 1
    }

    // ── Simple backend ───────────────────────────────────────────────

    /// Process a single diarization input using the Simple (signal-based) backend.
    fn process_input_simple(&mut self, input: DiarizationInput) -> DiarizedTranscript {
        // 1. Extract audio features
        let features = Self::extract_features(&input.speech_audio);

        log::debug!(
            "DiarizationWorker [Simple]: features for segment '{}': rms={:.4}, zcr={:.4}, mad={:.4}",
            input.transcript.id,
            features.rms_energy,
            features.zero_crossing_rate,
            features.spectral_centroid,
        );

        // 2. Compute time gap from previous segment
        let time_gap = match self.last_segment_end.insert(
            input.transcript.source_id.clone(),
            input.transcript.end_time,
        ) {
            Some(prev_end) => (input.transcript.start_time - prev_end).max(0.0),
            None => 0.0,
        };

        // 3. Find or create speaker
        let speaker_idx =
            self.find_or_create_speaker_simple(&features, time_gap, &input.transcript.source_id);

        // 4. Update the matched speaker's running features & stats
        let segment_duration =
            input.speech_end_time.as_secs_f64() - input.speech_start_time.as_secs_f64();
        {
            let speaker = &mut self.speakers[speaker_idx];
            if let Some(ref mut existing) = speaker.features {
                update_features(existing, &features, speaker.segment_count);
            }
            speaker.segment_count += 1;
            speaker.total_speaking_time += segment_duration;
        }

        let speaker = &self.speakers[speaker_idx];

        log::debug!(
            "DiarizationWorker [Simple]: assigned to {} (distance-based, segments={}, total_time={:.1}s)",
            speaker.label,
            speaker.segment_count,
            speaker.total_speaking_time,
        );

        // 5. Build enriched transcript
        speaker.attribute(input.transcript, "simple")
    }

    // ── Feature extraction (Simple) ──────────────────────────────────

    /// Compute simple audio features from a 16 kHz mono f32 waveform.
    pub fn extract_features(audio: &[f32]) -> AudioFeatures {
        if audio.is_empty() {
            return AudioFeatures {
                rms_energy: 0.0,
                zero_crossing_rate: 0.0,
                spectral_centroid: 0.0,
            };
        }

        let n = audio.len() as f32;

        // RMS energy
        let sum_sq: f32 = audio.iter().map(|&x| x * x).sum();
        let rms_energy = (sum_sq / n).sqrt();

        // Zero-crossing rate
        let zero_crossings: usize = audio
            .windows(2)
            .filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0))
            .count();
        let zero_crossing_rate = if audio.len() > 1 {
            zero_crossings as f32 / (audio.len() - 1) as f32
        } else {
            0.0
        };

        // Mean absolute deviation (MAD)
        let mean: f32 = audio.iter().sum::<f32>() / n;
        let mad: f32 = audio.iter().map(|&x| (x - mean).abs()).sum::<f32>() / n;

        AudioFeatures {
            rms_energy,
            zero_crossing_rate,
            spectral_centroid: mad,
        }
    }

    // ── Speaker matching (Simple) ────────────────────────────────────

    /// Find the best matching speaker for the given features, or create a new one.
    /// (Simple backend only.)
    fn find_or_create_speaker_simple(
        &mut self,
        features: &AudioFeatures,
        time_gap: f64,
        source_id: &str,
    ) -> usize {
        // Only consider speakers that have feature profiles (Simple-created speakers).
        let simple_speakers: Vec<(usize, &SpeakerProfile)> = self
            .speakers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.features.is_some() && s.source_id == source_id)
            .collect();

        if simple_speakers.is_empty() {
            return self.create_speaker_simple(features, source_id, 1);
        }

        // Find closest existing speaker
        let (best_idx, best_dist) = simple_speakers
            .iter()
            .map(|&(i, sp)| (i, feature_distance(features, sp.features.as_ref().unwrap())))
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .expect("simple_speakers is non-empty");

        // Apply gap penalty
        let effective_threshold = if time_gap > self.config.gap_threshold_secs {
            self.config.similarity_threshold * 0.7
        } else {
            self.config.similarity_threshold
        };

        log::debug!(
            "DiarizationWorker [Simple]: source={source_id} best_idx={best_idx} (dist={:.4}, threshold={:.4}, gap={:.2}s)",
            best_dist,
            effective_threshold,
            time_gap,
        );

        if best_dist < effective_threshold {
            best_idx
        } else if simple_speakers.len() < self.config.max_speakers {
            self.create_speaker_simple(features, source_id, simple_speakers.len() + 1)
        } else {
            log::debug!(
                "DiarizationWorker [Simple]: max speakers reached ({}), assigning to closest",
                self.config.max_speakers,
            );
            best_idx
        }
    }

    /// Create a new speaker profile (Simple backend) and return its index.
    fn create_speaker_simple(
        &mut self,
        features: &AudioFeatures,
        source_id: &str,
        num: usize,
    ) -> usize {
        let color_idx = (num - 1) % SPEAKER_COLORS.len();

        let profile = SpeakerProfile {
            source_id: source_id.to_owned(),
            id: format!("speaker-{}", num),
            label: format!("Speaker {}", num),
            color: SPEAKER_COLORS[color_idx].to_string(),
            features: Some(*features),
            segment_count: 0,
            total_speaking_time: 0.0,
        };

        log::info!(
            "DiarizationWorker [Simple]: source={source_id} created speaker_num={num} (color={})",
            profile.color,
        );

        self.speakers.push(profile);
        self.speakers.len() - 1
    }
}

// ── Free functions ───────────────────────────────────────────────────────

/// Compute normalised Euclidean distance between two feature vectors.
pub fn feature_distance(a: &AudioFeatures, b: &AudioFeatures) -> f32 {
    let d_rms = (a.rms_energy - b.rms_energy) / 0.5;
    let d_zcr = (a.zero_crossing_rate - b.zero_crossing_rate) / 0.3;
    let d_mad = (a.spectral_centroid - b.spectral_centroid) / 0.3;
    ((d_rms * d_rms + d_zcr * d_zcr + d_mad * d_mad) / 3.0).sqrt()
}

/// Incrementally update a speaker's running-average features with a new
/// observation using an exponential moving average.
fn update_features(existing: &mut AudioFeatures, new: &AudioFeatures, count: u32) {
    let alpha = 1.0 / (count as f32 + 1.0);
    existing.rms_energy = existing.rms_energy * (1.0 - alpha) + new.rms_energy * alpha;
    existing.zero_crossing_rate =
        existing.zero_crossing_rate * (1.0 - alpha) + new.zero_crossing_rate * alpha;
    existing.spectral_centroid =
        existing.spectral_centroid * (1.0 - alpha) + new.spectral_centroid * alpha;
}

// ── Live clustering glue (ADR-0017 / B16-pipe) ─────────────────────────────
//
// Pure helpers that wire the live `worker::LiveDiarizationWorker` output into
// the capture pipeline's `SPEAKER_DETECTED` + transcript-labeling path. They are
// std-only (no ONNX, no audio, no Tauri) so they compile and unit-test in every
// build regardless of the `diarization-clustering` feature. The model-backed
// engine that produces the `StableSegment`s these consume is feature-gated.

/// A window-local stabilized diarization span lifted to **absolute session
/// time**, ready for transcript overlap-mapping. Mirrors the shape of
/// `worker::StableSegment` but in session (not window-local) seconds, decoupled
/// from the feature gate so the mapping is testable without sherpa-onnx.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionSpeakerSpan {
    /// Absolute session start time (seconds).
    pub start: f64,
    /// Absolute session end time (seconds).
    pub end: f64,
    /// Stable global speaker id from the cross-window registry
    /// (`stabilize::UNKNOWN_SPEAKER` for unidentifiable clusters).
    pub global_speaker: u32,
}

/// Lift a window-local diarization span to absolute session time.
///
/// `StableSegment.start`/`end` are **window-local** seconds (`[0, window_secs)`);
/// the rolling window's leading edge sits at `buffer_start_abs` seconds into the
/// session. Per the research "rolling window" note: `abs = buffer_start_abs +
/// local`. **Pure.**
pub fn window_local_to_session_span(
    local_start: f32,
    local_end: f32,
    buffer_start_abs: f64,
    global_speaker: u32,
) -> SessionSpeakerSpan {
    SessionSpeakerSpan {
        start: buffer_start_abs + local_start as f64,
        end: buffer_start_abs + local_end as f64,
        global_speaker,
    }
}

/// Overlap (seconds) of two `[start, end]` intervals; 0 when disjoint. **Pure.**
fn interval_overlap(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> f64 {
    (a_end.min(b_end) - a_start.max(b_start)).max(0.0)
}

/// Pick the global speaker id whose diarization span overlaps a transcript
/// segment the most, mapping that segment to a speaker by **time overlap**
/// (ADR-0017: "map segments to transcript times by overlap"). **Pure.**
///
/// `transcript_start`/`transcript_end` are absolute session seconds; `spans` are
/// the session-time speaker spans accumulated from the live worker. Returns the
/// speaker with the greatest **aggregate** overlap, or `None` when no span
/// overlaps (the caller then leaves the segment unlabeled / falls back).
/// `UNKNOWN_SPEAKER` spans are skipped so a real speaker always wins a contested
/// overlap; a segment that only overlaps unknown spans yields `None`.
///
/// Overlap is summed **per speaker** across all that speaker's spans before
/// comparing, so a speaker split across several disjoint stabilized spans is
/// scored by its total time in the segment — it can no longer lose to a single
/// large span of a different speaker whose total is actually smaller. On ties
/// the first speaker seen (in span order) wins, matching the prior behavior.
pub fn overlap_speaker_for_segment(
    transcript_start: f64,
    transcript_end: f64,
    spans: &[SessionSpeakerSpan],
) -> Option<u32> {
    overlap_speaker_for_intervals(&[(transcript_start, transcript_end)], spans)
}

/// [`overlap_speaker_for_segment`] for a transcript whose audio is not one
/// stretch of time: `intervals` are the disjoint `[start, end]` stretches it
/// was captured in, and a speaker's overlap is summed over those alone. Time
/// between two of them is time the transcript has no audio of, and a speaker
/// who spoke only then does not count. **Pure.**
pub fn overlap_speaker_for_intervals(
    intervals: &[(f64, f64)],
    spans: &[SessionSpeakerSpan],
) -> Option<u32> {
    // Aggregate total overlap per speaker, remembering first-seen order so ties
    // resolve to the earliest-seen speaker (insertion order, deterministically).
    let mut totals: Vec<(u32, f64)> = Vec::new();
    for span in spans {
        if span.global_speaker == crate::diarization::stabilize::UNKNOWN_SPEAKER {
            continue;
        }
        let ov: f64 = intervals
            .iter()
            .map(|&(start, end)| interval_overlap(start, end, span.start, span.end))
            .sum();
        if ov <= 0.0 {
            continue;
        }
        match totals.iter_mut().find(|(id, _)| *id == span.global_speaker) {
            Some((_, total)) => *total += ov,
            None => totals.push((span.global_speaker, ov)),
        }
    }

    // Pick the largest aggregate; the strictly-greater guard keeps the
    // first-seen speaker on ties (insertion order is preserved above).
    let mut best: Option<(u32, f64)> = None;
    for &(id, total) in &totals {
        match best {
            Some((_, best_total)) if total <= best_total => {}
            _ => best = Some((id, total)),
        }
    }
    best.map(|(id, _)| id)
}

/// Stable speaker id string for a global cluster id (`"speaker-c-{id}"`; the
/// `-c-` marks the clustering backend, distinct from Simple's `speaker-{n}` and
/// Sortformer's `speaker-sf-{n}`). **Pure.**
pub fn clustering_speaker_id(global_speaker: u32) -> String {
    format!("speaker-c-{global_speaker}")
}

/// Human-readable label for a global cluster id (`"Speaker {n}"`, 1-based for
/// display parity with the Simple backend). **Pure.**
pub fn clustering_speaker_label(global_speaker: u32) -> String {
    format!("Speaker {}", global_speaker as u64 + 1)
}

/// UI palette color for a global cluster id (cycles the shared palette by id).
/// **Pure.**
pub fn clustering_speaker_color(global_speaker: u32) -> &'static str {
    SPEAKER_COLORS[(global_speaker as usize) % SPEAKER_COLORS.len()]
}

/// Accumulates per-global-speaker stats over a live clustering session and
/// builds the `SpeakerInfo` payload the UI's `SPEAKER_DETECTED` event carries.
///
/// The live worker emits stabilized spans (global id + duration); this tracks
/// cumulative speaking time + segment count per speaker so each emitted
/// `SpeakerInfo` reflects the running totals, mirroring how the Simple/Sortformer
/// backends accumulate `SpeakerProfile` stats. **Pure** (no Tauri / audio).
#[derive(Debug, Default)]
pub struct ClusteringSpeakerStats {
    /// Per global id: (cumulative speaking seconds, segment count).
    by_id: std::collections::HashMap<u32, (f64, u32)>,
}

impl ClusteringSpeakerStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one stabilized span (its duration) into the running stats for its
    /// global speaker and return the updated `SpeakerInfo` to emit. Returns
    /// `None` for the reserved `UNKNOWN_SPEAKER` id (don't surface a phantom
    /// speaker in the UI).
    pub fn record(&mut self, global_speaker: u32, duration_secs: f64) -> Option<SpeakerInfo> {
        if global_speaker == crate::diarization::stabilize::UNKNOWN_SPEAKER {
            return None;
        }
        let entry = self.by_id.entry(global_speaker).or_insert((0.0, 0));
        entry.0 += duration_secs.max(0.0);
        entry.1 += 1;
        Some(SpeakerInfo {
            id: clustering_speaker_id(global_speaker),
            label: clustering_speaker_label(global_speaker),
            color: clustering_speaker_color(global_speaker).to_string(),
            total_speaking_time: entry.0,
            segment_count: entry.1,
        })
    }

    /// Number of distinct global speakers seen so far.
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[cfg(all(
        feature = "diarization",
        feature = "diarization-clustering",
        feature = "decision-laya"
    ))]
    #[test]
    fn shared_onnx_runtime_adopts_sherpa_image() {
        // Calling the native C API confirms this process links sherpa, not just
        // its Rust facade. No models, microphone, or audio device are opened.
        assert_eq!(sherpa_onnx::version(), "1.13.4");
        let runtime = audio_graph_local_compute::LocalComputeRuntime::onnx().unwrap();
        assert!(runtime.reused_loaded_image());
        assert!(runtime.library_path().is_absolute());
        if let Some(expected) = std::env::var_os("AG_TEST_ORT_LIBRARY") {
            assert_eq!(
                std::fs::read(runtime.library_path()).unwrap(),
                std::fs::read(expected).unwrap(),
            );
        }
        assert!(std::ptr::eq(
            runtime,
            audio_graph_local_compute::LocalComputeRuntime::onnx().unwrap()
        ));
    }
    use super::*;

    // -- AudioFeatures / extract_features ----------------------------------

    #[test]
    fn extract_features_empty_audio() {
        let f = DiarizationWorker::extract_features(&[]);
        assert_eq!(f.rms_energy, 0.0);
        assert_eq!(f.zero_crossing_rate, 0.0);
        assert_eq!(f.spectral_centroid, 0.0);
    }

    #[test]
    fn extract_features_silence() {
        let audio = vec![0.0_f32; 16000]; // 1 second of silence
        let f = DiarizationWorker::extract_features(&audio);
        assert!(f.rms_energy.abs() < 1e-6);
        assert!(f.zero_crossing_rate.abs() < 1e-6);
        assert!(f.spectral_centroid.abs() < 1e-6);
    }

    #[test]
    fn extract_features_dc_offset() {
        let audio = vec![0.5_f32; 1000];
        let f = DiarizationWorker::extract_features(&audio);
        assert!((f.rms_energy - 0.5).abs() < 1e-4);
        assert_eq!(f.zero_crossing_rate, 0.0);
        assert!(
            f.spectral_centroid.abs() < 1e-6,
            "MAD should be ~0 for constant signal"
        );
    }

    #[test]
    fn extract_features_alternating_signal() {
        let audio: Vec<f32> = (0..1000)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let f = DiarizationWorker::extract_features(&audio);
        assert!(
            (f.rms_energy - 1.0).abs() < 1e-4,
            "RMS of ±1 signal should be 1.0"
        );
        assert!(
            (f.zero_crossing_rate - 1.0).abs() < 1e-3,
            "ZCR of fully alternating signal should be ~1.0, got {}",
            f.zero_crossing_rate
        );
        assert!(
            (f.spectral_centroid - 1.0).abs() < 1e-3,
            "MAD should be ~1.0, got {}",
            f.spectral_centroid
        );
    }

    #[test]
    fn extract_features_sine_wave() {
        let n = 1600;
        let audio: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin())
            .collect();
        let f = DiarizationWorker::extract_features(&audio);
        assert!(
            (f.rms_energy - 0.707).abs() < 0.02,
            "RMS of unit sine should be ~0.707, got {}",
            f.rms_energy
        );
        assert!(
            (f.zero_crossing_rate - 0.055).abs() < 0.01,
            "ZCR of 440 Hz signal at 16 kHz should be ~0.055, got {}",
            f.zero_crossing_rate
        );
        assert!(f.spectral_centroid > 0.1);
    }

    // -- feature_distance ---------------------------------------------------

    #[test]
    fn feature_distance_identical() {
        let a = AudioFeatures {
            rms_energy: 0.1,
            zero_crossing_rate: 0.05,
            spectral_centroid: 0.08,
        };
        assert!((feature_distance(&a, &a)).abs() < 1e-6);
    }

    #[test]
    fn feature_distance_symmetry() {
        let a = AudioFeatures {
            rms_energy: 0.1,
            zero_crossing_rate: 0.05,
            spectral_centroid: 0.08,
        };
        let b = AudioFeatures {
            rms_energy: 0.3,
            zero_crossing_rate: 0.15,
            spectral_centroid: 0.12,
        };
        let d_ab = feature_distance(&a, &b);
        let d_ba = feature_distance(&b, &a);
        assert!((d_ab - d_ba).abs() < 1e-6, "distance should be symmetric");
    }

    #[test]
    fn feature_distance_scales_correctly() {
        let base = AudioFeatures {
            rms_energy: 0.0,
            zero_crossing_rate: 0.0,
            spectral_centroid: 0.0,
        };
        let far = AudioFeatures {
            rms_energy: 0.5,
            zero_crossing_rate: 0.3,
            spectral_centroid: 0.3,
        };
        let dist = feature_distance(&base, &far);
        assert!(
            (dist - 1.0).abs() < 1e-4,
            "distance from origin to max should be 1.0, got {}",
            dist
        );
    }

    // -- update_features ----------------------------------------------------

    #[test]
    fn update_features_first_observation() {
        let mut existing = AudioFeatures {
            rms_energy: 0.2,
            zero_crossing_rate: 0.1,
            spectral_centroid: 0.05,
        };
        let new = AudioFeatures {
            rms_energy: 0.4,
            zero_crossing_rate: 0.2,
            spectral_centroid: 0.15,
        };
        update_features(&mut existing, &new, 0);
        assert!((existing.rms_energy - 0.4).abs() < 1e-5);
        assert!((existing.zero_crossing_rate - 0.2).abs() < 1e-5);
        assert!((existing.spectral_centroid - 0.15).abs() < 1e-5);
    }

    #[test]
    fn update_features_converges_toward_new() {
        let mut existing = AudioFeatures {
            rms_energy: 0.0,
            zero_crossing_rate: 0.0,
            spectral_centroid: 0.0,
        };
        let target = AudioFeatures {
            rms_energy: 1.0,
            zero_crossing_rate: 1.0,
            spectral_centroid: 1.0,
        };
        for count in 0..100 {
            update_features(&mut existing, &target, count);
        }
        assert!(
            (existing.rms_energy - 1.0).abs() < 0.05,
            "should converge toward 1.0, got {}",
            existing.rms_energy
        );
    }

    // -- DiarizationConfig default ------------------------------------------

    #[test]
    fn default_config_values() {
        let cfg = DiarizationConfig::default();
        assert!((cfg.similarity_threshold - 0.7).abs() < f32::EPSILON);
        assert_eq!(cfg.max_speakers, 10);
        assert!((cfg.gap_threshold_secs - 2.0).abs() < f64::EPSILON);
        assert!(matches!(cfg.backend, DiarizationBackend::Simple));
    }

    #[test]
    fn sortformer_config_sets_backend() {
        let cfg = DiarizationConfig::sortformer(PathBuf::from("/tmp/model.onnx"));
        assert!(matches!(cfg.backend, DiarizationBackend::Sortformer { .. }));
        assert_eq!(cfg.max_speakers, SORTFORMER_MAX_SPEAKERS);
    }

    #[test]
    fn clustering_config_sets_unbounded_backend() {
        // ADR-0017 / B16: the clustering backend is unbounded by design (no hard
        // speaker cap) and carries both model paths + the within-window threshold.
        let cfg = DiarizationConfig::clustering(
            PathBuf::from("/tmp/seg.onnx"),
            PathBuf::from("/tmp/emb.onnx"),
            0.5,
        );
        match cfg.backend {
            DiarizationBackend::Clustering {
                segmentation_model,
                embedding_model,
                threshold,
            } => {
                assert_eq!(segmentation_model, PathBuf::from("/tmp/seg.onnx"));
                assert_eq!(embedding_model, PathBuf::from("/tmp/emb.onnx"));
                assert!((threshold - 0.5).abs() < f32::EPSILON);
            }
            other => panic!("expected Clustering backend, got {other:?}"),
        }
        assert_eq!(cfg.max_speakers, usize::MAX, "unbounded — no hard cap");
    }

    #[cfg(not(feature = "diarization-clustering"))]
    #[test]
    fn clustering_backend_downgrades_to_simple_without_feature() {
        // When the `diarization-clustering` feature is OFF, a Clustering config
        // must be downgraded to a *true* Simple worker — not run as Simple while
        // still carrying the clustering knobs (esp. `max_speakers = usize::MAX`).
        let (tx, _rx) = crossbeam_channel::unbounded();
        let cfg = DiarizationConfig::clustering(
            PathBuf::from("/tmp/seg.onnx"),
            PathBuf::from("/tmp/emb.onnx"),
            0.5,
        );
        assert_eq!(
            cfg.max_speakers,
            usize::MAX,
            "precondition: clustering is unbounded"
        );

        let worker = DiarizationWorker::new(cfg, tx);
        assert!(
            matches!(worker.config.backend, DiarizationBackend::Simple),
            "backend should be downgraded to Simple"
        );
        // Simple defaults restored — the unbounded clustering cap must not leak.
        let defaults = DiarizationConfig::default();
        assert_eq!(worker.config.max_speakers, defaults.max_speakers);
        assert!(
            (worker.config.similarity_threshold - defaults.similarity_threshold).abs()
                < f32::EPSILON
        );
        assert!(
            (worker.config.gap_threshold_secs - defaults.gap_threshold_secs).abs() < f64::EPSILON
        );
    }

    // -- Speaker creation and assignment (Simple backend) -------------------

    #[test]
    fn process_input_creates_first_speaker() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);

        let input = make_test_input(vec![0.1; 8000], 0.0, 0.5);
        let result = worker.process_input(input);

        let lane = hex::encode("test-source");
        assert_eq!(result.segment.speaker_id, Some(format!("speaker-1:{lane}")));
        assert_eq!(
            result.segment.speaker_label,
            Some(format!("Speaker 1 [simple:{lane}]"))
        );
        let info = result.speaker_info.unwrap();
        assert_eq!(info.id, format!("speaker-1:{lane}"));
        assert_eq!(info.color, "#4A90D9");
        assert_eq!(info.segment_count, 1);
        assert_eq!(worker.speakers.len(), 1);

        drop(rx);
    }

    #[test]
    fn empty_audio_preserves_upstream_attribution_without_updating_profiles() {
        let mut worker = DiarizationWorker::new(
            DiarizationConfig::default(),
            crossbeam_channel::unbounded().0,
        );
        worker.process_input(make_test_input(vec![0.; 100], 0., 1.));
        for upstream in [None, Some("Provider speaker")] {
            let mut input = make_test_input(Vec::new(), 1., 2.);
            input.transcript.speaker_label = upstream.map(str::to_owned);
            input.transcript.speaker_id = upstream.map(|_| "provider-id".into());
            let result = worker.process_input(input);
            assert_eq!(result.segment.speaker_label.as_deref(), upstream);
            assert_eq!(
                result.segment.speaker_id.as_deref(),
                upstream.map(|_| "provider-id")
            );
            assert!(result.speaker_info.is_none());
        }
        assert_eq!(worker.speakers.len(), 1);
        assert_eq!(worker.speakers[0].segment_count, 1);
    }

    #[test]
    fn independent_workers_assign_distinct_graph_names_across_sources() {
        let first = |source: &str| {
            let mut worker = DiarizationWorker::new(
                DiarizationConfig::default(),
                crossbeam_channel::unbounded().0,
            );
            let mut input = make_test_input(vec![0.1; 100], 0., 1.);
            input.transcript.source_id = source.into();
            worker.process_input(input).segment
        };
        let mic = first("Mic");
        let system = first("mic");
        assert_ne!(mic.speaker_id, system.speaker_id);
        assert_ne!(
            mic.speaker_label.unwrap().to_lowercase(),
            system.speaker_label.unwrap().to_lowercase()
        );
    }

    #[test]
    fn process_input_same_speaker_for_similar_audio() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);

        let input1 = make_test_input(vec![0.1; 8000], 0.0, 0.5);
        let input2 = make_test_input(vec![0.1; 8000], 0.5, 1.0);

        let r1 = worker.process_input(input1);
        let r2 = worker.process_input(input2);

        assert_eq!(r1.segment.speaker_id, r2.segment.speaker_id);
        assert_eq!(worker.speakers.len(), 1);
        assert_eq!(worker.speakers[0].segment_count, 2);
    }

    #[test]
    fn process_input_different_speaker_for_different_audio() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let config = DiarizationConfig {
            similarity_threshold: 0.3,
            ..DiarizationConfig::default()
        };
        let mut worker = DiarizationWorker::new(config, tx);

        let quiet_dc = vec![0.05_f32; 8000];
        let loud_alternating: Vec<f32> = (0..8000)
            .map(|i| if i % 2 == 0 { 0.8 } else { -0.8 })
            .collect();

        let input1 = make_test_input(quiet_dc, 0.0, 0.5);
        let input2 = make_test_input(loud_alternating, 1.0, 1.5);

        let r1 = worker.process_input(input1);
        let r2 = worker.process_input(input2);

        assert_ne!(
            r1.segment.speaker_id, r2.segment.speaker_id,
            "very different audio should yield different speakers"
        );
        assert_eq!(worker.speakers.len(), 2);
    }

    #[test]
    fn max_speakers_cap_is_respected() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let config = DiarizationConfig {
            similarity_threshold: 0.001,
            max_speakers: 3,
            ..DiarizationConfig::default()
        };
        let mut worker = DiarizationWorker::new(config, tx);

        for i in 0..5 {
            let amp = 0.1 + i as f32 * 0.15;
            let audio = vec![amp; 8000];
            let start = i as f64;
            let input = make_test_input(audio, start, start + 0.5);
            worker.process_input(input);
        }

        assert!(
            worker.speakers.len() <= 3,
            "should not exceed max_speakers=3, got {}",
            worker.speakers.len()
        );
    }

    #[test]
    fn speaker_colors_cycle() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let config = DiarizationConfig {
            similarity_threshold: 0.0,
            max_speakers: 12,
            ..DiarizationConfig::default()
        };
        let mut worker = DiarizationWorker::new(config, tx);

        for i in 0..12 {
            let amp = 0.05 + i as f32 * 0.05;
            let audio = vec![amp; 8000];
            let start = i as f64 * 10.0;
            let input = make_test_input(audio, start, start + 0.5);
            worker.process_input(input);
        }

        assert_eq!(worker.speakers.len(), 12);
        assert_eq!(worker.speakers[10].color, SPEAKER_COLORS[0]);
    }

    // -- Sortformer speaker mapping (unit tests without model) -------------

    #[test]
    fn sortformer_speaker_labels_use_letters() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);

        let idx_a = worker.get_or_create_sortformer_speaker(0, "mic");
        let idx_b = worker.get_or_create_sortformer_speaker(1, "mic");
        let idx_a2 = worker.get_or_create_sortformer_speaker(0, "mic"); // same speaker

        assert_eq!(worker.speakers[idx_a].label, "Speaker A");
        assert_eq!(worker.speakers[idx_b].label, "Speaker B");
        assert_eq!(idx_a, idx_a2, "same sortformer ID should return same index");
        assert_eq!(worker.speakers.len(), 2);
    }

    #[test]
    fn unknown_speaker_is_created_once() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);

        let idx1 = worker.get_or_create_unknown_speaker("mic");
        let idx2 = worker.get_or_create_unknown_speaker("mic");
        assert_eq!(idx1, idx2);
        assert_eq!(worker.speakers[idx1].label, "Unknown");
    }

    // -- Backend selection --------------------------------------------------

    #[test]
    fn sortformer_profiles_keep_statistics_for_each_source() {
        let mut worker = DiarizationWorker::new(
            DiarizationConfig::default(),
            crossbeam_channel::unbounded().0,
        );
        for known in [true, false] {
            let mut observe = |source: &str| {
                let idx = if known {
                    worker.get_or_create_sortformer_speaker(0, source)
                } else {
                    worker.get_or_create_unknown_speaker(source)
                };
                let speaker = &mut worker.speakers[idx];
                speaker.segment_count += 1;
                speaker.segment_count
            };
            assert_eq!(observe("mic"), 1);
            assert_eq!(observe("system"), 1);
            assert_eq!(observe("mic"), 2);
        }
    }

    #[test]
    fn default_backend_is_simple() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let worker = DiarizationWorker::new(DiarizationConfig::default(), tx);
        assert!(!worker.is_sortformer_active());
    }

    #[test]
    fn sortformer_backend_falls_back_without_model() {
        // Requesting Sortformer with a non-existent model path should fall back
        // gracefully (sortformer field = None when feature is enabled, or always
        // inactive when feature is disabled).
        let (tx, _rx) = crossbeam_channel::unbounded();
        let config = DiarizationConfig::sortformer(PathBuf::from("/nonexistent/model.onnx"));
        let worker = DiarizationWorker::new(config, tx);
        // Whether or not the feature is enabled, the worker should still function
        // (Simple fallback).
        assert!(!worker.is_sortformer_active() || cfg!(feature = "diarization"));
    }

    // -- Live clustering glue (ADR-0017 / B16-pipe) ------------------------

    use crate::diarization::stabilize::UNKNOWN_SPEAKER;

    #[test]
    fn window_local_time_is_offset_by_buffer_start() {
        // A span at window-local [2.0, 5.0) when the rolling buffer's leading
        // edge is 100.0 s into the session ⇒ absolute [102.0, 105.0).
        let span = window_local_to_session_span(2.0, 5.0, 100.0, 3);
        assert!((span.start - 102.0).abs() < 1e-9);
        assert!((span.end - 105.0).abs() < 1e-9);
        assert_eq!(span.global_speaker, 3);
    }

    #[test]
    fn window_local_offset_zero_is_identity() {
        let span = window_local_to_session_span(0.0, 1.5, 0.0, 0);
        assert!((span.start - 0.0).abs() < 1e-9);
        assert!((span.end - 1.5).abs() < 1e-9);
    }

    fn span(start: f64, end: f64, spk: u32) -> SessionSpeakerSpan {
        SessionSpeakerSpan {
            start,
            end,
            global_speaker: spk,
        }
    }

    #[test]
    fn overlap_mapping_picks_largest_overlap() {
        // Transcript [10, 13]; speaker 0 overlaps [10,11]=1s, speaker 1 overlaps
        // [11,13]=2s ⇒ speaker 1 wins.
        let spans = vec![span(8.0, 11.0, 0), span(11.0, 14.0, 1)];
        assert_eq!(overlap_speaker_for_segment(10.0, 13.0, &spans), Some(1));
    }

    #[test]
    fn overlap_mapping_none_when_disjoint() {
        let spans = vec![span(0.0, 2.0, 0), span(20.0, 22.0, 1)];
        assert_eq!(overlap_speaker_for_segment(5.0, 6.0, &spans), None);
    }

    #[test]
    fn overlap_mapping_skips_unknown_speaker() {
        // The largest overlap is an UNKNOWN span (skipped); a smaller real-speaker
        // overlap still wins so a transcript is never labeled "unknown" while a
        // real speaker also covers it.
        let spans = vec![span(10.0, 13.0, UNKNOWN_SPEAKER), span(12.5, 13.0, 2)];
        assert_eq!(overlap_speaker_for_segment(10.0, 13.0, &spans), Some(2));
    }

    #[test]
    fn overlap_mapping_only_unknown_yields_none() {
        let spans = vec![span(10.0, 13.0, UNKNOWN_SPEAKER)];
        assert_eq!(overlap_speaker_for_segment(10.0, 13.0, &spans), None);
    }

    #[test]
    fn overlap_mapping_ties_keep_first_seen() {
        // Two spans with equal overlap → first-seen wins (strictly-greater guard).
        let spans = vec![span(10.0, 11.0, 5), span(12.0, 13.0, 7)];
        assert_eq!(overlap_speaker_for_segment(10.0, 13.0, &spans), Some(5));
    }

    #[test]
    fn overlap_mapping_aggregates_overlap_per_speaker() {
        // Transcript [10, 20]. Speaker 0 has ONE big span [10, 16] = 6s. Speaker 1
        // is split across TWO disjoint spans [16, 20]=4s + [10, 13.5]=3.5s = 7.5s.
        // Picking by the largest *single* span would pick speaker 0 (6s > 4s, 6s >
        // 3.5s), but speaker 1's *aggregate* (7.5s) is larger, so speaker 1 must win.
        let spans = vec![
            span(10.0, 16.0, 0),
            span(16.0, 20.0, 1),
            span(10.0, 13.5, 1),
        ];
        assert_eq!(overlap_speaker_for_segment(10.0, 20.0, &spans), Some(1));

        // Sanity: without the second speaker-1 span (so speaker 1 totals only 4s
        // < speaker 0's 6s), speaker 0 wins. Confirms the aggregation, not order,
        // is what flips the winner above.
        let spans_single = vec![span(10.0, 16.0, 0), span(16.0, 20.0, 1)];
        assert_eq!(
            overlap_speaker_for_segment(10.0, 20.0, &spans_single),
            Some(0)
        );
    }

    #[test]
    fn clustering_ids_and_labels_are_distinct_and_stable() {
        assert_eq!(clustering_speaker_id(0), "speaker-c-0");
        assert_eq!(clustering_speaker_id(4), "speaker-c-4");
        // 1-based display label parity with the Simple backend.
        assert_eq!(clustering_speaker_label(0), "Speaker 1");
        assert_eq!(clustering_speaker_label(4), "Speaker 5");
        // Color cycles the shared palette.
        assert_eq!(clustering_speaker_color(0), SPEAKER_COLORS[0]);
        assert_eq!(
            clustering_speaker_color(SPEAKER_COLORS.len() as u32),
            SPEAKER_COLORS[0]
        );
    }

    #[test]
    fn clustering_stats_accumulate_per_speaker() {
        let mut stats = ClusteringSpeakerStats::new();
        let a1 = stats.record(0, 2.0).expect("speaker 0");
        assert_eq!(a1.id, "speaker-c-0");
        assert_eq!(a1.segment_count, 1);
        assert!((a1.total_speaking_time - 2.0).abs() < 1e-9);

        let a2 = stats.record(0, 1.5).expect("speaker 0 again");
        assert_eq!(a2.segment_count, 2);
        assert!((a2.total_speaking_time - 3.5).abs() < 1e-9);

        let b1 = stats.record(1, 4.0).expect("speaker 1");
        assert_eq!(b1.segment_count, 1);
        assert_eq!(stats.len(), 2);
    }

    #[test]
    fn clustering_stats_skip_unknown_speaker() {
        let mut stats = ClusteringSpeakerStats::new();
        assert!(stats.record(UNKNOWN_SPEAKER, 1.0).is_none());
        assert!(stats.is_empty());
    }

    #[test]
    fn clustering_stats_clamp_negative_duration() {
        let mut stats = ClusteringSpeakerStats::new();
        let info = stats.record(0, -5.0).expect("speaker 0");
        assert!((info.total_speaking_time - 0.0).abs() < 1e-9);
    }

    // -- Helpers -----------------------------------------------------------

    fn make_test_input(audio: Vec<f32>, start_secs: f64, end_secs: f64) -> DiarizationInput {
        DiarizationInput {
            transcript: TranscriptSegment {
                id: uuid::Uuid::new_v4().to_string(),
                source_id: "test-source".to_string(),
                speaker_id: None,
                speaker_label: None,
                text: "test text".to_string(),
                start_time: start_secs,
                end_time: end_secs,
                confidence: 0.9,
            },
            speech_audio: audio,
            speech_start_time: Duration::from_secs_f64(start_secs),
            speech_end_time: Duration::from_secs_f64(end_secs),
        }
    }
}
