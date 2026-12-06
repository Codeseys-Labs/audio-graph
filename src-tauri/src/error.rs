//! Structured error codes for Tauri command handlers.
//!
//! Structured error boundary for Tauri commands. The goal is to give the
//! frontend a JSON payload
//! shaped like `{"code": "credential_missing", "message": {"key": "aws_secret_key"}}`
//! on rejected `invoke(...)` calls so it can:
//!
//!   1. Localize the error message via `i18n` (keyed on `code`).
//!   2. Offer recovery actions (e.g. "Open Settings" for `CredentialMissing`).
//!   3. Categorize for telemetry / user support.
//!
//! Fallible `#[tauri::command]` handlers should return `crate::error::Result<T>`
//! so legacy string errors are still serialized as `{ "code": "unknown", ... }`
//! at the invoke boundary.
//!
//! ## Serialization shape
//!
//! Legacy variants retain their established adjacent-tag shape:
//!
//! ```json
//! {"code": "io", "message": "file not found"}
//! {"code": "credential_missing", "message": {"key": "aws_secret_key"}}
//! {"code": "aws_credential_expired"}
//! ```
//!
//! The typed diagnostic variant deliberately uses a distinct top-level key:
//!
//! ```json
//! {"code": "runtime_diagnostic", "diagnostic": {"kind": "runtime", "detail": {"code": "internal", "retryable": false, "recovery_action": "none", "context": {"operation": "provider_request"}}}}
//! ```
//!
//! Tauri's serde integration automatically serializes `Err(AppError)` into
//! this shape when the command returns `Result<T, AppError>`.

use std::{fmt, sync::OnceLock};

use audio_graph_ipc_contract::{
    credential_contract::CredentialError,
    runtime_diagnostic::{RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorDiagnostic},
};
use regex::{Captures, Regex};

const REDACTED_SECRET: &str = "<redacted>";

/// Structured application error with a stable machine-readable `code`.
/// Legacy variants retain their existing `message` payload; the typed runtime
/// variant exposes its closed envelope under `diagnostic` instead.
#[derive(Debug, Clone)]
pub enum AppError {
    /// Closed, content-free credential or provider/runtime diagnostic.
    RuntimeDiagnostic(RuntimeDiagnostic),
    /// Generic I/O failure. Message is the underlying `io::Error` display.
    Io(String),
    /// A credential required for the current operation is not stored.
    /// `key` is the credential-store slot name (e.g. `"aws_secret_key"`).
    CredentialMissing { key: String },
    /// AWS STS reports the current credentials have expired.
    AwsCredentialExpired,
    /// A configured AWS region is empty or not a recognized region string.
    AwsRegionInvalid { region: String },
    /// Gemini API returned HTTP 429.
    GeminiRateLimited,
    /// A local model file was expected but is missing on disk.
    ModelNotFound { name: String },
    /// The selected provider was compiled out of this build.
    ProviderUnavailable {
        provider: String,
        required_feature: String,
    },
    /// The provider runtime exists but is not enabled for new content-bearing
    /// sessions in the current product scope (ADR-0033). Both fields come from
    /// the static registry; never add settings, endpoints, credentials, or
    /// captured content to this payload.
    ProviderDeferred {
        provider_id: String,
        display_name: String,
    },
    /// Runtime privacy mode blocks a content-bearing provider call.
    PrivacyPolicyBlocked {
        mode: String,
        action: String,
        provider: String,
        data_classes: Vec<String>,
        reason: String,
    },
    /// Session state precondition violated (e.g. capture not running).
    SessionInvalid { reason: String },
    /// A network call to `service` exceeded its timeout.
    NetworkTimeout { service: String },
    /// A per-artifact byte-size ceiling (seed audio-graph-4fa5) was exceeded
    /// on disk. The historical-session read path stats the artifact and
    /// refuses to materialize it into an IPC response rather than repeating
    /// the ~208MB `load_session` payload that field round 5 traced to a
    /// silent renderer-OOM/allocator-abort (seed audio-graph-cfa1: a
    /// materialized-graph artifact whose per-fact basis grows unbounded).
    /// `artifact_class` is a stable snake_case id (e.g. `"materialized_graph"`,
    /// `"materialized_notes"`, `"projection_events"`) the frontend keys its
    /// translated copy off of — never raw prose composed here, matching the
    /// `DiarizationDegradationNotice` reason-code convention.
    ArtifactTooLarge {
        artifact_class: String,
        size_bytes: u64,
        ceiling_bytes: u64,
    },
    /// A session artifact was being written for longer than a read waits
    /// (#644). Nothing is wrong with it: the caller reads again. A caller
    /// that samples treats this as no sample, never as an empty artifact.
    /// `artifact_class` is a stable snake_case id, as for `ArtifactTooLarge`.
    SessionArtifactBusy { artifact_class: &'static str },
    /// A session artifact could not be read. Reading again is not expected to
    /// help. Closed and content-free: no path, OS text or file content.
    SessionArtifactUnreadable {
        artifact_class: &'static str,
        reason: SessionArtifactUnreadableReason,
    },
    /// A capture start was refused or failed and nothing was left running.
    /// Closed and content-free: sources are identified by request position.
    CaptureStartFailed(Box<CaptureStartRefusal>),
    /// A capture Stop did not complete cleanly. The snapshot says whether the
    /// capture still runs.
    CaptureStopFailed(Box<CaptureStopFailure>),
    /// A transcription start was refused because its capture is not the
    /// live one, or failed before its speech thread ran.
    TranscriptionRefused(Box<TranscriptionRefusal>),
    /// A capture attach from a renderer realm a later attach superseded: a
    /// late delivery from a reloaded page. Nothing changed.
    CaptureAttachSuperseded,
    /// An ordered command that must not execute: its attachment was
    /// superseded, or a newer command of its attachment already executed.
    /// Nothing changed.
    StaleCommand(Box<StaleCommand>),
    /// A speaker-cluster command named a session that is not the active
    /// in-memory speaker timeline.
    SpeakerSessionChanged,
    /// The referenced speaker cluster is not present in the active session.
    SpeakerClusterUnknown,
    /// The referenced speaker cluster is not linked to another cluster.
    SpeakerNotLinked,
    /// A speaker identity edit could not be saved; nothing was changed.
    SpeakerEditNotSaved,
    /// A speaker identity edit was written with an outcome that is not known:
    /// it may be on disk, and the live view was not changed. Never shown as
    /// "nothing was changed".
    SpeakerEditOutcomeUnknown,
    /// The supplied speaker label is empty, reserved, or otherwise invalid.
    SpeakerInvalidName,
    /// Marking a speaker as self requires a configured display name first.
    SpeakerSelfNameMissing,
    /// Internal speaker or settings state was unavailable (poisoned lock).
    SpeakerStateUnavailable,
    /// Catch-all for errors not yet migrated to a typed variant.
    Unknown(String),
}

/// Why a session artifact could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionArtifactUnreadableReason {
    /// The file system refused the read.
    Io,
    /// It was read and did not parse or verify.
    InvalidContent,
}

