//! TTS adapters and route resolution.

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
};
use audio_graph_provider_contract::{
    DataClass, DispatchAdmission, EgressBoundary, PrivacyMode, ProviderContentEgressPolicy,
    ProviderId, RouteId, authorize_dispatch,
    tts::{TtsConfig, TtsEncoding, TtsEvent, TtsProvider, TtsSessionRequest},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub(crate) struct ResolvedTtsRoute {
    pub provider: Arc<dyn TtsProvider>,
    pub request: TtsSessionRequest,
}

pub(crate) fn resolve(
    settings: &crate::settings::TtsProvider,
    credentials: &Result<
        crate::credentials::CredentialStore,
        crate::credentials::LegacyCredentialError,
    >,
    policy: crate::asr::ProviderContentEgressPolicy,
) -> Result<Option<ResolvedTtsRoute>, String> {
    match settings {
        crate::settings::TtsProvider::None => Ok(None),
        crate::settings::TtsProvider::DeepgramAura {
            voice,
            sample_rate,
            speed,
        } => {
            let descriptor = crate::provider_registry::descriptor_for_tts_provider(settings);
            let allowed = policy.check_text(descriptor.id).is_ok();
            let auth = authorize_dispatch(DispatchAdmission {
                route_id: RouteId(descriptor.id),
                provider_id: ProviderId(descriptor.id),
                egress: EgressBoundary::Cloud,
                route_enabled: descriptor.ui_selectable,
                privacy_mode: if allowed {
                    PrivacyMode::ByokCloud
                } else {
                    PrivacyMode::LocalOnly
                },
                egress_policy: if allowed {
                    ProviderContentEgressPolicy::allow("byok_cloud")
                } else {
                    ProviderContentEgressPolicy::default()
                },
                operation: RuntimeOperation::SpeechSynthesis,
                transport: RuntimeTransport::Websocket,
                data_classes: vec![DataClass::Prompts, DataClass::LiveAudioOutput],
            })
            .map_err(|error| format!("tts_session_open:{error}"))?;
            let provider = deepgram_aura::DeepgramAuraProvider::from_store(
                credentials.as_ref().map_err(ToString::to_string)?,
            )
            .map_err(|_| "tts_credential_missing".to_owned())?
            .with_content_egress_policy(policy);
            let config = TtsConfig {
                voice: voice.clone(),
                sample_rate: *sample_rate,
                encoding: TtsEncoding::Linear16,
                speed: *speed,
            }
            .with_clamped_speed();
            Ok(Some(ResolvedTtsRoute {
                provider: Arc::new(provider),
                request: TtsSessionRequest { auth, config },
            }))
        }
    }
}

/// Adapter-private classification retained only to translate vendor warnings,
/// failures and legacy parser tests into the shared diagnostic/event contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsErrorKind {
    /// Bad / missing API key. (HTTP 401, 403.)
    Auth,
    /// HTTP 429 / quota exhaustion.
    RateLimit,
    /// HTTP 4xx (other) — request shape was wrong.
    BadRequest,
    /// HTTP 5xx — provider-side fault.
    Server,
    /// TLS, TCP, DNS, or socket-layer error.
    Network,
    /// Server returned malformed JSON / unexpected frame.
    Protocol,
    /// Reconnect ladder exhausted.
    Exhausted,
    /// Catch-all for not-yet-classified errors.
    Unknown,
}

/// Content-free diagnostic returned by trait methods.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsError {
    kind: TtsErrorKind,
    diagnostic: RuntimeDiagnostic,
}

impl TtsError {
    #[cfg(test)]
    pub fn kind(&self) -> TtsErrorKind {
        self.kind
    }

    #[cfg(test)]
    pub fn diagnostic(&self) -> &RuntimeDiagnostic {
        &self.diagnostic
    }

    pub(crate) fn new(kind: TtsErrorKind, diagnostic: impl Into<RuntimeDiagnostic>) -> Self {
        Self {
            kind,
            diagnostic: diagnostic.into(),
        }
    }

