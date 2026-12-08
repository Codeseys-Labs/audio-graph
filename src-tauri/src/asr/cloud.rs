//! Generic cloud-ASR worker contract.
//!
//! [`CloudAsrConfig`] is the minimal configuration shape shared by the
//! plain HTTP/OpenAI-compatible streaming backends (Groq, OpenAI-style
//! Whisper endpoints, etc.) — provider-specific backends like Deepgram,
//! AssemblyAI, and AWS Transcribe Streaming each live in their own
//! sibling module because their wire protocols, auth, and session
//! lifetimes differ enough to warrant it.
//!
//! The `CloudAsrWorker` in this module takes a [`SpeechSegment`] off the
//! input channel, POSTs the PCM payload to `endpoint` with the API key,
//! and emits a [`TranscriptSegment`] downstream. Unlike the WebSocket
//! providers this worker is request/response per utterance; there is no
//! session protocol or reconnect state machine. Eligible uploads share the
//! underlying HTTP connection.
//!
//! See also: [`crate::asr::deepgram`], [`crate::asr::assemblyai`],
//! [`crate::asr::aws_transcribe`].

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
};
use uuid::Uuid;

use crate::state::TranscriptSegment;

use super::{ProviderContentEgressPolicy, SpeechSegment, TranscriptTiming};

const EXPLICIT_POLICY_REQUIRED: &str = "explicit_policy_required";

/// Cloud ASR provider configuration.
#[derive(Clone)]
pub struct CloudAsrConfig {
    pub endpoint: String,
    pub api_key: String,
    pub model: String,
    pub language: String,
}

/// View over cloud-ASR settings plus a content-egress policy.
pub trait CloudAsrRequestConfig {
    fn endpoint(&self) -> &str;
    fn api_key(&self) -> &str;
    fn model(&self) -> &str;
    fn language(&self) -> &str;

    fn content_egress_policy(&self) -> ProviderContentEgressPolicy {
        ProviderContentEgressPolicy::block(EXPLICIT_POLICY_REQUIRED)
    }
}

impl CloudAsrRequestConfig for CloudAsrConfig {
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn api_key(&self) -> &str {
        &self.api_key
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn language(&self) -> &str {
        &self.language
    }
}

#[derive(Clone)]
pub struct GuardedCloudAsrConfig {
    inner: CloudAsrConfig,
    content_egress_policy: ProviderContentEgressPolicy,
}

impl CloudAsrConfig {
    pub fn with_content_egress_policy(
        self,
        policy: ProviderContentEgressPolicy,
    ) -> GuardedCloudAsrConfig {
        GuardedCloudAsrConfig {
            inner: self,
            content_egress_policy: policy,
        }
    }
}

impl std::fmt::Debug for GuardedCloudAsrConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedCloudAsrConfig")
            .field("inner", &self.inner)
            .field("content_egress_policy", &self.content_egress_policy)
            .finish()
    }
}

impl CloudAsrRequestConfig for GuardedCloudAsrConfig {
    fn endpoint(&self) -> &str {
        self.inner.endpoint()
    }

    fn api_key(&self) -> &str {
        self.inner.api_key()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn language(&self) -> &str {
        self.inner.language()
    }

    fn content_egress_policy(&self) -> ProviderContentEgressPolicy {
        self.content_egress_policy
    }
}

impl std::fmt::Debug for CloudAsrConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudAsrConfig")
            .field("endpoint", &self.endpoint)
            .field(
                "api_key",
                &crate::credentials::redacted_secret_presence(Some(&self.api_key)),
            )
            .field("model", &self.model)
            .field("language", &self.language)
            .finish()
    }
}

/// Result from a cloud ASR transcription call.
#[derive(Debug, serde::Deserialize)]
struct WhisperResponse {
    text: String,
    #[serde(default)]
    segments: Option<Vec<WhisperSegment>>,
}

#[derive(Debug, serde::Deserialize)]
struct WhisperSegment {
    #[serde(default)]
    start: Option<f64>,
    #[serde(default)]
    end: Option<f64>,
    text: String,
    #[serde(default)]
    no_speech_prob: Option<f64>,
}

/// Encode 16kHz mono f32 audio samples into a WAV byte buffer (PCM s16le).
fn encode_wav(
    samples: &[f32],
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>, crate::audio::wav_io::WavError> {
    let pcm = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16);
    crate::audio::wav_io::encode_samples(pcm, sample_rate, channels)
}