impl SessionArtifactUnreadableReason {
    /// The wire string, for log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Io => "io",
            Self::InvalidContent => "invalid_content",
        }
    }
}

/// A refused capture start as the renderer receives it: the closed failure
/// and the status snapshot after it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CaptureStartRefusal {
    #[serde(flatten)]
    pub failure: crate::audio::capture::CaptureStartFailure,
    pub snapshot: crate::events::PipelineStatus,
}

/// A capture Stop that did not complete cleanly, with the status snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CaptureStopFailure {
    pub snapshot: crate::events::PipelineStatus,
}

/// Why a transcription start was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionRefusalReason {
    /// The capture it names is not the live one.
    CaptureNotRunning,
    /// Its capture stopped while transcription was starting.
    CaptureLost,
    /// Its speech thread could not be started; the start was undone.
    StartFailed,
}

/// A refused transcription start, with the status snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TranscriptionRefusal {
    pub reason: TranscriptionRefusalReason,
    pub snapshot: crate::events::PipelineStatus,
}

/// Why an ordered command was refused as stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleCommandReason {
    /// Another renderer realm attached since its epoch was issued.
    StaleAttachment,
    /// A newer command of its attachment already executed.
    OutOfOrder,
}

/// A refused stale command, with the status snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StaleCommand {
    pub reason: StaleCommandReason,
    pub snapshot: crate::events::PipelineStatus,
}

