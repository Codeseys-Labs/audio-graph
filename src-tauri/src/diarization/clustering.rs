//! Pyannote segmentation and speaker embeddings via sherpa-onnx, with
//! Rust-native anonymous speaker clustering (ADR-0017).
//!
//! Sherpa 1.13.4 exposes segmentation only through OfflineSpeakerDiarization.
//! Its single-model-window path returns the local powerset labels without
//! invoking FastClustering. The managed pyannote segmentation-3.0 model has a
//! 10 s window; we feed exactly that size, embed each local speaker, and
//! cluster across windows ourselves.

/// One diarized span: `[start, end]` seconds attributed to a cluster id.
/// `speaker` is 0-based; the number of distinct ids equals the detected speaker
/// count (which can exceed 4, unlike Sortformer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClusterSegment {
    pub start: f32,
    pub end: f32,
    pub speaker: i32,
}

/// Average-linkage cosine distance cut (smaller ⇒ more speakers).
/// Retain the existing operating point pending meeting-domain calibration #345;
/// the research benchmark's dev thresholds are not production defaults.
pub const DEFAULT_CLUSTERING_THRESHOLD: f32 = 0.5;

/// Sample rate (Hz) the segmentation + embedding models expect. Inputs must be
/// resampled to this mono rate before [`ClusteringDiarizer::diarize`].
pub const CLUSTERING_SAMPLE_RATE: i32 = 16_000;

#[cfg(any(test, feature = "diarization-clustering"))]
pub(crate) fn managed_model_paths(
    models_dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use crate::models::{DIAR_EMB_TITANET_FILENAME, DIAR_SEG_PYANNOTE_DIR, DIAR_SEG_PYANNOTE_FILE};
    (
        crate::storage_roots::model_path(models_dir, DIAR_SEG_PYANNOTE_DIR)
            .join(DIAR_SEG_PYANNOTE_FILE),
        crate::storage_roots::model_path(models_dir, DIAR_EMB_TITANET_FILENAME),
    )
}

#[cfg(any(test, feature = "diarization-clustering"))]
fn append_tile_constraints(
    segments: &[ClusterSegment],
    observations: &[(i32, usize)],
    cannot_link: &mut Vec<(usize, usize)>,
) {
    for (i, &(speaker, a)) in observations.iter().enumerate() {
        for &(other, b) in &observations[i + 1..] {
            if segments.iter().filter(|s| s.speaker == speaker).any(|s| {
                segments
                    .iter()
                    .any(|t| t.speaker == other && s.start < t.end && t.start < s.end)
            }) {
                cannot_link.push((a, b));
            }
        }
    }
}

#[cfg(feature = "diarization-clustering")]
mod imp {
    use super::{CLUSTERING_SAMPLE_RATE, ClusterSegment, append_tile_constraints};
    use crate::diarization::speaker_clusterer::{
        ClustererConfig, cluster_embeddings_with_constraints,
    };
    use crate::diarization::worker::{cluster_sample_ranges, gather_cluster_samples};
    use std::{collections::HashMap, path::Path};

    use sherpa_onnx::{
        OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig,
        OfflineSpeakerSegmentationModelConfig, OfflineSpeakerSegmentationPyannoteModelConfig,
        SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig,
    };

    // Model contract: sherpa-onnx v1.13.4 scripts/pyannote/segmentation/export-onnx.py.
    const MODEL_WINDOW: usize = CLUSTERING_SAMPLE_RATE as usize * 10;
    const CONTEXT: usize = CLUSTERING_SAMPLE_RATE as usize;

    // ONNX ModelProto.metadata_props (field 14) contains StringStringEntryProto
    // messages. Prost skips the graph and weights; no second inference runtime.
    #[derive(prost::Message)]
    struct ModelMetadata {
        #[prost(message, repeated, tag = "14")]
        properties: Vec<ModelProperty>,
    }

    #[derive(prost::Message)]
    struct ModelProperty {
        #[prost(string, tag = "1")]
        key: String,
        #[prost(string, tag = "2")]
        value: String,
    }

