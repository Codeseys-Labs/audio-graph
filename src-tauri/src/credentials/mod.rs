//! Credential management for provider API keys.
//!
//! Production desktop builds use the OS credential store by default: macOS
//! Keychain, Windows Credential Manager, and Linux Secret Service via
//! `keyring`. Legacy `credentials.yaml` is still supported as a non-destructive
//! import source and as an explicit headless/dev fallback backend selected with
//! `AUDIO_GRAPH_CREDENTIAL_BACKEND`.
//!
//! NOTE: credentials are intentionally separate from Tauri app data / model
//! cache (`app_data_dir()` = `…/com.rsac.audiograph/`, by bundle id), so
//! secrets and downloaded models don't share a tree. Secrets are zeroized in
//! memory (`ZeroizeOnDrop`) and fallback files are locked owner-only on save
//! (`fs_util::set_owner_only`).
//!
//! ## Read precedence (default keychain backend)
//!
//! When the OS keychain is the active backend, a single key is resolved in
//! this order:
//! 1. **Delete tombstone** — a key marked deleted reads as missing, even if a
//!    stale value lingers in the keychain or `credentials.yaml`.
//! 2. **Edited `credentials.yaml` override** — for a key already migrated to
//!    the keychain, a present, non-empty plaintext entry in `credentials.yaml`
//!    OVERRIDES the keychain value. This makes hand-edits to the legacy file
//!    take effect instead of being silently ignored (otherwise a stale
//!    keychain copy shadows the edit and the provider 401s). The snapshot
//!    source label for such a key is `file_override`.
//! 3. **Keychain value** — the migrated value as stored in the OS keychain.
//! 4. **Imported / fallback file value** — for keys not yet in the keychain.

// Keep v2 dormant until the Tauri composition in #157.
#[allow(dead_code)]
pub(crate) mod adapters;
#[allow(dead_code)]
pub(crate) mod domain;
#[cfg(test)]
mod fake;
#[allow(dead_code)]
pub(crate) mod filesystem_policy;
pub(crate) mod install_read;
#[allow(dead_code)]
pub(crate) mod runtime;
#[allow(dead_code)]
pub(crate) mod service;
#[cfg(test)]
mod test_support;

use crate::crash_handler::{RedactedPanicOp, with_redacted_panic_scope};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Process-wide serialization lock for credential read-modify-write sequences.
///
/// The presence probe (`load_with_source`) is a hidden WRITE: it rewrites
/// `credentials-state.yaml` (`mark_present_keys`) and imports untracked YAML
/// keys into the OS keychain (`import_missing_from_yaml`). PR #70 multiplied its
/// call sites (App mount + ExpressSetup mount + Settings hydrate + Retry +
/// post-save refresh), several of which fire within the same tick. Without
/// serialization, two probes each load the state file, compute independent
/// `CredentialMigrationState` copies, and last-writer-wins on the whole-file
/// rewrite can DROP a `mark_deleted` tombstone recorded by a concurrent
/// `delete_credential` — resurrecting a just-deleted key from `credentials.yaml`
/// on the next load (audio-graph-cf22 / cred-review M1). The same shape reverts
/// a save's `mark_migrated`, re-arming YAML import over a fresh keychain value.
///
/// Holding this lock across every `DefaultCredentialBackend` load/set/delete/
/// save makes those read-modify-write sequences mutually exclusive, so a
/// tombstone (or a `mark_migrated`) can never be reverted by an interleaved
/// probe. Mirrors `settings::SETTINGS_IO_LOCK` (which does not cover credential
/// files). Recovers from poisoning for the same reason: a panic mid-write can't
/// corrupt the `()` payload, and refusing to touch credentials again after one
/// panic would be worse than proceeding.
static CREDENTIAL_IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Acquire the process-wide credential I/O lock (see [`CREDENTIAL_IO_LOCK`]).
fn lock_credential_io() -> MutexGuard<'static, ()> {
    CREDENTIAL_IO_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

use audio_graph_ipc_contract::credential_contract::{
    CredentialError, CredentialErrorCode as Code, CredentialSafeRecoveryAction as Action,
};
use audio_graph_ipc_contract::runtime_diagnostic::RuntimeDiagnostic;

/// The v1 backend discards native errors at the adapter boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(into = "RuntimeDiagnostic")]
pub struct LegacyCredentialError(pub(crate) Code);

impl std::fmt::Display for LegacyCredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "credential/{}", self.0.as_str())
    }
}

impl std::error::Error for LegacyCredentialError {}

impl From<LegacyCredentialError> for RuntimeDiagnostic {
    fn from(error: LegacyCredentialError) -> Self {
        let (retryable, recovery_action) = match error.0 {
            Code::Locked => (true, Action::UnlockStore),
            Code::AccessDenied | Code::PermissionHardeningFailed => {
                (false, Action::RepairPermissions)
            }
            Code::Cancelled | Code::StoreUnavailable => (true, Action::Retry),
            Code::StoreUnsupported => (false, Action::ChooseSupportedBackend),
            Code::LegacyCleanupRequired => (false, Action::RunCleanup),
            Code::CorruptRecord | Code::AmbiguousMatch | Code::CommitUnknown => {
                (false, Action::Reconcile)
            }
            Code::Missing => (false, Action::ReenterCredential),
            _ => (false, Action::None),
        };
        CredentialError {
            code: error.0,
            retryable,
            recovery_action,
            set_id: None,
        }
        .into()
    }
}

impl From<LegacyCredentialError> for crate::error::AppError {
    fn from(error: LegacyCredentialError) -> Self {
        RuntimeDiagnostic::from(error).into()
    }
}

impl From<LegacyCredentialError> for String {
    fn from(error: LegacyCredentialError) -> Self {
        error.to_string()
    }
}

fn io_error(error: &std::io::Error) -> LegacyCredentialError {
    use std::io::ErrorKind;
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(32 | 33)) {
        // ERROR_SHARING_VIOLATION or ERROR_LOCK_VIOLATION.
        return LegacyCredentialError(Code::Locked);
    }
    LegacyCredentialError(match error.kind() {
        // Reads treat an absent file as an empty store before this point, so a
        // missing path here vanished mid-write: a retry recreates it.
        ErrorKind::NotFound => Code::StoreUnavailable,
        ErrorKind::PermissionDenied => Code::AccessDenied,
        ErrorKind::WouldBlock => Code::Locked,
        // A directory where a credential file belongs, as the read path reports it.
        ErrorKind::InvalidData | ErrorKind::IsADirectory => Code::CorruptRecord,
        ErrorKind::NotConnected | ErrorKind::ConnectionRefused => Code::StoreUnavailable,
        _ => Code::Internal,
    })
}

/// The keychain call a failure came from. Only a Secret Service prompt needs
/// it: see `secret_service_code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeychainOp {
    Read,
    Write,
    Delete,
}

fn keyring_error(error: keyring::Error, op: KeychainOp) -> LegacyCredentialError {
    use keyring::Error;
    LegacyCredentialError(match error {
        Error::NoEntry => Code::Missing,
        Error::NoStorageAccess(native) => {
            return native_error(native.as_ref(), Code::StoreUnavailable, op);
        }
        Error::PlatformFailure(native) => return native_error(native.as_ref(), Code::Internal, op),
        Error::BadEncoding(_) | Error::BadDataFormat(_, _) | Error::BadStoreFormat(_) => {
            Code::CorruptRecord
        }
        Error::NoDefaultStore => Code::StoreUnavailable,
        Error::NotSupportedByStore(_) => Code::StoreUnsupported,
        Error::Ambiguous(_) => Code::AmbiguousMatch,
        Error::TooLong(_, _) => Code::PayloadTooLarge,
        Error::Invalid(_, _) => Code::InvalidCredentialSet,
        _ => Code::Internal,
    })
}

/// Map the platform error keyring boxes. On Windows the typed route is the
/// vendored store's one re-export: upstream keeps the type private (#541).
/// The downcasts match one exact type; scripts/check-credential-error-types.py
/// keeps the app's copies the ones keyring's stores box.
fn native_error(
    native: &(dyn std::error::Error + 'static),
    fallback: Code,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] op: KeychainOp,
) -> LegacyCredentialError {
    if let Some(error) = native.downcast_ref::<std::io::Error>() {
        return io_error(error);
    }
    #[cfg(target_os = "linux")]
    if let Some(error) = native.downcast_ref::<secret_service::Error>() {
        return LegacyCredentialError(secret_service_code(error, op));
    }
    #[cfg(target_os = "macos")]
    if let Some(error) = native.downcast_ref::<security_framework::base::Error>() {
        return LegacyCredentialError(keychain_status_code(error.code()));
    }
    #[cfg(target_os = "windows")]
    if let Some(error) = native.downcast_ref::<windows_native_keyring_store::PlatformError>() {
        return LegacyCredentialError(wincred_code(error.0));
    }
    LegacyCredentialError(fallback)
}

/// Secret Service failures, as the typed `secret_service::Error` keyring boxes.
#[cfg(target_os = "linux")]
fn secret_service_code(error: &secret_service::Error, op: KeychainOp) -> Code {
    use secret_service::Error;
    match error {
        Error::Locked => Code::Locked,
        // A prompt the user dismissed. On a read the only prompt is the unlock,
        // so the store is still locked. A write or delete can also prompt to
        // confirm creating or deleting an item in an unlocked collection, and
        // the error does not say which prompt it was: only "cancelled" is true.
        Error::Prompt => match op {
            KeychainOp::Read => Code::Locked,
            KeychainOp::Write | KeychainOp::Delete => Code::Cancelled,
        },
        // No session bus, no provider on it, or no default collection:
        // starting or retrying the service helps.
        Error::Unavailable | Error::NoResult => Code::StoreUnavailable,
        Error::Zbus(error) => zbus_code(error),
        Error::ZbusFdo(error) => fdo_code(error),
        // Message encoding or session encryption failed in this process.
        _ => Code::Internal,
    }
}

/// A failed D-Bus call to the Secret Service provider. A provider's error
/// reply arrives as `MethodError`; its name is a protocol identifier from the
/// Secret Service and D-Bus specifications, not message text, so matching it
/// is not message parsing. The description beside it is never read.
#[cfg(target_os = "linux")]
fn zbus_code(error: &zbus5::Error) -> Code {
    use zbus5::Error;
    match error {
        Error::MethodError(name, _, _) => match name.as_str() {
            "org.freedesktop.Secret.Error.IsLocked" => Code::Locked,
            "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.DBus.Error.AuthFailed"
            | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired" => Code::AccessDenied,
            "org.freedesktop.DBus.Error.NotSupported" => Code::StoreUnsupported,
            _ => Code::StoreUnavailable,
        },
        Error::FDO(error) => fdo_code(error),
        Error::Unsupported => Code::StoreUnsupported,
        // Message encoding failed in this process.
        Error::Variant(_) => Code::Internal,
        // No bus, no reply, or a broken connection.
        _ => Code::StoreUnavailable,
    }
}

/// The standard D-Bus errors, as credential v2's Secret Service adapter
/// classifies them.
#[cfg(target_os = "linux")]
fn fdo_code(error: &zbus5::fdo::Error) -> Code {
    use zbus5::fdo::Error;
    match error {
        Error::ZBus(error) => zbus_code(error),
        Error::AccessDenied(_)
        | Error::AuthFailed(_)
        | Error::InteractiveAuthorizationRequired(_) => Code::AccessDenied,
        Error::NotSupported(_) => Code::StoreUnsupported,
        _ => Code::StoreUnavailable,
    }
}

/// Security.framework keychain OSStatus values. The statuses credential v2's
/// macOS adapter classifies the same way for every operation are classified as
/// it does, so they read the same before and after the v2 cutover. The ones v2
/// classifies per operation (-25302 data too large, -25299 duplicate item,
/// -26275 decode) stay `internal` here. The call sites know the operation, but
/// v2 reads -26275 and -25302 as `corrupt_record` on a read, and in this
/// backend `corrupt_record` shows the credential-file repair text: the very
/// thing -25295 was moved away from.
#[cfg(any(target_os = "macos", test))]
fn keychain_status_code(status: i32) -> Code {
    match status {
        // errSecInteractionNotAllowed, errSecInteractionRequired
        -25308 | -25315 => Code::Locked,
        -128 => Code::Cancelled, // errSecUserCanceled
        // wrPermErr, errSecReadOnly, errSecAuthFailed, errSecReadOnlyAttr,
        // errSecDataNotModifiable, errSecMissingEntitlement, errSecRestrictedAPI
        -61 | -25292 | -25293 | -25309 | -25317 | -34018 | -34020 => Code::AccessDenied,
        // errSecNotAvailable, errSecNoSuchKeychain, errSecInvalidKeychain,
        // errSecNoDefaultKeychain, errSecNoStorageModule, errSecInDarkWake,
        // errSecServiceNotAvailable: the keychain itself, never the credential file.
        -25291 | -25294 | -25295 | -25307 | -25312 | -25320 | -67585 => Code::StoreUnavailable,
        // errSecUnimplemented, errSecWrongSecVersion
        -4 | -25310 => Code::StoreUnsupported,
        _ => Code::Internal,
    }
}

/// Win32 errors from Credential Manager, named only where credential v2's
/// Windows adapter names them. The number goes no further than this match. A
/// failed write or delete with any other code stays `internal`: telling
/// whether it landed needs the read back #598 adds.
#[cfg(any(target_os = "windows", test))]
fn wincred_code(code: u32) -> Code {
    match code {
        5 => Code::AccessDenied, // ERROR_ACCESS_DENIED
        // ERROR_NOT_FOUND. The store reports it as `NoEntry`, which the call
        // sites take as absent on a read and as done on a delete.
        1168 => Code::Missing,
        1223 => Code::Cancelled,        // ERROR_CANCELLED
        1312 => Code::StoreUnavailable, // ERROR_NO_SUCH_LOGON_SESSION
        _ => Code::Internal,
    }
}

pub(crate) fn validate_key(key: &str) -> Result<(), LegacyCredentialError> {
    if is_allowed_key(key) {
        Ok(())
    } else {
        Err(LegacyCredentialError(Code::InvalidCredentialSet))
    }
}

/// The bytes of a YAML file, or `None` when there is no file.
fn read_yaml_bytes(path: &Path) -> Result<Option<Vec<u8>>, LegacyCredentialError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(io_error(&e)),
                Ok(_) => Err(LegacyCredentialError(Code::StoreUnavailable)),
            }
        }
        // A directory where the file belongs reads as access denied on Windows
        // and as a directory error elsewhere; on every platform the file needs repair.
        Err(_) if fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()) => {
            Err(LegacyCredentialError(Code::CorruptRecord))
        }
        Err(error) => Err(io_error(&error)),
    }
}

trait LegacyYamlRecord: serde::de::DeserializeOwned + Default {
    fn check_collections(&self, _input: &[u8]) -> Result<(), ()> {
        Ok(())
    }
}

// All CredentialStore values are nullable strings.
impl LegacyYamlRecord for CredentialStore {}
impl LegacyYamlRecord for CredentialMigrationState {
    fn check_collections(&self, input: &[u8]) -> Result<(), ()> {
        crate::config_yaml::validate_collections(input, || {
            let mut shape = serde_json::to_value(self)?;
            if let Some(obj) = shape.as_object_mut() {
                // `superseded_keys` uses `skip_serializing_if = "BTreeSet::is_empty"`,
                // so restore its collection shape to reject explicit YAML `null`.
                obj.entry("superseded_keys")
                    .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            }
            Ok(shape)
        })
    }
}

fn parse_yaml<T: LegacyYamlRecord>(bytes: Option<&[u8]>) -> Result<T, LegacyCredentialError> {
    bytes.map_or_else(
        || Ok(T::default()),
        |bytes| {
            let record: T = crate::config_yaml::parse(bytes)
                .map_err(|_| LegacyCredentialError(Code::CorruptRecord))?;
            record
                .check_collections(bytes)
                .map_err(|_| LegacyCredentialError(Code::CorruptRecord))?;
            Ok(record)
        },
    )
}

fn read_yaml<T: LegacyYamlRecord>(path: &Path) -> Result<T, LegacyCredentialError> {
    parse_yaml(read_yaml_bytes(path)?.as_deref())
}

mod unknown_yaml;
use unknown_yaml::unknown_yaml_entries;

fn harden_permissions(path: &Path) -> Result<(), LegacyCredentialError> {
    crate::fs_util::try_set_owner_only(path)
        .map_err(|_| LegacyCredentialError(Code::PermissionHardeningFailed))
}

fn harden_best_effort(path: &Path) {
    if let Err(error) = harden_permissions(path) {
        log::warn!("{error}");
    }
}

/// Canonical list of credential keys accepted by the public credential IPC
/// boundary (`save_credential_cmd`, `delete_credential_cmd`, and
/// `load_credential_presence_cmd`). This is the boundary allowlist —
/// `set_field` below performs the inner-layer match, but commands should
/// reject unknown keys up front using [`is_allowed_key`].
///
/// IMPORTANT: this must stay in sync with the frontend constant
/// `ALLOWED_CREDENTIAL_KEYS` in `src/types/index.ts` and with the match arms
/// in `set_field` and the non-secret presence/readiness helpers.
pub const ALLOWED_CREDENTIAL_KEYS: &[&str] = &[
    "openai_api_key",
    "cerebras_api_key",
    "sambanova_api_key",
    "openrouter_api_key",
    "groq_api_key",
    "together_api_key",
    "fireworks_api_key",
    "typesafe_api_key",
    "cloudflare_workers_ai_token",
    "deepgram_api_key",
    "assemblyai_api_key",
    "soniox_api_key",
    "gladia_api_key",
    "speechmatics_api_key",
    "elevenlabs_api_key",
    "revai_api_key",
    "azure_speech_key",
    "gemini_api_key",
    "google_service_account_path",
    "aws_access_key",
    "aws_secret_key",
    "aws_session_token",
    "aws_profile",
    "aws_region",
];

/// Returns `true` if `key` is a recognized credential field name.
pub fn is_allowed_key(key: &str) -> bool {
    ALLOWED_CREDENTIAL_KEYS.contains(&key)
}

/// Stores API credentials for cloud providers.
///
/// # Security
///
/// This type derives [`Zeroize`] and [`ZeroizeOnDrop`] so that all secret
/// fields are overwritten with zeros when the struct goes out of scope.
/// This mitigates exposure of plaintext API keys in memory dumps, swap
/// files, and cold-boot attacks. The `serde` feature of the `zeroize`
/// crate makes the derive compatible with the existing `Serialize`/
/// `Deserialize` implementations.
#[derive(Clone, Default, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct CredentialStore {
    // --- OpenAI-compatible API keys ---
    #[serde(default)]
    pub openai_api_key: Option<String>,
    /// Cerebras Inference API key for the first-class OpenAI-compatible LLM preset.
    #[serde(default)]
    pub cerebras_api_key: Option<String>,
    /// SambaNova Cloud API key for the first-class OpenAI-compatible LLM preset.
    /// SambaNova is an OpenAI-compatible inference provider; this dedicated slot
    /// keeps its key from shadowing a user's generic `openai_api_key`.
    #[serde(default)]
    pub sambanova_api_key: Option<String>,
    /// OpenRouter API key (separate slot from `openai_api_key` so the first-class
    /// OpenRouter provider variant can validate against `/api/v1/models` without
    /// shadowing a user's other OpenAI-compatible key).
    #[serde(default)]
    pub openrouter_api_key: Option<String>,
    #[serde(default)]
    pub groq_api_key: Option<String>,
    #[serde(default)]
    pub together_api_key: Option<String>,
    #[serde(default)]
    pub fireworks_api_key: Option<String>,
    #[serde(default)]
    pub typesafe_api_key: Option<String>,
    #[serde(default)]
    pub cloudflare_workers_ai_token: Option<String>,

    // --- Streaming ASR provider keys ---
    #[serde(default)]
    pub deepgram_api_key: Option<String>,
    #[serde(default)]
    pub assemblyai_api_key: Option<String>,
    #[serde(default)]
    pub soniox_api_key: Option<String>,
    #[serde(default)]
    pub gladia_api_key: Option<String>,
    #[serde(default)]
    pub speechmatics_api_key: Option<String>,
    #[serde(default)]
    pub elevenlabs_api_key: Option<String>,
    #[serde(default)]
    pub revai_api_key: Option<String>,
    #[serde(default)]
    pub azure_speech_key: Option<String>,

    // --- Google ---
    #[serde(default)]
    pub gemini_api_key: Option<String>,
    #[serde(default)]
    pub google_service_account_path: Option<String>,

    // --- AWS ---
    #[serde(default)]
    pub aws_access_key: Option<String>,
    #[serde(default)]
    pub aws_secret_key: Option<String>,
    #[serde(default)]
    pub aws_session_token: Option<String>,
    #[serde(default)]
    pub aws_profile: Option<String>,
    #[serde(default)]
    pub aws_region: Option<String>,
}

pub struct CredentialSnapshot {
    pub store: CredentialStore,
    pub source: &'static str,
    pub key_sources: BTreeMap<&'static str, &'static str>,
    pub legacy_file_warning: Option<LegacyCredentialError>,
    /// Why file-fallback mode is reading the file instead of the keychain, so
    /// an empty file does not read as a first run.
    pub keychain_unavailable: Option<LegacyCredentialError>,
}

impl CredentialSnapshot {
    pub(crate) fn new(store: CredentialStore, source: &'static str) -> Self {
        let key_sources = credential_source_map_from_store(&store, source);
        Self {
            store,
            source,
            key_sources,
            legacy_file_warning: None,
            keychain_unavailable: None,
        }
    }

    pub(crate) fn with_key_sources(
        store: CredentialStore,
        source: &'static str,
        key_sources: BTreeMap<&'static str, &'static str>,
    ) -> Self {
        Self {
            store,
            source,
            key_sources,
            legacy_file_warning: None,
            keychain_unavailable: None,
        }
    }