/// Borrowed mirror of the pre-ec13 wire contract. Keeping the legacy mapping
/// separate lets [`AppError::RuntimeDiagnostic`] use `diagnostic` without
/// changing any unit, tuple, or struct variant already consumed by the UI.
#[derive(serde::Serialize)]
#[serde(tag = "code", content = "message", rename_all = "snake_case")]
enum LegacyAppErrorWire<'a> {
    Io(&'a str),
    CredentialMissing {
        key: &'a str,
    },
    AwsCredentialExpired,
    AwsRegionInvalid {
        region: &'a str,
    },
    GeminiRateLimited,
    ModelNotFound {
        name: &'a str,
    },
    ProviderUnavailable {
        provider: &'a str,
        required_feature: &'a str,
    },
    ProviderDeferred {
        provider_id: &'a str,
        display_name: &'a str,
    },
    ArtifactTooLarge {
        artifact_class: &'a str,
        size_bytes: u64,
        ceiling_bytes: u64,
    },
    SessionArtifactBusy {
        artifact_class: &'a str,
    },
    SessionArtifactUnreadable {
        artifact_class: &'a str,
        reason: SessionArtifactUnreadableReason,
    },
    CaptureStartFailed(&'a CaptureStartRefusal),
    CaptureStopFailed(&'a CaptureStopFailure),
    TranscriptionRefused(&'a TranscriptionRefusal),
    CaptureAttachSuperseded,
    StaleCommand(&'a StaleCommand),
    SpeakerSessionChanged,
    SpeakerClusterUnknown,
    SpeakerNotLinked,
    SpeakerEditNotSaved,
    SpeakerEditOutcomeUnknown,
    SpeakerInvalidName,
    SpeakerSelfNameMissing,
    SpeakerStateUnavailable,
    PrivacyPolicyBlocked {
        mode: &'a str,
        action: &'a str,
        provider: &'a str,
        data_classes: &'a [String],
        reason: &'a str,
    },
    SessionInvalid {
        reason: &'a str,
    },
    NetworkTimeout {
        service: &'a str,
    },
    Unknown(&'a str),
}

#[derive(serde::Serialize)]
struct RuntimeDiagnosticAppErrorWire<'a> {
    code: &'static str,
    diagnostic: &'a RuntimeDiagnostic,
}

impl serde::Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let legacy = match self {
            Self::RuntimeDiagnostic(diagnostic) => {
                return serde::Serialize::serialize(
                    &RuntimeDiagnosticAppErrorWire {
                        code: "runtime_diagnostic",
                        diagnostic,
                    },
                    serializer,
                );
            }
            Self::Io(message) => LegacyAppErrorWire::Io(message),
            Self::CredentialMissing { key } => LegacyAppErrorWire::CredentialMissing { key },
            Self::AwsCredentialExpired => LegacyAppErrorWire::AwsCredentialExpired,
            Self::AwsRegionInvalid { region } => LegacyAppErrorWire::AwsRegionInvalid { region },
            Self::GeminiRateLimited => LegacyAppErrorWire::GeminiRateLimited,
            Self::ModelNotFound { name } => LegacyAppErrorWire::ModelNotFound { name },
            Self::ProviderUnavailable {
                provider,
                required_feature,
            } => LegacyAppErrorWire::ProviderUnavailable {
                provider,
                required_feature,
            },
            Self::ProviderDeferred {
                provider_id,
                display_name,
            } => LegacyAppErrorWire::ProviderDeferred {
                provider_id,
                display_name,
            },
            Self::ArtifactTooLarge {
                artifact_class,
                size_bytes,
                ceiling_bytes,
            } => LegacyAppErrorWire::ArtifactTooLarge {
                artifact_class,
                size_bytes: *size_bytes,
                ceiling_bytes: *ceiling_bytes,
            },
            Self::SessionArtifactBusy { artifact_class } => {
                LegacyAppErrorWire::SessionArtifactBusy { artifact_class }
            }
            Self::SessionArtifactUnreadable {
                artifact_class,
                reason,
            } => LegacyAppErrorWire::SessionArtifactUnreadable {
                artifact_class,
                reason: *reason,
            },
            Self::CaptureStartFailed(refusal) => LegacyAppErrorWire::CaptureStartFailed(refusal),
            Self::CaptureStopFailed(failure) => LegacyAppErrorWire::CaptureStopFailed(failure),
            Self::TranscriptionRefused(refusal) => {
                LegacyAppErrorWire::TranscriptionRefused(refusal)
            }
            Self::CaptureAttachSuperseded => LegacyAppErrorWire::CaptureAttachSuperseded,
            Self::StaleCommand(stale) => LegacyAppErrorWire::StaleCommand(stale),
            Self::SpeakerSessionChanged => LegacyAppErrorWire::SpeakerSessionChanged,
            Self::SpeakerClusterUnknown => LegacyAppErrorWire::SpeakerClusterUnknown,
            Self::SpeakerNotLinked => LegacyAppErrorWire::SpeakerNotLinked,
            Self::SpeakerEditNotSaved => LegacyAppErrorWire::SpeakerEditNotSaved,
            Self::SpeakerEditOutcomeUnknown => LegacyAppErrorWire::SpeakerEditOutcomeUnknown,
            Self::SpeakerInvalidName => LegacyAppErrorWire::SpeakerInvalidName,
            Self::SpeakerSelfNameMissing => LegacyAppErrorWire::SpeakerSelfNameMissing,
            Self::SpeakerStateUnavailable => LegacyAppErrorWire::SpeakerStateUnavailable,
            Self::PrivacyPolicyBlocked {
                mode,
                action,
                provider,
                data_classes,
                reason,
            } => LegacyAppErrorWire::PrivacyPolicyBlocked {
                mode,
                action,
                provider,
                data_classes,
                reason,
            },
            Self::SessionInvalid { reason } => LegacyAppErrorWire::SessionInvalid { reason },
            Self::NetworkTimeout { service } => LegacyAppErrorWire::NetworkTimeout { service },
            Self::Unknown(message) => LegacyAppErrorWire::Unknown(message),
        };

        serde::Serialize::serialize(&legacy, serializer)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppError::RuntimeDiagnostic(diagnostic) => fmt::Display::fmt(diagnostic, f),
            AppError::Io(msg) => write!(f, "I/O error: {}", msg),
            AppError::CredentialMissing { key } => {
                write!(f, "Credential missing: {}", key)
            }
            AppError::AwsCredentialExpired => write!(f, "AWS credentials have expired"),
            AppError::AwsRegionInvalid { region } => {
                write!(f, "Invalid AWS region: {}", region)
            }
            AppError::GeminiRateLimited => write!(f, "Gemini API rate limited"),
            AppError::ModelNotFound { name } => write!(f, "Model not found: {}", name),
            AppError::ProviderUnavailable {
                provider,
                required_feature,
            } => write!(
                f,
                "{} is unavailable in this build; rebuild with {}",
                provider, required_feature
            ),
            AppError::ProviderDeferred {
                provider_id,
                display_name,
            } => write!(
                f,
                "{} ({}) is not enabled for new sessions in the current MVP",
                display_name, provider_id
            ),
            AppError::PrivacyPolicyBlocked {
                mode,
                action,
                provider,
                data_classes,
                reason,
            } => write!(
                f,
                "Privacy policy blocked {} for {} in mode {} ({}): {}",
                action,
                provider,
                mode,
                data_classes.join(", "),
                reason
            ),
            AppError::SessionInvalid { reason } => {
                write!(f, "Invalid session state: {}", reason)
            }
            AppError::NetworkTimeout { service } => {
                write!(f, "Network timeout calling {}", service)
            }
            AppError::ArtifactTooLarge {
                artifact_class,
                size_bytes,
                ceiling_bytes,
            } => write!(
                f,
                "{} artifact is {} bytes, exceeding the {}-byte ceiling; this session predates the artifact-size fix",
                artifact_class, size_bytes, ceiling_bytes
            ),
            AppError::SessionArtifactBusy { artifact_class } => write!(
                f,
                "{artifact_class} artifact is being written; read it again"
            ),
            AppError::SessionArtifactUnreadable {
                artifact_class,
                reason,
            } => write!(
                f,
                "{artifact_class} artifact is unreadable ({})",
                reason.as_str()
            ),
            AppError::CaptureStartFailed(refusal) => match refusal.failure.source_index {
                Some(index) => write!(
                    f,
                    "Capture start failed: {} (source {})",
                    refusal.failure.reason,
                    index + 1
                ),
                None => write!(f, "Capture start failed: {}", refusal.failure.reason),
            },
            AppError::CaptureStopFailed(_) => write!(f, "Capture stop did not complete cleanly"),
            AppError::TranscriptionRefused(refusal) => match refusal.reason {
                TranscriptionRefusalReason::CaptureNotRunning => {
                    write!(f, "Cannot start transcription: capture is not running")
                }
                TranscriptionRefusalReason::CaptureLost => write!(
                    f,
                    "Cannot start transcription: capture stopped while transcription was starting"
                ),
                TranscriptionRefusalReason::StartFailed => {
                    write!(f, "Transcription could not start; nothing was left running")
                }
            },
            AppError::CaptureAttachSuperseded => {
                write!(f, "A superseded window's capture attach was refused")
            }
            AppError::StaleCommand(stale) => match stale.reason {
                StaleCommandReason::StaleAttachment => {
                    write!(f, "A command from a superseded window was refused")
                }
                StaleCommandReason::OutOfOrder => write!(
                    f,
                    "A command older than one already executed from this window was refused"
                ),
            },
            AppError::SpeakerSessionChanged => {
                write!(f, "This is no longer the current session")
            }
            AppError::SpeakerClusterUnknown => {
                write!(f, "That speaker is no longer in this session")
            }
            AppError::SpeakerNotLinked => {
                write!(f, "That speaker is not linked to a name")
            }
            AppError::SpeakerEditNotSaved => {
                write!(f, "The speaker change could not be saved")
            }
            AppError::SpeakerEditOutcomeUnknown => {
                write!(f, "The speaker change may not have been saved")
            }
            AppError::SpeakerInvalidName => {
                write!(f, "Invalid or reserved speaker name")
            }
            AppError::SpeakerSelfNameMissing => {
                write!(f, "Set your display name first")
            }
            AppError::SpeakerStateUnavailable => {
                write!(f, "Speaker state is unavailable")
            }
            AppError::Unknown(msg) => write!(f, "{}", msg),
        }
    }
}

impl std::error::Error for AppError {}

impl AppError {
    /// Convert an unclassified provider/native failure without retaining or
    /// formatting its source. Callers should prefer a structural category when
    /// one is available; genuinely unknown input fails closed as `internal`.
    pub fn from_unclassified_runtime_error<T: ?Sized>(
        _source: &T,
        context: RuntimeDiagnosticContext,
    ) -> Self {
        RuntimeDiagnostic::internal(context).into()
    }
}

impl From<RuntimeDiagnostic> for AppError {
    fn from(diagnostic: RuntimeDiagnostic) -> Self {
        Self::RuntimeDiagnostic(diagnostic)
    }
}

impl From<RuntimeErrorDiagnostic> for AppError {
    fn from(error: RuntimeErrorDiagnostic) -> Self {
        RuntimeDiagnostic::from(error).into()
    }
}

impl From<CredentialError> for AppError {
    fn from(error: CredentialError) -> Self {
        RuntimeDiagnostic::from(error).into()
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Io(e.to_string())
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        AppError::Unknown(message)
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        AppError::Unknown(message.to_string())
    }
}

/// Lossy conversion to `String` for older helper boundaries that still need a
/// plain error message. The frontend loses the structured `code`, so prefer
/// bubbling `AppError` end-to-end where possible.
impl From<AppError> for String {
    fn from(e: AppError) -> Self {
        e.to_string()
    }
}

/// Convenience alias so command bodies can write `Result<T>` instead of
/// `std::result::Result<T, AppError>`.
pub type Result<T> = std::result::Result<T, AppError>;

/// Redact secrets before returning provider diagnostics to UI-visible errors.
///
/// This keeps status codes, provider names, and response context intact while
/// preventing echoing endpoints from reflecting submitted credentials back into
/// React state or logs.
pub fn redact_known_secrets<I, S>(message: &str, secrets: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut redacted = message.to_string();
    for secret in secrets {
        let secret = secret.as_ref().trim();
        if secret.len() >= 4 {
            redacted = redacted.replace(secret, REDACTED_SECRET);
        }
    }

    redacted
}

fn credential_field_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?ix)
            (
                \b(?:authorization|api[_-]?key|access[_-]?token|refresh[_-]?token|
                    id[_-]?token|client[_-]?secret|secret|token)\b
                ["']?
                \s*[:=]\s*
                (?:(?:bearer|token)\s+)?
                ["']?
            )
            [^"',;&}]+
            "#,
        )
        .expect("credential field regex compiles")
    })
}