    fn check_segmentation_window(path: &Path) -> Result<(), String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read segmentation model: {e}"))?;
        validate_segmentation_window(&bytes)
    }

    fn validate_segmentation_window(bytes: &[u8]) -> Result<(), String> {
        use prost::Message;
        let metadata = ModelMetadata::decode(bytes)
            .map_err(|e| format!("decode segmentation model metadata: {e}"))?;
        let window = metadata
            .properties
            .iter()
            .find(|p| p.key == "window_size")
            .and_then(|p| p.value.parse::<usize>().ok());
        if window != Some(MODEL_WINDOW) {
            return Err(format!(
                "expected a {MODEL_WINDOW}-sample pyannote segmentation window, got {window:?}"
            ));
        }
        Ok(())
    }

    pub struct ClusteringDiarizer {
        segmenter: OfflineSpeakerDiarization,
        embedder: SpeakerEmbeddingExtractor,
        config: ClustererConfig,
    }

    impl ClusteringDiarizer {
        pub fn new(
            segmentation_model: &Path,
            embedding_model: &Path,
            threshold: f32,
        ) -> Result<Self, String> {
            Self::with_config(
                segmentation_model,
                embedding_model,
                ClustererConfig {
                    distance_threshold: threshold,
                    ..Default::default()
                },
            )
        }

        /// Configure AHC for bounded live windows or NME-SC for offline refinement.
        /// The segmentation model must be the managed 10 s pyannote-3.0 export.
        pub fn with_config(
            segmentation_model: &Path,
            embedding_model: &Path,
            config: ClustererConfig,
        ) -> Result<Self, String> {
            for (label, p) in [
                ("segmentation", segmentation_model),
                ("embedding", embedding_model),
            ] {
                if !p.exists() {
                    return Err(format!(
                        "diarization {label} model not found at {}",
                        p.display()
                    ));
                }
            }
            check_segmentation_window(segmentation_model)?;
            audio_graph_local_compute::LocalComputeRuntime::onnx()
                .map_err(|error| format!("{}: {error}", error.diagnostic()))?;
            let embedding = SpeakerEmbeddingExtractorConfig {
                model: Some(embedding_model.display().to_string()),
                ..Default::default()
            };
            let segmenter = OfflineSpeakerDiarization::create(&OfflineSpeakerDiarizationConfig {
                segmentation: OfflineSpeakerSegmentationModelConfig {
                    pyannote: OfflineSpeakerSegmentationPyannoteModelConfig {
                        model: Some(segmentation_model.display().to_string()),
                    },
                    ..Default::default()
                },
                embedding: embedding.clone(),
                // Keep per-tile speaker activity unsmoothed so Sherpa's default
                // 0.5 s gap fill cannot bridge over a brief solo turn by another
                // speaker and erase its exclusive embedding or invent overlap.
                min_duration_off: 0.0,
                ..Default::default()
            })
            .ok_or_else(|| "failed to create pyannote segmentation model".to_string())?;
            let embedder = SpeakerEmbeddingExtractor::create(&embedding)
                .ok_or_else(|| "failed to create speaker embedding extractor".to_string())?;
            Ok(Self {
                segmenter,
                embedder,
                config,
            })
        }

        pub fn sample_rate(&self) -> i32 {
            self.segmenter.sample_rate()
        }

        pub(crate) fn embed(&self, samples: &[f32]) -> Option<Vec<f32>> {
            if samples.is_empty() {
                return None;
            }
            let stream = self.embedder.create_stream()?;
            stream.accept_waveform(CLUSTERING_SAMPLE_RATE, samples);
            stream.input_finished();
            if !self.embedder.is_ready(&stream) {
                return None;
            }
            self.embedder.compute(&stream)
        }

        /// Diarize mono PCM. Overlapping context is used for segmentation and
        /// embeddings, but each tile owns disjoint output time.
        pub fn diarize(&self, samples: &[f32]) -> Result<Vec<ClusterSegment>, String> {
            if self.sample_rate() != CLUSTERING_SAMPLE_RATE {
                return Err(format!(
                    "diarizer expects {CLUSTERING_SAMPLE_RATE} Hz, model reports {}",
                    self.sample_rate()
                ));
            }
            if samples.is_empty() {
                return Ok(Vec::new());
            }
            let sr = CLUSTERING_SAMPLE_RATE as f32;
            let core_size = if samples.len() <= MODEL_WINDOW {
                MODEL_WINDOW
            } else {
                MODEL_WINDOW - 2 * CONTEXT
            };
            let mut embeddings = Vec::new();
            let mut observations = Vec::new();
            let mut cannot_link = Vec::new();
            let mut padded = vec![0.0; MODEL_WINDOW];
            for core_start in (0..samples.len()).step_by(core_size) {
                let core_end = (core_start + core_size).min(samples.len());
                let start = core_start.saturating_sub(CONTEXT);
                let end = (core_end + CONTEXT).min(samples.len());
                let chunk = &samples[start..end];
                padded[..chunk.len()].copy_from_slice(chunk);
                padded[chunk.len()..].fill(0.0);
                let result = self
                    .segmenter
                    .process(&padded)
                    .ok_or_else(|| "pyannote segmentation failed".to_string())?;
                let duration = chunk.len() as f32 / sr;
                let segments: Vec<_> = result
                    .sort_by_start_time()
                    .into_iter()
                    .filter_map(|s| {
                        let start = s.start.max(0.0).min(duration);
                        let end = s.end.min(duration);
                        (end > start).then_some(ClusterSegment {
                            start,
                            end,
                            speaker: s.speaker,
                        })
                    })
                    .collect();
                let core_from = (core_start - start) as f32 / sr;
                let core_to = (core_end - start) as f32 / sr;
                let mut tile_observations = Vec::new();
                for group in
                    cluster_sample_ranges(&segments, CLUSTERING_SAMPLE_RATE as u32, chunk.len())
                {
                    let spans: Vec<_> = segments
                        .iter()
                        .filter(|s| s.speaker == group.local_speaker)
                        .filter_map(|s| {
                            let from = s.start.max(core_from);
                            let to = s.end.min(core_to);
                            (to > from).then_some(ClusterSegment {
                                start: from + start as f32 / sr,
                                end: to + start as f32 / sr,
                                speaker: s.speaker,
                            })
                        })
                        .collect();
                    if spans.is_empty() {
                        continue;
                    }
                    // Use only exclusive speech for clustering evidence. Keep
                    // overlapping output spans even if no clean embedding exists.
                    let ranges = exclusive_ranges(&segments, group.local_speaker, chunk.len());
                    let audio = gather_cluster_samples(chunk, &ranges);
                    embeddings.push(self.embed(&audio).unwrap_or_default());
                    tile_observations.push((group.local_speaker, observations.len()));
                    observations.push(spans);
                }
                append_tile_constraints(&segments, &tile_observations, &mut cannot_link);
            }
            Ok(relabel_observations(
                observations,
                cluster_embeddings_with_constraints(&embeddings, self.config, &cannot_link),
            ))
        }
    }

    fn relabel_observations(
        observations: Vec<Vec<ClusterSegment>>,
        labels: Vec<Option<usize>>,
    ) -> Vec<ClusterSegment> {
        let mut next = labels.iter().flatten().max().map_or(0, |x| x + 1);
        let mut output = Vec::new();
        for (spans, label) in observations.into_iter().zip(labels) {
            // An absent embedding must not merge unrelated local speakers.
            let id = label.unwrap_or_else(|| {
                let id = next;
                next += 1;
                id
            });
            output.extend(spans.into_iter().map(|s| ClusterSegment {
                speaker: id as i32,
                ..s
            }));
        }
        output.sort_by(|a, b| a.speaker.cmp(&b.speaker).then(a.start.total_cmp(&b.start)));
        let mut merged: Vec<ClusterSegment> = Vec::with_capacity(output.len());
        for span in output {
            if let Some(last) = merged.last_mut()
                && last.speaker == span.speaker
                && span.start <= last.end + 1.0 / CLUSTERING_SAMPLE_RATE as f32
            {
                last.end = last.end.max(span.end);
            } else {
                merged.push(span);
            }
        }
        merged.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.speaker.cmp(&b.speaker)));
        let mut canonical = HashMap::new();
        for span in &mut merged {
            let next = canonical.len() as i32;
            span.speaker = *canonical.entry(span.speaker).or_insert(next);
        }
        merged
    }

    fn exclusive_ranges(
        segments: &[ClusterSegment],
        speaker: i32,
        len: usize,
    ) -> Vec<(usize, usize)> {
        let sr = CLUSTERING_SAMPLE_RATE as f32;
        let mut ranges = Vec::new();
        for span in segments.iter().filter(|s| s.speaker == speaker) {
            let mut start = span.start;
            for other in segments
                .iter()
                .filter(|s| s.speaker != speaker && s.end > span.start && s.start < span.end)
            {
                let end = other.start.min(span.end);
                if end > start {
                    ranges.push((
                        (start * sr).round() as usize,
                        ((end * sr).round() as usize).min(len),
                    ));
                }
                start = start.max(other.end);
            }
            if span.end > start {
                ranges.push((
                    (start * sr).round() as usize,
                    ((span.end * sr).round() as usize).min(len),
                ));
            }
        }
        ranges
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use prost::Message;

        fn span(start: f32, end: f32, speaker: i32) -> ClusterSegment {
            ClusterSegment {
                start,
                end,
                speaker,
            }
        }

        #[test]
        fn segmentation_window_contract_rejects_other_models() {
            let metadata = |window: usize| {
                ModelMetadata {
                    properties: vec![ModelProperty {
                        key: "window_size".into(),
                        value: window.to_string(),
                    }],
                }
                .encode_to_vec()
            };
            assert!(validate_segmentation_window(&metadata(MODEL_WINDOW)).is_ok());
            assert!(validate_segmentation_window(&metadata(MODEL_WINDOW / 2)).is_err());
            assert!(validate_segmentation_window(&[]).is_err());
        }

        #[test]
        fn exclusive_samples_exclude_union_of_other_speakers() {
            let spans = [span(0.0, 5.0, 0), span(1.0, 3.0, 1), span(2.0, 4.0, 2)];
            assert_eq!(
                exclusive_ranges(&spans, 0, 80_000),
                vec![(0, 16_000), (64_000, 80_000)]
            );
            assert!(exclusive_ranges(&spans, 1, 80_000).is_empty());
        }

        #[test]
        fn clustered_tiles_stitch_and_unembedded_speakers_do_not_merge() {
            let groups = vec![
                vec![span(0.0, 2.0, 1)],
                vec![span(1.0, 3.0, 0)],
                vec![span(2.0, 5.0, 2)],
                vec![span(4.0, 6.0, 1)],
                vec![span(6.0, 7.0, 1)],
            ];
            let actual = relabel_observations(groups, vec![Some(1), Some(0), Some(1), None, None]);
            assert_eq!(
                actual,
                vec![
                    span(0.0, 5.0, 0),
                    span(1.0, 3.0, 1),
                    span(4.0, 6.0, 2),
                    span(6.0, 7.0, 3)
                ]
            );
        }
    }
}

