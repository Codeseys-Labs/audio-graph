//! Shared AWS SDK configuration helpers.
//!
//! Centralizes `aws_config::SdkConfig` construction so every call site
//! (test_aws_credentials, aws_preflight_probe, start_transcribe → AWS
//! Transcribe) gets the same credential-refresh behavior.
//!
//! # Why this module exists
//!
//! AWS Transcribe streams run for many minutes, sometimes hours. When the
//! user authenticates via STS (Assume Role, SSO, MFA) the session token has
//! a short TTL — one hour is the default. If we build an SDK config once
//! at session start and cache the creds, the SIGV4 signer will keep signing
//! with the stale token until AWS rejects it mid-stream with a cryptic
//! `Signature expired` error and the EventStream dies.
//!
//! `DefaultChain` and `Profile` modes don't have this problem — the SDK's
//! default credential chain handles refresh internally (the profile provider
//! re-reads `~/.aws/credentials` on expiry, SSO refreshes the token, etc.).
//!
//! `AccessKeys` mode *does* have this problem. Before this module, it built
//! a static `Credentials::new(...)` once. This module replaces that with
//! [`BackendRefreshingCredentialsProvider`], which re-reads the credential
//! backend on every SDK credential request whenever a session token is present.
//! Long-term IAM user keys (no session token) still use static credentials
//! since they don't expire.

#[cfg(feature = "provider-aws")]
mod sdk;
#[cfg(feature = "provider-aws")]
pub use sdk::*;

// ---------------------------------------------------------------------------
// UI-facing AWS error taxonomy (ag#13)
// ---------------------------------------------------------------------------

/// Structured classification of aws-sdk errors for the frontend.
///
/// The goal is to replace raw SDK strings like `DispatchFailure(...)` or
/// `Unable to refresh credentials. error=...` with a category the frontend
/// can localize and attach recovery hints to.
///
/// Kept as an `enum` (not a string) so the mapping is exhaustive at the
/// type system level — adding a new category forces an update to every
/// call-site that matches on it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "category", rename_all = "snake_case")]
pub enum UiAwsError {
    /// Access key ID is unknown to AWS. User needs to re-enter it.
    InvalidAccessKey,
    /// Secret key doesn't match the access key — signature validation failed.
    SignatureMismatch,
    /// STS session token has expired — user needs to refresh via their IdP.
    ExpiredToken,
    /// Credentials are valid but the principal lacks the required action.
    /// `permission` is the action name parsed out of the AWS message if present
    /// (e.g. `"transcribe:StartStreamTranscription"`).
    AccessDenied { permission: Option<String> },
    /// The target service isn't enabled in this region, or the region name
    /// itself was rejected.
    RegionNotSupported { region: String },
    /// Could not reach the AWS endpoint at all (DNS/TLS/connect failure).
    NetworkUnreachable,
    /// Fallback for errors that don't match any known AWS code.
    Unknown { message: String },
}