    pub fn source_for(&self, key: &str) -> &'static str {
        if !self.store.is_present(key).unwrap_or(false) {
            return "missing";
        }
        self.key_sources.get(key).copied().unwrap_or(self.source)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct CredentialMigrationState {
    #[serde(default)]
    migrated_keys: BTreeSet<String>,
    #[serde(default)]
    deleted_keys: BTreeSet<String>,
    /// Native writes supersede these legacy file entries until cleanup succeeds.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    superseded_keys: BTreeSet<String>,
}

impl CredentialMigrationState {
    const FIELDS: &'static [&'static str] = &["migrated_keys", "deleted_keys", "superseded_keys"];
}

impl std::fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialStore")
            .field("openai_api_key", &redacted_presence(&self.openai_api_key))
            .field(
                "cerebras_api_key",
                &redacted_presence(&self.cerebras_api_key),
            )
            .field(
                "sambanova_api_key",
                &redacted_presence(&self.sambanova_api_key),
            )
            .field(
                "openrouter_api_key",
                &redacted_presence(&self.openrouter_api_key),
            )
            .field("groq_api_key", &redacted_presence(&self.groq_api_key))
            .field(
                "together_api_key",
                &redacted_presence(&self.together_api_key),
            )
            .field(
                "fireworks_api_key",
                &redacted_presence(&self.fireworks_api_key),
            )
            .field(
                "typesafe_api_key",
                &redacted_presence(&self.typesafe_api_key),
            )
            .field(
                "cloudflare_workers_ai_token",
                &redacted_presence(&self.cloudflare_workers_ai_token),
            )
            .field(
                "deepgram_api_key",
                &redacted_presence(&self.deepgram_api_key),
            )
            .field(
                "assemblyai_api_key",
                &redacted_presence(&self.assemblyai_api_key),
            )
            .field("soniox_api_key", &redacted_presence(&self.soniox_api_key))
            .field("gladia_api_key", &redacted_presence(&self.gladia_api_key))
            .field(
                "speechmatics_api_key",
                &redacted_presence(&self.speechmatics_api_key),
            )
            .field(
                "elevenlabs_api_key",
                &redacted_presence(&self.elevenlabs_api_key),
            )
            .field("revai_api_key", &redacted_presence(&self.revai_api_key))
            .field(
                "azure_speech_key",
                &redacted_presence(&self.azure_speech_key),
            )
            .field("gemini_api_key", &redacted_presence(&self.gemini_api_key))
            .field(
                "google_service_account_path",
                &redacted_presence(&self.google_service_account_path),
            )
            .field("aws_access_key", &redacted_presence(&self.aws_access_key))
            .field("aws_secret_key", &redacted_presence(&self.aws_secret_key))
            .field(
                "aws_session_token",
                &redacted_presence(&self.aws_session_token),
            )
            .field("aws_profile", &redacted_presence(&self.aws_profile))
            .field("aws_region", &redacted_presence(&self.aws_region))
            .finish()
    }
}

impl CredentialStore {
    pub fn get(&self, key: &str) -> Result<Option<&str>, LegacyCredentialError> {
        let value = match key {
            "openai_api_key" => self.openai_api_key.as_deref(),
            "cerebras_api_key" => self.cerebras_api_key.as_deref(),
            "sambanova_api_key" => self.sambanova_api_key.as_deref(),
            "openrouter_api_key" => self.openrouter_api_key.as_deref(),
            "groq_api_key" => self.groq_api_key.as_deref(),
            "together_api_key" => self.together_api_key.as_deref(),
            "fireworks_api_key" => self.fireworks_api_key.as_deref(),
            "typesafe_api_key" => self.typesafe_api_key.as_deref(),
            "cloudflare_workers_ai_token" => self.cloudflare_workers_ai_token.as_deref(),
            "deepgram_api_key" => self.deepgram_api_key.as_deref(),
            "assemblyai_api_key" => self.assemblyai_api_key.as_deref(),
            "soniox_api_key" => self.soniox_api_key.as_deref(),
            "gladia_api_key" => self.gladia_api_key.as_deref(),
            "speechmatics_api_key" => self.speechmatics_api_key.as_deref(),
            "elevenlabs_api_key" => self.elevenlabs_api_key.as_deref(),
            "revai_api_key" => self.revai_api_key.as_deref(),
            "azure_speech_key" => self.azure_speech_key.as_deref(),
            "gemini_api_key" => self.gemini_api_key.as_deref(),
            "google_service_account_path" => self.google_service_account_path.as_deref(),
            "aws_access_key" => self.aws_access_key.as_deref(),
            "aws_secret_key" => self.aws_secret_key.as_deref(),
            "aws_session_token" => self.aws_session_token.as_deref(),
            "aws_profile" => self.aws_profile.as_deref(),
            "aws_region" => self.aws_region.as_deref(),
            _ => return Err(LegacyCredentialError(Code::InvalidCredentialSet)),
        };
        Ok(value)
    }

    pub fn get_owned(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        Ok(self.get(key)?.map(str::to_string))
    }

    pub fn is_present(&self, key: &str) -> Result<bool, LegacyCredentialError> {
        Ok(self
            .get(key)?
            .map(str::trim)
            .is_some_and(|value| !value.is_empty()))
    }

    pub fn present_count(&self) -> usize {
        ALLOWED_CREDENTIAL_KEYS
            .iter()
            .filter(|key| self.is_present(key).unwrap_or(false))
            .count()
    }
}

fn credential_source_map_from_store(
    store: &CredentialStore,
    source: &'static str,
) -> BTreeMap<&'static str, &'static str> {
    ALLOWED_CREDENTIAL_KEYS
        .iter()
        .filter_map(|&key| {
            store
                .is_present(key)
                .ok()
                .filter(|present| *present)
                .map(|_| (key, source))
        })
        .collect()
}

impl CredentialMigrationState {
    fn is_tracked(&self, key: &str) -> bool {
        self.migrated_keys.contains(key) || self.deleted_keys.contains(key)
    }

    fn is_deleted(&self, key: &str) -> bool {
        self.deleted_keys.contains(key)
    }

    fn mark_migrated(&mut self, key: &str) {
        if is_allowed_key(key) {
            self.deleted_keys.remove(key);
            self.migrated_keys.insert(key.to_string());
        }
    }

    fn mark_deleted(&mut self, key: &str) {
        if is_allowed_key(key) {
            self.migrated_keys.remove(key);
            self.deleted_keys.insert(key.to_string());
        }
    }

    fn mark_store_snapshot(&mut self, store: &CredentialStore) {
        for &key in ALLOWED_CREDENTIAL_KEYS {
            if store.is_present(key).unwrap_or(false) {
                self.mark_migrated(key);
            } else {
                self.mark_deleted(key);
            }
        }
    }

    fn mark_present_keys(&mut self, store: &CredentialStore) {
        for &key in ALLOWED_CREDENTIAL_KEYS {
            if store.is_present(key).unwrap_or(false) {
                self.mark_migrated(key);
            }
        }
    }

    fn clear_tracked_keys(&self, store: &mut CredentialStore) -> Result<(), LegacyCredentialError> {
        for key in self.migrated_keys.iter().chain(self.deleted_keys.iter()) {
            if is_allowed_key(key) {
                set_field(store, key, None)?;
            }
        }
        Ok(())
    }

    fn clear_deleted_keys(&self, store: &mut CredentialStore) -> Result<(), LegacyCredentialError> {
        for key in &self.deleted_keys {
            if is_allowed_key(key) {
                set_field(store, key, None)?;
            }
        }
        Ok(())
    }

    fn clear_file_fallback_keys(&mut self, store: &CredentialStore) {
        for &key in ALLOWED_CREDENTIAL_KEYS {
            if store.is_present(key).unwrap_or(false) {
                self.migrated_keys.remove(key);
                self.deleted_keys.remove(key);
                self.superseded_keys.remove(key);
            }
        }
    }
}

pub fn redacted_secret_presence(value: Option<&str>) -> &'static str {
    if value.map(str::trim).is_some_and(|value| !value.is_empty()) {
        "<present>"
    } else {
        "<missing>"
    }
}

fn redacted_presence(value: &Option<String>) -> &'static str {
    redacted_secret_presence(value.as_deref())
}

pub fn config_dir() -> Result<PathBuf, LegacyCredentialError> {
    let dir = crate::storage_roots::credential_root()
        .map_err(|_| LegacyCredentialError(Code::StoreUnavailable))?;
    fs::create_dir_all(&dir).map_err(|e| io_error(&e))?;
    Ok(dir)
}

pub fn credentials_path() -> Result<PathBuf, LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::LegacyFileRead, || {
        Ok(checked_file_path(config_dir()?.join("credentials.yaml")))
    })
}

fn credential_state_path() -> Result<PathBuf, LegacyCredentialError> {
    Ok(checked_file_path(
        config_dir()?.join("credentials-state.yaml"),
    ))
}

/// Check both default and explicit paths before test credential I/O.
fn checked_file_path(path: PathBuf) -> PathBuf {
    #[cfg(test)]
    crate::storage_roots::test_root::assert_owned(&path);
    path
}

pub trait CredentialBackend {
    fn source_label(&self) -> &'static str;
    fn load(&self) -> Result<CredentialStore, LegacyCredentialError>;
    fn save(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError>;

    fn get(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        self.load()?.get_owned(key)
    }

    fn set(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
        // Empty (or whitespace-only) values are treated as "delete" to prevent
        // accidentally clobbering a valid stored credential when a user leaves a
        // form field blank after it was pre-populated from disk. Callers that
        // actually want to clear a credential should use `delete`.
        validate_key(key)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            // Upgraded to info-level so an empty-value skip is visible in the
            // normal log without turning on debug — this is the "silent skip"
            // path that makes credential-save non-persistence look like a
            // backend bug. Logs the key only, never the value.
            log::info!(
                "set_credential({key}): value is empty/whitespace — skipping (use delete_credential to clear)"
            );
            return Ok(());
        }
        let mut store = self.load()?;
        set_field(&mut store, key, Some(trimmed.to_string()))?;
        self.save(&store)
    }

    fn set_with_warning(
        &self,
        key: &str,
        value: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        self.set(key, value).map(|()| None)
    }

    fn delete(&self, key: &str) -> Result<(), LegacyCredentialError> {
        let mut store = self.load()?;
        set_field(&mut store, key, None)?;
        self.save(&store)
    }

    /// `Ok(Some(warning))` when the key is gone from every read but a store
    /// still holds a copy the next attempt can remove.
    fn delete_with_warning(
        &self,
        key: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        self.delete(key).map(|()| None)
    }
}

trait KeychainStore {
    fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError>;
    fn set_key(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError>;
    fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError>;
}

#[derive(Debug, Clone, Default)]
struct OsKeychainStore;

#[derive(Debug, Clone)]
struct KeychainCredentialBackend<S = OsKeychainStore> {
    store: S,
}

#[derive(Clone)]
struct DefaultCredentialBackend<S = OsKeychainStore> {
    keychain: KeychainCredentialBackend<S>,
    yaml: YamlCredentialBackend,
    state: CredentialMigrationStateBackend,
    file_backend: bool,
    fallback_to_yaml: bool,
}

#[derive(Clone, Default)]
pub struct YamlCredentialBackend {
    path: Option<PathBuf>,
}

#[derive(Clone, Default)]
struct CredentialMigrationStateBackend {
    path: Option<PathBuf>,
}

impl YamlCredentialBackend {
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(checked_file_path(path.into())),
        }
    }

    pub fn resolved_path(&self) -> Result<PathBuf, LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileRead, || match &self.path {
            Some(path) => Ok(checked_file_path(path.clone())),
            None => credentials_path(),
        })
    }

    /// Only keychain mode may ignore an unreadable secondary import source.
    fn load_secondary(&self) -> Result<CredentialStore, LegacyCredentialError> {
        self.load().inspect_err(|error| {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| log::warn!("Legacy credential file could not be read: {error}"));
        })
    }

    /// Remove a single key's plaintext entry from `credentials.yaml`, preserving
    /// every other key's entry (a load-modify-save that touches only `key`).
    ///
    /// audio-graph-79aa: this is the yaml side of a keychain write. After a key
    /// is migrated, `migrated_overrides_from_yaml` treats a non-empty plaintext
    /// entry as a hand-edit that BEATS the keychain — so a `credentials.yaml`
    /// value left over from before migration permanently shadows every future
    /// keychain save (the Deepgram-401 loop). A save/delete calls this in the
    /// SAME `CREDENTIAL_IO_LOCK` critical section as the keychain write, so once
    /// the fresh value lands in the keychain the stale file entry is gone and
    /// `file_override` can only ever represent a hand-edit made AFTER the save.
    ///
    /// No-op when the file does not exist or already lacks the key, so a keychain
    /// save never *creates* a plaintext credentials file (nor needlessly rewrites
    /// one, bumping its mtime) just to clear an entry that was never there.
    fn clear_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileWrite, || {
            let mut store = self.load_secondary()?;
            if store.get(key)?.is_none() {
                return Ok(());
            }
            set_field(&mut store, key, None)?;
            self.save(&store)
                .inspect_err(|error| log::warn!("Credential file cleanup deferred: {error}"))
        })
    }
}

impl CredentialMigrationStateBackend {
    #[cfg(test)]
    fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(checked_file_path(path.into())),
        }
    }

    fn resolved_path(&self) -> Result<PathBuf, LegacyCredentialError> {
        match &self.path {
            Some(path) => Ok(checked_file_path(path.clone())),
            None => credential_state_path(),
        }
    }

    fn load(&self) -> Result<CredentialMigrationState, LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyStateIo, || {
            let path = self.resolved_path()?;
            read_yaml(&path)
        })
    }

    fn save(
        &self,
        path: &Path,
        state: &CredentialMigrationState,
        unknown: &str,
    ) -> Result<(), LegacyCredentialError> {
        let mut yaml =
            serde_saphyr::to_string(state).map_err(|_| LegacyCredentialError(Code::Internal))?;
        yaml.push_str(unknown);
        let tmp_path = path.with_extension("yaml.tmp");

        write_owner_only_temp_file(&tmp_path, &yaml)?;
        // BEST-EFFORT ACL hardening on the presence-STATE file (this is not a
        // secret — it records which keys are present, not their values). A
        // non-zero icacls / chmod result here must NOT abort the state write:
        // that regression spammed "Failed to finalize credential migration
        // state" every session and could drop presence-state writes. We still
        // attempt the hardening (security intent) and warn on failure.
        harden_best_effort(&tmp_path);
        rename_with_retry(&tmp_path, path)?;
        harden_best_effort(path);

        Ok(())
    }

    fn update(
        &self,
        f: impl FnOnce(&mut CredentialMigrationState) -> Result<(), LegacyCredentialError>,
    ) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyStateIo, || {
            let path = self.resolved_path()?;
            let existing = read_yaml_bytes(&path)?;
            let mut state: CredentialMigrationState = parse_yaml(existing.as_deref())?;
            let unknown =
                unknown_yaml_entries(existing.as_deref(), CredentialMigrationState::FIELDS)?;
            f(&mut state)?;
            self.save(&path, &state, &unknown)
        })
    }

    #[cfg(test)]
    fn mark_migrated(&self, key: &str) -> Result<(), LegacyCredentialError> {
        self.update(|state| {
            state.mark_migrated(key);
            Ok(())
        })
    }

    #[cfg(test)]
    fn mark_deleted(&self, key: &str) -> Result<(), LegacyCredentialError> {
        self.update(|state| {
            state.mark_deleted(key);
            Ok(())
        })
    }

    fn mark_imported_keys(&self, keys: &[&str]) -> Result<(), LegacyCredentialError> {
        if keys.is_empty() {
            return Ok(());
        }
        self.update(|state| {
            for key in keys {
                state.mark_migrated(key);
            }
            Ok(())
        })
    }

    fn mark_store_snapshot(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        self.update(|state| {
            state.mark_store_snapshot(store);
            Ok(())
        })
    }

    fn mark_present_keys(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        if store.present_count() == 0 {
            return Ok(());
        }
        self.update(|state| {
            state.mark_present_keys(store);
            Ok(())
        })
    }

    fn mark_file_fallback_store(
        &self,
        store: &CredentialStore,
    ) -> Result<(), LegacyCredentialError> {
        if store.present_count() == 0 {
            return Ok(());
        }
        self.update(|state| {
            state.clear_file_fallback_keys(store);
            Ok(())
        })
    }
}

impl CredentialBackend for YamlCredentialBackend {
    fn source_label(&self) -> &'static str {
        "credentials_yaml"
    }

    fn load(&self) -> Result<CredentialStore, LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileRead, || {
            let path = self.resolved_path()?;
            read_yaml(&path)
        })
    }

    fn save(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileWrite, || {
            let path = self.resolved_path()?;
            let existing = read_yaml_bytes(&path)?;
            // Never overwrite a file this version cannot read.
            parse_yaml::<CredentialStore>(existing.as_deref())?;
            let mut yaml = serde_saphyr::to_string(store)
                .map_err(|_| LegacyCredentialError(Code::Internal))?;
            yaml.push_str(&unknown_yaml_entries(
                existing.as_deref(),
                ALLOWED_CREDENTIAL_KEYS,
            )?);
            let tmp_path = path.with_extension("yaml.tmp");

            // The secret bytes are written under an owner-only temp file (0o600 on
            // Unix; icacls before-write on Windows) inside write_owner_only_temp_file,
            // so the file is never world-readable while it holds the secret. The two
            // set_owner_only calls below are a BEST-EFFORT belt-and-suspenders
            // re-harden (matching this code's pre-regression behaviour). A non-zero
            // icacls result must NOT abort the whole credentials save — that made a
            // transient icacls failure silently drop the user's key write. We still
            // attempt the hardening and warn on failure.
            write_owner_only_temp_file(&tmp_path, &yaml)?;

            // Set restrictive permissions on the tmp file before rename, in case the
            // rename preserves the source file's permissions on some platforms.
            harden_best_effort(&tmp_path);

            rename_with_retry(&tmp_path, &path)?;

            // And again on the final file to be safe.
            harden_best_effort(&path);

            log::info!("Credentials saved");
            Ok(())
        })
    }

    fn set(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileWrite, || {
            validate_key(key)?;
            let trimmed = value.trim();
            if trimmed.is_empty() {
                // Upgraded to info-level so an empty-value skip is visible in the
                // normal log without turning on debug — this is the "silent skip"
                // path that makes credential-save non-persistence look like a
                // backend bug. Logs the key only, never the value.
                log::info!(
                    "set_credential({key}): value is empty/whitespace — skipping (use delete_credential to clear)"
                );
                return Ok(());
            }
            let mut store = self.load()?;
            set_field(&mut store, key, Some(trimmed.to_string()))?;
            self.save(&store)
        })
    }

    fn delete(&self, key: &str) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::LegacyFileWrite, || {
            let mut store = self.load()?;
            set_field(&mut store, key, None)?;
            self.save(&store)
        })
    }
}

impl Default for KeychainCredentialBackend {
    fn default() -> Self {
        Self {
            store: OsKeychainStore,
        }
    }
}

impl OsKeychainStore {
    const SERVICE: &'static str = "audio-graph";

    fn entry(&self, key: &str, op: KeychainOp) -> Result<keyring::Entry, LegacyCredentialError> {
        if !is_allowed_key(key) {
            return Err(LegacyCredentialError(Code::InvalidCredentialSet));
        }
        keyring::Entry::new(Self::SERVICE, &format!("provider:{key}"))
            .map_err(|e| keyring_error(e, op))
    }
}

impl KeychainStore for OsKeychainStore {
    fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::KeychainRead, || {
            let entry = self.entry(key, KeychainOp::Read)?;
            match entry.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(keyring_error(e, KeychainOp::Read)),
            }
        })
    }

    fn set_key(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::KeychainWrite, || {
            let entry = self.entry(key, KeychainOp::Write)?;
            entry
                .set_password(value)
                .map_err(|e| keyring_error(e, KeychainOp::Write))
        })
    }

    fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
        with_redacted_panic_scope(RedactedPanicOp::KeychainDelete, || {
            let entry = self.entry(key, KeychainOp::Delete)?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(keyring_error(e, KeychainOp::Delete)),
            }
        })
    }
}

impl<S: KeychainStore> KeychainCredentialBackend<S> {
    #[cfg(test)]
    fn with_store(store: S) -> Self {
        Self { store }
    }

    fn import_missing_from_yaml(
        &self,
        keychain_store: &mut CredentialStore,
        file_store: &CredentialStore,
        state: &CredentialMigrationState,
    ) -> Result<Vec<&'static str>, LegacyCredentialError> {
        let mut imported_keys = Vec::new();
        for (key, value) in missing_credentials_from_yaml(keychain_store, file_store, state) {
            match self.store.set_key(key, &value) {
                Ok(()) => imported_keys.push(key),
                Err(error) => log::warn!("Credential import deferred: {error}"),
            }
            // YAML is still a valid source for this read if the native import failed.
            set_field(keychain_store, key, Some(value))?;
        }
        Ok(imported_keys)
    }
}