#[cfg(feature = "diarization-clustering")]
pub use imp::ClusteringDiarizer;

// ---------------------------------------------------------------------------
// Stub when the feature is off — keeps the type referenceable so callers and
// the backend enum compile in every build; construction reports unavailability.
// ---------------------------------------------------------------------------
#[cfg(not(feature = "diarization-clustering"))]
pub struct ClusteringDiarizer;

#[cfg(not(feature = "diarization-clustering"))]
impl ClusteringDiarizer {
    pub fn new(
        _segmentation_model: &std::path::Path,
        _embedding_model: &std::path::Path,
        _threshold: f32,
    ) -> Result<Self, String> {
        Err(
            "clustering diarization is not included in this build (rebuild with \
             the `diarization-clustering` feature)"
                .to_string(),
        )
    }
    pub fn with_config(
        _segmentation_model: &std::path::Path,
        _embedding_model: &std::path::Path,
        _config: super::speaker_clusterer::ClustererConfig,
    ) -> Result<Self, String> {
        Err("clustering diarization is not included in this build".to_string())
    }
    pub fn sample_rate(&self) -> i32 {
        CLUSTERING_SAMPLE_RATE
    }
    pub fn diarize(&self, _samples_16k_mono: &[f32]) -> Result<Vec<ClusterSegment>, String> {
        Err("clustering diarization is not included in this build".to_string())
    }
}