/// Classify a formatted aws-sdk error string into a [`UiAwsError`].
///
/// The aws-sdk-rust error types carry their AWS error code inside the
/// `DisplayErrorContext` wrapper, which is what `format!("{}", e)` produces
/// via the `SdkError::into_service_error()` / `ProvideErrorMetadata` trail.
/// Parsing on the displayed string keeps this classifier decoupled from the
/// SDK's concrete error types (which vary per service crate) and future-proof
/// against minor version bumps.
///
/// `region` is passed in rather than parsed out of the error because it's
/// easier to obtain at the call-site from the active `AwsCredentialSource`
/// context than to reliably pluck out of a free-form AWS message.
pub fn classify_aws_error(raw: &str, region: Option<&str>) -> UiAwsError {
    let lower = raw.to_lowercase();

    // Network/transport failures — no service response at all.
    // Check these first: a DispatchFailure will often contain the word
    // "region" too (wrong region can surface as DNS failure), but we want
    // the network classification to win when there was no HTTP response.
    if lower.contains("dispatchfailure")
        || lower.contains("dispatch failure")
        || lower.contains("io error")
        || lower.contains("connection refused")
        || lower.contains("dns error")
        || lower.contains("failed to lookup address")
        || lower.contains("timed out")
        || lower.contains("network is unreachable")
        || lower.contains("no route to host")
        || lower.contains("connection reset")
    {
        // If the message *explicitly names* the configured region, the
        // transport failure was almost certainly because the region itself
        // doesn't have the service — a made-up region like `us-fake-1`
        // surfaces as DNS lookup failure of a hostname containing that
        // region slug.
        if let Some(r) = region
            && !r.trim().is_empty()
            && lower.contains(&r.to_lowercase())
        {
            return UiAwsError::RegionNotSupported {
                region: r.to_string(),
            };
        }
        return UiAwsError::NetworkUnreachable;
    }

    // IAM permissions — the `User: arn:... is not authorized to perform: X`
    // pattern is emitted by aws-sdk-rust without necessarily including the
    // literal "AccessDenied" code in the Display output, so probe for the
    // phrasing before falling through to code-based matching.
    if lower.contains("not authorized to perform") {
        let permission = extract_action_from_access_denied(raw);
        return UiAwsError::AccessDenied { permission };
    }

    // Expired session token — both spellings appear in the wild
    // (StsError::ExpiredToken vs ExpiredTokenException).
    if lower.contains("expiredtoken")
        || lower.contains("expired token")
        || lower.contains("the security token included in the request is expired")
    {
        return UiAwsError::ExpiredToken;
    }

    // Access key unknown to AWS. Two codes both indicate this:
    //   InvalidClientTokenId — seen from STS
    //   InvalidAccessKeyId   — seen from most other services
    // UnrecognizedClient also sometimes surfaces with the same root cause,
    // but we keep it in the region bucket below since it also fires when
    // signing against the wrong regional endpoint.
    if lower.contains("invalidclienttokenid")
        || lower.contains("invalidaccesskeyid")
        || lower.contains("invalid access key id")
    {
        return UiAwsError::InvalidAccessKey;
    }

    // Secret key mismatch — signature didn't validate.
    if lower.contains("signaturedoesnotmatch") || lower.contains("signature does not match") {
        return UiAwsError::SignatureMismatch;
    }

    // IAM permissions — key + secret are correct but the principal can't
    // perform the action. Try to pull the action name out of the message;
    // AWS formats these as `User: arn:... is not authorized to perform: <action>`
    // or `not authorized to perform <action>`.
    if lower.contains("accessdenied") || lower.contains("access denied") {
        let permission = extract_action_from_access_denied(raw);
        return UiAwsError::AccessDenied { permission };
    }

    // UnrecognizedClient + anything explicitly mentioning "region" that got
    // this far (i.e. was not a network failure) → region not supported.
    if lower.contains("unrecognizedclient") || lower.contains("region") {
        let region_value = region.unwrap_or("").to_string();
        return UiAwsError::RegionNotSupported {
            region: region_value,
        };
    }

    UiAwsError::Unknown {
        message: raw.to_string(),
    }
}

/// Extract the `<action>` substring from an AWS AccessDenied message.
/// Returns `None` if the standard `not authorized to perform: <action>`
/// pattern isn't present — the frontend still has a generic fallback.
fn extract_action_from_access_denied(raw: &str) -> Option<String> {
    // Format variants observed from the SDK:
    //   "... is not authorized to perform: transcribe:StartStreamTranscription ..."
    //   "... not authorized to perform transcribe:StartStreamTranscription on ..."
    let needle_colon = "not authorized to perform: ";
    let needle_space = "not authorized to perform ";
    let start = raw
        .find(needle_colon)
        .map(|i| i + needle_colon.len())
        .or_else(|| raw.find(needle_space).map(|i| i + needle_space.len()))?;
    let tail = &raw[start..];
    // Action is the first whitespace-delimited token, trimmed of punctuation
    // the SDK sometimes appends (trailing "." or ",").
    let token: String = tail
        .chars()
        .take_while(|c| !c.is_whitespace())
        .collect::<String>()
        .trim_end_matches(['.', ',', ';', ':', ')', '(', '"'])
        .to_string();
    if token.is_empty() { None } else { Some(token) }
}
