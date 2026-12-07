use std::path::{Path, PathBuf};
use std::sync::Arc;

use aws_config::{BehaviorVersion, SdkConfig};

use crate::error::AppError;
use aws_credential_types::Credentials;
use aws_credential_types::provider::{
    ProvideCredentials, SharedCredentialsProvider, error::CredentialsError, future,
};

use crate::credentials::{CredentialBackend, CredentialStore, YamlCredentialBackend};
use crate::settings::AwsCredentialSource;

/// Build an `SdkConfig` for the requested region + credential source.
///
/// Callers in `commands.rs` and `asr::aws_transcribe` should use this
/// instead of inlining `aws_config::defaults(...)` so they all benefit
/// from the refreshing-credentials behavior in `AccessKeys` mode.
pub async fn build_aws_sdk_config(
    region: &str,
    source: AwsCredentialSource,
) -> Result<SdkConfig, AppError> {
    refuse_machine_credentials(&source, crate::storage_roots::read_install_mode())?;
    let region = aws_config::Region::new(region.to_string());
    match source {
        AwsCredentialSource::DefaultChain => Ok(aws_config::defaults(BehaviorVersion::latest())
            .region(region)
            .load()
            .await),
        AwsCredentialSource::Profile { name } => {
            Ok(aws_config::defaults(BehaviorVersion::latest())
                .profile_name(&name)
                .region(region)
                .load()
                .await)
        }
        AwsCredentialSource::AccessKeys { access_key, .. } => {
            // We need to decide between static (long-term IAM user) and
            // refreshing (STS session token) creds. Peek at the store once
            // to pick the right provider shape. The static case still
            // re-uses the key material captured here. The refreshing case
            // throws away the snapshot and re-reads on every SDK call.
            let store = crate::credentials::load_credentials()?;
            let access_key = aws_access_key_from_source_or_store(access_key, &store)?;
            let secret = store
                .aws_secret_key
                .clone()
                .ok_or_else(missing_credential)?;

            let provider: SharedCredentialsProvider = if store.aws_session_token.is_some() {
                // STS / short-TTL creds: wrap in the refreshing provider so
                // each SDK call picks up the latest credential backend values.
                SharedCredentialsProvider::new(BackendRefreshingCredentialsProvider::new(
                    access_key,
                ))
            } else {
                // Long-term IAM user creds: static is fine and matches
                // prior behavior exactly.
                //
                // cred-review m4 (known trade-off, documented): unlike the
                // session-token branch above, static creds are captured ONCE at
                // session-build time and are NOT re-read per SDK call. A key
                // rotated mid-session (via save_credential_cmd) bumps the
                // readiness epoch — so the Settings chip flips to "ready (new
                // key)" — while a live Transcribe/Bedrock session keeps signing
                // with the OLD secret until it is rebuilt (stop/start capture).
                // We keep static creds static here to match prior behavior and
                // avoid a store read on every request; the cost is that
                // rotation of a long-term IAM key requires a capture restart to
                // take effect. If per-request rotation of static creds is ever
                // required, wrap them in BackendRefreshingCredentialsProvider
                // like the session-token path (one store read per request).
                SharedCredentialsProvider::new(Credentials::new(
                    access_key,
                    secret,
                    None,
                    None,
                    "audio-graph",
                ))
            };

            Ok(aws_config::defaults(BehaviorVersion::latest())
                .credentials_provider(provider)
                .region(region)
                .load()
                .await)
        }
    }
}

/// The read-only install mode takes credentials through the app's own reader
/// only. The default chain and a named profile let the SDK take them from the
/// machine, so both are refused there before the SDK is asked for anything.
fn refuse_machine_credentials(
    source: &AwsCredentialSource,
    read_install: bool,
) -> Result<(), AppError> {
    if read_install && source.reads_the_machine() {
        return Err(crate::credentials::install_read::MACHINE_SOURCE_REFUSED.into());
    }
    Ok(())
}