#[cfg(all(test, feature = "diarization-clustering"))]
mod model_backed_tests {
    use super::*;
    use std::path::PathBuf;

    /// Env-gated (CI has no models): set both to local ONNX paths to run.
    ///   AG_DIAR_SEG_MODEL=/path/sherpa-onnx-pyannote-segmentation-3-0/model.onnx
    ///   AG_DIAR_EMB_MODEL=/path/3dspeaker_..._16k.onnx
    ///   AG_DIAR_TEST_WAV=/path/multi-speaker-16k-mono.f32  (raw little-endian f32)
    fn paths() -> Option<(PathBuf, PathBuf, PathBuf)> {
        let seg = std::env::var("AG_DIAR_SEG_MODEL").ok()?;
        let emb = std::env::var("AG_DIAR_EMB_MODEL").ok()?;
        let wav = std::env::var("AG_DIAR_TEST_WAV").ok()?;
        Some((PathBuf::from(seg), PathBuf::from(emb), PathBuf::from(wav)))
    }

    /// Model paths only (no labeled clip) — for validating real-ONNX load +
    /// diarizer construction without needing a curated multi-speaker WAV.
    fn model_paths() -> Option<(PathBuf, PathBuf)> {
        let seg = std::env::var("AG_DIAR_SEG_MODEL").ok()?;
        let emb = std::env::var("AG_DIAR_EMB_MODEL").ok()?;
        Some((PathBuf::from(seg), PathBuf::from(emb)))
    }