impl<S: KeychainStore> CredentialBackend for KeychainCredentialBackend<S> {
    fn source_label(&self) -> &'static str {
        "os_keychain"
    }

    fn load(&self) -> Result<CredentialStore, LegacyCredentialError> {
        let mut store = CredentialStore::default();
        for &key in ALLOWED_CREDENTIAL_KEYS {
            if let Some(value) = self.store.get_key(key)? {
                set_field(&mut store, key, Some(value))?;
            }
        }
        Ok(store)
    }

    fn save(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        self.load()?;
        for &key in ALLOWED_CREDENTIAL_KEYS {
            match store.get(key)? {
                Some(value) if !value.trim().is_empty() => self.store.set_key(key, value)?,
                _ => self.store.delete_key(key)?,
            }
        }
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        self.store.get_key(key)
    }

    fn set(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
        validate_key(key)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            // Upgraded to info-level so an empty-value skip is visible in the
            // normal log without turning on debug — this is the "silent skip"
            // path that makes credential-save non-persistence look like a
            // backend bug. Logs the key only, never the value.
            log::info!(
                "set_credential({key}): value is empty/whitespace — skipping (use delete_credential to clear)"
            );
            return Ok(());
        }
        self.store.set_key(key, trimmed)
    }

    fn delete(&self, key: &str) -> Result<(), LegacyCredentialError> {
        self.store.delete_key(key)
    }
}

impl DefaultCredentialBackend<OsKeychainStore> {
    fn new() -> Self {
        #[cfg(test)]
        crate::storage_roots::credential_root().expect("resolve test credential root");
        Self {
            keychain: KeychainCredentialBackend::default(),
            yaml: YamlCredentialBackend::default(),
            state: CredentialMigrationStateBackend::default(),
            file_backend: file_backend_requested(),
            fallback_to_yaml: keychain_file_fallback_requested(),
        }
    }
}

impl<S: KeychainStore> DefaultCredentialBackend<S> {
    // Always mask a superseded value in this snapshot. Retain the durable marker
    // if either cleanup step fails, so the next read retries it. Returns whether
    // the file entry is gone.
    fn finish_superseded(&self, key: &str) -> bool {
        if self.yaml.clear_key(key).is_err() {
            return false;
        }
        if let Err(error) = self.state.update(|state| {
            state.superseded_keys.remove(key);
            Ok(())
        }) {
            log::warn!("Credential cleanup bookkeeping deferred: {error}");
        }
        true
    }

    fn load_with_source(&self) -> Result<CredentialSnapshot, LegacyCredentialError> {
        // Serialize the probe's hidden read-modify-write (mark_present_keys +
        // import_missing_from_yaml) against concurrent set/delete/save so a
        // stale state snapshot written back here can't erase a tombstone or a
        // just-recorded migration (audio-graph-cf22 / cred-review M1). Held for
        // the whole load so the state read, the keychain import, and the state
        // write are one atomic critical section w.r.t. other credential writers.
        let _io_guard = lock_credential_io();

        if self.file_backend {
            return self
                .yaml
                .load()
                .map(|store| CredentialSnapshot::new(store, self.yaml.source_label()));
        }

        match self.keychain.load() {
            Ok(mut store) => {
                let state = self.state.load()?;
                state.clear_deleted_keys(&mut store)?;
                let mut key_sources =
                    credential_source_map_from_store(&store, self.keychain.source_label());
                if let Err(error) = self.state.mark_present_keys(&store) {
                    log::warn!("Credential presence bookkeeping deferred: {error}");
                }
                let mut file_store = match self.yaml.load_secondary() {
                    Ok(file_store) => file_store,
                    Err(warning) => {
                        let mut snapshot = CredentialSnapshot::with_key_sources(
                            store,
                            self.keychain.source_label(),
                            key_sources,
                        );
                        snapshot.legacy_file_warning = Some(warning);
                        return Ok(snapshot);
                    }
                };
                for key in state
                    .superseded_keys
                    .iter()
                    .filter(|key| is_allowed_key(key))
                {
                    self.finish_superseded(key);
                    set_field(&mut file_store, key, None)?;
                }
                let imported_keys =
                    self.keychain
                        .import_missing_from_yaml(&mut store, &file_store, &state)?;
                if let Err(error) = self.state.mark_imported_keys(&imported_keys) {
                    log::warn!("Credential import bookkeeping deferred: {error}");
                }
                for key in imported_keys {
                    key_sources.insert(key, "imported_file");
                }
                // A failed import still reads from the file: in pure keychain
                // mode that is the legacy file, not a fallback.
                let unimported = if self.fallback_to_yaml {
                    "file_fallback"
                } else {
                    self.yaml.source_label()
                };
                for &key in ALLOWED_CREDENTIAL_KEYS {
                    if store.is_present(key)? {
                        key_sources.entry(key).or_insert(unimported);
                    }
                }
                // A user who hand-edits credentials.yaml for a key that has
                // already been migrated to the OS keychain expects that edit to
                // take effect (BUG 7fc5). Without this, the keychain value
                // shadows the file and the edit is silently ignored -> 401. We
                // honor a non-empty plaintext entry as an explicit override of
                // the migrated keychain value. Deleted-key tombstones still win
                // (handled above via clear_deleted_keys + the is_deleted guard
                // inside migrated_overrides_from_yaml) so a delete can't be
                // resurrected by a stale file value.
                for (key, value) in
                    self.migrated_overrides_from_yaml(&store, &state, &file_store)?
                {
                    set_field(&mut store, key, Some(value))?;
                    key_sources.insert(key, "file_override");
                }
                Ok(CredentialSnapshot::with_key_sources(
                    store,
                    self.keychain.source_label(),
                    key_sources,
                ))
            }
            Err(e) if self.fallback_to_yaml => {
                log::warn!("OS credential store unavailable; using YAML credential fallback: {e}");
                let store = self.load_filtered_yaml_fallback()?;
                let mut snapshot = CredentialSnapshot::new(store, "file_fallback");
                snapshot.keychain_unavailable = Some(e);
                Ok(snapshot)
            }
            Err(e) => Err(e),
        }
    }

    fn load_filtered_yaml_fallback(&self) -> Result<CredentialStore, LegacyCredentialError> {
        let mut store = self.yaml.load()?;
        let state = self.state.load()?;
        state.clear_tracked_keys(&mut store)?;
        Ok(store)
    }

    /// Collect plaintext `credentials.yaml` values that should OVERRIDE the
    /// migrated keychain value for the same key.
    ///
    /// Precedence rule (BUG 7fc5, least-surprising behavior): for a key that
    /// has already been migrated to the OS keychain, a present **non-empty**
    /// plaintext entry in `credentials.yaml` is treated as a deliberate manual
    /// edit and wins over the keychain copy. This is the only credential path
    /// where the file overrides the keychain; it exists so that editing the
    /// legacy file is never silently ignored.
    ///
    /// A **deleted** key (tombstone) is never overridden — `is_deleted` short
    /// circuits so a delete can't be resurrected by a stale file value.
    fn migrated_overrides_from_yaml(
        &self,
        keychain_store: &CredentialStore,
        state: &CredentialMigrationState,
        file_store: &CredentialStore,
    ) -> Result<Vec<(&'static str, String)>, LegacyCredentialError> {
        let mut overrides = Vec::new();
        for &key in ALLOWED_CREDENTIAL_KEYS {
            // Only migrated (not deleted) keys participate; freshly-imported or
            // never-tracked keys already reflect the file via the import path.
            if state.is_deleted(key) || !state.migrated_keys.contains(key) {
                continue;
            }
            let Some(file_value) = file_store.get(key).ok().flatten() else {
                continue;
            };
            let file_value = file_value.trim();
            if file_value.is_empty() {
                continue;
            }
            // Only surface an override when the file actually differs from the
            // keychain copy; an identical value is a no-op (and keeps the source
            // label as the keychain rather than spuriously flipping it).
            // `CredentialStore::get` already yields `Option<&str>`, so this is a
            // borrowed value (no `.as_deref()` needed) and is `Copy`, letting us
            // reuse it below without re-fetching.
            let keychain_value = keychain_store.get(key).ok().flatten();
            if keychain_value == Some(file_value) {
                continue;
            }
            // cred-review m1: if the keychain ALSO holds a non-empty value for
            // this key, the file is actively SHADOWING it. This is the
            // rotation-defeat trap: a user rotates a key through the app UI (new
            // value lands in the keychain) while a stale credentials.yaml entry
            // keeps serving the OLD key, producing repeating 401s with no
            // signal — the exact Deepgram-401 class this repo already lived
            // through, wearing a different hat. Warn prominently so it shows up
            // in the log a user attaches to a bug report; the presence probe
            // additionally surfaces `source: "file_override"` in the UI. Logs
            // the key name only, never either secret value.
            //
            if file_override_shadows_keychain_value(keychain_value)
                && shadow_warn_state()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key)
            {
                log::warn!(
                    "credential {key}: a plaintext credentials.yaml entry is SHADOWING a \
                         different value stored in the OS keychain. If you rotated this key in \
                         the app, the file edit is overriding your rotation (likely cause of \
                         repeating 401s). Remove or update the {key} entry in credentials.yaml, \
                         or re-save the key in Settings after clearing the file."
                );
            }
            overrides.push((key, file_value.to_string()));
        }
        Ok(overrides)
    }
}

impl Default for DefaultCredentialBackend<OsKeychainStore> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: KeychainStore> CredentialBackend for DefaultCredentialBackend<S> {
    fn source_label(&self) -> &'static str {
        "credential_backend"
    }

    fn load(&self) -> Result<CredentialStore, LegacyCredentialError> {
        self.load_with_source().map(|snapshot| snapshot.store)
    }

    fn save(&self, store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        // Same critical section as the probe: the keychain write + the state
        // snapshot must not interleave with a concurrent probe's stale-state
        // write-back (audio-graph-cf22 / cred-review M1).
        let _io_guard = lock_credential_io();
        if self.file_backend {
            return self.yaml.save(store);
        }
        match self.keychain.save(store) {
            Ok(()) => self.state.mark_store_snapshot(store),
            Err(e) if self.fallback_to_yaml => {
                log::warn!(
                    "OS credential store unavailable; saving to YAML credential fallback: {e}"
                );
                self.yaml.save(store)?;
                self.state.mark_file_fallback_store(store)
            }
            Err(e) => Err(e),
        }
    }

    fn get(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        let _io_guard = lock_credential_io();
        if self.file_backend {
            return self.yaml.get(key);
        }
        match self.keychain.get(key) {
            Ok(value) => {
                let state = self.state.load()?;
                if state.superseded_keys.contains(key) {
                    self.finish_superseded(key);
                    return Ok(value.filter(|_| !state.is_deleted(key)));
                }
                if state.is_deleted(key) {
                    return Ok(None);
                }
                // An existing native value only takes a file override after migration.
                // A missing native value only imports an untracked file entry.
                let migrated = state.migrated_keys.contains(key);
                let consult_file = matches!((&value, migrated), (Some(_), true) | (None, false));
                if consult_file
                    && let Ok(file) = self.yaml.load_secondary()
                    && let Some(legacy) = file.get(key)?.map(str::trim).filter(|v| !v.is_empty())
                {
                    return Ok(Some(legacy.to_owned()));
                }
                Ok(value)
            }
            Err(error) if self.fallback_to_yaml => {
                log::warn!(
                    "OS credential store unavailable; reading YAML credential fallback: {error}"
                );
                self.load_filtered_yaml_fallback()?.get_owned(key)
            }
            Err(e) => Err(e),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
        self.set_with_warning(key, value)?.map_or(Ok(()), Err)
    }

    fn set_with_warning(
        &self,
        key: &str,
        value: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        let _io_guard = lock_credential_io();
        if self.file_backend {
            return self.yaml.set(key, value).map(|()| None);
        }
        match self.keychain.set(key, value) {
            Ok(()) if value.trim().is_empty() => Ok(None),
            Ok(()) => {
                let mut was_deleted = false;
                if let Err(error) = self.state.update(|state| {
                    was_deleted = state.is_deleted(key);
                    state.mark_migrated(key);
                    state.superseded_keys.insert(key.to_owned());
                    Ok(())
                }) {
                    if was_deleted {
                        // The durable tombstone still hides this write. Leave the native
                        // value in place: a successful retry replaces it and clears the
                        // tombstone without requiring a compensating keychain delete.
                        return Err(error);
                    }
                    log::warn!("Credential saved without migration bookkeeping: {error}");
                    let warning = if self.yaml.clear_key(key).is_err() {
                        LegacyCredentialError(Code::LegacyCleanupRequired)
                    } else {
                        error
                    };
                    return Ok(Some(warning));
                }
                self.finish_superseded(key);
                Ok(None)
            }
            Err(e) if self.fallback_to_yaml => {
                log::warn!(
                    "OS credential store unavailable; saving to YAML credential fallback: {e}"
                );
                self.yaml.set(key, value)?;
                let mut fallback_store = CredentialStore::default();
                set_field(&mut fallback_store, key, Some(value.trim().to_string()))?;
                self.state
                    .mark_file_fallback_store(&fallback_store)
                    .map(|()| None)
            }
            Err(e) => Err(e),
        }
    }

    fn delete(&self, key: &str) -> Result<(), LegacyCredentialError> {
        self.delete_with_warning(key)?.map_or(Ok(()), Err)
    }

    /// The tombstone is written before either store is touched, so a delete
    /// reported as done or partial never comes back on a later load: a failed
    /// file cleanup stays masked and is retried through `superseded_keys`, and
    /// a failed keychain delete leaves only a hidden copy, returned as the
    /// warning. A failed tombstone write is an error with nothing changed.
    fn delete_with_warning(
        &self,
        key: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        // The tombstone write (`mark_deleted`) is exactly what a racing probe's
        // stale-state write-back would erase, resurrecting the key. Serialize
        // the tombstone and both deletes against the probe (cred-review M1).
        let _io_guard = lock_credential_io();
        if self.file_backend {
            return self.yaml.delete(key).map(|()| None);
        }
        validate_key(key)?;
        self.state.update(|state| {
            state.mark_deleted(key);
            state.superseded_keys.insert(key.to_owned());
            Ok(())
        })?;
        let file_cleared = self.finish_superseded(key);
        match self.keychain.delete(key) {
            Ok(()) => Ok(None),
            // The file is this mode's store while the keychain is unavailable.
            Err(e) if self.fallback_to_yaml => {
                log::warn!(
                    "OS credential store unavailable; deleting from YAML credential fallback: {e}"
                );
                Ok((!file_cleared).then_some(LegacyCredentialError(Code::LegacyCleanupRequired)))
            }
            Err(e) => {
                log::warn!("Credential deleted; keychain cleanup deferred: {e}");
                Ok(Some(e))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialBackendMode {
    OsKeychain,
    File,
    KeychainWithFileFallback,
}

fn credential_backend_mode() -> CredentialBackendMode {
    // An isolated profile must never probe or mutate the desktop keychain.
    // Invalid overrides still select files; root resolution returns the error.
    if env::var_os(crate::storage_roots::PROFILE_DIR_ENV).is_some() {
        return CredentialBackendMode::File;
    }
    credential_backend_mode_from_env(credential_backend_env().as_deref())
}

fn credential_backend_mode_from_env(value: Option<&str>) -> CredentialBackendMode {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("file" | "yaml" | "credentials_yaml" | "file_fallback") => CredentialBackendMode::File,
        Some("keychain_with_file_fallback" | "os_keychain_with_file_fallback") => {
            CredentialBackendMode::KeychainWithFileFallback
        }
        _ => CredentialBackendMode::OsKeychain,
    }
}

fn keychain_file_fallback_requested() -> bool {
    matches!(
        credential_backend_mode(),
        CredentialBackendMode::KeychainWithFileFallback
    )
}

fn file_backend_requested() -> bool {
    #[cfg(test)]
    {
        true
    }

    #[cfg(not(test))]
    {
        matches!(credential_backend_mode(), CredentialBackendMode::File)
    }
}

fn credential_backend_env() -> Option<String> {
    env::var("AUDIO_GRAPH_CREDENTIAL_BACKEND")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
}

fn default_backend() -> DefaultCredentialBackend {
    DefaultCredentialBackend::new()
}

/// cred-review m1: decide whether a plaintext `credentials.yaml` override is
/// actively SHADOWING a real (non-empty) OS-keychain value — the caller has
/// already established the file value is non-empty and differs from the
/// keychain copy, so the only remaining question is whether the keychain also
/// holds a non-empty value being masked. Returns `true` iff so, meaning a
/// rotation done through the app could be silently defeated by the file.
fn file_override_shadows_keychain_value(keychain_value: Option<&str>) -> bool {
    keychain_value.map(str::trim).is_some_and(|v| !v.is_empty())
}

/// Report an override once per allowlisted key per process.
fn shadow_warn_state() -> &'static Mutex<BTreeSet<&'static str>> {
    static WARNED: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
    WARNED.get_or_init(Mutex::default)
}

#[cfg(test)]
thread_local! {
    static COMMAND_TEST_BACKEND: std::cell::RefCell<Option<Box<dyn CredentialBackend>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_command_test_backend(backend: Box<dyn CredentialBackend>, test: impl FnOnce()) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COMMAND_TEST_BACKEND.with_borrow_mut(|slot| *slot = None);
        }
    }
    COMMAND_TEST_BACKEND.with_borrow_mut(|slot| assert!(slot.replace(backend).is_none()));
    let _reset = Reset;
    test();
}

fn with_backend<T>(op: impl FnOnce(&dyn CredentialBackend) -> T) -> T {
    #[cfg(test)]
    if COMMAND_TEST_BACKEND.with_borrow(Option::is_some) {
        return COMMAND_TEST_BACKEND.with_borrow(|slot| op(slot.as_deref().unwrap()));
    }
    if crate::storage_roots::read_install_mode() {
        return op(&install_read::InstallReadBackend::os());
    }
    op(&default_backend())
}

fn missing_credentials_from_yaml(
    keychain_store: &CredentialStore,
    file_store: &CredentialStore,
    state: &CredentialMigrationState,
) -> Vec<(&'static str, String)> {
    ALLOWED_CREDENTIAL_KEYS
        .iter()
        .filter_map(|&key| {
            if keychain_store.is_present(key).unwrap_or(false) || state.is_tracked(key) {
                return None;
            }

            let value = file_store.get(key).ok().flatten()?;
            if value.trim().is_empty() {
                return None;
            }

            Some((key, value.to_string()))
        })
        .collect()
}

/// Ensure the parent directory of `path` exists, creating it (recursively) if
/// missing.
///
/// BUG 381c: `save()` writes a sibling `*.tmp` file and then `fs::rename`s it
/// onto the final path. If the parent directory does not exist the temp-file
/// `create_new` open — and, on Windows, the rename — fails with `os error 2`
/// (ENOENT / "The system cannot find the path specified"), which spammed a
/// WARN on every load. Production paths route through `config_dir()` which
/// already creates the dir, but custom/explicit paths (and a config dir that
/// was removed out from under a running app) do not. Ensuring the parent here
/// — in the shared temp writer — covers both `YamlCredentialBackend::save` and
/// `CredentialMigrationStateBackend::save`.
fn ensure_parent_dir(path: &Path) -> Result<(), LegacyCredentialError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| io_error(&e))?;
    }
    Ok(())
}

/// Rename `from` onto `to`, retrying a few times on transient failures.
///
/// On Windows an anti-virus scanner or the search indexer can briefly hold a
/// handle to the freshly-written temp file, making `fs::rename` fail with a
/// sharing violation. A short bounded retry turns those transient races into a
/// success instead of a spurious save failure / WARN.
fn rename_with_retry(from: &Path, to: &Path) -> Result<(), LegacyCredentialError> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut last_err = None;
    for attempt in 0..MAX_ATTEMPTS {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            // A directory now stands where the file belongs. Windows reports
            // that as access denied, so check the target rather than the kind;
            // no retry helps.
            Err(_) if to.is_dir() => return Err(LegacyCredentialError(Code::CorruptRecord)),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < MAX_ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1) as u64));
                }
            }
        }
    }
    Err(io_error(
        &last_err.expect("at least one rename attempt failed"),
    ))
}

/// Remove a KNOWN-stale temp file left behind by a prior crashed / aborted
/// write so the subsequent `create_new(true)` open does not fail with
/// "The file exists (os error 80)".
///
/// We deliberately clean only this specific `.tmp` sibling and keep the
/// `create_new` + rename atomicity (BUG 381c) — this is a bounded
/// "remove-if-exists then create_new", NOT a blind truncate. If the path
/// doesn't exist this is a no-op; a removal failure is surfaced so we don't
/// silently paper over a locked / undeletable file.
fn remove_stale_temp(path: &Path) -> Result<(), LegacyCredentialError> {
    match fs::remove_file(path) {
        Ok(()) => {
            log::warn!("Removed stale credentials temp file");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(LegacyCredentialError(Code::LegacyCleanupRequired)),
    }
}

fn write_owner_only_temp_file(path: &Path, contents: &str) -> Result<(), LegacyCredentialError> {
    // Ensure the destination directory exists before we create the temp file
    // (BUG 381c) — otherwise the create_new open below, and the caller's rename
    // onto a sibling path, fail with os error 2 on a missing parent.
    ensure_parent_dir(path)?;

    // A prior crashed / aborted write can leave this exact `.tmp` behind, which
    // makes the create_new(true) below fail with "file exists (os error 80)".
    // Clean that KNOWN-stale sibling first; we still use create_new + rename for
    // atomicity, so this is a bounded cleanup, not a blind truncate.
    remove_stale_temp(path)?;

    // Create the temp file with restrictive permissions FIRST so secrets are
    // never written into a world-readable file between write and chmod.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| io_error(&e))?;
        f.write_all(contents.as_bytes()).map_err(|e| io_error(&e))?;
    }

    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .map_err(|e| io_error(&e))?;
        // On Windows, `set_owner_only` applies an owner-only ACL via icacls.
        // Apply it before writing secret bytes so the temp file is empty during
        // the brief default-ACL window. BEST-EFFORT: a non-zero icacls result
        // must NOT abort the write (that leaked a leftover .tmp and spammed
        // WARNs, and could drop the user's key write). We still attempt the
        // pre-write hardening and warn on failure — this is strictly better
        // than the pre-regression behaviour, which had no pre-write ACL at all.
        harden_best_effort(path);
        f.write_all(contents.as_bytes()).map_err(|e| io_error(&e))?;
    }

    Ok(())
}