/// Build an `SdkConfig` for a one-shot Settings probe using unsaved draft AWS
/// access-key material.
///
/// Production streaming sessions should keep using [`build_aws_sdk_config`] so
/// STS-backed access-key sessions can refresh from the credential backend. A
/// Test Connection click is different: it should validate the exact values
/// visible in the form without writing them to disk first.
pub async fn build_aws_sdk_config_with_draft_credentials(
    region: &str,
    source: AwsCredentialSource,
    secret_access_key: Option<String>,
    session_token: Option<String>,
) -> Result<SdkConfig, AppError> {
    let has_draft_credentials = secret_access_key
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || session_token
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
    if !has_draft_credentials {
        return build_aws_sdk_config(region, source).await;
    }

    let AwsCredentialSource::AccessKeys { access_key, .. } = source else {
        return build_aws_sdk_config(region, source).await;
    };

    let store = crate::credentials::load_credentials()?;
    let access_key = aws_access_key_from_source_or_store(access_key, &store)?;
    let secret = draft_or_saved_secret(secret_access_key, store.aws_secret_key.as_deref())?;

    let session_token = session_token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .or_else(|| {
            store
                .aws_session_token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
        });

    let provider = SharedCredentialsProvider::new(Credentials::new(
        access_key,
        secret,
        session_token,
        None,
        "audio-graph-draft-test",
    ));

    Ok(aws_config::defaults(BehaviorVersion::latest())
        .credentials_provider(provider)
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await)
}

fn aws_access_key_from_source_or_store(
    access_key: String,
    store: &CredentialStore,
) -> Result<String, AppError> {
    let trimmed = access_key.trim();
    if !trimmed.is_empty() {
        return Ok(trimmed.to_string());
    }

    store
        .aws_access_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(missing_credential)
}

fn draft_or_saved_secret(draft: Option<String>, saved: Option<&str>) -> Result<String, AppError> {
    draft
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            saved
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .ok_or_else(missing_credential)
}

/// A credential the store does not hold. The slot is not named: the closed
/// credential code is the whole signal.
fn missing_credential() -> AppError {
    crate::credentials::LegacyCredentialError(
        audio_graph_ipc_contract::credential_contract::CredentialErrorCode::Missing,
    )
    .into()
}

/// A `ProvideCredentials` implementation that re-reads the configured
/// credential backend every time the SDK asks for credentials.
///
/// This is the minimum-viable refresh strategy for `AccessKeys` mode with
/// an STS session token: whenever the user updates saved credentials, the next
/// SDK call picks up the new values without tearing down the streaming
/// Transcribe session.
///
/// The `access_key_id` is passed in at construction because it can come from
/// non-secret settings/draft state. The secret and session token are read from
/// the credential backend on every call.
#[derive(Clone)]
pub struct BackendRefreshingCredentialsProvider {
    access_key_id: Arc<String>,
    /// Override the credential backend path for tests. `None` = use the
    /// default credential backend facade.
    yaml_path: Option<Arc<PathBuf>>,
}

impl std::fmt::Debug for BackendRefreshingCredentialsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendRefreshingCredentialsProvider")
            .field(
                "access_key_id",
                &crate::credentials::redacted_secret_presence(Some(self.access_key_id.as_str())),
            )
            .field(
                "yaml_path",
                &crate::credentials::redacted_secret_presence(
                    self.yaml_path.as_ref().map(|_| "configured"),
                ),
            )
            .finish()
    }
}

impl BackendRefreshingCredentialsProvider {
    /// Construct a provider that reads from the default credential backend.
    pub fn new(access_key_id: impl Into<String>) -> Self {
        Self {
            access_key_id: Arc::new(access_key_id.into()),
            yaml_path: None,
        }
    }

    /// Test-only: point at a specific yaml file instead of the
    /// default YAML credential backend path.
    #[cfg(test)]
    pub fn with_path(access_key_id: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            access_key_id: Arc::new(access_key_id.into()),
            yaml_path: Some(Arc::new(path.into())),
        }
    }

    fn read_once(&self) -> Result<Credentials, CredentialsError> {
        let store = match &self.yaml_path {
            Some(path) => load_store_from_path(path.as_ref()),
            None => crate::credentials::try_load_credentials().map_err(credential_load_error),
        }?;
        {
            let secret = store.aws_secret_key.clone().ok_or_else(|| {
                CredentialsError::not_loaded("AWS secret key not found in credentials store")
            })?;
            let session_token = store.aws_session_token.clone();
            Ok(Credentials::new(
                self.access_key_id.as_str(),
                secret,
                session_token,
                // No expiry is set: a sensible expiry would require
                // parsing the STS response, and we don't have it.
                // Since the SDK will just call us again on the next
                // request, "no expiry" is safe — the next call
                // re-reads disk anyway.
                None,
                "audio-graph-credential-refresh",
            ))
        }
    }
}

impl ProvideCredentials for BackendRefreshingCredentialsProvider {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::ready(self.read_once())
    }
}

/// Load an explicit YAML store using the same typed errors as the default backend.
fn load_store_from_path(path: &Path) -> Result<CredentialStore, CredentialsError> {
    YamlCredentialBackend::with_path(path.to_path_buf())
        .load()
        .map_err(credential_load_error)
}