    pub(crate) fn runtime(
        kind: TtsErrorKind,
        code: RuntimeErrorCode,
        context: RuntimeDiagnosticContext,
    ) -> Self {
        use RuntimeErrorCode as Code;
        use RuntimeSafeRecoveryAction as Action;

        let (retryable, action) = match code {
            Code::CredentialRejected => {
                return Self::new(kind, RuntimeErrorDiagnostic::credential_rejected(context));
            }
            Code::PermissionDenied => {
                return Self::new(kind, RuntimeErrorDiagnostic::permission_denied(context));
            }
            Code::RateLimited => (true, Action::RetryAfterDelay),
            Code::NetworkUnreachable => (true, Action::CheckNetwork),
            Code::Timeout | Code::ProviderUnavailable | Code::ProtocolError => {
                (true, Action::Retry)
            }
            Code::PolicyBlocked => (false, Action::ReviewPolicy),
            Code::RequestRejected => (false, Action::ReviewConfiguration),
            _ => (false, Action::None),
        };
        Self::new(
            kind,
            RuntimeErrorDiagnostic::new(code, retryable, action, context),
        )
    }

    /// Classify a synthesis HTTP failure using only its status, including
    /// failures returned by a WebSocket upgrade.
    pub fn from_http_status(status: u16, credential_sent: bool) -> Self {
        let context = RuntimeDiagnosticContext::new(RuntimeOperation::SpeechSynthesis)
            .with_transport(RuntimeTransport::Http);
        let kind = match status {
            401 | 403 => TtsErrorKind::Auth,
            429 => TtsErrorKind::RateLimit,
            400..=499 => TtsErrorKind::BadRequest,
            500..=599 => TtsErrorKind::Server,
            _ => TtsErrorKind::Unknown,
        };
        Self::new(
            kind,
            RuntimeErrorDiagnostic::from_http_status(status, credential_sent, context),
        )
    }
}

impl From<TtsError> for TtsEvent {
    fn from(error: TtsError) -> Self {
        Self::Error {
            fatal: matches!(
                error.kind,
                TtsErrorKind::Auth | TtsErrorKind::Exhausted | TtsErrorKind::Server
            ),
            diagnostic: error.diagnostic,
        }
    }
}

impl From<TtsError> for RuntimeDiagnostic {
    fn from(error: TtsError) -> Self {
        error.diagnostic
    }
}

impl std::fmt::Display for TtsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.diagnostic.fmt(f)
    }
}

impl std::error::Error for TtsError {}

pub mod deepgram_aura;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod test_support {
    use crate::test_log_capture::ThreadLogCapture;
    use std::cell::RefCell;

    thread_local! {
        static TTS_LOGS: RefCell<Option<ThreadLogCapture>> = const { RefCell::new(None) };
    }

    /// Test tasks that produce logs must run on the capturing thread.
    pub(crate) fn capture_tts_logs() {
        TTS_LOGS.with_borrow_mut(|capture| {
            *capture = None;
            *capture = Some(ThreadLogCapture::start());
        });
    }

    pub(crate) fn take_tts_logs() -> Vec<String> {
        TTS_LOGS
            .with_borrow_mut(|capture| capture.take().expect("start TTS log capture"))
            .finish()
            .into_iter()
            .filter(|record| {
                record
                    .target
                    .starts_with(module_path!().trim_end_matches("::test_support"))
                    || record.target.ends_with("::speak_aloud")
            })
            .map(|record| record.message)
            .collect()
    }

