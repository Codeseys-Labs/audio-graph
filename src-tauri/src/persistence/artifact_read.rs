//! Why a read of a Session artifact failed (#644).
//!
//! The class is what a caller may act on and what may be logged. The detail is
//! the text the `String`-returning readers have always carried; it can name a
//! path, so it never reaches a typed error or its log line.

use super::canonical_log::CanonicalLogError;
use super::canonical_reader::CanonicalReaderError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtifactReadFault {
    /// A writer held it for longer than the reader waits, or changed it under
    /// the read. Nothing is wrong with it: read again.
    Busy,
    /// The file system refused the read.
    Io,
    /// It was read and is not what a writer of this app commits.
    InvalidContent,
}

#[derive(Debug)]
pub(crate) struct ArtifactReadError {
    pub(crate) fault: ArtifactReadFault,
    detail: String,
}

impl ArtifactReadError {
    pub(crate) fn new(fault: ArtifactReadFault, detail: impl Into<String>) -> Self {
        Self {
            fault,
            detail: detail.into(),
        }
    }
}

impl From<ArtifactReadError> for String {
    fn from(error: ArtifactReadError) -> Self {
        error.detail
    }
}

impl From<CanonicalReaderError> for ArtifactReadError {
    fn from(error: CanonicalReaderError) -> Self {
        let fault = match &error {
            CanonicalReaderError::TranscriptLockContended
            | CanonicalReaderError::Canonical(CanonicalLogError::LockContended) => {
                ArtifactReadFault::Busy
            }
            CanonicalReaderError::Canonical(CanonicalLogError::Io { .. }) => ArtifactReadFault::Io,
            _ => ArtifactReadFault::InvalidContent,
        };
        Self::new(fault, error.to_string())
    }
}

/// Read one derived JSON snapshot. Writers replace it by rename, so a reader
/// sees one whole generation or the next; a missing file is `None`.
pub(super) fn read_snapshot<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> Result<Option<T>, ArtifactReadError> {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let fault = match error.kind() {
                std::io::ErrorKind::InvalidData => ArtifactReadFault::InvalidContent,
                _ => ArtifactReadFault::Io,
            };
            return Err(ArtifactReadError::new(fault, error.to_string()));
        }
    };
    serde_json::from_str(&data).map(Some).map_err(|error| {
        ArtifactReadError::new(ArtifactReadFault::InvalidContent, error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::super::canonical_log::CanonicalIoOperation;
    use super::*;

    #[test]
    fn reader_failures_are_classed_by_what_a_caller_may_do() {
        let class = |error| ArtifactReadError::from(error).fault;
        for busy in [
            CanonicalReaderError::TranscriptLockContended,
            CanonicalReaderError::Canonical(CanonicalLogError::LockContended),
        ] {
            assert_eq!(class(busy), ArtifactReadFault::Busy);
        }
        assert_eq!(
            class(CanonicalReaderError::Canonical(CanonicalLogError::Io {
                operation: CanonicalIoOperation::Read,
                kind: std::io::ErrorKind::PermissionDenied,
            })),
            ArtifactReadFault::Io
        );
        // A pending attempt needs recovery by a writer: reading again alone
        // is not expected to help.
        assert_eq!(
            class(CanonicalReaderError::TranscriptAttemptUnreadable),
            ArtifactReadFault::InvalidContent
        );
    }
}
