//! The credential reader of the read-only install mode
//! (`AUDIOGRAPH_E2E_READ_INSTALL=read-only`).
//!
//! It reads each allowed key once from the OS keychain under the install's
//! service name, and the install's `credentials-state.yaml` for deletion
//! marks: a marked key reads as missing. It never opens `credentials.yaml`,
//! never imports, never cleans up, never records presence and never creates
//! a directory. Every write is refused before any store is called.

use super::{
    ALLOWED_CREDENTIAL_KEYS, Code, CredentialBackend, CredentialMigrationState, CredentialSnapshot,
    CredentialStore, KeychainStore, LegacyCredentialError, OsKeychainStore, checked_file_path,
    parse_yaml, read_yaml_bytes, set_field, validate_key,
};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// The closed code every refused write returns.
pub(crate) const REFUSED: LegacyCredentialError = LegacyCredentialError(Code::AccessDenied);
/// What a command returns instead of sending a saved key to an endpoint its
/// caller chose.
pub(crate) const ENDPOINT_REFUSED: LegacyCredentialError =
    LegacyCredentialError(Code::AudienceNotAllowed);
/// What a provider returns instead of taking credentials from the machine
/// (an AWS default chain or named profile), which this reader does not cover.
#[cfg(feature = "provider-aws")]
pub(crate) const MACHINE_SOURCE_REFUSED: LegacyCredentialError =
    LegacyCredentialError(Code::StoreUnsupported);

pub(super) struct InstallReadBackend<S = OsKeychainStore> {
    store: S,
    state_path: Result<PathBuf, LegacyCredentialError>,
}

impl InstallReadBackend<OsKeychainStore> {
    pub(super) fn os() -> Self {
        let state_path = crate::storage_roots::install_credential_root()
            .map(|root| root.join("credentials-state.yaml"))
            .map_err(|_| LegacyCredentialError(Code::StoreUnavailable));
        Self {
            store: OsKeychainStore,
            state_path,
        }
    }
}

impl<S: KeychainStore> InstallReadBackend<S> {
    pub(super) fn load_with_source(&self) -> Result<CredentialSnapshot, LegacyCredentialError> {
        Ok(CredentialSnapshot::new(self.load()?, self.source_label()))
    }

    /// The deletion marks. A state file that does not exist is an empty state;
    /// one that cannot be read or parsed is an error.
    fn deleted_keys(&self) -> Result<BTreeSet<String>, LegacyCredentialError> {
        let path = checked_file_path(self.state_path.clone()?);
        let state: CredentialMigrationState = parse_yaml(read_yaml_bytes(&path)?.as_deref())?;
        Ok(state.deleted_keys)
    }
}

impl<S: KeychainStore> CredentialBackend for InstallReadBackend<S> {
    fn source_label(&self) -> &'static str {
        "os_keychain"
    }

    fn load(&self) -> Result<CredentialStore, LegacyCredentialError> {
        // The marks come first: a deleted key is not even read.
        let deleted = self.deleted_keys()?;
        let mut store = CredentialStore::default();
        for &key in ALLOWED_CREDENTIAL_KEYS {
            if deleted.contains(key) {
                continue;
            }
            if let Some(value) = self.store.get_key(key)? {
                set_field(&mut store, key, Some(value))?;
            }
        }
        Ok(store)
    }

    fn save(&self, _store: &CredentialStore) -> Result<(), LegacyCredentialError> {
        Err(REFUSED)
    }

    fn get(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
        validate_key(key)?;
        if self.deleted_keys()?.contains(key) {
            return Ok(None);
        }
        self.store.get_key(key)
    }

    fn set(&self, _key: &str, _value: &str) -> Result<(), LegacyCredentialError> {
        Err(REFUSED)
    }

    fn set_with_warning(
        &self,
        _key: &str,
        _value: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        Err(REFUSED)
    }

    fn delete(&self, _key: &str) -> Result<(), LegacyCredentialError> {
        Err(REFUSED)
    }

    fn delete_with_warning(
        &self,
        _key: &str,
    ) -> Result<Option<LegacyCredentialError>, LegacyCredentialError> {
        Err(REFUSED)
    }
}