/// How long the upload may wait for the response headers, and then, once
/// more, for the response body: the blocking client's 30 s, which it gave
/// each of the two waits.
const UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Transcribe a speech segment using an OpenAI-compatible STT API.
///
/// Works with: OpenAI Whisper API, Groq, Together AI, Deepgram (REST),
/// and any provider that implements the `/v1/audio/transcriptions` endpoint.
///
/// NOTE: The returned future takes the full round-trip to the API (typically
/// 0.5–5s depending on provider and audio length). The `cloud-asr-worker`
/// thread waits for it on the shared runtime, one segment at a time, so
/// callers that dispatch segments at real-time rates should budget for this
/// latency (the upstream `AccumulatedSegment` channel capacity must absorb the
/// in-flight segment plus any queued segments produced while the HTTP call
/// is in flight).
pub async fn transcribe_segment<C: CloudAsrRequestConfig + ?Sized>(
    config: &C,
    segment: &SpeechSegment,
) -> Result<CloudTranscription, RuntimeDiagnostic> {
    transcribe_segment_within(config, segment, UPLOAD_TIMEOUT).await
}

/// [`transcribe_segment`], with `timeout` for each of its two waits.
async fn transcribe_segment_within<C: CloudAsrRequestConfig + ?Sized>(
    config: &C,
    segment: &SpeechSegment,
    timeout: std::time::Duration,
) -> Result<CloudTranscription, RuntimeDiagnostic> {
    let ctx = RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
        .with_transport(RuntimeTransport::Http);
    config
        .content_egress_policy()
        .check_audio("asr.cloud")
        .map_err(|_| {
            super::asr_diagnostic(RuntimeErrorCode::PolicyBlocked, RuntimeTransport::Http)
        })?;
    let call_start = std::time::Instant::now();
    log::info!("Cloud ASR: starting transcription request");

    let wav_bytes = encode_wav(&segment.audio, 16000, 1).map_err(|_| {
        super::asr_diagnostic(RuntimeErrorCode::RequestRejected, RuntimeTransport::Http)
    })?;

    let url = format!(
        "{}/audio/transcriptions",
        config.endpoint().trim_end_matches('/')
    );

    let part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .map_err(|_| RuntimeDiagnostic::internal(ctx))?;

    let form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", config.model().to_string())
        .text("response_format", "verbose_json")
        .text("language", config.language().to_string());

    let api_key = config.api_key();
    let credential_sent = !api_key.is_empty();
    let url = reqwest::Url::parse(&url)
        .map_err(|_| RuntimeErrorDiagnostic::invalid_configuration(ctx))?;
    let client = crate::http_client::build(crate::http_client::ClientSpec::CloudAsrUpload {
        credentialed: credential_sent,
    })
    .map_err(|_| RuntimeDiagnostic::internal(ctx))?;

    let mut request = client.post(url).multipart(form);
    if credential_sent {
        request = request.bearer_auth(api_key);
    }

    let timed_out = || super::asr_diagnostic(RuntimeErrorCode::Timeout, RuntimeTransport::Http);
    use crate::http_client::{TransferError, send_transfer};
    let response = tokio::time::timeout(timeout, send_transfer(request, credential_sent))
        .await
        .map_err(|_| timed_out())?
        .map_err(|error| match error {
            TransferError::Http(error) if error.is_builder() => {
                RuntimeErrorDiagnostic::invalid_configuration(ctx).into()
            }
            TransferError::Http(error) if error.is_timeout() => timed_out(),
            _ => {
                super::asr_diagnostic(RuntimeErrorCode::NetworkUnreachable, RuntimeTransport::Http)
            }
        })?;
    let status = response.status();
    if !status.is_success() {
        crate::analytics::capture_diagnostic(crate::analytics::DiagEvent {
            name: "asr.cloud.http_error",
            category: crate::analytics::Category::Asr,
            level: sentry::Level::Error,
            provider: Some("cloud_asr"),
            kind: Some("http_error"),
            http_status: Some(status.as_u16()),
            recoverable: None,
        });
        return Err(RuntimeErrorDiagnostic::from_http_status(
            status.as_u16(),
            credential_sent,
            ctx,
        )
        .into());
    }
    let whisper_resp: WhisperResponse = tokio::time::timeout(timeout, response.json())
        .await
        .map_err(|_| timed_out())?
        .map_err(|error| {
            if error.is_timeout() {
                super::asr_diagnostic(RuntimeErrorCode::Timeout, RuntimeTransport::Http)
            } else {
                RuntimeErrorDiagnostic::new(
                    RuntimeErrorCode::InvalidResponse,
                    true,
                    RuntimeSafeRecoveryAction::Retry,
                    ctx,
                )
                .into()
            }
        })?;
    if call_start.elapsed() > std::time::Duration::from_secs(2) {
        log::warn!("Cloud ASR: slow API response");
    } else {
        log::info!("Cloud ASR: transcription complete");
    }

    Ok(map_whisper_response(
        whisper_resp,
        &segment.source_id,
        segment.start_time.as_secs_f64(),
        segment.end_time.as_secs_f64(),
    ))
}