fn auth_scheme_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)(\b(?:bearer|token)\s+)[A-Za-z0-9._~+/=-]{8,}"#)
            .expect("auth scheme regex compiles")
    })
}

fn url_query_credential_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)([?&](?:api[_-]?key|key|token|access[_-]?token|refresh[_-]?token|secret)=)[^&#\s"']+"#,
        )
            .expect("url query credential regex compiles")
    })
}

fn url_userinfo_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)((?:https?|wss?)://)[^/@\s"']+@"#).expect("url userinfo regex compiles")
    })
}

fn aws_access_key_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"#).expect("aws access key regex compiles")
    })
}

fn sk_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\bsk-[A-Za-z0-9][A-Za-z0-9._-]{8,}\b"#).expect("sk regex"))
}

fn redact_with_prefix(input: &str, regex: &Regex) -> String {
    regex
        .replace_all(input, |caps: &Captures<'_>| {
            let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            format!("{prefix}{REDACTED_SECRET}")
        })
        .into_owned()
}

fn redact_known_secret_patterns(message: &str) -> String {
    let redacted = redact_with_prefix(message, credential_field_regex());
    let redacted = redact_with_prefix(&redacted, auth_scheme_regex());
    let redacted = redact_with_prefix(&redacted, url_query_credential_regex());
    let redacted = url_userinfo_regex()
        .replace_all(&redacted, |caps: &Captures<'_>| {
            let scheme = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            format!("{scheme}{REDACTED_SECRET}@")
        })
        .into_owned();
    let redacted = aws_access_key_regex()
        .replace_all(&redacted, REDACTED_SECRET)
        .into_owned();
    sk_token_regex()
        .replace_all(&redacted, REDACTED_SECRET)
        .into_owned()
}