    /// Validates that `ClusteringDiarizer` constructs against the REAL pyannote +
    /// embedding ONNX models (loads both, reports the expected 16 kHz rate) and
    /// that `diarize()` runs the full segmentation→embedding→clustering pipeline
    /// end-to-end on a buffer without erroring. This is the model-load /
    /// wiring-correctness check that does NOT need a labeled clip; the
    /// speaker-count *accuracy* assertion lives in
    /// `diarizes_a_clip_into_speaker_segments` (WAV-gated). Set
    /// `AG_DIAR_SEG_MODEL` + `AG_DIAR_EMB_MODEL` to run (e.g. the AudioGraph
    /// model cache `…/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx`
    /// + `…/models/nemo_en_titanet_small.onnx`).
    #[test]
    fn constructs_and_runs_against_real_models() {
        let Some((seg, emb)) = model_paths() else {
            eprintln!(
                "skipping constructs_and_runs_against_real_models: set AG_DIAR_SEG_MODEL + AG_DIAR_EMB_MODEL"
            );
            return;
        };
        let diarizer = ClusteringDiarizer::new(&seg, &emb, DEFAULT_CLUSTERING_THRESHOLD)
            .expect("diarizer should construct from the real ONNX models");
        assert_eq!(
            diarizer.sample_rate(),
            CLUSTERING_SAMPLE_RATE,
            "pyannote segmentation model must report 16 kHz"
        );

        // ~5 s of 16 kHz mono audio (a quiet sine — no labeled speakers, so we
        // assert the pipeline RUNS, not the speaker count). diarize() must drive
        // segmentation→embedding→clustering without erroring; an empty result is
        // valid for non-speech input.
        let n = (CLUSTERING_SAMPLE_RATE as usize) * 5;
        let samples: Vec<f32> = (0..n)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 0.1)
            .collect();
        let segments = diarizer
            .diarize(&samples)
            .expect("diarize() should run the real ONNX pipeline without error");
        eprintln!(
            "real-model diarize() produced {} segment(s) on synthetic audio",
            segments.len()
        );
    }

    #[test]
    #[ignore = "requires AG_DIAR_MODELS_DIR containing the managed Pyannote and TitaNet artifacts"]
    fn managed_titanet_diarizes_labeled_speech() {
        let root =
            PathBuf::from(std::env::var_os("AG_DIAR_MODELS_DIR").expect("set AG_DIAR_MODELS_DIR"));
        let (seg, emb) = managed_model_paths(&root);
        let diarizer = ClusteringDiarizer::new(&seg, &emb, DEFAULT_CLUSTERING_THRESHOLD)
            .expect("load managed Pyannote and TitaNet");
        let wav = crate::audio::wav_io::decode(include_bytes!(
            "../../fixtures/source_separation/audio/two-speaker-turn-taking-librispeech.wav"
        ))
        .expect("decode labeled LibriSpeech fixture");
        assert_eq!(wav.sample_rate, CLUSTERING_SAMPLE_RATE as u32);
        assert_eq!(wav.channels, 1);
        let sr = CLUSTERING_SAMPLE_RATE as usize;
        let mut samples: Vec<_> = wav
            .samples
            .iter()
            .map(|&s| f32::from(s) / 32768.0)
            .collect();
        // Repeat across a tile boundary, with 1.2 s of silence between clips.
        samples.resize(8 * sr, 0.0);
        samples.extend(wav.samples.iter().map(|&s| f32::from(s) / 32768.0));
        let spans = diarizer
            .diarize(&samples)
            .expect("diarize managed TitaNet fixture");
        let mut speakers = std::collections::BTreeSet::new();
        for s in &spans {
            assert!(s.start >= 0.0 && s.start < s.end && s.end <= samples.len() as f32 / sr as f32);
            speakers.insert(s.speaker);
        }
        assert_eq!(speakers.len(), 2, "expected two speakers: {spans:?}");
        let dominant = |start: f32, end: f32| {
            let mut coverage = std::collections::BTreeMap::<i32, f32>::new();
            for s in &spans {
                *coverage.entry(s.speaker).or_default() +=
                    (s.end.min(end) - s.start.max(start)).max(0.0);
            }
            let (&id, &seconds) = coverage
                .iter()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .expect("speech");
            assert!(
                seconds > 1.5,
                "missing speaker coverage in {start}..{end}: {spans:?}"
            );
            id
        };
        let a = dominant(0.0, 3.0);
        let b = dominant(3.4, 6.4);
        assert_ne!(a, b);
        assert_eq!(a, dominant(8.0, 11.0));
        assert_eq!(b, dominant(11.4, 14.4));
    }

    #[test]
    fn diarizes_a_clip_into_speaker_segments() {
        let Some((seg, emb, wav)) = paths() else {
            eprintln!("skipping diarizes_a_clip_into_speaker_segments: set AG_DIAR_* env vars");
            return;
        };
        let diarizer = ClusteringDiarizer::new(&seg, &emb, DEFAULT_CLUSTERING_THRESHOLD)
            .expect("diarizer should construct from the test models");
        assert_eq!(diarizer.sample_rate(), CLUSTERING_SAMPLE_RATE);

        let bytes = std::fs::read(&wav).expect("read test wav f32 dump");
        let samples: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();

        let segments = diarizer
            .diarize(&samples)
            .expect("diarization should succeed");
        assert!(
            !segments.is_empty(),
            "expected at least one speaker segment"
        );
        let speakers: std::collections::BTreeSet<i32> =
            segments.iter().map(|s| s.speaker).collect();
        // Unbounded: the count is whatever the clip contains, not capped at 4.
        assert!(
            !speakers.is_empty(),
            "expected >=1 distinct speaker; got {speakers:?}"
        );
        eprintln!(
            "diarized {} segments across {} speakers",
            segments.len(),
            speakers.len()
        );
    }
}
#[cfg(test)]
mod constraint_tests {
    use super::*;
    use crate::diarization::speaker_clusterer::{
        ClustererConfig, ClusteringAlgorithm, cluster_embeddings_with_constraints,
    };