    pub(crate) fn assert_no_canaries(output: &str, canaries: &[&str]) {
        for canary in canaries {
            assert!(!output.contains(canary), "TTS diagnostic leaked {canary:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_provider_contract::tts::TtsStatus;

    #[test]
    fn config_default_matches_aura_streaming_spec() {
        let cfg = TtsConfig::default();
        assert_eq!(cfg.voice, "aura-asteria-en");
        assert_eq!(cfg.sample_rate, 24_000);
        assert_eq!(cfg.encoding, TtsEncoding::Linear16);
        assert!((cfg.speed - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn encoding_wire_name_matches_aura_query_param() {
        assert_eq!(TtsEncoding::Linear16.wire_name(), "linear16");
        assert_eq!(TtsEncoding::Mulaw.wire_name(), "mulaw");
        assert_eq!(TtsEncoding::Alaw.wire_name(), "alaw");
    }

    #[test]
    fn speed_clamp_keeps_in_supported_range() {
        let too_slow = TtsConfig {
            speed: 0.1,
            ..TtsConfig::default()
        }
        .with_clamped_speed();
        assert!((too_slow.speed - 0.7).abs() < f32::EPSILON);

        let too_fast = TtsConfig {
            speed: 9.0,
            ..TtsConfig::default()
        }
        .with_clamped_speed();
        assert!((too_fast.speed - 1.5).abs() < f32::EPSILON);

        let nan = TtsConfig {
            speed: f32::NAN,
            ..TtsConfig::default()
        }
        .with_clamped_speed();
        assert!((nan.speed - 1.0).abs() < f32::EPSILON);

        let in_range = TtsConfig {
            speed: 1.2,
            ..TtsConfig::default()
        }
        .with_clamped_speed();
        assert!((in_range.speed - 1.2).abs() < f32::EPSILON);
    }

    #[test]
    fn http_status_classification_exports_only_closed_context() {
        use RuntimeErrorCode as Code;
        use RuntimeSafeRecoveryAction as Action;
        use audio_graph_ipc_contract::runtime_diagnostic::RuntimeStatusClass as Status;

        for (status, credential_sent, kind, code, retryable, action, status_class) in [
            (
                307,
                true,
                TtsErrorKind::Unknown,
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                Some(Status::Redirect),
            ),
            (
                401,
                true,
                TtsErrorKind::Auth,
                Code::CredentialRejected,
                false,
                Action::ReenterCredential,
                Some(Status::ClientError),
            ),
            (
                401,
                false,
                TtsErrorKind::Auth,
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                Some(Status::ClientError),
            ),
            (
                403,
                true,
                TtsErrorKind::Auth,
                Code::PermissionDenied,
                false,
                Action::ReviewConfiguration,
                Some(Status::ClientError),
            ),
            (
                408,
                true,
                TtsErrorKind::BadRequest,
                Code::Timeout,
                true,
                Action::Retry,
                Some(Status::ClientError),
            ),
            (
                429,
                true,
                TtsErrorKind::RateLimit,
                Code::RateLimited,
                true,
                Action::RetryAfterDelay,
                Some(Status::ClientError),
            ),
            (
                422,
                true,
                TtsErrorKind::BadRequest,
                Code::RequestRejected,
                false,
                Action::ReviewConfiguration,
                Some(Status::ClientError),
            ),
            (
                503,
                true,
                TtsErrorKind::Server,
                Code::ProviderUnavailable,
                true,
                Action::Retry,
                Some(Status::ServerError),
            ),
            (
                504,
                true,
                TtsErrorKind::Server,
                Code::ProviderUnavailable,
                true,
                Action::Retry,
                Some(Status::ServerError),
            ),
            (
                700,
                true,
                TtsErrorKind::Unknown,
                Code::Internal,
                false,
                Action::None,
                None,
            ),
        ] {
            let error = TtsError::from_http_status(status, credential_sent);
            assert_eq!(error.kind(), kind);
            let RuntimeDiagnostic::Runtime(diagnostic) = error.diagnostic() else {
                panic!("expected a runtime diagnostic");
            };
            assert_eq!(diagnostic.code, code);
            assert_eq!(diagnostic.retryable, retryable);
            assert_eq!(diagnostic.recovery_action, action);
            assert_eq!(
                diagnostic.context.operation,
                RuntimeOperation::SpeechSynthesis
            );
            assert_eq!(diagnostic.context.transport, Some(RuntimeTransport::Http));
            assert_eq!(diagnostic.context.status_class, status_class);
            let serialized = serde_json::to_string(&error).unwrap();
            assert!(!serialized.contains(&status.to_string()));
        }
    }

    #[test]
    fn event_serialization_roundtrips() {
        let events = vec![
            TtsEvent::AudioChunk {
                samples: vec![1, -1, 2, -2],
                sample_rate: 24_000,
            },
            TtsEvent::Status(TtsStatus::Connected),
            TtsEvent::Status(TtsStatus::Flushed { sequence: 7 }),
            TtsEvent::Status(TtsStatus::Cleared),
            TtsEvent::Status(TtsStatus::Metadata),
            TtsEvent::Status(TtsStatus::Disconnected),
            TtsEvent::Status(TtsStatus::Reconnecting {
                attempt: 2,
                backoff_secs: 2,
            }),
            TtsEvent::Status(TtsStatus::Reconnected),
            TtsError::from_http_status(403, true).into(),
        ];

        for event in &events {
            let json = serde_json::to_string(event).expect("serialize");
            let back: TtsEvent = serde_json::from_str(&json).expect("parse");
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }
}