// NOTE (cred-review m2): a public whole-store `save_credentials(&store)`
// wrapper used to live here. It was dead (no callers) and a latent footgun —
// `KeychainCredentialBackend::save` iterates ALL allowlisted keys and
// `delete_key`s any that are absent in the passed store, so a caller that built
// a partial `CredentialStore` and saved it would wipe every other provider's
// key from the OS keychain. All live mutation goes through `set_credential` /
// `delete_credential`, which load the full store first (merge-on-save), so the
// whole-store entry point is removed rather than kept as a destructive-by-
// default API. Re-introduce a merge-on-save variant if a batch writer is ever
// needed.

pub fn load_credentials() -> Result<CredentialStore, LegacyCredentialError> {
    try_load_credentials()
}

/// Read the configured store. A missing first-run file is empty. Read failures propagate.
pub fn try_load_credentials() -> Result<CredentialStore, LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::CredentialBoundary, || {
        with_backend(|backend| backend.load())
    })
}

pub fn try_load_credentials_with_source() -> Result<CredentialSnapshot, LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::CredentialBoundary, || {
        if crate::storage_roots::read_install_mode() {
            return install_read::InstallReadBackend::os().load_with_source();
        }
        default_backend().load_with_source()
    })
}

fn set_field(
    store: &mut CredentialStore,
    key: &str,
    value: Option<String>,
) -> Result<(), LegacyCredentialError> {
    match key {
        "openai_api_key" => store.openai_api_key = value,
        "cerebras_api_key" => store.cerebras_api_key = value,
        "sambanova_api_key" => store.sambanova_api_key = value,
        "openrouter_api_key" => store.openrouter_api_key = value,
        "groq_api_key" => store.groq_api_key = value,
        "together_api_key" => store.together_api_key = value,
        "fireworks_api_key" => store.fireworks_api_key = value,
        "typesafe_api_key" => store.typesafe_api_key = value,
        "cloudflare_workers_ai_token" => store.cloudflare_workers_ai_token = value,
        "deepgram_api_key" => store.deepgram_api_key = value,
        "assemblyai_api_key" => store.assemblyai_api_key = value,
        "soniox_api_key" => store.soniox_api_key = value,
        "gladia_api_key" => store.gladia_api_key = value,
        "speechmatics_api_key" => store.speechmatics_api_key = value,
        "elevenlabs_api_key" => store.elevenlabs_api_key = value,
        "revai_api_key" => store.revai_api_key = value,
        "azure_speech_key" => store.azure_speech_key = value,
        "gemini_api_key" => store.gemini_api_key = value,
        "google_service_account_path" => store.google_service_account_path = value,
        "aws_access_key" => store.aws_access_key = value,
        "aws_secret_key" => store.aws_secret_key = value,
        "aws_session_token" => store.aws_session_token = value,
        "aws_profile" => store.aws_profile = value,
        "aws_region" => store.aws_region = value,
        _ => return Err(LegacyCredentialError(Code::InvalidCredentialSet)),
    }
    Ok(())
}

pub fn set_credential(key: &str, value: &str) -> Result<(), LegacyCredentialError> {
    set_credential_with_warning(key, value)?.map_or(Ok(()), Err)
}

pub fn set_credential_with_warning(
    key: &str,
    value: &str,
) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::CredentialBoundary, || {
        with_backend(|backend| backend.set_with_warning(key, value))
    })
}

/// Store the stdin-only Jev credential in the OS backend, never file fallback.
/// Verify the saved value by reading it back. Only a closed diagnostic leaves on failure.
pub fn save_typesafe_credential_from_reader(
    reader: impl std::io::Read,
) -> Result<(), LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::CredentialBoundary, || {
        typesafe_saver_allowed(crate::storage_roots::profile_root())?;
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::default(),
            yaml: YamlCredentialBackend::default(),
            state: CredentialMigrationStateBackend::default(),
            file_backend: false,
            fallback_to_yaml: false,
        };
        save_typesafe_from_reader(&backend, reader)
    })
}

/// The typed saver writes to the desktop keychain, so it refuses in a profile
/// (and so in the read-only install mode, which needs one).
fn typesafe_saver_allowed(
    profile: Result<Option<PathBuf>, crate::storage_roots::StorageRootError>,
) -> Result<(), LegacyCredentialError> {
    match profile {
        Ok(None) => Ok(()),
        Ok(Some(_)) | Err(_) => Err(LegacyCredentialError(Code::StoreUnsupported)),
    }
}

fn save_typesafe_from_reader(
    backend: &impl CredentialBackend,
    mut reader: impl std::io::Read,
) -> Result<(), LegacyCredentialError> {
    const MAX_INPUT_BYTES: usize = 16 * 1024;
    const KEY: &str = "typesafe_api_key";
    let mut input = zeroize::Zeroizing::new([0_u8; MAX_INPUT_BYTES + 1]);
    let mut used = 0;
    loop {
        match reader.read(&mut input[used..]) {
            Ok(0) => break,
            Ok(count) => {
                used += count;
                if used > MAX_INPUT_BYTES {
                    return Err(LegacyCredentialError(Code::PayloadTooLarge));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_error(&e)),
        }
    }
    let value = std::str::from_utf8(&input[..used])
        .map_err(|_| LegacyCredentialError(Code::InvalidCredentialSet))?
        .trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(LegacyCredentialError(Code::InvalidCredentialSet));
    }
    backend.set(KEY, value)?;
    let saved = backend.get(KEY)?.map(zeroize::Zeroizing::new);
    if saved.as_ref().is_some_and(|saved| saved.as_str() == value) {
        Ok(())
    } else {
        Err(LegacyCredentialError(Code::CommitUnknown))
    }
}

/// `Ok(Some(warning))`: the key is gone from every read, but a store kept a
/// copy that another delete can remove.
pub fn delete_credential_with_warning(
    key: &str,
) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
    with_redacted_panic_scope(RedactedPanicOp::CredentialBoundary, || {
        with_backend(|backend| backend.delete_with_warning(key))
    })
}