    fn span(start: f32, end: f32, speaker: i32) -> ClusterSegment {
        ClusterSegment {
            start,
            end,
            speaker,
        }
    }

    #[test]
    fn tile_overlap_is_a_hard_constraint_but_cross_tile_overlap_is_not() {
        let mut conflicts = Vec::new();
        append_tile_constraints(
            &[span(1.0, 5.0, 0), span(3.0, 7.0, 1)],
            &[(0, 0), (1, 1)],
            &mut conflicts,
        );
        append_tile_constraints(&[span(2.0, 6.0, 0)], &[(0, 2)], &mut conflicts);
        assert_eq!(conflicts, vec![(0, 1)]);
        let embeddings = [vec![1.0, 0.0], vec![0.98, 0.2], vec![1.0, 0.01]];
        for algorithm in [
            ClusteringAlgorithm::AverageLinkage,
            ClusteringAlgorithm::NmeSpectral,
        ] {
            let config = ClustererConfig {
                algorithm,
                ..Default::default()
            };
            assert_eq!(
                cluster_embeddings_with_constraints(&embeddings[..2], config, &conflicts),
                vec![Some(0), Some(1)]
            );
            assert_eq!(
                cluster_embeddings_with_constraints(&embeddings, config, &conflicts),
                vec![Some(0), Some(1), Some(0)]
            );
            assert_eq!(
                cluster_embeddings_with_constraints(
                    &[embeddings[0].clone(), embeddings[2].clone()],
                    config,
                    &[]
                ),
                vec![Some(0), Some(0)]
            );
        }
    }