/// The transcripts of one response, and how their times were found.
#[derive(Debug, Clone)]
pub struct CloudTranscription {
    pub transcripts: Vec<TranscriptSegment>,
    /// [`TranscriptTiming::PcmOffsets`] when the response timed its segments;
    /// [`TranscriptTiming::WholeSegment`] when it did not, and its one
    /// transcript was given the bounds of the audio it was sent.
    pub timing: TranscriptTiming,
}

/// Map a parsed [`WhisperResponse`] into downstream [`TranscriptSegment`]s.
///
/// This is the pure (no-I/O) tail of [`transcribe_segment`]: it runs *after*
/// the HTTP response has been read and JSON-parsed. Pulling it out makes the
/// mapping rules unit-testable without a network round-trip.
///
/// Rules (behaviour-preserving):
/// - When the response carries per-`segments` timing, each segment is emitted
///   with empty-text segments filtered out; `confidence = 1.0 - no_speech_prob`
///   (defaulting to `0.9` when `no_speech_prob` is absent); and `start`/`end`
///   offsets are added to `segment_start_secs`.
/// - When there are no `segments`, the top-level `text` becomes a single
///   segment spanning `segment_start_secs..segment_end_secs` with confidence
///   `0.9`; an empty top-level `text` yields no segments. Those bounds are
///   the segment's own, not offsets into its audio, and the result says so
///   ([`TranscriptTiming::WholeSegment`]).
fn map_whisper_response(
    whisper_resp: WhisperResponse,
    source_id: &str,
    segment_start_secs: f64,
    segment_end_secs: f64,
) -> CloudTranscription {
    if let Some(segments) = whisper_resp.segments {
        let non_empty: Vec<WhisperSegment> = segments
            .into_iter()
            .filter(|s| !s.text.trim().is_empty())
            .collect();
        if non_empty.is_empty() {
            return CloudTranscription {
                transcripts: vec![],
                timing: TranscriptTiming::PcmOffsets,
            };
        }
        if non_empty
            .iter()
            .all(|s| s.start.is_some() && s.end.is_some())
        {
            let transcripts = non_empty
                .into_iter()
                .map(|s| {
                    let confidence = s.no_speech_prob.map(|p| (1.0 - p) as f32).unwrap_or(0.9);
                    TranscriptSegment {
                        id: Uuid::new_v4().to_string(),
                        source_id: source_id.to_string(),
                        speaker_id: None,
                        speaker_label: None,
                        text: s.text.trim().to_string(),
                        start_time: segment_start_secs + s.start.unwrap_or(0.0),
                        end_time: segment_start_secs + s.end.unwrap_or(0.0),
                        confidence,
                    }
                })
                .collect();
            return CloudTranscription {
                transcripts,
                timing: TranscriptTiming::PcmOffsets,
            };
        }
        // Segments present but missing timestamps: fall back to whole-segment
        // bounds so downstream speaker lookup does not treat 0..0 as PCM offsets.
        let fallback_text = {
            let top = whisper_resp.text.trim();
            if !top.is_empty() {
                top.to_string()
            } else {
                non_empty
                    .iter()
                    .map(|s| s.text.trim())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        };
        return CloudTranscription {
            transcripts: vec![TranscriptSegment {
                id: Uuid::new_v4().to_string(),
                source_id: source_id.to_string(),
                speaker_id: None,
                speaker_label: None,
                text: fallback_text,
                start_time: segment_start_secs,
                end_time: segment_end_secs,
                confidence: 0.9,
            }],
            timing: TranscriptTiming::WholeSegment,
        };
    }

    let text = whisper_resp.text.trim().to_string();
    let transcripts = if text.is_empty() {
        vec![]
    } else {
        vec![TranscriptSegment {
            id: Uuid::new_v4().to_string(),
            source_id: source_id.to_string(),
            speaker_id: None,
            speaker_label: None,
            text,
            start_time: segment_start_secs,
            end_time: segment_end_secs,
            confidence: 0.9,
        }]
    };
    CloudTranscription {
        transcripts,
        timing: TranscriptTiming::WholeSegment,
    }
}

#[cfg(test)]
mod tests_mapping {
    use super::*;

    fn seg(start: f64, end: f64, text: &str, no_speech_prob: Option<f64>) -> WhisperSegment {
        WhisperSegment {
            start: Some(start),
            end: Some(end),
            text: text.to_string(),
            no_speech_prob,
        }
    }

    #[test]
    fn segments_missing_timestamps_fall_back_to_whole_segment() {
        let resp: WhisperResponse =
            serde_json::from_str(r#"{"text":"hello","segments":[{"text":"hello"}]}"#).unwrap();
        let mapped = map_whisper_response(resp, "mic", 10.0, 14.5);
        assert_eq!(mapped.timing, TranscriptTiming::WholeSegment);
        assert_eq!(mapped.transcripts.len(), 1);
        assert_eq!(mapped.transcripts[0].text, "hello");
        assert!((mapped.transcripts[0].start_time - 10.0).abs() < 1e-9);
        assert!((mapped.transcripts[0].end_time - 14.5).abs() < 1e-9);
    }

    #[test]
    fn empty_text_segments_are_filtered() {
        let resp = WhisperResponse {
            text: "ignored top-level".to_string(),
            segments: Some(vec![
                seg(0.0, 1.0, "  hello  ", Some(0.1)),
                seg(1.0, 2.0, "   ", Some(0.1)), // whitespace-only -> dropped
                seg(2.0, 3.0, "", Some(0.1)),    // empty -> dropped
                seg(3.0, 4.0, "world", Some(0.1)),
            ]),
        };

        let out = map_whisper_response(resp, "src-1", 0.0, 10.0).transcripts;

        assert_eq!(out.len(), 2, "only the two non-empty segments survive");
        // text is trimmed
        assert_eq!(out[0].text, "hello");
        assert_eq!(out[1].text, "world");
        assert_eq!(out[0].source_id, "src-1");
        assert!(out[0].speaker_id.is_none());
        assert!(out[0].speaker_label.is_none());
    }

    #[test]
    fn confidence_is_one_minus_no_speech_prob_with_default() {
        let resp = WhisperResponse {
            text: String::new(),
            segments: Some(vec![
                seg(0.0, 1.0, "a", Some(0.25)), // 1.0 - 0.25 = 0.75
                seg(1.0, 2.0, "b", None),       // default 0.9
                seg(2.0, 3.0, "c", Some(0.0)),  // 1.0
            ]),
        };

        let out = map_whisper_response(resp, "src", 0.0, 3.0).transcripts;

        assert_eq!(out.len(), 3);
        assert!((out[0].confidence - 0.75).abs() < 1e-6);
        assert!(
            (out[1].confidence - 0.9).abs() < 1e-6,
            "no_speech_prob=None must default to 0.9"
        );
        assert!((out[2].confidence - 1.0).abs() < 1e-6);
    }

    #[test]
    fn segment_times_are_offset_by_segment_start() {
        let resp = WhisperResponse {
            text: String::new(),
            segments: Some(vec![seg(0.5, 1.5, "offset me", Some(0.1))]),
        };

        // segment_start_secs offsets both start and end; segment_end_secs is
        // unused when per-segment timing is present.
        let mapped = map_whisper_response(resp, "src", 100.0, 999.0);
        assert_eq!(mapped.timing, TranscriptTiming::PcmOffsets);
        let out = mapped.transcripts;

        assert_eq!(out.len(), 1);
        assert!((out[0].start_time - 100.5).abs() < 1e-9);
        assert!((out[0].end_time - 101.5).abs() < 1e-9);
    }

    #[test]
    fn text_only_no_segments_falls_back_to_single_span() {
        let resp = WhisperResponse {
            text: "  full utterance  ".to_string(),
            segments: None,
        };

        let mapped = map_whisper_response(resp, "src-2", 5.0, 8.0);
        // The bounds are the segment's own, not offsets into its PCM: a
        // reader that adds the segment's capture gaps to them adds them twice.
        assert_eq!(mapped.timing, TranscriptTiming::WholeSegment);
        let out = mapped.transcripts;

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "full utterance"); // trimmed
        assert_eq!(out[0].source_id, "src-2");
        // spans the whole segment using the provided start/end bounds
        assert!((out[0].start_time - 5.0).abs() < 1e-9);
        assert!((out[0].end_time - 8.0).abs() < 1e-9);
        assert!((out[0].confidence - 0.9).abs() < 1e-6);
    }

    #[test]
    fn empty_top_level_text_with_no_segments_yields_nothing() {
        let resp = WhisperResponse {
            text: "   ".to_string(),
            segments: None,
        };

        let out = map_whisper_response(resp, "src", 0.0, 1.0).transcripts;

        assert!(out.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    fn le_u32(b: &[u8]) -> u32 {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
    fn le_u16(b: &[u8]) -> u16 {
        u16::from_le_bytes([b[0], b[1]])
    }
    fn le_i16(b: &[u8]) -> i16 {
        i16::from_le_bytes([b[0], b[1]])
    }

    fn test_config() -> CloudAsrConfig {
        CloudAsrConfig {
            endpoint: "https://invalid.localhost.test/v1".into(),
            api_key: "private cloud test credential".into(),
            model: "whisper-1".into(),
            language: "en".into(),
        }
    }

    fn speech_segment(audio: Vec<f32>) -> SpeechSegment {
        let num_frames = audio.len();
        SpeechSegment {
            source_id: "mic-private-source".into(),
            audio,
            start_time: Duration::from_millis(0),
            end_time: Duration::from_millis(32),
            num_frames,
        }
    }

    #[test]
    fn encode_wav_header_is_44_bytes_and_well_formed() {
        let samples = [0.0_f32, 0.5, -0.5];
        let sample_rate = 16_000u32;
        let channels = 1u16;
        let wav = encode_wav(&samples, sample_rate, channels).unwrap();

        // 44-byte header + 2 bytes per sample.
        assert_eq!(wav.len(), 44 + samples.len() * 2);

        // RIFF / WAVE / fmt / data tags at their canonical offsets.
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");

        // file_size = 36 + data_size.
        let data_size = (samples.len() * 2) as u32;
        assert_eq!(le_u32(&wav[4..8]), 36 + data_size);

        // fmt chunk: size 16, PCM(1), channels, sample_rate, byte_rate, block_align, bits.
        assert_eq!(le_u32(&wav[16..20]), 16, "fmt chunk size");
        assert_eq!(le_u16(&wav[20..22]), 1, "PCM format tag");
        assert_eq!(le_u16(&wav[22..24]), channels);
        assert_eq!(le_u32(&wav[24..28]), sample_rate);
        let bytes_per_sample = 2u32;
        assert_eq!(
            le_u32(&wav[28..32]),
            sample_rate * channels as u32 * bytes_per_sample,
            "byte_rate"
        );
        assert_eq!(le_u16(&wav[32..34]), channels * 2, "block_align");
        assert_eq!(le_u16(&wav[34..36]), 16, "bits per sample");

        // data chunk size.
        assert_eq!(le_u32(&wav[40..44]), data_size);
    }

    #[test]
    fn encode_wav_clamps_and_scales_samples() {
        // Out-of-range samples must clamp to ±1.0 before scaling by 32767.
        let samples = [1.0_f32, -1.0, 2.0, -2.0, 0.0];
        let wav = encode_wav(&samples, 16_000, 1).unwrap();

        let pcm: Vec<i16> = wav[44..].chunks_exact(2).map(le_i16).collect();
        assert_eq!(pcm.len(), samples.len());
        assert_eq!(pcm[0], 32767, "1.0 → 32767");
        assert_eq!(pcm[1], -32767, "-1.0 → -32767");
        assert_eq!(pcm[2], 32767, "2.0 clamps to 1.0 → 32767");
        assert_eq!(pcm[3], -32767, "-2.0 clamps to -1.0 → -32767");
        assert_eq!(pcm[4], 0, "0.0 → 0");
    }

    #[test]
    fn encode_wav_empty_samples_is_just_the_header() {
        let wav = encode_wav(&[], 16_000, 1).unwrap();
        assert_eq!(wav.len(), 44);
        assert_eq!(le_u32(&wav[40..44]), 0, "empty data chunk");
        assert_eq!(le_u32(&wav[4..8]), 36, "file_size = 36 + 0");
    }

    #[test]
    fn encode_wav_stereo_byte_rate_and_block_align() {
        // Exercise the channels arithmetic with a 2-channel, 44.1kHz buffer.
        let wav = encode_wav(&[0.0, 0.0], 44_100, 2).unwrap();
        assert_eq!(le_u32(&wav[24..28]), 44_100);
        assert_eq!(le_u16(&wav[22..24]), 2);
        // byte_rate = 44100 * 2 * 2
        assert_eq!(le_u32(&wav[28..32]), 44_100 * 2 * 2);
        // block_align = channels * bytes_per_sample = 2 * 2
        assert_eq!(le_u16(&wav[32..34]), 4);
    }

    #[test]
    fn cloud_asr_content_policy_defaults_to_explicit_policy_required() {
        let config = test_config();

        let error = config
            .content_egress_policy()
            .check_audio("asr.cloud")
            .unwrap_err();

        assert!(error.contains("Privacy policy blocked audio egress"));
        assert!(error.contains("asr.cloud"));
        assert!(error.contains(EXPLICIT_POLICY_REQUIRED));
    }

    #[test]
    fn cloud_asr_explicit_allow_policy_permits_audio_guard() {
        let config = test_config().with_content_egress_policy(ProviderContentEgressPolicy::allow());

        assert!(
            config
                .content_egress_policy()
                .check_audio("asr.cloud")
                .is_ok()
        );
    }

    #[test]
    fn default_policy_rejects_audio_before_http_request() {
        let config = test_config();
        let segment = speech_segment(vec![0.5, -0.25]);

        let error =
            crate::shared_runtime::block_on(transcribe_segment(&config, &segment)).unwrap_err();

        assert_eq!(
            error,
            super::super::asr_diagnostic(RuntimeErrorCode::PolicyBlocked, RuntimeTransport::Http)
        );
    }

    #[test]
    fn blocked_policy_rejects_audio_before_http_request() {
        let config = test_config()
            .with_content_egress_policy(ProviderContentEgressPolicy::block("local_only"));
        let segment = speech_segment(vec![0.5, -0.25]);

        let error =
            crate::shared_runtime::block_on(transcribe_segment(&config, &segment)).unwrap_err();

        assert_eq!(
            error,
            super::super::asr_diagnostic(RuntimeErrorCode::PolicyBlocked, RuntimeTransport::Http)
        );
    }

    #[test]
    fn blocked_policy_error_redacts_cloud_audio_and_secret_values() {
        let config = test_config()
            .with_content_egress_policy(ProviderContentEgressPolicy::block("local_only"));
        let segment = speech_segment(vec![0.5, -0.25]);

        let error =
            crate::shared_runtime::block_on(transcribe_segment(&config, &segment)).unwrap_err();

        for forbidden in [
            "private cloud test credential",
            "0.5",
            "-0.25",
            "patient said private diagnosis",
            "mic-private-source",
        ] {
            assert!(
                !serde_json::to_string(&error).unwrap().contains(forbidden),
                "privacy error leaked {forbidden}: {error}"
            );
        }
    }

    /// Consume the request body before replying so the client sees the response
    /// even on platforms that reset sockets closed with unread bytes.
    fn receive_request(stream: &mut TcpStream) -> (String, bool, usize) {
        let mut request = BufReader::new(stream);
        let mut lines = request.by_ref().lines().map(Result::unwrap);
        let path = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        let mut authorized = false;
        let mut length = 0;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                authorized = true;
            } else if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        request.read_exact(&mut vec![0; length]).unwrap();
        (path, authorized, length)
    }

    #[test]
    fn http_responses_produce_closed_diagnostics() {
        use RuntimeErrorCode as Code;
        use RuntimeSafeRecoveryAction as Action;
        for (status, key, code, retryable, recovery) in [
            (
                401,
                "private credential",
                Code::CredentialRejected,
                false,
                Action::ReenterCredential,
            ),
            (
                401,
                "",
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
            ),
            (
                403,
                "private credential",
                Code::PermissionDenied,
                false,
                Action::ReviewConfiguration,
            ),
            (429, "", Code::RateLimited, true, Action::RetryAfterDelay),
            (200, "", Code::InvalidResponse, true, Action::Retry),
        ] {
            let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut config = test_config();
            config.endpoint = format!("http://{}", server.local_addr().unwrap());
            config.api_key = key.into();
            let worker = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let (_, authorized, length) = receive_request(&mut stream);
                assert_eq!(authorized, !key.is_empty());
                assert!(length > 0);
                let body = "private provider prose";
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let config = config.with_content_egress_policy(ProviderContentEgressPolicy::allow());
            let diagnostic = crate::shared_runtime::block_on(transcribe_segment(
                &config,
                &speech_segment(vec![0.5]),
            ))
            .unwrap_err();
            worker.join().unwrap();
            let mut ctx = RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
                .with_transport(RuntimeTransport::Http);
            if status != 200 {
                ctx = ctx.with_status_class(
                    audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass::ClientError,
                );
            }
            assert_eq!(
                diagnostic,
                RuntimeErrorDiagnostic::new(code, retryable, recovery, ctx).into()
            );
        }
    }

    #[test]
    fn credentialed_redirects_only_reach_the_original_origin() {
        use audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass;
        let original = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let foreign = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", original.local_addr().unwrap());
        let other = format!("http://{}", foreign.local_addr().unwrap());
        for listener in [&original, &foreign] {
            listener.set_nonblocking(true).unwrap();
        }
        for route in ["same-origin", "cross-origin", "round-trip"] {
            let mut config = test_config();
            config.endpoint = format!("{origin}/{route}");
            let config = config.with_content_egress_policy(ProviderContentEgressPolicy::allow());
            let client = std::thread::spawn(move || {
                crate::shared_runtime::block_on(transcribe_segment(
                    &config,
                    &speech_segment(vec![0.5]),
                ))
                .unwrap_err()
            });
            let mut requests = Vec::new();
            while !client.is_finished() {
                for (is_original, listener) in [(true, &original), (false, &foreign)] {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                        Err(e) => panic!("accept failed: {e}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    let (path, authorized, length) = receive_request(&mut stream);
                    let response = match path.as_str() {
                        "/same-origin/audio/transcriptions" | "/return" => {
                            format!("302 Found\r\nLocation: {origin}/final")
                        }
                        "/cross-origin/audio/transcriptions" => {
                            format!("307 Temporary Redirect\r\nLocation: {other}/final")
                        }
                        "/round-trip/audio/transcriptions" => {
                            format!("302 Found\r\nLocation: {other}/return")
                        }
                        "/final" => "401 Unauthorized".into(),
                        _ => panic!("unexpected route"),
                    };
                    requests.push((is_original, path, authorized, length));
                    write!(
                        stream,
                        "HTTP/1.1 {response}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let diagnostic = client.join().unwrap();
            let ctx = RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
                .with_transport(RuntimeTransport::Http);
            assert_eq!(requests[0].1, format!("/{route}/audio/transcriptions"));
            assert!(requests[0].2 && requests[0].3 > 0);
            assert!(
                requests.iter().all(|(is_original, ..)| *is_original),
                "{route} reached the foreign listener"
            );
            let expected = if route == "same-origin" {
                assert_eq!(requests.len(), 2);
                assert_eq!(requests[1].1, "/final");
                assert!(requests[1].2);
                RuntimeErrorDiagnostic::credential_rejected(
                    ctx.with_status_class(RuntimeStatusClass::ClientError),
                )
            } else {
                assert_eq!(requests.len(), 1);
                RuntimeErrorDiagnostic::new(
                    RuntimeErrorCode::RequestRejected,
                    false,
                    RuntimeSafeRecoveryAction::ReviewConfiguration,
                    ctx.with_status_class(RuntimeStatusClass::Redirect),
                )
            };
            assert_eq!(diagnostic, expected.into(), "{route}");
        }
    }

    #[test]
    fn cloud_asr_config_debug_redacts_api_key() {
        let config = CloudAsrConfig {
            endpoint: "https://api.openai.com/v1".into(),
            api_key: "sk-cloud-asr-debug-secret".into(),
            model: "whisper-1".into(),
            language: "en".into(),
        };

        let debug = format!("{config:?}");

        assert!(!debug.contains("sk-cloud-asr-debug-secret"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("https://api.openai.com/v1"));
        assert!(debug.contains("whisper-1"));
    }

    #[tokio::test]
    async fn pooled_uploads_bind_redirects_and_credentials_to_each_request() {
        if crate::http_client::test_server::run_in_direct_child() {
            return;
        }
        use crate::http_client::test_server::{Server, ok};
        let other = Server::start(|r| {
            if r.target.starts_with("/same/") {
                "HTTP/1.1 302 Found\r\nLocation: /same-final\r\nContent-Length: 0\r\n\r\n".into()
            } else {
                ok(r#"{"text":"other"}"#)
            }
        })
        .await;
        let location = other.url.clone();
        let original = Server::start(move |r| {
            if r.target.starts_with("/redirect/") {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}/final\r\nContent-Length: 0\r\n\r\n"
                )
            } else {
                ok(r#"{"text":"first"}"#)
            }
        })
        .await;
        let upload = async |endpoint: String, key: &str| {
            let config = CloudAsrConfig {
                endpoint,
                api_key: key.into(),
                ..test_config()
            }
            .with_content_egress_policy(ProviderContentEgressPolicy::allow());
            transcribe_segment(&config, &speech_segment(vec![0.5])).await
        };
        let redirect = format!("{}/redirect", original.url);
        upload(original.url.clone(), "first").await.unwrap();
        let blocked = CloudAsrConfig {
            endpoint: original.url.clone(),
            ..test_config()
        };
        assert_eq!(
            transcribe_segment(&blocked, &speech_segment(vec![0.5]))
                .await
                .unwrap_err(),
            super::super::asr_diagnostic(RuntimeErrorCode::PolicyBlocked, RuntimeTransport::Http)
        );
        upload(original.url.clone(), "second").await.unwrap();
        upload(format!("{}/same", other.url), "third")
            .await
            .unwrap();
        // An anonymous chain can follow the cross-origin 302. A later keyed
        // request to the very same endpoint must stop before that hop.
        upload(redirect.clone(), "").await.unwrap();
        upload(redirect, "fourth").await.unwrap_err();
        let a = original.requests();
        let b = other.requests();
        assert_eq!((a.len(), b.len()), (4, 3));
        assert_eq!(
            a[0].peer, a[1].peer,
            "two uploads on one accepted TCP socket"
        );
        assert_eq!(a[0].authorization.as_deref(), Some("Bearer first"));
        assert_eq!(a[1].authorization.as_deref(), Some("Bearer second"));
        assert!(a[2].authorization.is_none());
        assert_eq!(a[3].authorization.as_deref(), Some("Bearer fourth"));
        assert!(a.iter().all(|r| r.body.windows(4).any(|w| w == b"RIFF")));
        assert_eq!(b[0].authorization.as_deref(), Some("Bearer third"));
        assert!(b[0].body.windows(4).any(|w| w == b"RIFF"));
        assert_eq!(b[1].target, "/same-final");
        assert_eq!(b[1].authorization.as_deref(), Some("Bearer third"));
        assert!(b[1].body.is_empty());
        assert_eq!(b[2].target, "/final");
        assert!(b[2].authorization.is_none() && b[2].body.is_empty());
    }

    #[test]
    fn whisper_response_deserializes_verbose_json_segments() {
        // Confirms the serde shape used by transcribe_segment: a verbose_json
        // body with per-segment timings + no_speech_prob.
        let body = serde_json::json!({
            "text": "hello world",
            "segments": [
                { "start": 0.0, "end": 1.0, "text": "hello", "no_speech_prob": 0.1 },
                { "start": 1.0, "end": 2.0, "text": " world" }
            ]
        })
        .to_string();
        let resp: WhisperResponse = serde_json::from_str(&body).expect("parse verbose_json");
        let segs = resp.segments.expect("segments present");
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "hello");
        assert!((segs[0].no_speech_prob.unwrap() - 0.1).abs() < 1e-9);
        // Missing no_speech_prob defaults to None (→ 0.9 confidence in mapping).
        assert!(segs[1].no_speech_prob.is_none());
        assert!((segs[1].start.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn whisper_response_deserializes_text_only_body() {
        // No `segments` key → segments is None (top-level-text fallback path).
        let body = serde_json::json!({ "text": "just text" }).to_string();
        let resp: WhisperResponse = serde_json::from_str(&body).expect("parse text-only");
        assert_eq!(resp.text, "just text");
        assert!(resp.segments.is_none());
    }

    /// Warm the socket with the normal timeout, then stall the next upload
    /// after `prefix`. Guard the test independently of the request deadline.
    fn upload_to_a_stalling_server(
        prefix: &'static str,
        timeout: Duration,
    ) -> (Result<CloudTranscription, RuntimeDiagnostic>, Duration) {
        use crate::http_client::test_server::{Server, ok};
        crate::shared_runtime::block_on(async {
            let server = Server::start(move |r| {
                if !r.reused_connection || r.target.starts_with("/warm/") {
                    ok(r#"{"text":"warm"}"#)
                } else {
                    prefix.into()
                }
            })
            .await;
            let config = |path| {
                CloudAsrConfig {
                    endpoint: format!("{}/{path}", server.url),
                    ..test_config()
                }
                .with_content_egress_policy(ProviderContentEgressPolicy::allow())
            };
            let segment = speech_segment(vec![0.5]);
            transcribe_segment(&config("warm"), &segment).await.unwrap();
            // The HTTP dispatcher can return the first response before it
            // makes the socket idle. Only stall an observed reused connection.
            for _ in 0..4 {
                let started = std::time::Instant::now();
                let outcome = tokio::time::timeout(
                    Duration::from_secs(20),
                    transcribe_segment_within(&config("stall"), &segment, timeout),
                )
                .await
                .expect("the upload ends at its timeout");
                if outcome.is_err() {
                    assert!(server.requests().last().unwrap().reused_connection);
                    return (outcome, started.elapsed());
                }
            }
            panic!("no upload reused a connection");
        })
    }

    /// #717 part 2: no reply at all fails at the timeout, as the blocking
    /// client's 30 s did, with the same diagnostic (`Timeout`, HTTP).
    ///
    /// Control: without the `tokio::time::timeout` around the send the
    /// async client has no timeout, and this fails at the 20 s guard.
    #[test]
    fn an_upload_with_no_reply_fails_at_its_timeout() {
        if crate::http_client::test_server::run_in_direct_child() {
            return;
        }
        let timeout = Duration::from_millis(300);
        let (outcome, elapsed) = upload_to_a_stalling_server("", timeout);
        assert_eq!(
            outcome.unwrap_err(),
            crate::asr::asr_diagnostic(RuntimeErrorCode::Timeout, RuntimeTransport::Http)
        );
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(elapsed < timeout * 10, "{elapsed:?}");
    }

    /// #717 part 2: a reply whose body stops part-way fails at a second wait
    /// of the same length, as the blocking client's body read did, with the
    /// same diagnostic.
    ///
    /// Control: without the `tokio::time::timeout` around the body read the
    /// read never ends, and this fails at the 20 s guard.
    #[test]
    fn an_upload_whose_reply_stops_part_way_fails_at_its_timeout() {
        if crate::http_client::test_server::run_in_direct_child() {
            return;
        }
        let timeout = Duration::from_millis(300);
        let (outcome, elapsed) = upload_to_a_stalling_server(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"text",
            timeout,
        );
        assert_eq!(
            outcome.unwrap_err(),
            crate::asr::asr_diagnostic(RuntimeErrorCode::Timeout, RuntimeTransport::Http)
        );
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(elapsed < timeout * 10, "{elapsed:?}");
    }
}