/// A stand-in for the OS keychain whose writes panic, as a boxed backend.
#[cfg(test)]
pub(crate) fn stand_in_backend(
    values: &[(&'static str, &'static str)],
    state_path: PathBuf,
) -> Box<dyn CredentialBackend> {
    Box::new(InstallReadBackend {
        store: tests::StandIn::new(values),
        state_path: Ok(state_path),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::storage_roots::test_root::{RemoveOnDrop, process_root};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::path::Path;

    pub(crate) struct StandIn {
        values: BTreeMap<&'static str, &'static str>,
        reads: Cell<usize>,
    }

    impl StandIn {
        pub(crate) fn new(values: &[(&'static str, &'static str)]) -> Self {
            Self {
                values: values.iter().copied().collect(),
                reads: Cell::new(0),
            }
        }
    }

    impl KeychainStore for StandIn {
        fn get_key(&self, key: &str) -> Result<Option<String>, LegacyCredentialError> {
            self.reads.set(self.reads.get() + 1);
            Ok(self.values.get(key).map(|value| value.to_string()))
        }

        fn set_key(&self, _key: &str, _value: &str) -> Result<(), LegacyCredentialError> {
            panic!("the read-only reader wrote to the keychain");
        }

        fn delete_key(&self, _key: &str) -> Result<(), LegacyCredentialError> {
            panic!("the read-only reader deleted from the keychain");
        }
    }

    fn fixture(label: &str) -> (PathBuf, RemoveOnDrop) {
        let dir = process_root().join(format!("install-read-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), RemoveOnDrop(dir))
    }

    fn reader(values: &[(&'static str, &'static str)], dir: &Path) -> InstallReadBackend<StandIn> {
        InstallReadBackend {
            store: StandIn::new(values),
            state_path: Ok(dir.join("credentials-state.yaml")),
        }
    }

    /// Every entry below `dir`: kind, size and modification time.
    fn listing(dir: &Path) -> Vec<(PathBuf, bool, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next).unwrap() {
                let path = entry.unwrap().path();
                let metadata = std::fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    pending.push(path.clone());
                }
                found.push((
                    path,
                    metadata.is_dir(),
                    metadata.len(),
                    metadata.modified().unwrap(),
                ));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn values_come_from_the_store_and_a_deletion_mark_hides_one() {
        let (dir, _cleanup) = fixture("values");
        let values = [
            ("openai_api_key", "canary-willow-openai"),
            ("deepgram_api_key", "canary-willow-deepgram"),
        ];
        let backend = reader(&values, &dir);
        let store = backend.load().unwrap();
        assert_eq!(
            store.openai_api_key.as_deref(),
            Some("canary-willow-openai")
        );
        assert_eq!(
            store.deepgram_api_key.as_deref(),
            Some("canary-willow-deepgram")
        );
        // One keychain read per allowed key, and nothing else.
        assert_eq!(backend.store.reads.get(), ALLOWED_CREDENTIAL_KEYS.len());
        assert_eq!(
            backend.get("deepgram_api_key").unwrap().as_deref(),
            Some("canary-willow-deepgram")
        );

        std::fs::write(
            dir.join("credentials-state.yaml"),
            "migrated_keys: [deepgram_api_key]\ndeleted_keys: [openai_api_key]\n",
        )
        .unwrap();
        let store = backend.load().unwrap();
        assert_eq!(store.openai_api_key, None);
        assert!(store.deepgram_api_key.is_some());
        assert_eq!(backend.get("openai_api_key").unwrap(), None);
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("openai_api_key"), "missing");
        assert_eq!(snapshot.source_for("deepgram_api_key"), "os_keychain");
        assert!(snapshot.legacy_file_warning.is_none());
    }

    #[test]
    fn an_unreadable_state_file_is_an_error_and_an_absent_one_is_not() {
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let (dir, _cleanup) = fixture("state");
        let values = [("openai_api_key", "canary-aspen-value")];
        assert!(reader(&values, &dir).load().is_ok());
        // Absent in a folder that does not exist either: nothing is created.
        let missing = dir.join("missing-folder");
        assert!(reader(&values, &missing).load().is_ok());
        assert!(!missing.try_exists().unwrap());

        let state = dir.join("credentials-state.yaml");
        std::fs::write(&state, "deleted_keys: {not: [a list\n").unwrap();
        for error in [
            reader(&values, &dir).load().unwrap_err(),
            reader(&values, &dir).get("openai_api_key").unwrap_err(),
        ] {
            crate::credentials::assert_closed(error, Code::CorruptRecord, &["canary-aspen-value"]);
        }
        std::fs::remove_file(&state).unwrap();
        std::fs::create_dir(&state).unwrap();
        let error = reader(&values, &dir).load().unwrap_err();
        crate::credentials::assert_closed(error, Code::CorruptRecord, &["canary-aspen-value"]);
    }

    #[test]
    fn the_legacy_file_is_never_read_and_nothing_changes_on_disk() {
        let _capture = crate::test_log_capture::ThreadLogCapture::start();
        let (dir, _cleanup) = fixture("legacy");
        let canary = "canary-hazel-legacy-only";
        std::fs::write(
            dir.join("credentials.yaml"),
            format!("groq_api_key: {canary}\nopenai_api_key: canary-hazel-shadow\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("credentials-state.yaml"),
            "migrated_keys: [openai_api_key]\nsuperseded_keys: [openai_api_key]\n",
        )
        .unwrap();
        let before = listing(&dir);
        let backend = reader(&[("openai_api_key", "canary-hazel-keychain")], &dir);

        let store = backend.load().unwrap();
        assert_eq!(store.groq_api_key, None);
        assert_eq!(
            store.openai_api_key.as_deref(),
            Some("canary-hazel-keychain")
        );
        assert_eq!(backend.get("groq_api_key").unwrap(), None);
        let snapshot = backend.load_with_source().unwrap();
        assert_eq!(snapshot.source_for("groq_api_key"), "missing");
        let mut sinks = vec![format!("{store:?}"), format!("{:?}", snapshot.store)];
        for error in [
            backend.save(&store).unwrap_err(),
            backend.set("groq_api_key", "canary-hazel-new").unwrap_err(),
            backend
                .set_with_warning("groq_api_key", "canary-hazel-new")
                .unwrap_err(),
            backend.delete("openai_api_key").unwrap_err(),
            backend.delete_with_warning("openai_api_key").unwrap_err(),
        ] {
            sinks.push(error.to_string());
            crate::credentials::assert_closed(error, Code::AccessDenied, &[canary]);
        }
        assert!(sinks.iter().all(|sink| !sink.contains(canary)));
        crate::test_log_capture::assert_thread_logs_exclude(&[canary, "canary-hazel"]);
        assert_eq!(listing(&dir), before);
    }

    /// The public entry points, with the reader as the backend inside a
    /// profile: every write refuses and the profile's credential folder is
    /// never created.
    #[test]
    #[allow(unsafe_code)]
    fn every_mutation_entry_point_refuses_and_the_profile_stays_empty() {
        crate::user_data::in_private_test_process(|| {
            let profile = process_root().join("profile");
            // SAFETY: only this test runs in the child process.
            unsafe { std::env::set_var(crate::storage_roots::PROFILE_DIR_ENV, &profile) };
            let (dir, _cleanup) = fixture("entry");
            let before = listing(&dir);
            let values = [("openai_api_key", "canary-rowan-keychain")];
            crate::credentials::with_command_test_backend(
                stand_in_backend(&values, dir.join("credentials-state.yaml")),
                || {
                    assert_eq!(
                        crate::credentials::try_load_credentials()
                            .unwrap()
                            .openai_api_key
                            .as_deref(),
                        Some("canary-rowan-keychain")
                    );
                    for error in [
                        crate::credentials::set_credential("openai_api_key", "canary-rowan-new")
                            .unwrap_err(),
                        crate::credentials::set_credential_with_warning(
                            "openai_api_key",
                            "canary-rowan-new",
                        )
                        .unwrap_err(),
                        crate::credentials::delete_credential_with_warning("openai_api_key")
                            .unwrap_err(),
                    ] {
                        assert_eq!(error, REFUSED);
                    }
                    // What `persist_inline_credentials` and so every settings
                    // save would reach.
                    let settings = crate::settings::AppSettings {
                        llm_provider: crate::settings::LlmProvider::Api {
                            endpoint: "https://api.openai.com/v1".into(),
                            api_key: "canary-rowan-inline".into(),
                            model: "m".into(),
                        },
                        ..Default::default()
                    };
                    assert_eq!(
                        crate::settings::persist_inline_credentials(&settings).unwrap_err(),
                        "Failed to save openai_api_key: credential/access_denied"
                    );
                },
            );
            assert_eq!(
                super::super::save_typesafe_credential_from_reader(&b"canary-rowan-typed"[..])
                    .unwrap_err(),
                LegacyCredentialError(Code::StoreUnsupported)
            );
            assert!(!profile.join("credentials").try_exists().unwrap());
            assert_eq!(listing(&dir), before);
        });
    }

    /// The typed saver refuses in a profile, including an invalid one.
    #[test]
    fn the_typed_saver_refuses_in_a_profile() {
        use crate::storage_roots::StorageRootError;
        assert_eq!(super::super::typesafe_saver_allowed(Ok(None)), Ok(()));
        for profile in [
            Ok(Some(process_root().join("profile"))),
            Err(StorageRootError::ProfileDirRelative),
        ] {
            assert_eq!(
                super::super::typesafe_saver_allowed(profile),
                Err(LegacyCredentialError(Code::StoreUnsupported))
            );
        }
    }

    /// With the mode off, the presence probe still takes the normal route.
    #[test]
    fn with_the_mode_off_the_normal_backend_answers() {
        crate::user_data::in_private_test_process(|| {
            assert!(!crate::storage_roots::read_install_mode());
            let path = crate::credentials::credentials_path().unwrap();
            std::fs::write(&path, "groq_api_key: canary-elm-file\n").unwrap();
            let snapshot = crate::credentials::try_load_credentials_with_source().unwrap();
            assert_eq!(
                snapshot.store.groq_api_key.as_deref(),
                Some("canary-elm-file")
            );
            assert_eq!(snapshot.source_for("groq_api_key"), "credentials_yaml");
            crate::credentials::set_credential("openai_api_key", "canary-elm-new").unwrap();
            assert!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("canary-elm-new")
            );
        });
    }
}