    #[test]
    fn spectral_partition_cannot_collapse_simultaneous_speakers() {
        let embeddings = [
            vec![1.0, 0.0],
            vec![0.98, 0.2],
            vec![1.0, 0.01],
            vec![-1.0, 0.0],
            vec![-1.0, -0.01],
        ];
        let config = ClustererConfig {
            algorithm: ClusteringAlgorithm::NmeSpectral,
            min_clusters: Some(2),
            max_clusters: Some(2),
            ..Default::default()
        };
        assert_eq!(
            cluster_embeddings_with_constraints(&embeddings, config, &[]),
            vec![Some(0), Some(0), Some(0), Some(1), Some(1)]
        );
        assert_eq!(
            cluster_embeddings_with_constraints(&embeddings, config, &[(0, 1)]),
            vec![Some(0), Some(1), Some(0), Some(2), Some(2)]
        );
    }

    #[test]
    fn cannot_link_overrides_cluster_cap_and_survives_invalid_embeddings() {
        let embeddings = [vec![1.0, 0.0], vec![], vec![0.99, 0.1], vec![1.0, 0.01]];
        for algorithm in [
            ClusteringAlgorithm::AverageLinkage,
            ClusteringAlgorithm::NmeSpectral,
        ] {
            let config = ClustererConfig {
                algorithm,
                max_clusters: Some(1),
                distance_threshold: f32::NAN,
                ..Default::default()
            };
            assert_eq!(
                cluster_embeddings_with_constraints(&embeddings, config, &[(0, 1), (0, 2)]),
                vec![Some(0), None, Some(1), Some(0)]
            );
        }
    }

    #[test]
    fn managed_model_paths_select_pyannote_and_titanet() {
        let root = std::path::Path::new("models");
        let (seg, emb) = managed_model_paths(root);
        assert_eq!(
            seg,
            root.join("sherpa-onnx-pyannote-segmentation-3-0")
                .join("model.int8.onnx")
        );
        assert_eq!(emb, root.join("nemo_en_titanet_small.onnx"));
    }
}