#[cfg(test)]
pub(crate) use tests::{assert_closed, with_partially_locked_keychain};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_roots::test_root::process_root;
    use std::cell::RefCell;
    use std::rc::Rc;

    pub(crate) fn assert_closed(error: LegacyCredentialError, code: Code, canaries: &[&str]) {
        assert_eq!(error.0, code);
        let ipc_error = crate::error::AppError::from(error);
        let wire = serde_json::to_value(&ipc_error).unwrap();
        assert_eq!(wire["code"], "runtime_diagnostic");
        assert_eq!(wire["diagnostic"]["detail"]["code"], code.as_str());
        let sinks = [
            error.to_string(),
            format!("{error:?}"),
            serde_json::to_string(&error).unwrap(),
            ipc_error.to_string(),
            format!("{ipc_error:?}"),
            wire.to_string(),
        ];
        for canary in canaries {
            assert!(sinks.iter().all(|sink| !sink.contains(canary)));
        }
        crate::test_log_capture::assert_thread_logs_exclude(canaries);
    }

    #[test]
    fn keyring_failures_drop_native_payloads_at_the_adapter() {
        use std::io::{Error, ErrorKind};
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let canaries = [
            "canary-prose-heron",
            "canary-heron-path",
            "canary-heron-value",
        ];
        let prose = canaries.join(" ");
        for (native, expected) in [
            (keyring::Error::NoEntry, Code::Missing),
            (
                keyring::Error::NoStorageAccess(Box::new(Error::new(
                    ErrorKind::WouldBlock,
                    prose.clone(),
                ))),
                Code::Locked,
            ),
            (
                keyring::Error::PlatformFailure(Box::new(Error::new(
                    ErrorKind::PermissionDenied,
                    prose.clone(),
                ))),
                Code::AccessDenied,
            ),
            (
                keyring::Error::NoStorageAccess(prose.clone().into()),
                Code::StoreUnavailable,
            ),
            (
                keyring::Error::BadDataFormat(prose.as_bytes().to_vec(), prose.clone().into()),
                Code::CorruptRecord,
            ),
            (
                keyring::Error::PlatformFailure(prose.into()),
                Code::Internal,
            ),
        ] {
            assert_closed(keyring_error(native, KeychainOp::Read), expected, &canaries);
        }
    }

    /// Every OSStatus the keychain mapping names, plus ones it leaves unmapped.
    const KEYCHAIN_STATUSES: &[(i32, Code)] = &[
        (-25308, Code::Locked),
        (-25315, Code::Locked),
        (-128, Code::Cancelled),
        (-61, Code::AccessDenied),
        (-25292, Code::AccessDenied),
        (-25293, Code::AccessDenied),
        (-25309, Code::AccessDenied),
        (-25317, Code::AccessDenied),
        (-34018, Code::AccessDenied),
        (-34020, Code::AccessDenied),
        (-25291, Code::StoreUnavailable),
        (-25294, Code::StoreUnavailable),
        (-25295, Code::StoreUnavailable),
        (-25307, Code::StoreUnavailable),
        (-25312, Code::StoreUnavailable),
        (-25320, Code::StoreUnavailable),
        (-67585, Code::StoreUnavailable),
        (-4, Code::StoreUnsupported),
        (-25310, Code::StoreUnsupported),
        (-25299, Code::Internal),
        (-26275, Code::Internal),
    ];

    #[test]
    fn keychain_statuses_map_to_a_code_the_user_can_act_on() {
        for &(status, code) in KEYCHAIN_STATUSES {
            assert_eq!(keychain_status_code(status), code, "OSStatus {status}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn security_framework_errors_map_through_either_keyring_wrapper() {
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        for &(status, code) in KEYCHAIN_STATUSES {
            for op in [KeychainOp::Read, KeychainOp::Write, KeychainOp::Delete] {
                for wrap in [
                    keyring::Error::NoStorageAccess,
                    keyring::Error::PlatformFailure,
                ] {
                    let native = security_framework::base::Error::from_code(status);
                    let text = native.to_string();
                    let canaries: Vec<&str> = [text.as_str()]
                        .into_iter()
                        .filter(|text| !text.is_empty())
                        .collect();
                    assert_closed(keyring_error(wrap(Box::new(native)), op), code, &canaries);
                }
            }
        }
    }

    #[test]
    fn wincred_codes_map_only_the_four_named_errors() {
        for (code, expected) in [
            (5, Code::AccessDenied),
            (1168, Code::Missing),
            (1223, Code::Cancelled),
            (1312, Code::StoreUnavailable),
            (0, Code::Internal),
            (31, Code::Internal),
            (87, Code::Internal),
            (u32::MAX, Code::Internal),
        ] {
            assert_eq!(wincred_code(code), expected, "Win32 error {code}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn credential_manager_failures_map_to_a_code_the_user_can_act_on() {
        use windows_native_keyring_store::PlatformError;
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        // As the store wraps them: only 1312 arrives as `NoStorageAccess`.
        type Wrap = fn(Box<dyn std::error::Error + Send + Sync>) -> keyring::Error;
        let cases: [(u32, Wrap, Code); 5] = [
            (5, keyring::Error::PlatformFailure, Code::AccessDenied),
            (1223, keyring::Error::PlatformFailure, Code::Cancelled),
            (87, keyring::Error::PlatformFailure, Code::Internal),
            (31, keyring::Error::PlatformFailure, Code::Internal),
            (
                1312,
                keyring::Error::NoStorageAccess,
                Code::StoreUnavailable,
            ),
        ];
        for (number, wrap, code) in cases {
            for op in [KeychainOp::Read, KeychainOp::Write, KeychainOp::Delete] {
                let native = PlatformError(number);
                let os_text = std::io::Error::from_raw_os_error(number as i32).to_string();
                let canaries = [
                    number.to_string(),
                    format!("{number:x}"),
                    native.to_string(),
                    format!("{native:?}"),
                    os_text.split(" (os error").next().unwrap().to_owned(),
                ];
                assert_closed(
                    keyring_error(wrap(Box::new(native)), op),
                    code,
                    &canaries.each_ref().map(String::as_str),
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn secret_service_failures_map_to_a_code_the_user_can_act_on() {
        use secret_service::Error;
        use zbus5::fdo::Error as Fdo;
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        // A provider's D-Bus error reply, carrying prose no mapping may read.
        fn reply(name: &'static str) -> zbus5::Error {
            let call = zbus5::Message::method_call("/org/freedesktop/secrets", "GetSecrets")
                .unwrap()
                .build(&())
                .unwrap();
            zbus5::Error::from(
                zbus5::Message::error(&call.header(), name)
                    .unwrap()
                    .build(&("canary-alder-detail",))
                    .unwrap(),
            )
        }
        fn every(code: Code) -> [Code; 3] {
            [code; 3]
        }
        // A native error, and its codes for a read, a write and a delete.
        type Case = (fn() -> Error, [Code; 3]);
        let cases: [Case; 18] = [
            (|| Error::Locked, every(Code::Locked)),
            (
                || Error::Prompt,
                [Code::Locked, Code::Cancelled, Code::Cancelled],
            ),
            (|| Error::Unavailable, every(Code::StoreUnavailable)),
            (|| Error::NoResult, every(Code::StoreUnavailable)),
            (
                || Error::Zbus(reply("org.freedesktop.Secret.Error.IsLocked")),
                every(Code::Locked),
            ),
            (
                || Error::Zbus(reply("org.freedesktop.DBus.Error.AccessDenied")),
                every(Code::AccessDenied),
            ),
            (
                || Error::Zbus(reply("org.freedesktop.DBus.Error.NotSupported")),
                every(Code::StoreUnsupported),
            ),
            (
                || Error::Zbus(reply("org.freedesktop.Secret.Error.NoSession")),
                every(Code::StoreUnavailable),
            ),
            (
                || {
                    Error::Zbus(zbus5::Error::FDO(Box::new(Fdo::AuthFailed(
                        "canary-alder-auth".into(),
                    ))))
                },
                every(Code::AccessDenied),
            ),
            (
                || Error::ZbusFdo(Fdo::AccessDenied("canary-alder-denied".into())),
                every(Code::AccessDenied),
            ),
            (
                || {
                    Error::ZbusFdo(Fdo::InteractiveAuthorizationRequired(
                        "canary-alder-interactive".into(),
                    ))
                },
                every(Code::AccessDenied),
            ),
            (
                || Error::ZbusFdo(Fdo::NotSupported("canary-alder-unsupported".into())),
                every(Code::StoreUnsupported),
            ),
            (
                || Error::ZbusFdo(Fdo::ZBus(reply("org.freedesktop.Secret.Error.IsLocked"))),
                every(Code::Locked),
            ),
            (
                || Error::Zbus(zbus5::Error::Unsupported),
                every(Code::StoreUnsupported),
            ),
            (
                || {
                    Error::Zbus(zbus5::Error::Variant(zbus5::zvariant::Error::Message(
                        "canary-alder-variant".into(),
                    )))
                },
                every(Code::Internal),
            ),
            (
                || Error::Zbus(zbus5::Error::InterfaceNotFound),
                every(Code::StoreUnavailable),
            ),
            (
                || Error::ZbusFdo(Fdo::ServiceUnknown("canary-alder-service".into())),
                every(Code::StoreUnavailable),
            ),
            (
                || Error::Crypto("canary-alder-crypto"),
                every(Code::Internal),
            ),
        ];
        for (native, codes) in cases {
            for (op, code) in [KeychainOp::Read, KeychainOp::Write, KeychainOp::Delete]
                .into_iter()
                .zip(codes)
            {
                for wrap in [
                    keyring::Error::NoStorageAccess,
                    keyring::Error::PlatformFailure,
                ] {
                    let text = native().to_string();
                    assert_closed(
                        keyring_error(wrap(Box::new(native())), op),
                        code,
                        &[&text, "canary-alder"],
                    );
                }
            }
        }
    }

    #[test]
    fn credential_file_failures_name_the_same_fix_on_every_platform() {
        let dir = process_root().join(format!("canary-aspen-path-{}", uuid::Uuid::new_v4()));
        // A directory where each file belongs.
        fs::create_dir_all(dir.join("credentials.yaml")).unwrap();
        fs::create_dir_all(dir.join("state.yaml")).unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        for error in [
            YamlCredentialBackend::with_path(dir.join("credentials.yaml"))
                .load()
                .unwrap_err(),
            CredentialMigrationStateBackend::with_path(dir.join("state.yaml"))
                .load()
                .err()
                .expect("a directory is not a state file"),
        ] {
            assert_closed(error, Code::CorruptRecord, &["canary-aspen"]);
        }
        // A write whose temp file vanished before its rename: a retry recreates it.
        assert_closed(
            rename_with_retry(&dir.join("gone.yaml.tmp"), &dir.join("target.yaml")).unwrap_err(),
            Code::StoreUnavailable,
            &["canary-aspen"],
        );
        // A directory that appeared where the file belongs after the read.
        let tmp = dir.join("replacement.yaml.tmp");
        fs::write(&tmp, "aws_region: canary-aspen-value").unwrap();
        assert_closed(
            rename_with_retry(&tmp, &dir.join("credentials.yaml")).unwrap_err(),
            Code::CorruptRecord,
            &["canary-aspen"],
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_temp_cleanup_failure_leaves_the_store_intact() {
        let path = process_root().join(format!(
            "canary-chestnut-path-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = YamlCredentialBackend::with_path(&path);
        let tmp_path = path.with_extension("yaml.tmp");
        let original = "aws_region: canary-chestnut-value";
        fs::write(&path, original).unwrap();
        fs::create_dir(&tmp_path).unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_closed(
            backend.delete("aws_region").unwrap_err(),
            Code::LegacyCleanupRequired,
            &["canary-chestnut-path", "canary-chestnut-value"],
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::remove_file(path).unwrap();
        fs::remove_dir(tmp_path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_refuses_reads_and_writes_without_disclosing_its_path() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = process_root().join(format!("canary-maple-path-{}.yaml", uuid::Uuid::new_v4()));
        let original = "aws_region: canary-maple-value";
        fs::write(&path, original).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let backend = YamlCredentialBackend::with_path(&path);
        for error in [
            backend.load().unwrap_err(),
            backend.save(&CredentialStore::default()).unwrap_err(),
        ] {
            assert_closed(
                error,
                Code::Locked,
                &["canary-maple-path", "canary-maple-value"],
            );
        }
        drop(lock);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn fallback_distinguishes_missing_empty_and_unreadable_files() {
        let path = process_root().join(format!("canary-finch-path-{}.yaml", uuid::Uuid::new_v4()));
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(&path),
            state: CredentialMigrationStateBackend::with_path(path.with_extension("state.yaml")),
            file_backend: false,
            fallback_to_yaml: true,
        };
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        for contents in [None, Some(""), Some("{}")] {
            if let Some(contents) = contents {
                fs::write(&path, contents).unwrap();
            }
            let snapshot = backend.load_with_source().unwrap();
            assert_eq!(snapshot.source, "file_fallback");
            assert_eq!(snapshot.store.present_count(), 0);
            assert_eq!(
                snapshot.keychain_unavailable,
                Some(LegacyCredentialError(Code::StoreUnavailable))
            );
            assert_eq!(backend.get("aws_region").unwrap(), None);
        }
        fs::write(&path, "canary-finch-prose").unwrap();
        for error in [
            backend.load().unwrap_err(),
            backend.get("aws_region").unwrap_err(),
        ] {
            assert_closed(
                error,
                Code::CorruptRecord,
                &["canary-finch-path", "canary-finch-prose"],
            );
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn unknown_migration_names_survive_updates_but_invalid_state_remains_fatal() {
        let path = process_root().join(format!("canary-thrush-path-{}.yaml", uuid::Uuid::new_v4()));
        let backend = CredentialMigrationStateBackend::with_path(&path);
        fs::write(&path, "deleted_keys: [canary-thrush-field]").unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        backend.mark_migrated("aws_region").unwrap();
        let persisted = backend.load().unwrap();
        assert!(persisted.is_deleted("canary-thrush-field"));
        assert!(persisted.migrated_keys.contains("aws_region"));
        fs::write(&path, "canary-thrush-value").unwrap();
        assert_closed(
            backend.mark_deleted("aws_region").unwrap_err(),
            Code::CorruptRecord,
            &[
                "canary-thrush-path",
                "canary-thrush-value",
                "canary-thrush-field",
            ],
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "canary-thrush-value");
        fs::remove_file(path).unwrap();
    }

    pub(crate) fn with_partially_locked_keychain(expected: Option<&str>, test: impl FnOnce()) {
        let dir = process_root().join(format!("canary-cedar-path-{}", uuid::Uuid::new_v4()));
        let fake = FakeKeychainStore {
            unreadable_key: Some("aws_region"),
            ..Default::default()
        };
        fake.set_initial("openai_api_key", "canary-cedar-old");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(dir.join("credentials.yaml")),
            state: CredentialMigrationStateBackend::with_path(dir.join("state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };
        with_command_test_backend(Box::new(backend), test);
        assert_eq!(fake.value("openai_api_key").as_deref(), expected);
        if dir.exists() {
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn repaired_file_cannot_override_a_rotation_or_resurrect_a_deletion() {
        let dir = process_root().join(format!("canary-beech-path-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("credentials.yaml");
        let state_path = dir.join("state.yaml");
        let original = "aws_region: canary-beech-old\ngroq_api_key: canary-beech-deleted\ngemini_api_key: canary-beech-keep\n";
        let malformed = format!("{original}[");
        fs::write(&path, &malformed).unwrap();
        let fake = FakeKeychainStore::default();
        fake.set_initial("groq_api_key", "canary-beech-deleted");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(&path),
            state: CredentialMigrationStateBackend::with_path(&state_path),
            file_backend: false,
            fallback_to_yaml: false,
        };
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_eq!(
            backend
                .set_with_warning("aws_region", "canary-beech-new")
                .unwrap(),
            None
        );
        backend.delete("groq_api_key").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
        assert_eq!(
            backend.state.load().unwrap().superseded_keys,
            ["aws_region".to_owned(), "groq_api_key".to_owned()]
                .into_iter()
                .collect()
        );
        assert!(
            !fs::read_to_string(&state_path)
                .unwrap()
                .contains("canary-beech")
        );
        fs::write(&path, original).unwrap();
        let blocked_cleanup = path.with_extension("yaml.tmp");
        fs::create_dir(&blocked_cleanup).unwrap();
        assert_eq!(
            backend.get("aws_region").unwrap().as_deref(),
            Some("canary-beech-new")
        );
        assert_eq!(backend.get("groq_api_key").unwrap(), None);
        assert_eq!(
            backend.load().unwrap().aws_region.as_deref(),
            Some("canary-beech-new")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(backend.state.load().unwrap().superseded_keys.len(), 2);
        fs::remove_dir(blocked_cleanup).unwrap();
        let store = backend.load().unwrap();
        assert_eq!(store.aws_region.as_deref(), Some("canary-beech-new"));
        assert_eq!(store.groq_api_key, None);
        let file = backend.yaml.load().unwrap();
        assert_eq!(file.aws_region, None);
        assert_eq!(file.groq_api_key, None);
        assert_eq!(file.gemini_api_key.as_deref(), Some("canary-beech-keep"));
        assert!(backend.state.load().unwrap().superseded_keys.is_empty());
        // A later hand edit is once again a genuine override.
        backend
            .yaml
            .set("aws_region", "canary-beech-hand-edit")
            .unwrap();
        assert_eq!(
            backend.get("aws_region").unwrap().as_deref(),
            Some("canary-beech-hand-edit")
        );

        fs::write(&path, &malformed).unwrap();
        fs::create_dir(state_path.with_extension("yaml.tmp")).unwrap();
        let warning = backend
            .set_with_warning("aws_region", "canary-beech-rotated")
            .unwrap()
            .unwrap();
        assert_closed(warning, Code::LegacyCleanupRequired, &["canary-beech"]);
        assert_eq!(
            fake.value("aws_region").as_deref(),
            Some("canary-beech-rotated")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
        fs::remove_dir_all(dir).unwrap();
    }

    fn keychain_backend_in(dir: &Path) -> DefaultCredentialBackend<FakeKeychainStore> {
        DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore::default()),
            yaml: YamlCredentialBackend::with_path(dir.join("credentials.yaml")),
            state: CredentialMigrationStateBackend::with_path(dir.join("state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        }
    }

    #[test]
    fn failed_state_write_keeps_a_resaved_deleted_key_hidden() {
        let dir = process_root().join(format!("canary-pear-path-{}", uuid::Uuid::new_v4()));
        let backend = keychain_backend_in(&dir);
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let key = "aws_region";
        backend.set(key, "canary-pear-old").unwrap();
        backend.delete(key).unwrap();
        let blocked = dir.join("state.yaml.tmp");
        fs::create_dir(&blocked).unwrap();

        let result = backend.set_with_warning(key, "canary-pear-new");
        assert_eq!(
            backend.keychain.get(key).unwrap().as_deref(),
            Some("canary-pear-new")
        );
        assert_eq!(backend.get(key).unwrap(), None);
        assert_eq!(backend.load().unwrap().aws_region, None);
        fs::remove_dir(blocked).unwrap();
        assert_eq!(
            backend.set_with_warning(key, "canary-pear-retry").unwrap(),
            None
        );
        assert_eq!(
            backend.load().unwrap().aws_region.as_deref(),
            Some("canary-pear-retry")
        );
        fs::remove_dir_all(dir).unwrap();
        assert_closed(
            result.unwrap_err(),
            Code::LegacyCleanupRequired,
            &["canary-pear"],
        );
    }

    #[test]
    fn failed_state_write_returns_a_warning_when_cleanup_makes_the_save_visible() {
        let dir = process_root().join(format!("canary-plum-path-{}", uuid::Uuid::new_v4()));
        let backend = keychain_backend_in(&dir);
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let key = "aws_region";
        backend.set(key, "canary-plum-old").unwrap();
        backend.yaml.set(key, "canary-plum-file").unwrap();
        fs::create_dir(dir.join("state.yaml.tmp")).unwrap();

        let warning = backend
            .set_with_warning(key, "canary-plum-new")
            .unwrap()
            .unwrap();
        assert_eq!(backend.yaml.get(key).unwrap(), None);
        assert_eq!(
            backend.get(key).unwrap().as_deref(),
            Some("canary-plum-new")
        );
        assert_eq!(
            backend.load().unwrap().aws_region.as_deref(),
            Some("canary-plum-new")
        );
        fs::remove_dir_all(dir).unwrap();
        assert_closed(warning, Code::LegacyCleanupRequired, &["canary-plum"]);
    }

    #[test]
    fn unreadable_secondary_yaml_never_blocks_keychain_reads_or_writes() {
        let path = process_root().join(format!("canary-pine-path-{}.yaml", uuid::Uuid::new_v4()));
        let state_path = path.with_extension("state.yaml");
        let fake = FakeKeychainStore::default();
        fake.set_initial("aws_region", "canary-pine-old");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(&path),
            state: CredentialMigrationStateBackend::with_path(&state_path),
            file_backend: false,
            fallback_to_yaml: false,
        };
        fs::write(&path, "canary-pine-prose").unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_eq!(
            backend.load().unwrap().aws_region.as_deref(),
            Some("canary-pine-old")
        );
        let warning = backend
            .load_with_source()
            .unwrap()
            .legacy_file_warning
            .unwrap();
        assert_closed(
            warning,
            Code::CorruptRecord,
            &["canary-pine-path", "canary-pine-prose"],
        );
        backend.set("aws_region", "canary-pine-new").unwrap();
        assert_eq!(
            backend.get("aws_region").unwrap().as_deref(),
            Some("canary-pine-new")
        );
        assert_eq!(backend.get("groq_api_key").unwrap(), None);
        backend.delete("aws_region").unwrap();
        assert_eq!(backend.get("aws_region").unwrap(), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "canary-pine-prose");
        crate::test_log_capture::assert_thread_logs_exclude(&[
            "canary-pine-prose",
            "canary-pine-path",
            "canary-pine-new",
        ]);
        fs::remove_file(path).unwrap();
        fs::remove_file(state_path).unwrap();
    }

    #[test]
    fn read_remains_usable_when_bookkeeping_or_one_import_fails() {
        let path = process_root().join(format!("canary-elm-path-{}.yaml", uuid::Uuid::new_v4()));
        let state_path = path.with_extension("state.yaml");
        let blocked = state_path.with_extension("yaml.tmp");
        fs::create_dir(&blocked).unwrap();
        let fake = FakeKeychainStore {
            reject_import: Some("aws_session_token"),
            ..Default::default()
        };
        fake.set_initial("openai_api_key", "canary-elm-native");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(&path),
            state: CredentialMigrationStateBackend::with_path(&state_path),
            file_backend: false,
            fallback_to_yaml: false,
        };
        fs::write(
            &path,
            "aws_session_token: canary-elm-token\naws_region: canary-elm-region",
        )
        .unwrap();
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "os_keychain");
        assert_eq!(snapshot.source_for("aws_session_token"), "credentials_yaml");
        assert_eq!(
            snapshot.store.aws_session_token.as_deref(),
            Some("canary-elm-token")
        );
        assert_eq!(snapshot.source_for("aws_region"), "imported_file");
        assert_eq!(
            fake.value("aws_region").as_deref(),
            Some("canary-elm-region")
        );
        assert!(fake.value("aws_session_token").is_none());
        crate::test_log_capture::assert_thread_logs_exclude(&[
            "canary-elm-path",
            "canary-elm-native",
            "canary-elm-token",
            "canary-elm-region",
        ]);
        let logs = crate::test_log_capture::render(&capture.finish());
        assert!(logs.contains("credential/payload_too_large"));
        assert!(logs.contains(
            "Credential presence bookkeeping deferred: credential/legacy_cleanup_required"
        ));
        assert!(logs.contains(
            "Credential import bookkeeping deferred: credential/legacy_cleanup_required"
        ));
        fs::remove_dir(blocked).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn denied_yaml_read_preserves_the_file() {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo},
            Security::{
                ACL, ACL_REVISION, DACL_SECURITY_INFORMATION, InitializeAcl,
                PROTECTED_DACL_SECURITY_INFORMATION,
            },
            Storage::FileSystem::{READ_CONTROL, WRITE_DAC},
        };
        let path = process_root().join(format!("canary-birch-path-{}.yaml", uuid::Uuid::new_v4()));
        let original = "aws_region: canary-birch-value";
        fs::write(&path, original).unwrap();
        // Hold the right to restore the ACL before denying subsequent read opens.
        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL.0 | WRITE_DAC.0)
            .open(&path)
            .unwrap();
        let mut acl = ACL::default();
        // SAFETY: the empty ACL lives through SetSecurityInfo and the borrowed handle
        // belongs to our unique temp file. A present, empty DACL denies data access.
        unsafe {
            InitializeAcl(&mut acl, std::mem::size_of::<ACL>() as u32, ACL_REVISION).unwrap();
            SetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&acl),
                None,
            )
            .ok()
            .unwrap();
        }
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let backend = YamlCredentialBackend::with_path(&path);
        let read = backend.load();
        let delete = backend.delete("aws_region");
        harden_permissions(&path).unwrap();
        drop(file);
        assert_closed(
            read.unwrap_err(),
            Code::AccessDenied,
            &["canary-birch-path", "canary-birch-value"],
        );
        assert_closed(
            delete.unwrap_err(),
            Code::AccessDenied,
            &["canary-birch-path", "canary-birch-value"],
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn denied_yaml_read_preserves_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let path = process_root().join(format!("canary-oak-path-{}.yaml", uuid::Uuid::new_v4()));
        let original = "aws_region: canary-oak-value";
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        let backend = YamlCredentialBackend::with_path(&path);
        if fs::File::open(&path).is_ok() {
            // Root reads mode 000, so check the read this runner can make.
            assert_eq!(
                backend.load().unwrap().aws_region.as_deref(),
                Some("canary-oak-value")
            );
        } else {
            for err in [
                backend.load().unwrap_err(),
                backend.delete("aws_region").unwrap_err(),
            ] {
                assert_closed(
                    err,
                    Code::AccessDenied,
                    &["canary-oak-path", "canary-oak-value"],
                );
            }
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::remove_file(path).unwrap();
        drop(capture);
    }

    #[derive(Clone, Default)]
    struct FakeKeychainStore {
        reject_import: Option<&'static str>,
        unreadable_key: Option<&'static str>,
        undeletable_key: Option<&'static str>,
        values: Rc<RefCell<BTreeMap<String, String>>>,
    }

    #[derive(Clone, Default)]
    struct FakeUnavailableKeychainStore;

    #[derive(Clone)]
    struct ScopedOsKeychainStore {
        service: String,
        account_namespace: String,
    }

    struct ScopedOsKeychainCleanup {
        store: ScopedOsKeychainStore,
    }

    impl FakeKeychainStore {
        fn set_initial(&self, key: &str, value: &str) {
            self.values
                .borrow_mut()
                .insert(key.to_string(), value.to_string());
        }

        fn value(&self, key: &str) -> Option<String> {
            self.values.borrow().get(key).cloned()
        }
    }

    impl KeychainStore for FakeKeychainStore {
        fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
            if self.unreadable_key == Some(key) {
                return Err(LegacyCredentialError(Code::Locked));
            }
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            Ok(self.value(key))
        }

        fn set_key(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            if self.reject_import == Some(key) {
                return Err(LegacyCredentialError(Code::PayloadTooLarge));
            }
            self.values
                .borrow_mut()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            if self.undeletable_key == Some(key) {
                return Err(LegacyCredentialError(Code::Locked));
            }
            self.values.borrow_mut().remove(key);
            Ok(())
        }
    }

    /// Thread-safe in-memory keychain fake for concurrency tests. `FakeKeychainStore`
    /// uses `Rc<RefCell<..>>` and cannot cross thread boundaries; this variant
    /// swaps in `Arc<Mutex<..>>` so a `DefaultCredentialBackend` built on it can be
    /// shared across probe/delete threads (audio-graph-cf22 race test).
    #[derive(Clone, Default)]
    struct SharedKeychainStore {
        values: std::sync::Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    }

    impl KeychainStore for SharedKeychainStore {
        fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            Ok(self.values.lock().unwrap().get(key).cloned())
        }

        fn set_key(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            self.values
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            self.values.lock().unwrap().remove(key);
            Ok(())
        }
    }

    impl ScopedOsKeychainStore {
        fn new(service: String, account_namespace: String) -> Self {
            Self {
                service,
                account_namespace,
            }
        }

        fn entry(
            &self,
            key: &str,
            op: KeychainOp,
        ) -> Result<keyring::Entry, LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            keyring::Entry::new(&self.service, &format!("{}:{key}", self.account_namespace))
                .map_err(|e| keyring_error(e, op))
        }
    }

    impl KeychainStore for ScopedOsKeychainStore {
        fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
            let entry = self.entry(key, KeychainOp::Read)?;
            match entry.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(keyring_error(e, KeychainOp::Read)),
            }
        }

        fn set_key(&self, key: &str, value: &str) -> Result<(), LegacyCredentialError> {
            let entry = self.entry(key, KeychainOp::Write)?;
            entry
                .set_password(value)
                .map_err(|e| keyring_error(e, KeychainOp::Write))
        }

        fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
            let entry = self.entry(key, KeychainOp::Delete)?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(keyring_error(e, KeychainOp::Delete)),
            }
        }
    }

    impl Drop for ScopedOsKeychainCleanup {
        fn drop(&mut self) {
            for key in ["openai_api_key", "deepgram_api_key", "aws_region"] {
                let _ = self.store.delete_key(key);
            }
        }
    }

    impl KeychainStore for FakeUnavailableKeychainStore {
        fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            Err(LegacyCredentialError(Code::StoreUnavailable))
        }

        fn set_key(&self, key: &str, _value: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            Err(LegacyCredentialError(Code::StoreUnavailable))
        }

        fn delete_key(&self, key: &str) -> Result<(), LegacyCredentialError> {
            if !is_allowed_key(key) {
                return Err(LegacyCredentialError(Code::InvalidCredentialSet));
            }
            Err(LegacyCredentialError(Code::StoreUnavailable))
        }
    }

    #[derive(serde::Serialize)]
    struct SmokePresencePayload {
        key: &'static str,
        present: bool,
        source: &'static str,
    }

    fn serialize_smoke_presence(snapshot: &CredentialSnapshot) -> String {
        let presence: Vec<SmokePresencePayload> = ALLOWED_CREDENTIAL_KEYS
            .iter()
            .map(|&key| SmokePresencePayload {
                key,
                present: snapshot.store.is_present(key).unwrap_or(false),
                source: snapshot.source_for(key),
            })
            .collect();
        serde_json::to_string(&presence).expect("serialize non-secret smoke presence")
    }

    fn assert_payload_omits_plaintext(payload: &str, plaintext_values: &[&str]) {
        for value in plaintext_values {
            assert!(!payload.contains(value));
        }
    }

    #[test]
    fn decision_credentials_survive_keychain_save_and_delete_without_plaintext_presence() {
        let dir = process_root().join(format!(
            "audio-graph-decision-credentials-{}",
            uuid::Uuid::new_v4()
        ));
        let yaml_path = dir.join("credentials.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore::default()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };
        for (key, sentinel) in [
            ("typesafe_api_key", "fixture-typesafe-secret"),
            ("cloudflare_workers_ai_token", "fixture-cloudflare-secret"),
        ] {
            assert!(
                !backend
                    .load_with_source()
                    .unwrap()
                    .store
                    .is_present(key)
                    .unwrap()
            );
            backend.set(key, sentinel).unwrap();
            let snapshot = backend.load_with_source().unwrap();
            assert_eq!(snapshot.store.get(key).unwrap(), Some(sentinel));
            assert_eq!(snapshot.source_for(key), "os_keychain");
            let presence = serialize_smoke_presence(&snapshot);
            assert_payload_omits_plaintext(&presence, &[sentinel]);
            assert_payload_omits_plaintext(&format!("{:?}", snapshot.store), &[sentinel]);
            assert!(!yaml_path.exists());
            backend.delete(key).unwrap();
            let snapshot = backend.load_with_source().unwrap();
            assert!(!snapshot.store.is_present(key).unwrap());
            assert_eq!(snapshot.source_for(key), "missing");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stdin_credential_save_uses_keychain_and_invalid_input_preserves_saved_value() {
        use std::io::Read as _;
        let dir = process_root().join(format!(
            "audio-graph-stdin-credential-{}",
            uuid::Uuid::new_v4()
        ));
        let yaml_path = dir.join("credentials.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore::default()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };
        assert!(save_typesafe_from_reader(&backend, &b"  fixture-stdin-value \r\n"[..]).is_ok());
        assert_eq!(
            backend.get("typesafe_api_key").unwrap().as_deref(),
            Some("fixture-stdin-value")
        );
        assert_eq!(
            backend
                .load_with_source()
                .unwrap()
                .source_for("typesafe_api_key"),
            "os_keychain"
        );
        for invalid in [
            &b""[..],
            &b" \r\n"[..],
            &b"first\nsecond"[..],
            &b"bad\0value"[..],
            &[0xff][..],
        ] {
            assert!(save_typesafe_from_reader(&backend, invalid).is_err());
            assert_eq!(
                backend.get("typesafe_api_key").unwrap().as_deref(),
                Some("fixture-stdin-value")
            );
        }
        assert!(
            save_typesafe_from_reader(&backend, std::io::repeat(b'x').take(16 * 1024 + 1)).is_err()
        );
        assert_eq!(
            backend.get("typesafe_api_key").unwrap().as_deref(),
            Some("fixture-stdin-value")
        );
        assert!(!yaml_path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stdin_credential_failure_never_creates_plaintext_fallback() {
        let dir = process_root().join(format!(
            "audio-graph-stdin-unavailable-{}",
            uuid::Uuid::new_v4()
        ));
        let yaml_path = dir.join("credentials.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };
        assert!(save_typesafe_from_reader(&backend, &b"fixture-stdin-value"[..]).is_err());
        assert!(!yaml_path.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn is_allowed_key_accepts_known_credential_name() {
        assert!(is_allowed_key("openai_api_key"));
    }

    #[test]
    fn is_allowed_key_rejects_unknown_key_and_path_traversal_attempts() {
        assert!(!is_allowed_key("not_a_real_key"));
        assert!(!is_allowed_key(""));
        assert!(!is_allowed_key("../etc/passwd"));
    }

    #[test]
    fn debug_output_redacts_secret_values() {
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-openai-secret".to_string());
        store.aws_secret_key = Some("aws-secret-value".to_string());
        store.aws_session_token = Some("aws-session-token".to_string());

        let debug = format!("{store:?}");

        assert!(debug.contains("openai_api_key"));
        assert!(debug.contains("<present>"));
        assert!(!debug.contains("sk-openai-secret"));
        assert!(!debug.contains("aws-secret-value"));
        assert!(!debug.contains("aws-session-token"));
    }

    #[test]
    fn yaml_backend_round_trips_store_from_explicit_path() {
        let path = process_root().join(format!(
            "audio-graph-credentials-backend-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = YamlCredentialBackend::with_path(path.clone());
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-openai".to_string());
        store.aws_secret_key = Some("aws-secret".to_string());

        backend.save(&store).expect("save explicit yaml backend");
        let loaded = backend.load().expect("load explicit yaml backend");

        assert_eq!(backend.source_label(), "credentials_yaml");
        assert_eq!(loaded.openai_api_key.as_deref(), Some("sk-openai"));
        assert_eq!(loaded.aws_secret_key.as_deref(), Some("aws-secret"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn yaml_backend_missing_file_returns_empty_store() {
        let path = process_root().join(format!(
            "audio-graph-missing-credentials-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = YamlCredentialBackend::with_path(path.clone());

        let loaded = backend.load().expect("missing file is first-run empty");

        assert!(loaded.openai_api_key.is_none());
        assert!(loaded.aws_secret_key.is_none());
    }

    #[test]
    fn yaml_backend_malformed_file_surfaces_error() {
        let path = process_root().join(format!(
            "audio-graph-bad-credentials-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        fs::write(&path, "openai_api_key: [not valid").expect("write malformed yaml");
        let backend = YamlCredentialBackend::with_path(path.clone());

        let err = backend.load().expect_err("malformed yaml is surfaced");

        assert_eq!(err.0, Code::CorruptRecord);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn legacy_yaml_empty_null_duplicates_and_scalar_strings() {
        for text in ["", " \n", "--- # empty\n", "# comment\n"] {
            let store: CredentialStore = parse_yaml(Some(text.as_bytes())).unwrap();
            assert!(store.openai_api_key.is_none());
            assert!(
                unknown_yaml_entries(Some(text.as_bytes()), ALLOWED_CREDENTIAL_KEYS)
                    .unwrap()
                    .is_empty()
            );
        }
        for text in [
            "null",
            "~",
            "--- null # comment",
            "openai_api_key: first\nopenai_api_key: second",
        ] {
            assert!(matches!(
                parse_yaml::<CredentialStore>(Some(text.as_bytes())),
                Err(LegacyCredentialError(Code::CorruptRecord))
            ));
        }
        assert!(parse_yaml::<CredentialMigrationState>(Some(b"deleted_keys: null")).is_err());
        assert!(parse_yaml::<CredentialMigrationState>(Some(b"deleted_keys:")).is_ok());
        let store: CredentialStore =
            parse_yaml(Some(b"openai_api_key: null\naws_profile: 0001")).unwrap();
        assert!(store.openai_api_key.is_none());
        assert_eq!(store.aws_profile.as_deref(), Some("0001"));
        for (value, expected) in [
            ("!!str null", "null"),
            ("nUlL", "nUlL"),
            ("!!str ~", "~"),
            ("!!int null", "null"),
            ("!!null 'value'", "value"),
            ("!!str", ""),
            ("!!binary YWJj", "YWJj"),
        ] {
            let input = format!("openai_api_key: {value}\n");
            let parsed: CredentialStore = parse_yaml(Some(input.as_bytes())).unwrap();
            assert_eq!(parsed.openai_api_key.as_deref(), Some(expected));
            let saved = serde_saphyr::to_string(&parsed).unwrap();
            let reread: CredentialStore = parse_yaml(Some(saved.as_bytes())).unwrap();
            assert_eq!(reread.openai_api_key.as_deref(), Some(expected));
        }
        assert!(parse_yaml::<CredentialStore>(Some(b"openai_api_key: !!null invalid")).is_err());
    }

    #[test]
    fn unknown_legacy_yaml_keeps_tags_nonfinite_numbers_and_shared_nodes() {
        let input = b"openai_api_key: private-known\naws_profile: &profile '0001'\nfuture: !extra [*profile, .inf, '.inf', { ? [x, y] : &s shared, again: *s }]\n";
        let kept = unknown_yaml_entries(Some(input), ALLOWED_CREDENTIAL_KEYS).unwrap();
        assert!(!kept.contains("private-known"));
        let mut actual = Vec::new();
        let mut tagged = false;
        for item in serde_saphyr::granit_parser::Parser::new_from_str(&kept) {
            use serde_saphyr::granit_parser::Event;
            match item.unwrap().0 {
                Event::SequenceStart(_, _, Some(tag)) => {
                    tagged = format!("{}{}", tag.handle, tag.suffix) == "!extra"
                }
                Event::Scalar(value, style, ..) if value == ".inf" => actual.push(style),
                _ => {}
            }
        }
        use serde_saphyr::granit_parser::ScalarStyle;
        assert!(tagged);
        assert_eq!(actual, [ScalarStyle::Plain, ScalarStyle::DoubleQuoted]);
        let second = unknown_yaml_entries(Some(kept.as_bytes()), ALLOWED_CREDENTIAL_KEYS).unwrap();
        let parsed: CredentialStore = parse_yaml(Some(second.as_bytes())).unwrap();
        assert!(parsed.openai_api_key.is_none());
        // Recursive aliases cannot smuggle a whole credential record into an unknown field.
        assert!(
            unknown_yaml_entries(
                Some(b"&all {openai_api_key: private, extra: *all}"),
                ALLOWED_CREDENTIAL_KEYS
            )
            .is_err()
        );
    }

    #[test]
    fn malformed_credentials_yaml_parse_error_never_leaks_key_fragments() {
        const SENTINEL: &str = "canary-walnut-record";
        let path = process_root().join(format!("canary-walnut-path-{}", uuid::Uuid::new_v4()));
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        fs::write(&path, SENTINEL).unwrap();
        let backend = YamlCredentialBackend::with_path(&path);
        for err in [
            backend.load().unwrap_err(),
            backend
                .set("aws_region", "canary-walnut-value")
                .unwrap_err(),
            backend.delete("aws_region").unwrap_err(),
        ] {
            assert_closed(
                err,
                Code::CorruptRecord,
                &[SENTINEL, "canary-walnut-path", "canary-walnut-value"],
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), SENTINEL);
        }

        let _ = fs::remove_file(&path);
    }

    /// The default backend can only reach the process temporary root in a test
    /// build, and a backend aimed anywhere else fails before any file access.
    #[test]
    fn a_test_cannot_reach_credential_files_outside_the_temporary_root() {
        let root = crate::storage_roots::test_root::process_root();
        // Before anything that creates a folder.
        assert!(
            crate::storage_roots::credential_root()
                .unwrap()
                .starts_with(root)
        );
        let backend = default_backend();
        assert!(backend.file_backend);
        for path in [
            backend.yaml.resolved_path().unwrap(),
            backend.state.resolved_path().unwrap(),
            credentials_path().unwrap(),
            credential_state_path().unwrap(),
            config_dir().unwrap(),
        ] {
            assert!(path.starts_with(root));
        }

        let outside = root.with_file_name(format!("audiograph-unowned-{}", uuid::Uuid::new_v4()));
        let file = outside.join("credentials.yaml");
        // Built through the constructors, or as a literal and then used.
        let attempts: [&dyn Fn(); 7] = [
            &|| drop(YamlCredentialBackend::with_path(&file)),
            &|| drop(CredentialMigrationStateBackend::with_path(&file)),
            &|| {
                let yaml = YamlCredentialBackend {
                    path: Some(file.clone()),
                };
                let _ = yaml.load();
            },
            &|| {
                let mut backend = default_backend();
                backend.yaml.path = Some(file.clone());
                let _ = backend.load_with_source();
            },
            &|| {
                let mut backend = default_backend();
                backend.yaml.path = Some(file.clone());
                let _ = backend.set("openai_api_key", "canary-juniper");
            },
            &|| {
                let mut backend = default_backend();
                backend.yaml.path = Some(file.clone());
                let _ = backend.delete("openai_api_key");
            },
            &|| {
                let state = CredentialMigrationStateBackend {
                    path: Some(file.clone()),
                };
                let _ = state.mark_migrated("openai_api_key");
            },
        ];
        for attempt in attempts {
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt))
                .expect_err("the path is refused");
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"storage_root/test_path_unowned")
            );
        }
        assert!(!outside.exists());
    }

    #[test]
    #[allow(unsafe_code)]
    fn default_backend_refuses_an_unowned_process_parent_at_construction() {
        crate::user_data::in_private_test_process(|| {
            let parent = std::env::var_os(crate::storage_roots::test_root::PROCESS_PARENT_ENV)
                .map(PathBuf::from)
                .expect("authorized child fixture");
            let outside =
                parent.with_file_name(format!("audiograph-unowned-{}", uuid::Uuid::new_v4()));
            // SAFETY: this child process runs this one test.
            unsafe {
                std::env::set_var(crate::storage_roots::test_root::PROCESS_PARENT_ENV, outside);
            }
            let panic = std::panic::catch_unwind(default_backend)
                .err()
                .expect("the process root is refused");
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"storage_root/test_path_outside_temporary_root")
            );
        });
    }

    #[test]
    fn default_backend_uses_yaml_path_in_unit_tests() {
        let path = process_root().join(format!(
            "audio-graph-default-credentials-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::default(),
            yaml: YamlCredentialBackend::with_path(path.clone()),
            state: CredentialMigrationStateBackend::with_path(path.with_extension("state.yaml")),
            file_backend: true,
            fallback_to_yaml: true,
        };
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-file".to_string());

        backend.save(&store).expect("save through default backend");
        let snapshot = backend.load_with_source().expect("load with source");

        assert_eq!(snapshot.source, "credentials_yaml");
        assert_eq!(snapshot.store.openai_api_key.as_deref(), Some("sk-file"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_unowned_temporary_sibling_is_refused_by_file_backends() {
        let fixture =
            std::env::temp_dir().join(format!("audiograph-foreign-{}", uuid::Uuid::new_v4()));
        let _cleanup = crate::storage_roots::test_root::RemoveOnDrop(fixture.clone());
        std::fs::create_dir(&fixture).unwrap();
        let path = fixture.join("credentials.yaml");
        assert!(std::panic::catch_unwind(|| YamlCredentialBackend::with_path(&path)).is_err());
        assert!(
            std::panic::catch_unwind(|| CredentialMigrationStateBackend::with_path(&path)).is_err()
        );
        assert_eq!(std::fs::read_dir(fixture).unwrap().count(), 0);
    }

    #[test]
    #[allow(unsafe_code)]
    fn isolated_profile_uses_files_even_when_the_environment_requests_keychain() {
        crate::user_data::in_private_test_process(|| {
            let profile = crate::storage_roots::test_root::process_root().join("profile");
            // SAFETY: this private child runs only this test.
            unsafe {
                std::env::set_var(crate::storage_roots::PROFILE_DIR_ENV, &profile);
                std::env::set_var("AUDIO_GRAPH_CREDENTIAL_BACKEND", "os_keychain");
            }
            assert_eq!(credential_backend_mode(), CredentialBackendMode::File);
            assert_eq!(
                credentials_path().unwrap(),
                profile.join("credentials/credentials.yaml")
            );
        });
    }

    #[test]
    fn backend_mode_defaults_to_os_keychain_without_plaintext_fallback() {
        assert_eq!(
            credential_backend_mode_from_env(None),
            CredentialBackendMode::OsKeychain
        );
        assert_eq!(
            credential_backend_mode_from_env(Some("")),
            CredentialBackendMode::OsKeychain
        );
        assert_eq!(
            credential_backend_mode_from_env(Some("os_keychain")),
            CredentialBackendMode::OsKeychain
        );
    }

    #[test]
    fn backend_mode_requires_explicit_file_or_keychain_fallback() {
        assert_eq!(
            credential_backend_mode_from_env(Some("credentials_yaml")),
            CredentialBackendMode::File
        );
        assert_eq!(
            credential_backend_mode_from_env(Some("file_fallback")),
            CredentialBackendMode::File
        );
        assert_eq!(
            credential_backend_mode_from_env(Some("keychain_with_file_fallback")),
            CredentialBackendMode::KeychainWithFileFallback
        );
        assert_eq!(
            credential_backend_mode_from_env(Some("OS_KEYCHAIN_WITH_FILE_FALLBACK")),
            CredentialBackendMode::KeychainWithFileFallback
        );
    }

    #[test]
    fn credential_snapshot_labels_imported_yaml_keys_as_imported_file() {
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-keychain".to_string());
        store.deepgram_api_key = Some("dg-imported".to_string());
        store.aws_secret_key = Some("   ".to_string());

        let mut key_sources = credential_source_map_from_store(&store, "os_keychain");
        key_sources.insert("deepgram_api_key", "imported_file");
        let snapshot = CredentialSnapshot::with_key_sources(store, "os_keychain", key_sources);

        assert_eq!(snapshot.source_for("openai_api_key"), "os_keychain");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "imported_file");
        assert_eq!(snapshot.source_for("aws_secret_key"), "missing");
        assert_eq!(snapshot.source_for("revai_api_key"), "missing");
    }

    #[test]
    fn credential_snapshot_labels_filtered_fallback_keys_as_file_fallback() {
        let mut store = CredentialStore::default();
        store.deepgram_api_key = Some("dg-fallback".to_string());
        store.aws_region = Some("us-east-1".to_string());

        let snapshot = CredentialSnapshot::new(store, "file_fallback");

        assert_eq!(snapshot.source_for("deepgram_api_key"), "file_fallback");
        assert_eq!(snapshot.source_for("aws_region"), "file_fallback");
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
    }

    #[test]
    fn credential_snapshot_does_not_label_tombstoned_yaml_keys_present() {
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-stale".to_string());
        store.deepgram_api_key = Some("dg-legacy".to_string());
        store.aws_region = Some("us-east-1".to_string());

        let mut state = CredentialMigrationState::default();
        state.mark_migrated("openai_api_key");
        state.mark_deleted("aws_region");
        state
            .clear_tracked_keys(&mut store)
            .expect("filter tracked");

        let snapshot = CredentialSnapshot::new(store, "file_fallback");

        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(snapshot.source_for("aws_region"), "missing");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "file_fallback");
    }

    #[test]
    fn yaml_backend_set_preserves_malformed_file() {
        let path = process_root().join(format!(
            "audio-graph-bad-set-credentials-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let original = "openai_api_key: [not valid";
        fs::write(&path, original).expect("write malformed yaml");
        let backend = YamlCredentialBackend::with_path(path.clone());

        let err = backend
            .set("openai_api_key", "sk-new")
            .expect_err("set should reject malformed yaml");

        assert_eq!(err.0, Code::CorruptRecord);
        assert_eq!(fs::read_to_string(&path).expect("read yaml"), original);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn yaml_backend_delete_preserves_malformed_file() {
        let path = process_root().join(format!(
            "audio-graph-bad-delete-credentials-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let original = "openai_api_key: [not valid";
        fs::write(&path, original).expect("write malformed yaml");
        let backend = YamlCredentialBackend::with_path(path.clone());

        let err = backend
            .delete("openai_api_key")
            .expect_err("delete should reject malformed yaml");

        assert_eq!(err.0, Code::CorruptRecord);
        assert_eq!(fs::read_to_string(&path).expect("read yaml"), original);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn keychain_backend_rejects_unknown_key_before_opening_platform_store() {
        let err = KeychainCredentialBackend::default()
            .get("not_a_real_key")
            .expect_err("unknown key must be rejected by allowlist");

        assert_eq!(err.0, Code::InvalidCredentialSet);
    }

    #[test]
    fn fake_unavailable_keychain_returns_diagnostics_without_fallback() {
        let dir = process_root().join(format!(
            "audio-graph-fake-keychain-unavailable-{}",
            uuid::Uuid::new_v4()
        ));
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path.clone()),
            file_backend: false,
            fallback_to_yaml: false,
        };

        let err = match backend.load_with_source() {
            Ok(_) => panic!("unavailable keychain should fail when fallback is disabled"),
            Err(err) => err,
        };

        assert_eq!(err.0, Code::StoreUnavailable);
        assert!(!yaml_path.exists());
        assert!(!state_path.exists());
    }

    #[test]
    #[ignore]
    fn os_keychain_smoke_save_import_delete_tombstone_and_redaction() {
        const RUN_ENV: &str = "AUDIO_GRAPH_RUN_OS_KEYCHAIN_SMOKE";
        if std::env::var(RUN_ENV).ok().as_deref() != Some("1") {
            eprintln!("skipping ignored OS keychain smoke; set {RUN_ENV}=1 to run it");
            return;
        }

        let run_id = uuid::Uuid::new_v4().simple().to_string();
        let service = format!("audio-graph-test-os-keychain-smoke-{run_id}");
        let account_namespace = format!("smoke-{run_id}:provider");
        assert_ne!(service, OsKeychainStore::SERVICE);

        let os_store = ScopedOsKeychainStore::new(service, account_namespace);
        let _cleanup = ScopedOsKeychainCleanup {
            store: os_store.clone(),
        };

        let dir = process_root().join(format!("audio-graph-os-keychain-smoke-{run_id}"));
        fs::create_dir_all(&dir).expect("create smoke temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");

        let keychain_secret = format!("dummy-keychain-{run_id}");
        let yaml_secret = format!("dummy-imported-{run_id}");
        let yaml_region = format!("dummy-region-{run_id}");
        let original_yaml = format!("deepgram_api_key: {yaml_secret}\naws_region: {yaml_region}\n");
        fs::write(&yaml_path, &original_yaml).expect("write smoke credentials.yaml");

        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(os_store.clone()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path),
            file_backend: false,
            fallback_to_yaml: false,
        };
        let plaintext_values = [
            keychain_secret.as_str(),
            yaml_secret.as_str(),
            yaml_region.as_str(),
        ];

        backend
            .set("openai_api_key", &keychain_secret)
            .expect("save key to scoped OS keychain");

        let imported = backend
            .load_with_source()
            .expect("load scoped OS keychain and import missing YAML keys");

        assert_eq!(imported.source, "os_keychain");
        assert_eq!(imported.source_for("openai_api_key"), "os_keychain");
        assert_eq!(imported.source_for("deepgram_api_key"), "imported_file");
        assert_eq!(imported.source_for("aws_region"), "imported_file");
        assert!(imported.store.openai_api_key.as_deref() == Some(keychain_secret.as_str()));
        assert!(imported.store.deepgram_api_key.as_deref() == Some(yaml_secret.as_str()));
        assert!(imported.store.aws_region.as_deref() == Some(yaml_region.as_str()));
        assert_eq!(
            fs::read_to_string(&yaml_path).expect("legacy credentials.yaml remains readable"),
            original_yaml
        );

        let presence_payload = serialize_smoke_presence(&imported);
        assert_payload_omits_plaintext(&presence_payload, &plaintext_values);

        let error = backend
            .get("not_a_real_key")
            .expect_err("unknown key should produce non-secret diagnostic");
        let error_payload =
            serde_json::to_string(&serde_json::json!({ "source": "error", "error": error }))
                .expect("serialize non-secret smoke error");
        assert_payload_omits_plaintext(&error_payload, &plaintext_values);

        backend
            .delete("deepgram_api_key")
            .expect("delete imported OS keychain credential");

        let reloaded = backend
            .load_with_source()
            .expect("reload after tombstoned delete");

        assert_eq!(reloaded.source, "os_keychain");
        assert_eq!(reloaded.source_for("openai_api_key"), "os_keychain");
        assert_eq!(reloaded.source_for("deepgram_api_key"), "missing");
        assert_eq!(reloaded.source_for("aws_region"), "os_keychain");
        assert!(reloaded.store.deepgram_api_key.is_none());
        assert!(
            os_store
                .get_key("deepgram_api_key")
                .expect("read deleted smoke OS key")
                .is_none()
        );
        // audio-graph-79aa (symmetric writer): the delete clears the deleted
        // key's plaintext entry from credentials.yaml too, so the deleted
        // secret no longer lingers on disk (and cannot resurrect if the state
        // file is lost). The unrelated aws_region entry is preserved. Assert
        // semantically via a reload rather than exact-string equality, since the
        // clear rewrites the file through the serde serializer.
        let post_delete_yaml = YamlCredentialBackend::with_path(yaml_path.clone())
            .load()
            .expect("reload smoke credentials.yaml after delete");
        assert!(
            post_delete_yaml.deepgram_api_key.is_none(),
            "delete must clear the deleted key's plaintext credentials.yaml entry"
        );
        assert_eq!(
            post_delete_yaml.aws_region.as_deref(),
            Some(yaml_region.as_str()),
            "delete must preserve unrelated credentials.yaml entries"
        );
        // The deleted plaintext secret must no longer appear anywhere in the file.
        let raw_post_delete =
            fs::read_to_string(&yaml_path).expect("legacy credentials.yaml remains readable");
        assert!(
            !raw_post_delete.contains(yaml_secret.as_str()),
            "the deleted plaintext secret must be gone from credentials.yaml"
        );

        let reloaded_presence_payload = serialize_smoke_presence(&reloaded);
        assert_payload_omits_plaintext(&reloaded_presence_payload, &plaintext_values);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_unavailable_keychain_fallback_labels_filtered_yaml_values() {
        let dir = process_root().join(format!(
            "audio-graph-fake-keychain-fallback-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(
            &yaml_path,
            [
                "openai_api_key: dummy-filtered-openai-key",
                "deepgram_api_key: dummy-file-fallback-deepgram-key",
                "aws_region: dummy-file-fallback-region",
            ]
            .join("\n"),
        )
        .expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("openai_api_key")
            .expect("mark migrated key");
        state.mark_deleted("aws_region").expect("mark deleted key");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state,
            file_backend: false,
            fallback_to_yaml: true,
        };

        let snapshot = backend.load_with_source().expect("load fallback snapshot");

        assert_eq!(snapshot.source, "file_fallback");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "file_fallback");
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(snapshot.source_for("aws_region"), "missing");
        assert_eq!(snapshot.store.present_count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_delete_tombstone_masks_recovered_keychain_value() {
        let dir = process_root().join(format!(
            "audio-graph-fallback-delete-tombstone-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(&yaml_path, "openai_api_key: dummy-yaml-key\n").expect("write yaml");

        let unavailable_backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path.clone()),
            file_backend: false,
            fallback_to_yaml: true,
        };

        unavailable_backend
            .delete("openai_api_key")
            .expect("fallback delete should update YAML and tombstone state");

        let recovered_keychain = FakeKeychainStore::default();
        recovered_keychain.set_initial("openai_api_key", "dummy-stale-keychain-key");
        let recovered_backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(recovered_keychain),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path),
            file_backend: false,
            fallback_to_yaml: true,
        };

        assert_eq!(
            recovered_backend
                .get("openai_api_key")
                .expect("tombstone masks recovered keychain get"),
            None
        );
        let snapshot = recovered_backend
            .load_with_source()
            .expect("tombstone masks recovered keychain load");
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert!(snapshot.store.openai_api_key.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_keychain_import_labels_yaml_values_as_imported_file_source() {
        let dir = process_root().join(format!(
            "audio-graph-fake-keychain-source-labels-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        fs::write(
            &yaml_path,
            [
                "deepgram_api_key: dummy-imported-deepgram-key",
                "aws_region: dummy-imported-region",
            ]
            .join("\n"),
        )
        .expect("write yaml");
        let fake = FakeKeychainStore::default();
        fake.set_initial("openai_api_key", "dummy-keychain-openai-key");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(yaml_path),
            state: CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml")),
            file_backend: false,
            fallback_to_yaml: true,
        };

        let snapshot = backend.load_with_source().expect("load import snapshot");

        assert_eq!(snapshot.source, "os_keychain");
        assert_eq!(snapshot.source_for("openai_api_key"), "os_keychain");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "imported_file");
        assert_eq!(snapshot.source_for("aws_region"), "imported_file");
        assert_eq!(snapshot.source_for("aws_secret_key"), "missing");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn edited_credentials_yaml_overrides_migrated_keychain_value() {
        // BUG 7fc5: once a key is migrated to the keychain, hand-editing its
        // plaintext value in credentials.yaml must NOT be silently ignored.
        // A present, non-empty file value overrides the stale keychain copy on
        // both the snapshot loader and the single-key getter.
        let dir = process_root().join(format!(
            "audio-graph-migrated-yaml-override-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");

        // deepgram_api_key lives in the keychain with the old value and is
        // marked migrated; the user has since edited the file to a new value.
        fs::write(&yaml_path, "deepgram_api_key: dg-edited-in-file\n").expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("deepgram_api_key")
            .expect("mark migrated key");

        let fake = FakeKeychainStore::default();
        fake.set_initial("deepgram_api_key", "dg-stale-keychain");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(yaml_path),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        let snapshot = backend.load_with_source().expect("load override snapshot");
        assert_eq!(
            snapshot.store.deepgram_api_key.as_deref(),
            Some("dg-edited-in-file"),
            "edited credentials.yaml value must win over the migrated keychain copy"
        );
        assert_eq!(snapshot.source_for("deepgram_api_key"), "file_override");

        assert_eq!(
            backend
                .get("deepgram_api_key")
                .expect("single-key get honors file override"),
            Some("dg-edited-in-file".to_string()),
            "single-key get must match the snapshot loader's file-override precedence"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_after_preexisting_yaml_entry_clears_shadow_and_returns_new_value() {
        // audio-graph-79aa (the Deepgram-401 loop): a key that lived in
        // credentials.yaml BEFORE migration leaves a stale plaintext entry.
        // `migrated_overrides_from_yaml` makes that non-empty file entry BEAT the
        // keychain, so a user who re-saves a rotated key writes the new value to
        // the keychain but every read still returns the stale file value -> a
        // permanent 401 with a "successful" save. `set` must now clear the stale
        // file entry in the same critical section as the keychain write.
        let dir = process_root().join(format!(
            "audio-graph-save-clears-yaml-shadow-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");

        // Pre-migration state: the stale key sits in credentials.yaml, the same
        // value was migrated into the keychain, and state marks it migrated.
        fs::write(
            &yaml_path,
            "deepgram_api_key: dg-stale-preexisting\nopenai_api_key: sk-other-untouched\n",
        )
        .expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("deepgram_api_key")
            .expect("mark migrated key");

        let fake = FakeKeychainStore::default();
        fake.set_initial("deepgram_api_key", "dg-stale-preexisting");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        // The user rotates the key in the app: save a fresh value.
        backend
            .set("deepgram_api_key", "dg-fresh-rotated")
            .expect("save rotated key");

        // The keychain holds the fresh value...
        assert_eq!(
            fake.value("deepgram_api_key").as_deref(),
            Some("dg-fresh-rotated")
        );
        // ...and the stale plaintext entry is gone from credentials.yaml, so it
        // can no longer shadow the fresh value.
        let raw_yaml = YamlCredentialBackend::with_path(yaml_path.clone());
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .deepgram_api_key
                .as_deref(),
            None,
            "the stale credentials.yaml entry must be cleared by the save"
        );
        // Sibling keys in the same file are preserved (clear touches only the
        // saved key).
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .openai_api_key
                .as_deref(),
            Some("sk-other-untouched"),
            "unrelated credentials.yaml entries must be preserved"
        );

        // The single-key get returns the NEW value, sourced from the keychain
        // (not a file_override), which is the whole point.
        assert_eq!(
            backend.get("deepgram_api_key").expect("get after rotate"),
            Some("dg-fresh-rotated".to_string()),
            "get must return the freshly saved value, not the stale shadow"
        );
        let snapshot = backend.load_with_source().expect("load after rotate");
        assert_eq!(
            snapshot.store.deepgram_api_key.as_deref(),
            Some("dg-fresh-rotated")
        );
        assert_eq!(
            snapshot.source_for("deepgram_api_key"),
            "os_keychain",
            "with the shadow cleared, the source is the keychain, not file_override"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_probe_after_save_does_not_resurrect_stale_yaml_value() {
        // The readiness probe (`load_with_source`) reads through the same
        // file-override precedence and re-imports untracked YAML keys. After a
        // save clears the stale entry, no number of probes may bring it back
        // (the 401 loop was the probe validating the stale key on every mount).
        let dir = process_root().join(format!(
            "audio-graph-probe-no-resurrect-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(&yaml_path, "deepgram_api_key: dg-stale-preexisting\n").expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("deepgram_api_key")
            .expect("mark migrated key");
        let fake = FakeKeychainStore::default();
        fake.set_initial("deepgram_api_key", "dg-stale-preexisting");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(yaml_path),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        backend
            .set("deepgram_api_key", "dg-fresh-rotated")
            .expect("save rotated key");

        for _ in 0..5 {
            let snapshot = backend.load_with_source().expect("probe reload");
            assert_eq!(
                snapshot.store.deepgram_api_key.as_deref(),
                Some("dg-fresh-rotated"),
                "no probe may resurrect the cleared stale value"
            );
            assert_eq!(snapshot.source_for("deepgram_api_key"), "os_keychain");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hand_edit_after_save_still_overrides_keychain() {
        // The 7fc5 feature must survive the 79aa fix: a hand-edit made AFTER a
        // save (a genuinely newer plaintext value) must still override the
        // keychain. The fix only clears the file DURING a save, so a later edit
        // is once again honored as a deliberate override.
        let dir = process_root().join(format!(
            "audio-graph-hand-edit-after-save-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(&yaml_path, "deepgram_api_key: dg-stale-preexisting\n").expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("deepgram_api_key")
            .expect("mark migrated key");
        let fake = FakeKeychainStore::default();
        fake.set_initial("deepgram_api_key", "dg-stale-preexisting");
        let yaml = YamlCredentialBackend::with_path(yaml_path.clone());
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: yaml.clone(),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        // Save through the app: clears the stale file entry.
        backend
            .set("deepgram_api_key", "dg-saved-via-app")
            .expect("save via app");
        assert_eq!(
            backend.get("deepgram_api_key").expect("get after save"),
            Some("dg-saved-via-app".to_string())
        );

        // Now the user deliberately hand-edits credentials.yaml to a NEWER value
        // (e.g. debugging with a temporary key). That edit must win again.
        yaml.set("deepgram_api_key", "dg-hand-edited-newer")
            .expect("hand-edit the file after the save");

        assert_eq!(
            backend
                .get("deepgram_api_key")
                .expect("get after hand-edit"),
            Some("dg-hand-edited-newer".to_string()),
            "a hand-edit made AFTER a save must still override the keychain (7fc5 preserved)"
        );
        let snapshot = backend.load_with_source().expect("load after hand-edit");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "file_override");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_clears_yaml_and_survives_lost_state_file() {
        // audio-graph-79aa symmetric writer: delete must clear the plaintext
        // credentials.yaml entry too, not just tombstone in state. If it only
        // tombstoned, a lost/reset credentials-state.yaml would let the import
        // path resurrect the deleted key from its leftover plaintext value.
        let dir = process_root().join(format!(
            "audio-graph-delete-clears-yaml-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(
            &yaml_path,
            "deepgram_api_key: dg-stale-preexisting\nopenai_api_key: sk-keep-me\n",
        )
        .expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_migrated("deepgram_api_key")
            .expect("mark migrated key");
        let fake = FakeKeychainStore::default();
        fake.set_initial("deepgram_api_key", "dg-stale-preexisting");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        backend
            .delete("deepgram_api_key")
            .expect("delete migrated key");

        // Keychain entry gone, plaintext entry gone, sibling preserved.
        assert!(fake.value("deepgram_api_key").is_none());
        let raw_yaml = YamlCredentialBackend::with_path(yaml_path.clone());
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .deepgram_api_key
                .as_deref(),
            None,
            "delete must clear the plaintext credentials.yaml entry"
        );
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .openai_api_key
                .as_deref(),
            Some("sk-keep-me"),
            "delete must not touch unrelated credentials.yaml entries"
        );

        // Simulate a lost/reset state file: the tombstone is gone. With the
        // plaintext entry cleared there is nothing left to resurrect.
        let _ = fs::remove_file(&state_path);
        let fresh_state = CredentialMigrationStateBackend::with_path(state_path.clone());
        let recovered_backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(yaml_path),
            state: fresh_state,
            file_backend: false,
            fallback_to_yaml: false,
        };
        assert_eq!(
            recovered_backend
                .get("deepgram_api_key")
                .expect("get after state loss"),
            None,
            "a deleted key must not resurrect from yaml even after the state file is lost"
        );
        let snapshot = recovered_backend
            .load_with_source()
            .expect("load after state loss");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "missing");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_backend_save_keeps_yaml_as_primary_store() {
        // Invariant (1) from audio-graph-79aa: in file_backend mode the yaml IS
        // the primary store. A save writes the value INTO credentials.yaml and
        // must never clear it — clearing here would drop the only copy.
        let dir = process_root().join(format!(
            "audio-graph-file-backend-keeps-yaml-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore::default()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path),
            file_backend: true,
            fallback_to_yaml: false,
        };

        backend
            .set("deepgram_api_key", "dg-file-backend-value")
            .expect("save in file_backend mode");

        // The value lives in credentials.yaml (the primary store) and reads back.
        let raw_yaml = YamlCredentialBackend::with_path(yaml_path);
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .deepgram_api_key
                .as_deref(),
            Some("dg-file-backend-value"),
            "file_backend mode must keep the value in credentials.yaml"
        );
        assert_eq!(
            backend
                .get("deepgram_api_key")
                .expect("get in file_backend"),
            Some("dg-file-backend-value".to_string())
        );

        // And a delete in file_backend mode clears it from the yaml store.
        backend
            .delete("deepgram_api_key")
            .expect("delete in file_backend mode");
        assert_eq!(
            backend.get("deepgram_api_key").expect("get after delete"),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_save_keeps_yaml_when_keychain_unavailable() {
        // Invariant (1) continued: in keychain-with-file-fallback mode, when the
        // keychain is unavailable the save goes to yaml (the fallback primary
        // store). The clear_key path only runs on a SUCCESSFUL keychain write,
        // so the fallback value must survive.
        let dir = process_root().join(format!(
            "audio-graph-fallback-keeps-yaml-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(state_path),
            file_backend: false,
            fallback_to_yaml: true,
        };

        backend
            .set("deepgram_api_key", "dg-fallback-value")
            .expect("save via yaml fallback");

        let raw_yaml = YamlCredentialBackend::with_path(yaml_path);
        assert_eq!(
            raw_yaml
                .load()
                .expect("reload yaml")
                .deepgram_api_key
                .as_deref(),
            Some("dg-fallback-value"),
            "keychain-unavailable fallback save must keep the value in credentials.yaml"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn yaml_clear_key_is_noop_when_file_absent() {
        // clear_key must never CREATE a plaintext credentials file: a keychain
        // save on a machine that never had a credentials.yaml must not write one
        // out just to clear a non-existent entry.
        let dir = process_root().join(format!(
            "audio-graph-clear-key-noop-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let yaml = YamlCredentialBackend::with_path(yaml_path.clone());

        yaml.clear_key("deepgram_api_key")
            .expect("clear on absent file is a no-op");
        assert!(
            !yaml_path.exists(),
            "clear_key must not create a plaintext credentials.yaml"
        );

        // And clearing a key that isn't in an existing file leaves it untouched.
        fs::write(&yaml_path, "openai_api_key: sk-keep\n").expect("write yaml");
        yaml.clear_key("deepgram_api_key")
            .expect("clear on absent key is a no-op");
        assert_eq!(
            yaml.load().expect("reload yaml").openai_api_key.as_deref(),
            Some("sk-keep"),
            "clearing an absent key must not disturb the file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_source_and_present_count_stay_coherent() {
        // cred-review n3: `source_for` returns "missing" for an absent OR
        // present-but-whitespace key, and a real source only for a genuinely
        // present key — and `present_count` must agree with that split. This
        // coherence was previously only exercised by the ignored OS-keychain
        // smoke test's payload builder; pin it directly here.
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-real".to_string()); // present
        store.deepgram_api_key = Some("   ".to_string()); // whitespace → absent
        // gemini_api_key left None → absent

        let snapshot = CredentialSnapshot::new(store, "credentials_yaml");

        assert_eq!(
            snapshot.source_for("openai_api_key"),
            "credentials_yaml",
            "a genuinely present key reports its source"
        );
        assert_eq!(
            snapshot.source_for("deepgram_api_key"),
            "missing",
            "a whitespace-only key is not present, so its source is 'missing'"
        );
        assert_eq!(
            snapshot.source_for("gemini_api_key"),
            "missing",
            "an absent key reports 'missing'"
        );

        // present_count counts exactly the keys source_for calls non-missing.
        assert_eq!(
            snapshot.store.present_count(),
            1,
            "only openai_api_key is genuinely present"
        );
        let non_missing = ALLOWED_CREDENTIAL_KEYS
            .iter()
            .filter(|&&key| snapshot.source_for(key) != "missing")
            .count();
        assert_eq!(
            non_missing,
            snapshot.store.present_count(),
            "source_for's non-missing set must equal present_count"
        );
    }

    #[test]
    fn file_override_shadow_detection() {
        // cred-review m1: the shadow warning fires only when the keychain holds
        // a real (non-empty) value being masked by the file override. The
        // caller has already filtered to "file value non-empty AND differs from
        // keychain", so this predicate only inspects the keychain side.
        assert!(
            file_override_shadows_keychain_value(Some("dg-rotated-in-app")),
            "a non-empty keychain value shadowed by the file is the rotation-defeat trap"
        );
        assert!(
            !file_override_shadows_keychain_value(None),
            "no keychain value means the file is the sole source, not a shadow"
        );
        assert!(
            !file_override_shadows_keychain_value(Some("")),
            "an empty keychain value is not being meaningfully shadowed"
        );
        assert!(
            !file_override_shadows_keychain_value(Some("   ")),
            "a whitespace-only keychain value is not being meaningfully shadowed"
        );
    }

    #[test]
    fn migrated_yaml_override_does_not_resurrect_deleted_key() {
        // The override must never defeat a delete tombstone: a deleted key with
        // a stale plaintext value in credentials.yaml stays gone.
        let dir = process_root().join(format!(
            "audio-graph-migrated-override-tombstone-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        fs::write(&yaml_path, "deepgram_api_key: dg-stale-file\n").expect("write yaml");
        let state = CredentialMigrationStateBackend::with_path(state_path.clone());
        state
            .mark_deleted("deepgram_api_key")
            .expect("mark deleted key");

        let fake = FakeKeychainStore::default();
        // Keychain still has a residual value the tombstone must mask.
        fake.set_initial("deepgram_api_key", "dg-residual-keychain");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(yaml_path),
            state,
            file_backend: false,
            fallback_to_yaml: false,
        };

        let snapshot = backend.load_with_source().expect("load tombstone snapshot");
        assert!(snapshot.store.deepgram_api_key.is_none());
        assert_eq!(snapshot.source_for("deepgram_api_key"), "missing");
        assert_eq!(
            backend.get("deepgram_api_key").expect("get tombstoned key"),
            None,
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_probe_and_delete_keeps_tombstone_and_does_not_resurrect_key() -> Result<(), String>
    {
        // audio-graph-cf22 / cred-review M1: the presence probe
        // (`load_with_source`) is a hidden WRITE — it rewrites
        // credentials-state.yaml and imports untracked YAML keys. Before the
        // CREDENTIAL_IO_LOCK, a probe that loaded state (tombstone absent), had a
        // delete write the tombstone under it, then wrote its stale state back,
        // would ERASE the tombstone -> the deleted key resurrects from
        // credentials.yaml on the next load. Hammer probe-vs-delete on N threads
        // and assert the key STAYS deleted afterward.
        use std::sync::Arc;

        let dir = process_root().join(format!(
            "audio-graph-cred-probe-delete-race-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        // A legacy plaintext value that WOULD resurrect the key if the tombstone
        // were dropped (the import path re-imports untracked YAML keys).
        fs::write(
            &yaml_path,
            "openai_api_key: sk-legacy-should-stay-deleted\n",
        )
        .expect("write yaml");

        let make_backend = || {
            let shared = SharedKeychainStore::default();
            // Seed a keychain value so the key is present + migrated at start.
            shared
                .set_key("openai_api_key", "sk-keychain-initial")
                .expect("seed keychain");
            DefaultCredentialBackend {
                keychain: KeychainCredentialBackend::with_store(shared),
                yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
                state: CredentialMigrationStateBackend::with_path(state_path.clone()),
                file_backend: false,
                fallback_to_yaml: false,
            }
        };

        // First load migrates + imports so the key is tracked as migrated.
        let seed = make_backend();
        seed.state.mark_migrated("openai_api_key")?;
        let backend = Arc::new(make_backend());

        let mut handles = Vec::new();
        // Fire a wave of concurrent probes racing the single authoritative
        // delete. Each probe does the full read-modify-write of the state file.
        for _ in 0..16 {
            let b = Arc::clone(&backend);
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    let _ = b.load_with_source();
                }
            }));
        }
        {
            let b = Arc::clone(&backend);
            handles.push(std::thread::spawn(move || {
                // Let a few probes run first so the delete lands mid-storm.
                std::thread::sleep(std::time::Duration::from_millis(1));
                b.delete("openai_api_key")
                    .expect("delete under probe storm");
            }));
        }
        for h in handles {
            h.join().expect("thread joined");
        }

        // A final settle-probe (the delete may have raced ahead of some probes).
        let snapshot = backend.load_with_source().expect("final load");
        assert!(
            snapshot.store.openai_api_key.is_none(),
            "deleted key must NOT resurrect after a concurrent probe+delete storm"
        );
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(
            backend.get("openai_api_key").expect("get after race"),
            None,
            "single-key get must also see the surviving tombstone"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn fake_keychain_imports_missing_yaml_without_overwriting_existing_values() {
        let dir = process_root().join(format!(
            "audio-graph-fake-keychain-import-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        fs::write(
            &yaml_path,
            [
                "openai_api_key: sk-yaml",
                "deepgram_api_key: dg-yaml",
                "aws_region: us-east-1",
            ]
            .join("\n"),
        )
        .expect("write yaml");
        let yaml = YamlCredentialBackend::with_path(yaml_path.clone());
        let state = CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml"));
        let fake = FakeKeychainStore::default();
        fake.set_initial("openai_api_key", "sk-keychain");
        let keychain = KeychainCredentialBackend::with_store(fake.clone());
        let mut keychain_store = keychain.load().expect("load fake keychain");

        let imported = keychain
            .import_missing_from_yaml(
                &mut keychain_store,
                &yaml.load().unwrap(),
                &state.load().unwrap(),
            )
            .unwrap();
        state.mark_imported_keys(&imported).unwrap();

        assert_eq!(fake.value("openai_api_key").as_deref(), Some("sk-keychain"));
        assert_eq!(fake.value("deepgram_api_key").as_deref(), Some("dg-yaml"));
        assert_eq!(fake.value("aws_region").as_deref(), Some("us-east-1"));
        assert!(imported.contains(&"deepgram_api_key"));
        assert!(imported.contains(&"aws_region"));
        assert!(!imported.contains(&"openai_api_key"));
        assert_eq!(
            keychain_store.openai_api_key.as_deref(),
            Some("sk-keychain")
        );
        assert_eq!(keychain_store.deepgram_api_key.as_deref(), Some("dg-yaml"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_default_backend_delete_tombstone_blocks_yaml_resurrection() {
        let dir = process_root().join(format!(
            "audio-graph-fake-keychain-delete-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let yaml_path = dir.join("credentials.yaml");
        fs::write(&yaml_path, "openai_api_key: sk-yaml\n").expect("write yaml");
        let fake = FakeKeychainStore::default();
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake.clone()),
            yaml: YamlCredentialBackend::with_path(yaml_path.clone()),
            state: CredentialMigrationStateBackend::with_path(dir.join("credentials-state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };

        let imported = backend.load_with_source().expect("first import");
        assert_eq!(imported.source_for("openai_api_key"), "imported_file");
        assert_eq!(fake.value("openai_api_key").as_deref(), Some("sk-yaml"));

        backend
            .delete("openai_api_key")
            .expect("delete imported key");

        let reloaded = backend
            .load_with_source()
            .expect("reload after tombstoned delete");
        assert_eq!(fake.value("openai_api_key"), None);
        assert_eq!(reloaded.source_for("openai_api_key"), "missing");
        assert!(reloaded.store.openai_api_key.is_none());
        // audio-graph-79aa (symmetric writer): the delete now ALSO clears the
        // key's plaintext entry from credentials.yaml, not just the tombstone.
        // Previously the plaintext `sk-yaml` was left behind and only the state
        // tombstone masked it on read — a latent resurrection risk if the state
        // file were ever lost/reset. Deleting the plaintext too makes the delete
        // durable and removes the leftover secret from disk.
        assert!(
            !fs::read_to_string(&yaml_path)
                .expect("legacy yaml remains readable")
                .contains("sk-yaml"),
            "delete must clear the plaintext credentials.yaml entry, not just tombstone it"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn yaml_import_candidates_never_overwrite_existing_keychain_values() {
        let mut keychain_store = CredentialStore::default();
        keychain_store.openai_api_key = Some("sk-keychain".to_string());
        keychain_store.aws_region = Some("  ".to_string());

        let mut file_store = CredentialStore::default();
        file_store.openai_api_key = Some("sk-yaml".to_string());
        file_store.deepgram_api_key = Some("dg-yaml".to_string());
        file_store.aws_region = Some("us-east-1".to_string());
        file_store.aws_secret_key = Some("   ".to_string());
        let state = CredentialMigrationState::default();

        let candidates = missing_credentials_from_yaml(&keychain_store, &file_store, &state);

        assert!(!candidates.iter().any(|(key, _)| *key == "openai_api_key"));
        assert!(
            candidates
                .iter()
                .any(|(key, value)| *key == "deepgram_api_key" && value == "dg-yaml")
        );
        assert!(
            candidates
                .iter()
                .any(|(key, value)| *key == "aws_region" && value == "us-east-1")
        );
        assert!(!candidates.iter().any(|(key, _)| *key == "aws_secret_key"));
    }

    #[test]
    fn yaml_import_candidates_skip_migrated_and_deleted_keys() {
        let keychain_store = CredentialStore::default();
        let mut file_store = CredentialStore::default();
        file_store.openai_api_key = Some("sk-yaml".to_string());
        file_store.deepgram_api_key = Some("dg-yaml".to_string());
        file_store.aws_region = Some("us-east-1".to_string());

        let mut state = CredentialMigrationState::default();
        state.mark_migrated("openai_api_key");
        state.mark_deleted("aws_region");

        let candidates = missing_credentials_from_yaml(&keychain_store, &file_store, &state);

        assert!(!candidates.iter().any(|(key, _)| *key == "openai_api_key"));
        assert!(!candidates.iter().any(|(key, _)| *key == "aws_region"));
        assert!(
            candidates
                .iter()
                .any(|(key, value)| *key == "deepgram_api_key" && value == "dg-yaml")
        );
    }

    #[test]
    fn migration_state_filters_tracked_keys_from_yaml_fallback() {
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-stale".to_string());
        store.deepgram_api_key = Some("dg-legacy".to_string());
        store.aws_region = Some("us-east-1".to_string());

        let mut state = CredentialMigrationState::default();
        state.mark_migrated("openai_api_key");
        state.mark_deleted("aws_region");

        state
            .clear_tracked_keys(&mut store)
            .expect("filter tracked");

        assert!(store.openai_api_key.is_none());
        assert_eq!(store.deepgram_api_key.as_deref(), Some("dg-legacy"));
        assert!(store.aws_region.is_none());
    }

    #[test]
    fn migration_state_keeps_new_file_fallback_writes_visible() {
        let mut state = CredentialMigrationState::default();
        state.mark_migrated("openai_api_key");
        state.mark_deleted("aws_region");

        let mut fallback_store = CredentialStore::default();
        fallback_store.openai_api_key = Some("sk-new-file".to_string());
        fallback_store.aws_region = Some("us-west-2".to_string());

        state.clear_file_fallback_keys(&fallback_store);

        assert!(!state.is_tracked("openai_api_key"));
        assert!(!state.is_tracked("aws_region"));

        let mut filtered = fallback_store.clone();
        state
            .clear_tracked_keys(&mut filtered)
            .expect("filter tracked");

        assert_eq!(filtered.openai_api_key.as_deref(), Some("sk-new-file"));
        assert_eq!(filtered.aws_region.as_deref(), Some("us-west-2"));
    }

    #[test]
    fn migration_state_save_creates_missing_parent_dir() {
        // BUG 381c: save() must create the parent dir before rename, so a
        // state path under a non-existent directory succeeds instead of
        // failing with os error 2 (ENOENT) and spamming a WARN on every load.
        let base = process_root().join(format!(
            "audio-graph-state-missing-parent-{}",
            uuid::Uuid::new_v4()
        ));
        // Intentionally do NOT create `base`; the state file lives under a
        // nested, not-yet-existing subdirectory.
        let state_path = base.join("nested").join("credentials-state.yaml");
        assert!(!state_path.parent().unwrap().exists());

        let backend = CredentialMigrationStateBackend::with_path(state_path.clone());
        backend
            .mark_migrated("openai_api_key")
            .expect("save into a non-existent parent dir must succeed (BUG 381c)");

        assert!(state_path.exists(), "state file should have been written");
        let loaded = backend.load().expect("reload saved state");
        assert!(loaded.migrated_keys.contains("openai_api_key"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn yaml_backend_save_creates_missing_parent_dir() {
        // BUG 381c companion: the YAML credential save path shares the same
        // temp-write + rename idiom and must also create a missing parent dir.
        let base = process_root().join(format!(
            "audio-graph-yaml-missing-parent-{}",
            uuid::Uuid::new_v4()
        ));
        let yaml_path = base.join("nested").join("credentials.yaml");
        assert!(!yaml_path.parent().unwrap().exists());

        let backend = YamlCredentialBackend::with_path(yaml_path.clone());
        let mut store = CredentialStore::default();
        store.openai_api_key = Some("sk-missing-parent".to_string());
        backend
            .save(&store)
            .expect("yaml save into a non-existent parent dir must succeed (BUG 381c)");

        assert!(yaml_path.exists());
        let loaded = backend.load().expect("reload saved yaml");
        assert_eq!(loaded.openai_api_key.as_deref(), Some("sk-missing-parent"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migration_state_backend_round_trips_without_secret_values() {
        let path = process_root().join(format!(
            "audio-graph-credential-state-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = CredentialMigrationStateBackend::with_path(path.clone());

        backend
            .mark_migrated("openai_api_key")
            .expect("mark migrated");
        backend.mark_deleted("aws_region").expect("mark deleted");

        let loaded = backend.load().expect("load state");
        assert!(loaded.migrated_keys.contains("openai_api_key"));
        assert!(loaded.deleted_keys.contains("aws_region"));

        let serialized = fs::read_to_string(&path).expect("read state file");
        assert!(serialized.contains("openai_api_key"));
        assert!(serialized.contains("aws_region"));
        assert!(!serialized.contains("sk-"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn owner_only_temp_writer_writes_contents() {
        let path = std::env::temp_dir().join(format!(
            "audio-graph-credentials-{}.yaml.tmp",
            uuid::Uuid::new_v4()
        ));

        write_owner_only_temp_file(&path, "openai_api_key: sk-test\n").expect("write temp file");

        let contents = fs::read_to_string(&path).expect("read temp file");
        assert_eq!(contents, "openai_api_key: sk-test\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn owner_only_temp_writer_replaces_stale_permissive_file_before_secret_write() {
        let path = std::env::temp_dir().join(format!(
            "audio-graph-credentials-stale-{}.yaml.tmp",
            uuid::Uuid::new_v4()
        ));
        fs::write(&path, "stale").expect("write stale temp file");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                .expect("make stale temp permissive");
        }

        write_owner_only_temp_file(&path, "openai_api_key: sk-test\n")
            .expect("replace stale temp file");

        let contents = fs::read_to_string(&path).expect("read temp file");
        assert_eq!(contents, "openai_api_key: sk-test\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_file(&path);
    }

    /// FIX 2(a): the ACL-hardening step at the save sites is BEST-EFFORT. This
    /// pins the invariant that a hardening failure can never abort the save:
    /// `set_owner_only` swallows a guaranteed `try_set_owner_only` failure
    /// (a missing path) and returns `()`, so the `save` paths that call it can
    /// never propagate an ACL error via `?`.
    #[test]
    fn set_owner_only_is_best_effort_and_never_aborts() {
        let missing = std::env::temp_dir().join(format!(
            "canary-robin-permission-{}.tmp",
            uuid::Uuid::new_v4()
        ));
        let capture = crate::test_log_capture::ThreadLogCapture::start();
        harden_best_effort(&missing);
        assert_closed(
            harden_permissions(&missing).unwrap_err(),
            Code::PermissionHardeningFailed,
            &["canary-robin-permission"],
        );
        assert!(
            crate::test_log_capture::render(&capture.finish())
                .contains("credential/permission_hardening_failed")
        );
    }

    /// FIX 2(a): a full credentials save completes even though the ACL step is
    /// only best-effort. The saved secret is still readable back, confirming the
    /// save is not aborted by (and does not depend on) the hardening result.
    #[test]
    fn save_completes_with_best_effort_hardening() {
        let path = process_root().join(format!(
            "audio-graph-credentials-besteffort-save-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let backend = YamlCredentialBackend::with_path(path.clone());
        let mut store = CredentialStore::default();
        store.deepgram_api_key = Some("dg-key".to_string());

        backend
            .save(&store)
            .expect("save must complete even if ACL is best-effort");
        let loaded = backend.load().expect("load saved store");
        assert_eq!(loaded.deepgram_api_key.as_deref(), Some("dg-key"));

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("yaml.tmp"));
    }

    /// FIX 2(b): a pre-existing stale `.tmp` (left by a prior crashed / aborted
    /// write) must NOT block a subsequent full save with "file exists (os error
    /// 80)". The save path removes the known-stale sibling before create_new.
    #[test]
    fn save_succeeds_despite_pre_existing_stale_tmp() {
        let path = process_root().join(format!(
            "audio-graph-credentials-stale-blocks-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let tmp_path = path.with_extension("yaml.tmp");
        // Simulate the leftover from a prior aborted write.
        fs::write(&tmp_path, "leftover-from-crash").expect("seed stale tmp");
        assert!(tmp_path.exists());

        let backend = YamlCredentialBackend::with_path(path.clone());
        let mut store = CredentialStore::default();
        store.deepgram_api_key = Some("dg-after-stale".to_string());

        backend
            .save(&store)
            .expect("stale .tmp must not block the save");

        let loaded = backend.load().expect("load saved store");
        assert_eq!(loaded.deepgram_api_key.as_deref(), Some("dg-after-stale"));
        // The tmp was consumed by the create_new + rename; it should not linger.
        assert!(
            !tmp_path.exists(),
            "stale/temp file should be gone after save"
        );

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&tmp_path);
    }

    /// FIX 2(b): `remove_stale_temp` is a no-op when there is nothing to remove,
    /// and cleans a leftover when present.
    #[test]
    fn remove_stale_temp_handles_missing_and_present() {
        let path = std::env::temp_dir().join(format!(
            "audio-graph-remove-stale-{}.yaml.tmp",
            uuid::Uuid::new_v4()
        ));
        // Missing -> Ok (no-op).
        remove_stale_temp(&path).expect("missing stale tmp is a no-op");
        // Present -> removed.
        fs::write(&path, "leftover").expect("seed leftover");
        remove_stale_temp(&path).expect("present stale tmp is removed");
        assert!(!path.exists());
    }

    const LARCH_FILE: &str = "openai_api_key: canary-larch-value\n";

    /// A keychain-mode backend whose keychain and legacy file both hold the
    /// same migrated `openai_api_key`.
    fn delete_fixture(
        fake: FakeKeychainStore,
    ) -> (PathBuf, DefaultCredentialBackend<FakeKeychainStore>) {
        let dir = process_root().join(format!("canary-larch-path-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("credentials.yaml"), LARCH_FILE).unwrap();
        fake.set_initial("openai_api_key", "canary-larch-value");
        let backend = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(fake),
            yaml: YamlCredentialBackend::with_path(dir.join("credentials.yaml")),
            state: CredentialMigrationStateBackend::with_path(dir.join("state.yaml")),
            file_backend: false,
            fallback_to_yaml: false,
        };
        backend.state.mark_migrated("openai_api_key").unwrap();
        (dir, backend)
    }

    #[test]
    fn a_delete_that_cannot_record_its_tombstone_changes_nothing() {
        let fake = FakeKeychainStore::default();
        let (dir, backend) = delete_fixture(fake.clone());
        let blocked = dir.join("state.yaml.tmp");
        fs::create_dir(&blocked).unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_closed(
            backend.delete_with_warning("openai_api_key").unwrap_err(),
            Code::LegacyCleanupRequired,
            &["canary-larch"],
        );
        fs::remove_dir(&blocked).unwrap();
        assert_eq!(
            fake.value("openai_api_key").as_deref(),
            Some("canary-larch-value")
        );
        assert_eq!(
            fs::read_to_string(dir.join("credentials.yaml")).unwrap(),
            LARCH_FILE
        );
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "os_keychain");
        assert_eq!(snapshot.keychain_unavailable, None);
        crate::test_log_capture::assert_thread_logs_exclude(&["canary-larch"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_delete_whose_file_cleanup_fails_stays_deleted_and_finishes_later() {
        let fake = FakeKeychainStore::default();
        let (dir, backend) = delete_fixture(fake.clone());
        let blocked = dir.join("credentials.yaml.tmp");
        fs::create_dir(&blocked).unwrap();
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_eq!(backend.delete_with_warning("openai_api_key").unwrap(), None);
        assert_eq!(fake.value("openai_api_key"), None);
        assert_eq!(
            fs::read_to_string(dir.join("credentials.yaml")).unwrap(),
            LARCH_FILE
        );
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(backend.get("openai_api_key").unwrap(), None);
        fs::remove_dir(&blocked).unwrap();
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert!(
            !fs::read_to_string(dir.join("credentials.yaml"))
                .unwrap()
                .contains("canary-larch")
        );
        assert!(backend.state.load().unwrap().superseded_keys.is_empty());
        crate::test_log_capture::assert_thread_logs_exclude(&["canary-larch"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_delete_the_keychain_refuses_is_partial_and_stays_deleted() {
        let fake = FakeKeychainStore {
            undeletable_key: Some("openai_api_key"),
            ..Default::default()
        };
        let (dir, backend) = delete_fixture(fake.clone());
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_closed(
            backend
                .delete_with_warning("openai_api_key")
                .unwrap()
                .unwrap(),
            Code::Locked,
            &["canary-larch"],
        );
        // The keychain still holds the value, hidden by the tombstone.
        assert_eq!(
            fake.value("openai_api_key").as_deref(),
            Some("canary-larch-value")
        );
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(backend.get("openai_api_key").unwrap(), None);
        assert!(
            !fs::read_to_string(dir.join("credentials.yaml"))
                .unwrap()
                .contains("canary-larch")
        );
        let unlocked = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore {
                values: fake.values.clone(),
                ..Default::default()
            }),
            ..backend.clone()
        };
        assert_eq!(
            unlocked.delete_with_warning("openai_api_key").unwrap(),
            None
        );
        assert_eq!(fake.value("openai_api_key"), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_fallback_delete_stays_whole_or_undone_when_the_keychain_returns() {
        let dir = process_root().join(format!("canary-larch-path-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let yaml = YamlCredentialBackend::with_path(dir.join("credentials.yaml"));
        let state = CredentialMigrationStateBackend::with_path(dir.join("state.yaml"));
        fs::write(dir.join("credentials.yaml"), LARCH_FILE).unwrap();
        let locked = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeUnavailableKeychainStore),
            yaml: yaml.clone(),
            state: state.clone(),
            file_backend: false,
            fallback_to_yaml: true,
        };
        let recovered = FakeKeychainStore::default();
        recovered.set_initial("openai_api_key", "canary-larch-value");
        let unlocked = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(recovered),
            yaml,
            state,
            file_backend: false,
            fallback_to_yaml: true,
        };
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let blocked = dir.join("state.yaml.tmp");
        fs::create_dir(&blocked).unwrap();
        assert_closed(
            locked.delete_with_warning("openai_api_key").unwrap_err(),
            Code::LegacyCleanupRequired,
            &["canary-larch"],
        );
        fs::remove_dir(&blocked).unwrap();
        assert_eq!(
            locked.load().unwrap().openai_api_key.as_deref(),
            Some("canary-larch-value")
        );
        assert_eq!(locked.delete_with_warning("openai_api_key").unwrap(), None);
        assert_eq!(locked.load().unwrap().openai_api_key, None);
        assert_eq!(unlocked.load().unwrap().openai_api_key, None);
        crate::test_log_capture::assert_thread_logs_exclude(&["canary-larch"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rewrites_keep_unknown_top_level_entries_in_both_files() {
        let dir = process_root().join(format!("canary-hazel-path-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("state.yaml");
        // `aws_profile` is a known key whose plain scalar YAML reads as a
        // number; it must keep loading as a string.
        fs::write(
            &yaml_path,
            "openai_api_key: canary-hazel-old\naws_profile: 123456789012\nfuture_api_key: canary-hazel-future\nfuture_count: 3\nfuture_flag: true\nfuture_options:\n  region: canary-hazel-region\n",
        )
        .unwrap();
        fs::write(
            &state_path,
            "migrated_keys: []\ndeleted_keys: []\nfuture_marker: canary-hazel-marker\n",
        )
        .unwrap();
        let yaml = YamlCredentialBackend::with_path(&yaml_path);
        let state = CredentialMigrationStateBackend::with_path(&state_path);
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        assert_eq!(
            yaml.load().unwrap().aws_profile.as_deref(),
            Some("123456789012")
        );
        yaml.set("openai_api_key", "canary-hazel-new").unwrap();
        assert_eq!(
            yaml.load().unwrap().aws_profile.as_deref(),
            Some("123456789012")
        );
        state.mark_deleted("openai_api_key").unwrap();
        let file: serde_json::Value =
            serde_saphyr::from_str(&fs::read_to_string(&yaml_path).unwrap()).unwrap();
        assert_eq!(file["openai_api_key"].as_str(), Some("canary-hazel-new"));
        assert_eq!(file["future_api_key"].as_str(), Some("canary-hazel-future"));
        assert_eq!(
            file["future_options"]["region"].as_str(),
            Some("canary-hazel-region")
        );
        let marker: serde_json::Value =
            serde_saphyr::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(
            marker["future_marker"].as_str(),
            Some("canary-hazel-marker")
        );
        assert!(state.load().unwrap().is_deleted("openai_api_key"));
        // A keychain-mode delete clears the file entry through `clear_key`.
        let keychain = DefaultCredentialBackend {
            keychain: KeychainCredentialBackend::with_store(FakeKeychainStore::default()),
            yaml: yaml.clone(),
            state: state.clone(),
            file_backend: false,
            fallback_to_yaml: false,
        };
        keychain.delete("aws_profile").unwrap();
        let file: serde_json::Value =
            serde_saphyr::from_str(&fs::read_to_string(&yaml_path).unwrap()).unwrap();
        assert!(file["aws_profile"].is_null());
        assert_eq!(file["future_api_key"].as_str(), Some("canary-hazel-future"));
        assert_eq!(file["future_count"].as_u64(), Some(3));
        assert_eq!(file["future_flag"].as_bool(), Some(true));
        assert_eq!(
            file["future_options"]["region"].as_str(),
            Some("canary-hazel-region")
        );
        let marker: serde_json::Value =
            serde_saphyr::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(
            marker["future_marker"].as_str(),
            Some("canary-hazel-marker")
        );
        // An empty file has nothing to keep and still takes a write.
        fs::write(&yaml_path, "").unwrap();
        yaml.set("openai_api_key", "canary-hazel-new").unwrap();
        assert_eq!(
            yaml.load().unwrap().openai_api_key.as_deref(),
            Some("canary-hazel-new")
        );
        crate::test_log_capture::assert_thread_logs_exclude(&["canary-hazel"]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// What healthy keychain, `keychain_with_file_fallback` and file mode load,
    /// save, delete and re-save round trips leave on disk, and what the
    /// snapshot and `get` show after each step. `check` sees every snapshot.
    fn healthy_round_trip(check: impl Fn(&CredentialSnapshot)) -> Vec<String> {
        let dir = process_root().join(format!("round-trip-{}", uuid::Uuid::new_v4()));
        let read = |path: &Path| fs::read_to_string(path).unwrap_or_else(|_| "<absent>".into());
        let yaml_path = dir.join("credentials.yaml");
        let state_path = dir.join("credentials-state.yaml");
        let record = |label: &str, backend: &DefaultCredentialBackend<FakeKeychainStore>| {
            let snapshot = backend.load_with_source().unwrap();
            check(&snapshot);
            let values: Vec<String> = ALLOWED_CREDENTIAL_KEYS
                .iter()
                .filter_map(|&key| {
                    let value = snapshot.store.get(key).unwrap()?;
                    Some(format!("{key}={value}"))
                })
                .collect();
            let gets: Vec<String> = ALLOWED_CREDENTIAL_KEYS
                .iter()
                .filter_map(|&key| Some(format!("{key}={}", backend.get(key).unwrap()?)))
                .collect();
            format!(
                "{label}\nsource: {}\npresence: {}\nlegacy_file_warning: {:?}\nvalues: {values:?}\nget: {gets:?}\nyaml:\n{}\nstate:\n{}",
                snapshot.source,
                serialize_smoke_presence(&snapshot),
                snapshot.legacy_file_warning,
                read(&yaml_path),
                read(&state_path),
            )
        };
        let mut steps = Vec::new();
        for (mode, file_backend, fallback_to_yaml) in [
            ("keychain", false, false),
            ("keychain_with_file_fallback", false, true),
            ("file", true, false),
        ] {
            fs::create_dir_all(&dir).unwrap();
            if !file_backend {
                fs::write(&yaml_path, "gemini_api_key: round-trip-legacy\n").unwrap();
            }
            let fake = FakeKeychainStore::default();
            let backend = DefaultCredentialBackend {
                keychain: KeychainCredentialBackend::with_store(fake.clone()),
                yaml: YamlCredentialBackend::with_path(&yaml_path),
                state: CredentialMigrationStateBackend::with_path(&state_path),
                file_backend,
                fallback_to_yaml,
            };
            steps.push(record(&format!("{mode} load"), &backend));
            assert_eq!(
                backend
                    .set_with_warning("openai_api_key", "round-trip-value")
                    .unwrap(),
                None
            );
            steps.push(record(&format!("{mode} save"), &backend));
            backend.delete("openai_api_key").unwrap();
            steps.push(record(&format!("{mode} delete"), &backend));
            assert_eq!(
                backend
                    .set_with_warning("openai_api_key", "round-trip-again")
                    .unwrap(),
                None
            );
            steps.push(record(&format!("{mode} re-save"), &backend));
            if !file_backend {
                backend.delete("gemini_api_key").unwrap();
                steps.push(record(&format!("{mode} delete imported"), &backend));
            }
            steps.push(format!("{mode} keychain: {:?}", fake.values.borrow()));
            fs::remove_dir_all(&dir).unwrap();
        }
        steps
    }

    #[test]
    fn a_healthy_round_trip_matches_master_on_disk_and_in_the_snapshot() {
        // Recorded by running `healthy_round_trip(|_| {})` on `master` at
        // da28706, before the #546 changes.
        let recorded: String = healthy_round_trip(|snapshot| {
            assert_eq!(snapshot.keychain_unavailable, None);
        })
        .iter()
        .map(|step| format!("=====\n{step}\n"))
        .collect();
        assert_eq!(recorded, include_str!("healthy_round_trip.golden"));
    }
}