/// Redact known secrets and return a bounded character excerpt for provider
/// response bodies.
pub fn redacted_error_excerpt<I, S>(body: &str, secrets: I, max_chars: usize) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    redact_known_secret_patterns(&redact_known_secrets(body, secrets))
        .chars()
        .take(max_chars)
        .collect()
}

/// Redact a bounded diagnostic string before it can reach UI-visible events or
/// logs. Use this for WebSocket close reasons, protocol errors, and transport
/// errors where the text is not strictly an HTTP response body.
pub fn redacted_provider_diagnostic<I, S>(message: &str, secrets: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    redacted_error_excerpt(message, secrets, 500)
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_ipc_contract::{
        credential_contract::{
            BuiltInCredentialSetId, CredentialErrorCode, CredentialSafeRecoveryAction,
            CredentialSetId,
        },
        runtime_diagnostic::{
            RuntimeErrorCode, RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
        },
    };

    #[test]
    fn typed_credential_error_converts_without_altering_the_e11c_tuple() {
        let credential = CredentialError {
            code: CredentialErrorCode::AccessDenied,
            retryable: false,
            recovery_action: CredentialSafeRecoveryAction::ReenterCredential,
            set_id: Some(CredentialSetId::BuiltIn(BuiltInCredentialSetId::Openai)),
        };
        let app_error = AppError::from(credential.clone());

        assert_eq!(
            serde_json::to_value(&app_error).expect("typed AppError JSON"),
            serde_json::json!({
                "code": "runtime_diagnostic",
                "diagnostic": {
                    "kind": "credential",
                    "detail": {
                        "code": "access_denied",
                        "retryable": false,
                        "recovery_action": "reenter_credential",
                        "set_id": "openai",
                    },
                },
            })
        );
        assert!(
            !serde_json::to_value(&app_error)
                .expect("typed AppError JSON")
                .as_object()
                .expect("typed AppError object")
                .contains_key("message")
        );
        match app_error {
            AppError::RuntimeDiagnostic(RuntimeDiagnostic::Credential(actual)) => {
                assert_eq!(actual, credential);
            }
            other => panic!("expected typed credential diagnostic, got {other:?}"),
        }
    }

    #[test]
    fn typed_runtime_error_converts_structurally() {
        let runtime = RuntimeErrorDiagnostic::new(
            RuntimeErrorCode::NetworkUnreachable,
            true,
            RuntimeSafeRecoveryAction::CheckNetwork,
            RuntimeDiagnosticContext::new(RuntimeOperation::ProviderReadiness)
                .with_transport(RuntimeTransport::Http),
        );
        let app_error = AppError::from(runtime);

        assert_eq!(
            serde_json::to_value(&app_error).expect("typed AppError JSON"),
            serde_json::json!({
                "code": "runtime_diagnostic",
                "diagnostic": {
                    "kind": "runtime",
                    "detail": {
                        "code": "network_unreachable",
                        "retryable": true,
                        "recovery_action": "check_network",
                        "context": {
                            "operation": "provider_readiness",
                            "transport": "http",
                        },
                    },
                },
            })
        );
        assert!(
            !serde_json::to_value(&app_error)
                .expect("typed AppError JSON")
                .as_object()
                .expect("typed AppError object")
                .contains_key("message")
        );
        assert_eq!(app_error.to_string(), "runtime/network_unreachable");
    }

    #[test]
    fn unknown_native_provider_input_maps_to_internal_without_text_or_dimensions() {
        #[allow(dead_code)]
        struct UnclassifiedSource {
            secret: String,
            response_body: String,
            private_path: String,
            native_prose: String,
            request_id: String,
            fingerprint: String,
            exact_secret_length: usize,
            exact_body_length: usize,
        }

        let source = UnclassifiedSource {
            secret: "EC13_SECRET_VALUE_CANARY_ALPHA".into(),
            response_body: "EC13_PROVIDER_BODY_CANARY_BRAVO".into(),
            private_path: "/home/private-user/.config/ec13/credential-store".into(),
            native_prose: "EC13 native adapter denied the private item".into(),
            request_id: "req_ec13_charlie_7f2a".into(),
            fingerprint: "sha256:ec13-delta-deterministic".into(),
            exact_secret_length: 4_096_731,
            exact_body_length: 7_919_977,
        };
        let app_error = AppError::from_unclassified_runtime_error(
            &source,
            RuntimeDiagnosticContext::new(RuntimeOperation::ProviderRequest)
                .with_transport(RuntimeTransport::Sdk),
        );
        let serialized = serde_json::to_string(&app_error).expect("typed AppError JSON");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serialized).expect("valid JSON"),
            serde_json::json!({
                "code": "runtime_diagnostic",
                "diagnostic": {
                    "kind": "runtime",
                    "detail": {
                        "code": "internal",
                        "retryable": false,
                        "recovery_action": "none",
                        "context": {
                            "operation": "provider_request",
                            "transport": "sdk",
                        },
                    },
                },
            })
        );
        assert!(
            !serde_json::from_str::<serde_json::Value>(&serialized)
                .expect("valid JSON")
                .as_object()
                .expect("typed AppError object")
                .contains_key("message")
        );
        for forbidden in [
            source.secret.as_str(),
            source.response_body.as_str(),
            source.private_path.as_str(),
            source.native_prose.as_str(),
            source.request_id.as_str(),
            source.fingerprint.as_str(),
            "4096731",
            "7919977",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "unclassified source escaped typed boundary: {forbidden}"
            );
        }
        assert_eq!(app_error.to_string(), "runtime/internal");
    }

    #[test]
    fn legacy_wire_shapes_are_exhaustively_unchanged() {
        let cases = [
            (
                AppError::Io("disk full".into()),
                serde_json::json!({"code": "io", "message": "disk full"}),
            ),
            (
                AppError::CredentialMissing {
                    key: "aws_secret_key".into(),
                },
                serde_json::json!({
                    "code": "credential_missing",
                    "message": {"key": "aws_secret_key"},
                }),
            ),
            (
                AppError::AwsCredentialExpired,
                serde_json::json!({"code": "aws_credential_expired"}),
            ),
            (
                AppError::AwsRegionInvalid {
                    region: "xx-fake-1".into(),
                },
                serde_json::json!({
                    "code": "aws_region_invalid",
                    "message": {"region": "xx-fake-1"},
                }),
            ),
            (
                AppError::GeminiRateLimited,
                serde_json::json!({"code": "gemini_rate_limited"}),
            ),
            (
                AppError::ModelNotFound {
                    name: "missing-model.bin".into(),
                },
                serde_json::json!({
                    "code": "model_not_found",
                    "message": {"name": "missing-model.bin"},
                }),
            ),
            (
                AppError::ProviderUnavailable {
                    provider: "LocalWhisper".into(),
                    required_feature: "asr-whisper".into(),
                },
                serde_json::json!({
                    "code": "provider_unavailable",
                    "message": {
                        "provider": "LocalWhisper",
                        "required_feature": "asr-whisper",
                    },
                }),
            ),
            (
                AppError::ProviderDeferred {
                    provider_id: "asr.local_whisper".into(),
                    display_name: "Local Whisper".into(),
                },
                serde_json::json!({
                    "code": "provider_deferred",
                    "message": {"provider_id": "asr.local_whisper", "display_name": "Local Whisper"},
                }),
            ),
            (
                AppError::ArtifactTooLarge {
                    artifact_class: "materialized_graph".into(),
                    size_bytes: 156_579_416,
                    ceiling_bytes: 24 * 1024 * 1024,
                },
                serde_json::json!({
                    "code": "artifact_too_large",
                    "message": {
                        "artifact_class": "materialized_graph",
                        "size_bytes": 156_579_416,
                        "ceiling_bytes": 24 * 1024 * 1024,
                    },
                }),
            ),
            (
                AppError::SessionArtifactBusy {
                    artifact_class: "diarization_events",
                },
                serde_json::json!({
                    "code": "session_artifact_busy",
                    "message": {"artifact_class": "diarization_events"},
                }),
            ),
            (
                AppError::SessionArtifactUnreadable {
                    artifact_class: "materialized_graph",
                    reason: SessionArtifactUnreadableReason::InvalidContent,
                },
                serde_json::json!({
                    "code": "session_artifact_unreadable",
                    "message": {"artifact_class": "materialized_graph", "reason": "invalid_content"},
                }),
            ),
            (
                AppError::SessionArtifactUnreadable {
                    artifact_class: "session_inventory",
                    reason: SessionArtifactUnreadableReason::Io,
                },
                serde_json::json!({
                    "code": "session_artifact_unreadable",
                    "message": {"artifact_class": "session_inventory", "reason": "io"},
                }),
            ),
            (
                AppError::PrivacyPolicyBlocked {
                    mode: "local_only".into(),
                    action: "transcription".into(),
                    provider: "remote".into(),
                    data_classes: vec!["audio".into(), "transcript".into()],
                    reason: "cloud transfer disabled".into(),
                },
                serde_json::json!({
                    "code": "privacy_policy_blocked",
                    "message": {
                        "mode": "local_only",
                        "action": "transcription",
                        "provider": "remote",
                        "data_classes": ["audio", "transcript"],
                        "reason": "cloud transfer disabled",
                    },
                }),
            ),
            (
                AppError::SessionInvalid {
                    reason: "capture not running".into(),
                },
                serde_json::json!({
                    "code": "session_invalid",
                    "message": {"reason": "capture not running"},
                }),
            ),
            (
                AppError::NetworkTimeout {
                    service: "provider readiness".into(),
                },
                serde_json::json!({
                    "code": "network_timeout",
                    "message": {"service": "provider readiness"},
                }),
            ),
            (
                AppError::SpeakerSessionChanged,
                serde_json::json!({"code": "speaker_session_changed"}),
            ),
            (
                AppError::SpeakerClusterUnknown,
                serde_json::json!({"code": "speaker_cluster_unknown"}),
            ),
            (
                AppError::SpeakerNotLinked,
                serde_json::json!({"code": "speaker_not_linked"}),
            ),
            (
                AppError::SpeakerEditNotSaved,
                serde_json::json!({"code": "speaker_edit_not_saved"}),
            ),
            (
                AppError::SpeakerEditOutcomeUnknown,
                serde_json::json!({"code": "speaker_edit_outcome_unknown"}),
            ),
            (
                AppError::SpeakerInvalidName,
                serde_json::json!({"code": "speaker_invalid_name"}),
            ),
            (
                AppError::SpeakerSelfNameMissing,
                serde_json::json!({"code": "speaker_self_name_missing"}),
            ),
            (
                AppError::SpeakerStateUnavailable,
                serde_json::json!({"code": "speaker_state_unavailable"}),
            ),
            (
                AppError::Unknown("legacy failure".into()),
                serde_json::json!({"code": "unknown", "message": "legacy failure"}),
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(
                serde_json::to_value(&error).expect("legacy AppError JSON"),
                expected,
                "legacy AppError wire drifted for {error:?}"
            );
        }
    }

    #[test]
    fn io_error_converts_via_from() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let app_err: AppError = io_err.into();
        match app_err {
            AppError::Io(msg) => assert!(msg.contains("no such file")),
            other => panic!("expected AppError::Io, got {:?}", other),
        }
    }

    #[test]
    fn legacy_string_errors_convert_to_unknown_payload() {
        let app_err: AppError = "legacy failure".to_string().into();
        let json = serde_json::to_value(&app_err).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "code": "unknown",
                "message": "legacy failure",
            })
        );
    }

    #[test]
    fn display_formats_all_variants_readably() {
        assert_eq!(
            AppError::CredentialMissing {
                key: "gemini_api_key".to_string()
            }
            .to_string(),
            "Credential missing: gemini_api_key"
        );
        assert_eq!(
            AppError::AwsRegionInvalid {
                region: "xx-fake-1".to_string()
            }
            .to_string(),
            "Invalid AWS region: xx-fake-1"
        );
        assert_eq!(
            AppError::AwsCredentialExpired.to_string(),
            "AWS credentials have expired"
        );
        assert_eq!(
            AppError::ProviderUnavailable {
                provider: "LocalLlama".to_string(),
                required_feature: "local-ml or llm-llama".to_string(),
            }
            .to_string(),
            "LocalLlama is unavailable in this build; rebuild with local-ml or llm-llama"
        );
        assert_eq!(
            AppError::ProviderDeferred {
                provider_id: "realtime_agent.gemini_live".to_string(),
                display_name: "Gemini Live".to_string(),
            }
            .to_string(),
            "Gemini Live (realtime_agent.gemini_live) is not enabled for new sessions in the current MVP"
        );
        // String round-trip via From<AppError> for String.
        let s: String = AppError::Unknown("boom".to_string()).into();
        assert_eq!(s, "boom");
    }

    #[test]
    fn redacts_known_secrets_from_provider_errors() {
        let body = r#"{"error":"invalid token sk-test-provider-secret-123"}"#;
        let redacted = redact_known_secrets(body, ["sk-test-provider-secret-123"]);

        assert!(!redacted.contains("sk-test-provider-secret-123"));
        assert!(redacted.contains(REDACTED_SECRET));
        assert!(redacted.contains("invalid token"));
    }

    #[test]
    fn redacted_error_excerpt_redacts_before_truncating() {
        let body = format!(
            "{}{}",
            "x".repeat(180),
            " sk-test-provider-secret-123 echoed"
        );
        let redacted = redacted_error_excerpt(&body, ["sk-test-provider-secret-123"], 200);

        assert!(!redacted.contains("sk-test-provider-secret-123"));
        assert!(redacted.contains(REDACTED_SECRET));
        assert!(redacted.chars().count() <= 200);
    }

    #[test]
    fn redacted_error_excerpt_redacts_common_provider_secret_patterns() {
        let body = concat!(
            r#"{"api_key":"sk-live-provider-secret-12345","#,
            r#""authorization":"Bearer bearer-token-secret-12345","#,
            r#""access_token":"access-token-secret-12345"} "#,
            "url=https://user:pass@example.com/v1?api_key=query-secret-12345 ",
            "ws=wss://ws-user:ws-pass@example.com/v1?token=ws-token-secret-12345 ",
            "aws=AKIA1234567890ABCDEF"
        );
        let redacted = redacted_error_excerpt(body, std::iter::empty::<&str>(), 1000);

        for leaked in [
            "sk-live-provider-secret-12345",
            "bearer-token-secret-12345",
            "access-token-secret-12345",
            "user:pass",
            "ws-user:ws-pass",
            "ws-token-secret-12345",
            "query-secret-12345",
            "AKIA1234567890ABCDEF",
        ] {
            assert!(
                !redacted.contains(leaked),
                "redacted excerpt leaked {leaked}: {redacted}"
            );
        }
        assert!(redacted.matches(REDACTED_SECRET).count() >= 5);
        assert!(redacted.contains("example.com"));
    }

    #[test]
    fn redacted_provider_diagnostic_bounds_websocket_close_reasons() {
        let key = "dg-websocket-secret";
        let message = format!(
            "Close(Some(CloseFrame {{ code: Policy, reason: \"bad token {key} Authorization: Bearer bearer-secret-12345 wss://user:pass@example.com?api_key=url-secret-12345 aws AKIA1234567890ABCDEF {}\" }}))",
            "x".repeat(700)
        );

        let redacted = redacted_provider_diagnostic(&message, [key]);

        assert!(!redacted.contains(key));
        assert!(!redacted.contains("bearer-secret-12345"));
        assert!(!redacted.contains("user:pass"));
        assert!(!redacted.contains("url-secret-12345"));
        assert!(!redacted.contains("AKIA1234567890ABCDEF"));
        assert!(redacted.contains(REDACTED_SECRET));
        assert!(redacted.chars().count() <= 500);
    }
}