fn credential_load_error(error: crate::credentials::LegacyCredentialError) -> CredentialsError {
    if error.0 == audio_graph_ipc_contract::credential_contract::CredentialErrorCode::CorruptRecord
    {
        CredentialsError::invalid_configuration(error)
    } else {
        CredentialsError::not_loaded(error)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aws_util::{UiAwsError, classify_aws_error};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Build a unique tempdir for this test. We don't use the `tempfile`
    /// crate because it's not a declared dependency of audio-graph.
    fn unique_tempdir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let dir = crate::storage_roots::test_root::process_root().join(format!(
            "audio-graph-aws-util-{}-{}-{}-{}",
            label, pid, nanos, n
        ));
        fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    fn write_yaml(path: &Path, secret: &str, session_token: Option<&str>) {
        let mut yaml = String::new();
        yaml.push_str(&format!("aws_secret_key: {}\n", secret));
        if let Some(tok) = session_token {
            yaml.push_str(&format!("aws_session_token: {}\n", tok));
        }
        fs::write(path, yaml).expect("write credentials.yaml");
    }

    #[test]
    fn machine_credentials_are_refused_only_in_the_read_install_mode() {
        let access_keys = AwsCredentialSource::AccessKeys {
            access_key: String::new(),
            secret_key: None,
            session_token: None,
        };
        let profile = AwsCredentialSource::Profile {
            name: "canary-profile".into(),
        };
        for source in [&AwsCredentialSource::DefaultChain, &profile] {
            let error = refuse_machine_credentials(source, true).unwrap_err();
            let wire = serde_json::to_value(&error).unwrap();
            assert_eq!(wire["diagnostic"]["detail"]["code"], "store_unsupported");
            assert!(!wire.to_string().contains("canary-profile"));
            assert!(refuse_machine_credentials(source, false).is_ok());
        }
        assert!(refuse_machine_credentials(&access_keys, true).is_ok());
        assert!(refuse_machine_credentials(&access_keys, false).is_ok());
    }

    #[test]
    fn backend_refreshing_credentials_provider_debug_redacts_access_key_id() {
        let provider = BackendRefreshingCredentialsProvider::with_path(
            "AKIA-YAML-DEBUG-SECRET",
            "/tmp/audio-graph-test-credentials.yaml",
        );

        let debug = format!("{provider:?}");

        assert!(!debug.contains("AKIA-YAML-DEBUG-SECRET"));
        assert!(!debug.contains("/tmp/audio-graph-test-credentials.yaml"));
        assert!(debug.contains("<present>"));
        assert!(debug.contains("BackendRefreshingCredentialsProvider"));
    }

    #[test]
    fn draft_credentials_config_uses_supplied_secret_and_token() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        let sdk_config = rt
            .block_on(async {
                build_aws_sdk_config_with_draft_credentials(
                    "us-east-1",
                    AwsCredentialSource::AccessKeys {
                        access_key: "AKIA_DRAFT".to_string(),
                        secret_key: None,
                        session_token: None,
                    },
                    Some("SECRET_DRAFT".to_string()),
                    Some("TOKEN_DRAFT".to_string()),
                )
                .await
            })
            .expect("build draft AWS SDK config");

        let provider = sdk_config
            .credentials_provider()
            .expect("draft config should include credentials provider");
        let credentials = rt
            .block_on(async { provider.provide_credentials().await })
            .expect("draft provider should resolve credentials");

        assert_eq!(credentials.access_key_id(), "AKIA_DRAFT");
        assert_eq!(credentials.secret_access_key(), "SECRET_DRAFT");
        assert_eq!(credentials.session_token(), Some("TOKEN_DRAFT"));
    }

    #[test]
    fn access_key_resolution_prefers_draft_key() {
        let mut store = CredentialStore::default();
        store.aws_access_key = Some("AKIA_SAVED".to_string());

        let access_key = aws_access_key_from_source_or_store(" AKIA_DRAFT ".to_string(), &store)
            .expect("draft access key");

        assert_eq!(access_key, "AKIA_DRAFT");
    }

    #[test]
    fn access_key_resolution_uses_saved_key_when_draft_is_blank() {
        let mut store = CredentialStore::default();
        store.aws_access_key = Some(" AKIA_SAVED ".to_string());

        let access_key =
            aws_access_key_from_source_or_store("   ".to_string(), &store).expect("saved key");

        assert_eq!(access_key, "AKIA_SAVED");
    }

    #[test]
    fn draft_or_saved_secret_uses_saved_secret_when_draft_is_blank() {
        let secret = draft_or_saved_secret(Some("   ".to_string()), Some(" SECRET_SAVED "))
            .expect("saved secret");

        assert_eq!(secret, "SECRET_SAVED");
    }

    #[test]
    fn a_missing_aws_credential_is_the_closed_missing_code() {
        let store = CredentialStore::default();
        for error in [
            aws_access_key_from_source_or_store("   ".to_string(), &store).unwrap_err(),
            draft_or_saved_secret(None, None).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "credential/missing");
        }
    }

    #[test]
    fn backend_credentials_provider_explicit_yaml_path_reads_latest_disk_value() {
        let dir = unique_tempdir("refresh");
        let yaml = dir.join("credentials.yaml");

        // First write: initial creds.
        write_yaml(&yaml, "SECRET_ONE", Some("TOKEN_ONE"));

        let provider =
            BackendRefreshingCredentialsProvider::with_path("AKIAIOSFODNN7EXAMPLE", yaml.clone());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        let first = rt
            .block_on(async { provider.provide_credentials().await })
            .expect("first provide_credentials");
        assert_eq!(first.access_key_id(), "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(first.secret_access_key(), "SECRET_ONE");
        assert_eq!(first.session_token(), Some("TOKEN_ONE"));

        // Rewrite yaml with rotated creds; provider should see them on
        // the next call without any cache invalidation from us.
        write_yaml(&yaml, "SECRET_TWO", Some("TOKEN_TWO"));

        let second = rt
            .block_on(async { provider.provide_credentials().await })
            .expect("second provide_credentials");
        assert_eq!(second.access_key_id(), "AKIAIOSFODNN7EXAMPLE");
        assert_eq!(second.secret_access_key(), "SECRET_TWO");
        assert_eq!(second.session_token(), Some("TOKEN_TWO"));

        // Housekeeping (best-effort, never panics on CI quirks).
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_credentials_provider_explicit_yaml_path_errors_on_missing_file() {
        // Point the provider at a path that does not exist. The SDK should
        // get back a CredentialsError rather than silent empty creds — this
        // is the case that, before the refreshing-provider refactor, would
        // have let the signer sign with whatever was in the static snapshot.
        let dir = unique_tempdir("missing");
        let yaml = dir.join("does-not-exist.yaml");
        assert!(!yaml.exists(), "precondition: yaml must not exist");

        let provider =
            BackendRefreshingCredentialsProvider::with_path("AKIAIOSFODNN7EXAMPLE", yaml);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        let err = rt
            .block_on(async { provider.provide_credentials().await })
            .expect_err("provide_credentials should fail when yaml file is missing");

        // Missing file surfaces via `not_loaded`. Anything else (e.g.
        // `invalid_configuration`) would hide the actual failure mode from
        // the SDK's retry/backoff logic, so pin the variant explicitly.
        assert!(
            matches!(err, CredentialsError::CredentialsNotLoaded(_)),
            "expected CredentialsNotLoaded, got: {:?}",
            err
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn backend_credentials_provider_explicit_yaml_path_errors_on_malformed_yaml() {
        let dir = unique_tempdir("malformed");
        let yaml = dir.join("credentials.yaml");
        // Deliberately broken YAML — unterminated flow mapping.
        fs::write(&yaml, "not: [valid: yaml:").expect("write malformed yaml");

        let provider =
            BackendRefreshingCredentialsProvider::with_path("AKIAIOSFODNN7EXAMPLE", yaml);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        let err = rt
            .block_on(async { provider.provide_credentials().await })
            .expect_err("provide_credentials should fail on malformed yaml");

        // Malformed YAML is a configuration error (the file exists but the
        // contents are invalid), not a not-loaded error.
        assert!(
            matches!(err, CredentialsError::InvalidConfiguration(_)),
            "expected InvalidConfiguration, got: {:?}",
            err
        );

        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // ag#13 — classify_aws_error mapping coverage
    //
    // The classifier is the contract between the raw aws-sdk error strings
    // and the frontend's i18n keys. These tests lock in the mapping for the
    // five specific strings from the ag#13 issue body plus the network
    // transport failure so a regression can't silently collapse a real
    // error into the Unknown bucket.
    // -----------------------------------------------------------------------

    #[test]
    fn classify_invalid_access_key_id() {
        // STS and Transcribe both can surface this; check one of each spelling.
        let sts = "service error: InvalidClientTokenId: The security token included \
                   in the request is invalid.";
        assert_eq!(
            classify_aws_error(sts, Some("us-east-1")),
            UiAwsError::InvalidAccessKey
        );

        let transcribe = "Unhandled(Unhandled { source: ErrorMetadata { \
                          code: Some(\"InvalidAccessKeyId\"), message: ... } })";
        assert_eq!(
            classify_aws_error(transcribe, Some("us-east-1")),
            UiAwsError::InvalidAccessKey
        );
    }

    #[test]
    fn classify_signature_and_expired_token() {
        // Secret-key mismatch: different IAM keys signing against the wrong secret.
        let sig = "service error: SignatureDoesNotMatch: The request signature we \
                   calculated does not match the signature you provided.";
        assert_eq!(
            classify_aws_error(sig, Some("us-east-1")),
            UiAwsError::SignatureMismatch
        );

        // STS spelling (ExpiredToken).
        let sts_expired = "service error: ExpiredToken: The security token included \
                           in the request is expired";
        assert_eq!(
            classify_aws_error(sts_expired, Some("us-east-1")),
            UiAwsError::ExpiredToken
        );
        // Non-STS spelling (ExpiredTokenException).
        let other_expired = "code: \"ExpiredTokenException\", message: \"Token has expired\"";
        assert_eq!(
            classify_aws_error(other_expired, Some("us-east-1")),
            UiAwsError::ExpiredToken
        );
    }

    #[test]
    fn classify_access_denied_extracts_permission() {
        // Realistic message from an AWS Transcribe call made with an IAM user
        // that doesn't have transcribe:StartStreamTranscription attached.
        let raw = "User: arn:aws:iam::123456789012:user/tester is not authorized \
                   to perform: transcribe:StartStreamTranscription on resource: *";
        let err = classify_aws_error(raw, Some("us-east-1"));
        assert_eq!(
            err,
            UiAwsError::AccessDenied {
                permission: Some("transcribe:StartStreamTranscription".to_string()),
            }
        );

        // Fallback when the message just says "AccessDenied" without the
        // standard "is not authorized to perform" phrasing.
        let bare = "service error: AccessDenied: access denied.";
        assert_eq!(
            classify_aws_error(bare, Some("us-east-1")),
            UiAwsError::AccessDenied { permission: None }
        );
    }

    #[test]
    fn classify_region_and_network() {
        // UnrecognizedClient often means the client is signing against a
        // region that doesn't have the requested service.
        let region_err = "service error: UnrecognizedClientException: The security \
                          token is not recognized in this region.";
        assert_eq!(
            classify_aws_error(region_err, Some("ap-south-2")),
            UiAwsError::RegionNotSupported {
                region: "ap-south-2".to_string(),
            }
        );

        // Pure transport-layer failure — no HTTP response, no service code.
        let net_err = "dispatch failure: io error: failed to lookup address \
                       information: nodename nor servname provided";
        // When the region string doesn't appear in the error, the transport
        // layer wins and we report NetworkUnreachable rather than incorrectly
        // fingerpointing at the region.
        assert_eq!(
            classify_aws_error(net_err, Some("us-east-1")),
            UiAwsError::NetworkUnreachable
        );

        // Fallback path: non-AWS string should land in Unknown, preserving
        // the original for debugging.
        let other = "something entirely unexpected";
        match classify_aws_error(other, None) {
            UiAwsError::Unknown { message } => assert_eq!(message, other),
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn backend_credentials_provider_explicit_yaml_path_errors_on_missing_secret_key() {
        let dir = unique_tempdir("no-secret");
        let yaml = dir.join("credentials.yaml");
        // Valid YAML, but no `aws_secret_key` field. The session token
        // alone is not enough to sign SIGV4 requests.
        fs::write(&yaml, "aws_session_token: SOMETOKEN\n").expect("write yaml");

        let provider =
            BackendRefreshingCredentialsProvider::with_path("AKIAIOSFODNN7EXAMPLE", yaml);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        let err = rt
            .block_on(async { provider.provide_credentials().await })
            .expect_err("provide_credentials should fail when secret_key is missing");

        // Missing secret is reported as not-loaded (the file parsed fine,
        // it just doesn't carry the required field).
        assert!(
            matches!(err, CredentialsError::CredentialsNotLoaded(_)),
            "expected CredentialsNotLoaded, got: {:?}",
            err
        );
        // And the underlying source message should mention the secret key
        // so the Settings UI can point the user at the right field.
        // `CredentialsError::Display` renders only the variant description
        // ("the credential provider was not enabled"), so we walk the
        // `source()` chain to reach the inner string we set in
        // `read_once` / `load_store_from_path`.
        use std::error::Error as _;
        let debug_msg = format!("{:?}", err);
        let source_msg = err.source().map(|s| s.to_string()).unwrap_or_default();
        assert!(
            debug_msg.to_lowercase().contains("secret")
                || source_msg.to_lowercase().contains("secret"),
            "error should mention the missing secret key — debug={:?}, source={:?}",
            debug_msg,
            source_msg
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
