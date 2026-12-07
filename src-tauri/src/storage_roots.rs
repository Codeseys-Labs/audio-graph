//! The storage roots AudioGraph keeps on disk, resolved in one place.
//!
//! | Root | Where | Holds |
//! |---|---|---|
//! | data | `$AUDIOGRAPH_DATA_DIR`, else `<home>/.audiograph` | session artifacts |
//! | credentials | `<config>/audio-graph` | credential files |
//! | logs | `$AUDIOGRAPH_DATA_DIR/logs`, else `<config>/audio-graph/logs` | `audio-graph.log`, archived logs |
//! | settings | `<config>/<app identifier>` | `config.yaml` |
//! | models | per-user local data/<app identifier>/models | managed model downloads |
//! | app data | `<data>/<app identifier>` | legacy `settings.json` |
//!
//! In production callers that write create what they need.
//! An explicit profile redirects every root, including recovery and webview data.
//!
//! In a test build the OS folders are replaced by folders under a temporary
//! root owned by the process (see [`test_root`]), so no root can reach the
//! profile of whoever runs the tests, on any platform. This does not depend on
//! an environment variable: on Windows the known folders come from an OS call
//! that environment variables do not reliably redirect.

use std::ffi::OsString;
use std::path::PathBuf;
#[cfg(not(test))]
use std::sync::OnceLock;

/// Moves the data root and log root. Credentials, settings and app data are not affected by it.
pub const DATA_DIR_ENV: &str = "AUDIOGRAPH_DATA_DIR";
pub const PROFILE_DIR_ENV: &str = "AUDIOGRAPH_PROFILE_DIR";
/// Lets an end-to-end build read the install's settings and saved keys, read-only.
pub const READ_INSTALL_ENV: &str = "AUDIOGRAPH_E2E_READ_INSTALL";
/// The only value [`READ_INSTALL_ENV`] accepts.
pub const READ_INSTALL_VALUE: &str = "read-only";
/// The desktop app's identifier, whose settings folder the read-only mode reads.
pub(crate) const DESKTOP_IDENTIFIER: &str = "com.rsac.audiograph";

/// Why a root could not be resolved. Carries no path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageRootError {
    /// `AUDIOGRAPH_DATA_DIR` is set to the empty string.
    DataDirEmpty,
    /// `AUDIOGRAPH_DATA_DIR` is not an absolute path.
    DataDirRelative,
    ProfileDirEmpty,
    ProfileDirRelative,
    ProfileDirRequired,
    /// The read-only install switch is set in a build without `wdio-e2e`.
    ReadInstallRequiresE2eBuild,
    /// The read-only install switch has a value other than `read-only`.
    ReadInstallInvalid,
    /// The read-only install switch is set under CI.
    ReadInstallInCi,
    /// The read-only mode found no canonical `config.yaml` in the install.
    InstallSettingsMissing,
    /// The install's `config.yaml` cannot be read or parsed.
    InstallSettingsUnreadable,
    /// The install's `config.yaml` carries a credential inline.
    InstallSettingsInlineCredentials,
    /// The install's `config.yaml` selects a provider whose credentials come
    /// from the machine, not from the app's store.
    InstallSettingsMachineCredentials,
    /// The profile holds a settings file while the read-only install mode is
    /// on. The mode takes its settings from the install only.
    ReadInstallProfileHasSettings,
    /// A settings write while the read-only install mode is on.
    ReadInstallWriteRefused,
    #[cfg(windows)]
    WebviewProfileConflict,
    /// The OS reports no home folder.
    HomeUnavailable,
    /// The OS reports no per-user config folder.
    ConfigUnavailable,
    /// The OS reports no per-user data folder.
    DataUnavailable,
    /// The marker is unreadable or names an unsupported layout.
    LayoutMarkerRefused,
    #[cfg(test)]
    TestPathUnowned,
}

impl StorageRootError {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::DataDirEmpty => "data_dir_empty",
            Self::DataDirRelative => "data_dir_relative",
            Self::ProfileDirEmpty => "profile_dir_empty",
            Self::ProfileDirRelative => "profile_dir_relative",
            Self::ProfileDirRequired => "profile_dir_required",
            Self::ReadInstallRequiresE2eBuild => "read_install_requires_e2e_build",
            Self::ReadInstallInvalid => "read_install_invalid",
            Self::ReadInstallInCi => "read_install_in_ci",
            Self::InstallSettingsMissing => "install_settings_missing",
            Self::InstallSettingsUnreadable => "install_settings_unreadable",
            Self::InstallSettingsInlineCredentials => "install_settings_inline_credentials",
            Self::InstallSettingsMachineCredentials => "install_settings_machine_credentials",
            Self::ReadInstallProfileHasSettings => "read_install_profile_has_settings",
            Self::ReadInstallWriteRefused => "read_install_write_refused",
            #[cfg(windows)]
            Self::WebviewProfileConflict => "webview_profile_conflict",
            Self::HomeUnavailable => "home_unavailable",
            Self::ConfigUnavailable => "config_unavailable",
            Self::DataUnavailable => "data_unavailable",
            Self::LayoutMarkerRefused => "layout_marker_refused",
            #[cfg(test)]
            Self::TestPathUnowned => "test_path_unowned",
        }
    }
}

impl std::fmt::Display for StorageRootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "storage_root/{}", self.as_code())
    }
}

impl std::error::Error for StorageRootError {}

impl From<StorageRootError> for String {
    fn from(error: StorageRootError) -> Self {
        error.to_string()
    }
}

/// The per-user folders the OS reports. Lookups only; nothing is created.
mod os_base {
    use std::path::PathBuf;

    pub(super) fn home() -> Option<PathBuf> {
        dirs::home_dir()
    }

    pub(super) fn config() -> Option<PathBuf> {
        dirs::config_dir()
    }

    #[cfg(windows)]
    pub(super) fn local_data() -> Option<PathBuf> {
        dirs::data_local_dir()
    }

    pub(super) fn data() -> Option<PathBuf> {
        dirs::data_dir()
    }
}

#[cfg(not(test))]
use os_base as base;
#[cfg(test)]
use test_root::base;

fn data_root_in(home: Option<PathBuf>) -> Result<PathBuf, StorageRootError> {
    home.map(|home| home.join(".audiograph"))
        .ok_or(StorageRootError::HomeUnavailable)
}

fn credential_root_in(config: Option<PathBuf>) -> Result<PathBuf, StorageRootError> {
    config
        .map(|config| config.join("audio-graph"))
        .ok_or(StorageRootError::ConfigUnavailable)
}

fn logs_root_in(
    data_override: Result<Option<PathBuf>, StorageRootError>,
    config: Option<PathBuf>,
) -> Result<PathBuf, StorageRootError> {
    match data_override? {
        Some(dir) => Ok(dir.join("logs")),
        None => Ok(credential_root_in(config)?.join("logs")),
    }
}

// The next two are Tauri's desktop `app_config_dir` and `app_data_dir`. A test
// below compares them with Tauri's own answer on the platform it runs on.

fn settings_root_in(
    config: Option<PathBuf>,
    identifier: &str,
) -> Result<PathBuf, StorageRootError> {
    config
        .map(|config| config.join(identifier))
        .ok_or(StorageRootError::ConfigUnavailable)
}

fn app_data_root_in(data: Option<PathBuf>, identifier: &str) -> Result<PathBuf, StorageRootError> {
    data.map(|data| data.join(identifier))
        .ok_or(StorageRootError::DataUnavailable)
}

fn models_root_in(
    app_data: Result<PathBuf, StorageRootError>,
) -> Result<PathBuf, StorageRootError> {
    Ok(app_data?.join("models"))
}

/// An empty or relative override is an error. Falling back to the home root or
/// to the working directory would put sessions somewhere nobody asked for.
fn parse_data_override(value: Option<OsString>) -> Result<Option<PathBuf>, StorageRootError> {
    parse_override(
        value,
        StorageRootError::DataDirEmpty,
        StorageRootError::DataDirRelative,
    )
}

fn parse_override(
    value: Option<OsString>,
    empty: StorageRootError,
    relative: StorageRootError,
) -> Result<Option<PathBuf>, StorageRootError> {
    let Some(path) = value.map(PathBuf::from) else {
        return Ok(None);
    };
    if path.as_os_str().is_empty() {
        Err(empty)
    } else if !path.is_absolute() {
        Err(relative)
    } else {
        Ok(Some(path))
    }
}

pub(crate) fn profile_root() -> Result<Option<PathBuf>, StorageRootError> {
    let path = parse_override(
        std::env::var_os(PROFILE_DIR_ENV),
        StorageRootError::ProfileDirEmpty,
        StorageRootError::ProfileDirRelative,
    )?;
    #[cfg(test)]
    if let Some(path) = &path {
        test_root::assert_owned(path);
    }
    Ok(path)
}

/// Whether the read-only install mode is on, from the switch's value, the
/// build, whether a valid profile is set and whether CI is detected.
pub(crate) fn decide_read_install(
    value: Option<&std::ffi::OsStr>,
    e2e_build: bool,
    profile_valid: bool,
    in_ci: bool,
) -> Result<bool, StorageRootError> {
    let Some(value) = value else {
        return Ok(false);
    };
    if !e2e_build {
        Err(StorageRootError::ReadInstallRequiresE2eBuild)
    } else if value != READ_INSTALL_VALUE {
        Err(StorageRootError::ReadInstallInvalid)
    } else if !profile_valid {
        Err(StorageRootError::ProfileDirRequired)
    } else if in_ci {
        Err(StorageRootError::ReadInstallInCi)
    } else {
        Ok(true)
    }
}

#[cfg(not(test))]
static READ_INSTALL: OnceLock<bool> = OnceLock::new();

/// Decide the mode from this process's environment and keep the answer for
/// the life of the process. Called once by `run()`, before anything writes.
pub(crate) fn establish_read_install(profile_valid: bool) -> Result<bool, StorageRootError> {
    let in_ci = ["CI", "GITHUB_ACTIONS"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let on = decide_read_install(
        std::env::var_os(READ_INSTALL_ENV).as_deref(),
        cfg!(feature = "wdio-e2e"),
        profile_valid,
        in_ci,
    )?;
    #[cfg(not(test))]
    return Ok(*READ_INSTALL.get_or_init(|| on));
    #[cfg(test)]
    Ok(on)
}

/// Whether this process runs in the read-only install mode. Always off in a
/// unit-test build; tests reach the logic through parameters.
pub(crate) fn read_install_mode() -> bool {
    #[cfg(not(test))]
    return READ_INSTALL.get().copied().unwrap_or(false);
    #[cfg(test)]
    false
}

/// The install's own credential folder, never the profile's. Only the
/// read-only readers use it. Nothing is created.
pub(crate) fn install_credential_root() -> Result<PathBuf, StorageRootError> {
    let path = credential_root_in(base::config())?;
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// The desktop install's settings folder, never the profile's. Only the
/// read-only readers use it. Nothing is created.
pub(crate) fn install_settings_root() -> Result<PathBuf, StorageRootError> {
    let path = settings_root_in(base::config(), DESKTOP_IDENTIFIER)?;
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// The data root selected by the environment, if any.
pub(crate) fn data_override() -> Result<Option<PathBuf>, StorageRootError> {
    let path = match profile_root()? {
        Some(profile) => Some(profile.join("data")),
        None => parse_data_override(std::env::var_os(DATA_DIR_ENV))?,
    };
    #[cfg(test)]
    if let Some(path) = &path {
        test_root::assert_temporary(path);
        if !test_root::owns(path) {
            return Err(StorageRootError::TestPathUnowned);
        }
    }
    path.map(checked_data_root).transpose()
}

/// Session artifacts.
pub(crate) fn data_root() -> Result<PathBuf, StorageRootError> {
    match data_override()? {
        Some(path) => Ok(path),
        None => home_data_root(),
    }
}

pub(crate) fn checked_data_root(path: PathBuf) -> Result<PathBuf, StorageRootError> {
    crate::layout_marker::read_version(&path)?;
    Ok(path)
}

/// The data root of an install without an override, used by recovery.
pub(crate) fn home_data_root() -> Result<PathBuf, StorageRootError> {
    let path = match profile_root()? {
        Some(profile) => profile.join("data"),
        None => data_root_in(base::home())?,
    };
    #[cfg(test)]
    test_root::assert_owned(&path);
    checked_data_root(path)
}

/// Credential files.
pub(crate) fn credential_root() -> Result<PathBuf, StorageRootError> {
    let path = match profile_root()? {
        Some(profile) => profile.join("credentials"),
        None => credential_root_in(base::config())?,
    };
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// Log files: `<$AUDIOGRAPH_DATA_DIR>/logs` when an override is set, else
/// `<config>/audio-graph/logs`.
pub(crate) fn logs_root() -> Result<PathBuf, StorageRootError> {
    let path = logs_root_in(data_override(), base::config())?;
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// Where a profile keeps its `config.yaml`.
pub(crate) fn profile_settings_root(profile: &std::path::Path) -> PathBuf {
    profile.join("settings")
}

/// `config.yaml`.
pub(crate) fn settings_root<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<PathBuf, StorageRootError> {
    let path = match profile_root()? {
        Some(profile) => profile_settings_root(&profile),
        None => settings_root_in(base::config(), identifier(app))?,
    };
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// The per-user app data folder containing the legacy `settings.json`.
pub(crate) fn app_data_root<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<PathBuf, StorageRootError> {
    let path = match profile_root()? {
        Some(profile) => profile.join("app-data"),
        None => app_data_root_in(base::data(), identifier(app))?,
    };
    #[cfg(test)]
    test_root::assert_owned(&path);
    Ok(path)
}

/// Managed model writes use LocalAppData on Windows and follow an explicit profile.
pub(crate) fn models_root<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<PathBuf, StorageRootError> {
    #[cfg(windows)]
    if profile_root()?.is_none() {
        let primary = models_root_in(app_data_root_in(base::local_data(), identifier(app)))?;
        #[cfg(test)]
        test_root::assert_owned(&primary);
        if legacy_models_root(&primary).is_some_and(|legacy| legacy.is_dir()) {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| log::warn!("Existing models in Roaming AppData are still available. New model downloads use LocalAppData."));
        }
        return Ok(primary);
    }
    models_root_in(app_data_root(app))
}

/// Only the default Windows models store has a roaming predecessor.
#[cfg(windows)]
pub(crate) fn legacy_models_root(primary: &std::path::Path) -> Option<PathBuf> {
    if !matches!(profile_root(), Ok(None)) {
        return None;
    }
    let local = base::local_data()?;
    let relative = primary.strip_prefix(local).ok()?;
    if relative.file_name()? != "models" || relative.components().count() > 2 {
        return None;
    }
    let legacy = base::data()?.join(relative);
    (primary != legacy).then_some(legacy)
}

#[cfg(not(windows))]
pub(crate) fn legacy_models_root(_: &std::path::Path) -> Option<PathBuf> {
    None
}

/// Select the store independently for each model, including on mixed installs.
/// A local entry (even a dangling link) owns its name through a directory swap.
pub(crate) fn model_path(primary: &std::path::Path, name: impl AsRef<std::path::Path>) -> PathBuf {
    use std::path::Component;
    let name = name.as_ref();
    let local = primary.join(name);
    let mut components = name.components();
    let Some(Component::Normal(model)) = components.next() else {
        return local;
    };
    if !components.all(|c| matches!(c, Component::Normal(_))) {
        return local;
    }
    let local_model = primary.join(model);
    let missing = || matches!(std::fs::symlink_metadata(&local_model), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !missing() {
        return local;
    }
    if let Some(model) = model.to_str()
        && let Err(error) = crate::models::recover_model_for_read(primary, model)
    {
        log::warn!("Could not recover interrupted model publication: {error}");
        return local;
    }
    #[cfg(windows)]
    if let Some(legacy) = legacy_models_root(primary)
        && std::fs::symlink_metadata(legacy.join(name)).is_ok()
        && missing()
    {
        return legacy.join(name);
    }
    local
}

fn identifier<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> &str {
    &app.config().identifier
}

/// Where every root lives in a test build.
#[cfg(test)]
pub(crate) mod test_root {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Component, Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    pub(crate) const PROCESS_PARENT_ENV: &str = "AUDIOGRAPH_TEST_PROCESS_PARENT";
    pub(crate) const CHILD_TOKEN_ENV: &str = "AUDIOGRAPH_TEST_CHILD_TOKEN";

    /// Stands in for `os_base`.
    pub(in crate::storage_roots) mod base {
        use super::process_root;
        use std::path::PathBuf;

        pub(in crate::storage_roots) fn home() -> Option<PathBuf> {
            Some(process_root().join("home"))
        }

        pub(in crate::storage_roots) fn config() -> Option<PathBuf> {
            Some(process_root().join("config"))
        }

        #[cfg(windows)]
        pub(in crate::storage_roots) fn local_data() -> Option<PathBuf> {
            Some(process_root().join("local-data"))
        }

        pub(in crate::storage_roots) fn data() -> Option<PathBuf> {
            Some(process_root().join("data"))
        }
    }

    struct ProcessRoot {
        path: PathBuf,
        canonical: PathBuf,
        child_fixture: Option<PathBuf>,
    }

    static PROCESS_ROOT: OnceLock<Result<ProcessRoot, ()>> = OnceLock::new();

    /// Create a directory exclusive to this test process on first use.
    pub(crate) fn process_root() -> &'static Path {
        &process_scope()
            .unwrap_or_else(|| panic!("storage_root/test_path_outside_temporary_root"))
            .path
    }

    fn process_scope() -> Option<&'static ProcessRoot> {
        PROCESS_ROOT.get_or_init(create_process_scope).as_ref().ok()
    }

    fn create_process_scope() -> Result<ProcessRoot, ()> {
        let parent = std::env::var_os(PROCESS_PARENT_ENV).map(PathBuf::from);
        let child_fixture = parent.as_deref().map(accept_child_fixture).transpose()?;
        let path = parent
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("audiograph-libtest-{}", uuid::Uuid::new_v4()));
        let expected = temporary_path(&path).ok_or(())?;
        fs::create_dir(&path).map_err(|_| ())?;
        let canonical = path.canonicalize().map_err(|_| ())?;
        if canonical != expected {
            return Err(());
        }
        super::tests::remove_process_root_at_exit();
        Ok(ProcessRoot {
            path,
            canonical,
            child_fixture,
        })
    }

    pub(super) fn created_process_root() -> Option<&'static Path> {
        PROCESS_ROOT
            .get()?
            .as_ref()
            .ok()
            .map(|root| root.path.as_path())
    }

    /// Authorize a child to use one of our fixtures. The parent owns cleanup
    /// of the fixture even when it has to kill the child.
    pub(crate) fn child_command(fixture: &Path) -> Command {
        assert_owned(fixture);
        fs::create_dir_all(fixture).expect("create child test fixture");
        let token = uuid::Uuid::new_v4();
        fs::File::create_new(child_marker(fixture, token)).expect("create child test handoff");
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .env(PROCESS_PARENT_ENV, fixture)
            .env(CHILD_TOKEN_ENV, token.to_string());
        command
    }

    fn child_marker(fixture: &Path, token: uuid::Uuid) -> PathBuf {
        fixture.join(format!(".audiograph-child-{token}"))
    }

    fn accept_child_fixture(path: &Path) -> Result<PathBuf, ()> {
        let fixture = temporary_path(path).ok_or(())?;
        let token = std::env::var(CHILD_TOKEN_ENV).map_err(|_| ())?;
        let token = uuid::Uuid::parse_str(&token).map_err(|_| ())?;
        // Consume the handoff. A copied environment alone can't authorize
        // another process or give it access to a different fixture.
        fs::remove_file(child_marker(&fixture, token)).map_err(|_| ())?;
        Ok(fixture)
    }

    pub(super) fn owns(path: &Path) -> bool {
        let Some(path) = temporary_path(path) else {
            return false;
        };
        process_scope().is_some_and(|root| {
            path.starts_with(&root.canonical)
                || root
                    .child_fixture
                    .as_ref()
                    .is_some_and(|fixture| path.starts_with(fixture))
        })
    }

    /// Require a process-owned path or a fixture explicitly handed to us.
    #[track_caller]
    pub(crate) fn assert_owned(path: &Path) {
        assert_temporary(path);
        assert!(owns(path), "storage_root/test_path_unowned");
    }

    /// Fail unless `path` is below the OS temporary folder after links, drive
    /// mappings and short names are resolved. The message is closed.
    #[track_caller]
    pub(crate) fn assert_temporary(path: &Path) {
        assert!(
            temporary_path(path).is_some(),
            "storage_root/test_path_outside_temporary_root"
        );
    }

    /// Removes a fixture when the test ends, whether it passed or panicked.
    pub(crate) struct RemoveOnDrop(pub(crate) PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            // A writer thread or a webview process that is still closing can
            // hold a file open on Windows for a moment.
            for _ in 0..50 {
                match std::fs::remove_dir_all(&self.0) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    _ => return,
                }
            }
        }
    }

    fn temporary_path(path: &Path) -> Option<PathBuf> {
        static TEMPORARY: OnceLock<PathBuf> = OnceLock::new();
        let temporary = TEMPORARY.get_or_init(|| {
            std::env::temp_dir()
                .canonicalize()
                .expect("the OS temporary folder exists")
        });
        if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
            return None;
        }
        // A missing path or one below a regular file can still belong to an
        // owned fixture. Let its writer report the directory error. A link
        // that cannot be resolved must still be refused.
        for ancestor in path.ancestors() {
            match ancestor.canonicalize() {
                Ok(mut real) => {
                    if ancestor != path {
                        real.push(path.strip_prefix(ancestor).ok()?);
                    }
                    return (real != *temporary && real.starts_with(temporary)).then_some(real);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    match ancestor.symlink_metadata() {
                        Err(error)
                            if matches!(
                                error.kind(),
                                ErrorKind::NotFound | ErrorKind::NotADirectory
                            ) =>
                        {
                            continue;
                        }
                        _ => return None,
                    }
                }
                #[cfg(windows)]
                Err(error)
                    if ancestor == path
                        && error.kind() == ErrorKind::PermissionDenied
                        && is_non_reparse_file(path) =>
                {
                    continue;
                }
                Err(_) => return None,
            }
        }
        None
    }

    #[cfg(windows)]
    fn is_non_reparse_file(path: &Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        // An empty DACL can block canonicalizing a file while still allowing
        // metadata without following links. The caller then canonicalizes
        // the parent, which may itself be redirected.
        path.symlink_metadata().is_ok_and(|metadata| {
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const IDENTIFIER: &str = "com.rsac.audiograph";

    // In this module because the source inventory of the credential adapters
    // allows no foreign function declaration outside a test module.
    pub(super) fn remove_process_root_at_exit() {
        extern "C" fn remove() {
            if let Some(root) = test_root::created_process_root()
                && let Err(error) = std::fs::remove_dir_all(root)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "libtest root cleanup failed: {:?}",
                    error.kind()
                );
            }
        }
        // Rust statics do not run Drop at process exit. The caller registers
        // once, even if several test or writer threads resolve the first root.
        // SAFETY: this C callback has static lifetime and never unwinds.
        #[allow(unsafe_code)]
        let registered = unsafe { libc::atexit(remove) };
        assert_eq!(registered, 0, "cannot register libtest root cleanup");
    }

    fn app_named(identifier: &str) -> tauri::App<tauri::test::MockRuntime> {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().identifier = identifier.into();
        tauri::test::mock_builder().build(context).unwrap()
    }

    /// The guard: no root resolves outside the temporary folder in a test build.
    #[test]
    fn every_root_is_temporary_in_a_test_build() {
        use tauri::Manager;
        let app = app_named(IDENTIFIER);
        let handle = app.handle();
        let mut roots = vec![
            data_root().unwrap(),
            home_data_root().unwrap(),
            credential_root().unwrap(),
            settings_root(handle).unwrap(),
            app_data_root(handle).unwrap(),
            models_root(handle).unwrap(),
            install_credential_root().unwrap(),
            install_settings_root().unwrap(),
        ];
        // Before anything that creates a folder.
        for root in &roots {
            test_root::assert_temporary(root);
        }
        // What the app's own entry points answer.
        roots.extend([
            crate::user_data::resolve_data_root().unwrap(),
            crate::user_data::legacy_data_root().unwrap(),
            crate::credentials::config_dir().unwrap(),
            crate::credentials::credentials_path().unwrap(),
            crate::logging::logs_dir().unwrap(),
            crate::settings::get_settings_path(handle).unwrap(),
            crate::settings::get_legacy_settings_json_path(handle).unwrap(),
            crate::models::get_models_dir(handle).unwrap(),
        ]);
        for root in &roots {
            test_root::assert_temporary(root);
        }
        for real in [
            data_root_in(os_base::home()).ok(),
            credential_root_in(os_base::config()).ok(),
            app.path().app_config_dir().ok(),
            app.path().app_data_dir().ok(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(roots.iter().all(|root| !root.starts_with(&real)));
        }
        // Not through the environment: these three ignore it altogether.
        for root in [
            credential_root().unwrap(),
            settings_root(handle).unwrap(),
            app_data_root(handle).unwrap(),
        ] {
            assert!(root.starts_with(test_root::process_root()));
        }
    }

    /// The log root resolves under the process temporary folder in a test build,
    /// both with `AUDIOGRAPH_DATA_DIR` set and without it, while credentials,
    /// settings and app data stay in their own temporary roots.
    #[test]
    #[allow(unsafe_code)]
    fn log_root_is_temporary_in_a_test_build() {
        crate::user_data::in_private_test_process(|| {
            use tauri::Manager;
            let app = app_named(IDENTIFIER);
            let handle = app.handle();
            let override_dir = PathBuf::from(std::env::var_os(DATA_DIR_ENV).unwrap());
            let default_cred = credential_root().unwrap();
            let default_logs = default_cred.join("logs");

            let override_logs = logs_root().unwrap();
            assert_eq!(override_logs, override_dir.join("logs"));
            assert_ne!(override_logs, default_logs);
            test_root::assert_temporary(&override_logs);
            assert!(default_cred.starts_with(test_root::process_root()));
            assert!(
                settings_root(handle)
                    .unwrap()
                    .starts_with(test_root::process_root())
            );
            assert!(
                app_data_root(handle)
                    .unwrap()
                    .starts_with(test_root::process_root())
            );
            assert_eq!(crate::logging::logs_dir().unwrap(), override_logs);
            assert!(!default_logs.exists());

            // SAFETY: this private child process runs this one test.
            unsafe { std::env::remove_var(DATA_DIR_ENV) };
            let fallback_logs = logs_root().unwrap();
            assert_eq!(fallback_logs, default_logs);
            assert!(fallback_logs.starts_with(test_root::process_root()));
            test_root::assert_temporary(&fallback_logs);
            assert_eq!(crate::logging::logs_dir().unwrap(), fallback_logs);

            for real in [
                data_root_in(os_base::home()).ok(),
                credential_root_in(os_base::config()).ok(),
                app.path().app_config_dir().ok(),
                app.path().app_data_dir().ok(),
            ]
            .into_iter()
            .flatten()
            {
                assert!(!override_logs.starts_with(&real));
                assert!(!fallback_logs.starts_with(&real));
            }
        });
    }

    /// Every folder lookup the app's own roots need lives in this file. The
    /// other names below read a folder that belongs to another program.
    #[test]
    fn no_other_module_looks_up_a_root() {
        fn visit(dir: &Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    let lookups = [
                        "dirs::",
                        ".app_config_dir()",
                        ".app_data_dir()",
                        ".app_local_data_dir()",
                        ".app_log_dir()",
                        ".app_cache_dir()",
                        "SHGetKnownFolderPath(",
                    ];
                    let count = source
                        .lines()
                        .filter(|line| !line.trim_start().starts_with("//"))
                        .filter(|line| lookups.iter().any(|lookup| line.contains(lookup)))
                        .count();
                    if count > 0 {
                        let name = path.file_name().unwrap().to_string_lossy().into_owned();
                        found.push(format!("{name}:{count}"));
                    }
                }
            }
        }
        let mut found = Vec::new();
        visit(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        found.retain(|entry| !entry.starts_with("storage_roots.rs:"));
        // The AWS profile files, which are the AWS SDK's and are only read.
        assert_eq!(found, ["commands.rs:1"]);
    }

    /// The expressions `origin/master` used at 6357c530, per call site. Strings
    /// only: no folder is created, listed or opened.
    #[test]
    fn roots_match_the_previous_resolvers_on_this_platform() {
        use tauri::Manager;
        let _home = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(
            data_root_in(os_base::home()).ok(),
            dirs::home_dir().map(|home| home.join(".audiograph"))
        );
        assert_eq!(
            credential_root_in(os_base::config()).ok(),
            dirs::config_dir().map(|base| base.join("audio-graph"))
        );
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(config["identifier"], IDENTIFIER);
        // `com.rsac.audiograph` and what the test context uses by default.
        for name in [IDENTIFIER, ""] {
            let app = app_named(name);
            assert_eq!(identifier(app.handle()), name);
            assert_eq!(
                settings_root_in(os_base::config(), name).ok(),
                app.path().app_config_dir().ok()
            );
            let app_data = app_data_root_in(os_base::data(), name);
            assert_eq!(app_data.clone().ok(), app.path().app_data_dir().ok());
            #[cfg(windows)]
            let models_base = app_data_root_in(os_base::local_data(), name);
            #[cfg(not(windows))]
            let models_base = app_data;
            assert_eq!(
                models_root_in(models_base).ok(),
                app.path()
                    .app_local_data_dir()
                    .ok()
                    .map(|dir| dir.join("models"))
            );
        }
    }

    /// The literal layout each platform has always had.
    #[test]
    fn layout_is_pinned_per_platform() {
        let cases: &[(&str, &str, &str)] = &[
            // Windows: roaming application data serves config and data.
            ("H", "H/AppData/Roaming", "H/AppData/Roaming"),
            // macOS.
            (
                "H",
                "H/Library/Application Support",
                "H/Library/Application Support",
            ),
            // Linux.
            ("H", "H/.config", "H/.local/share"),
        ];
        for (home, config, data) in cases {
            let some = |base: &str| Some(PathBuf::from(base));
            let expect = |base: &str, name: &str| PathBuf::from(format!("{base}/{name}"));
            assert_eq!(
                data_root_in(some(home)).unwrap(),
                expect(home, ".audiograph")
            );
            assert_eq!(
                credential_root_in(some(config)).unwrap(),
                expect(config, "audio-graph")
            );
            assert_eq!(
                settings_root_in(some(config), IDENTIFIER).unwrap(),
                expect(config, IDENTIFIER)
            );
            let app_data = app_data_root_in(some(data), IDENTIFIER);
            assert_eq!(
                models_root_in(app_data.clone()).unwrap(),
                expect(data, "com.rsac.audiograph/models")
            );
            assert_eq!(app_data.unwrap(), expect(data, IDENTIFIER));
        }
        // Without a base folder, each resolver returns its closed error.
        assert_eq!(data_root_in(None), Err(StorageRootError::HomeUnavailable));
        assert_eq!(
            credential_root_in(None),
            Err(StorageRootError::ConfigUnavailable)
        );
        assert_eq!(
            settings_root_in(None, IDENTIFIER),
            Err(StorageRootError::ConfigUnavailable)
        );
        assert_eq!(
            app_data_root_in(None, IDENTIFIER),
            Err(StorageRootError::DataUnavailable)
        );
    }

    #[test]
    fn unavailable_models_root_leaves_the_working_directory_empty() {
        crate::user_data::in_private_test_process(|| {
            std::env::set_current_dir(data_root().unwrap()).unwrap();
            assert_eq!(
                models_root_in(Err(StorageRootError::DataUnavailable)),
                Err(StorageRootError::DataUnavailable)
            );
            assert!(!Path::new("models").try_exists().unwrap());
        });
    }

    /// What the OS lookups answer for a known profile, where the profile can be
    /// chosen. Windows takes its known folders from an OS call.
    #[test]
    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn os_folders_are_pinned_for_a_made_up_profile() {
        crate::user_data::in_private_test_process(|| {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            // SAFETY: this child process runs this one test.
            unsafe {
                std::env::remove_var("XDG_CONFIG_HOME");
                std::env::remove_var("XDG_DATA_HOME");
            }
            let (config, data) = if cfg!(target_os = "macos") {
                ("Library/Application Support", "Library/Application Support")
            } else {
                (".config", ".local/share")
            };
            assert_eq!(os_base::home(), Some(home.clone()));
            assert_eq!(os_base::config(), Some(home.join(config)));
            assert_eq!(os_base::data(), Some(home.join(data)));
            assert!(!home.join(config).exists() && !home.join(data).exists());
        });
    }

    #[test]
    #[cfg(windows)]
    fn windows_uses_the_same_base_for_config_and_data() {
        let _home = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Both use the OS roaming folder, including a redirected profile.
        // The Tauri parity test above compares the resolved locations.
        assert_eq!(os_base::config(), os_base::data());
    }

    #[test]
    #[allow(unsafe_code)]
    fn profile_owns_every_root_even_with_a_separate_data_override() {
        crate::user_data::in_private_test_process(|| {
            let profile = test_root::process_root().join("profile");
            let app = app_named(IDENTIFIER);
            let handle = app.handle();
            // SAFETY: only this test runs in the child process.
            unsafe { std::env::set_var(PROFILE_DIR_ENV, &profile) };
            let data = profile.join("data");
            assert_eq!(data_root().unwrap(), data);
            assert_eq!(
                crate::user_data::recovery_roots(),
                std::slice::from_ref(&data)
            );
            assert_eq!(home_data_root().unwrap(), data);
            assert_eq!(credential_root().unwrap(), profile.join("credentials"));
            assert_eq!(logs_root().unwrap(), data.join("logs"));
            assert_eq!(settings_root(handle).unwrap(), profile.join("settings"));
            assert_eq!(app_data_root(handle).unwrap(), profile.join("app-data"));
            assert_eq!(
                models_root(handle).unwrap(),
                profile.join("app-data/models")
            );
            std::fs::write(data.join("layout.json"), br#"{"version":2}"#).unwrap();
            assert_eq!(data_root(), Err(StorageRootError::LayoutMarkerRefused));

            for (value, error) in [
                ("", StorageRootError::ProfileDirEmpty),
                ("relative", StorageRootError::ProfileDirRelative),
            ] {
                // SAFETY: only this test runs in the child process.
                unsafe { std::env::set_var(PROFILE_DIR_ENV, value) };
                for result in [
                    data_root(),
                    home_data_root(),
                    credential_root(),
                    logs_root(),
                    settings_root(handle),
                    app_data_root(handle),
                    models_root(handle),
                ] {
                    assert_eq!(result, Err(error));
                }
                assert!(crate::user_data::recovery_roots().is_empty());
            }
        });
    }

    /// Every row of the switch's table, in a default test build.
    #[test]
    fn the_read_install_switch_is_on_only_in_a_valid_e2e_run() {
        use StorageRootError as E;
        let on = Some(std::ffi::OsStr::new(READ_INSTALL_VALUE));
        // Value, `wdio-e2e` build, valid profile, CI, result.
        type Row = (Option<&'static str>, bool, bool, bool, Result<bool, E>);
        let cases: &[Row] = &[
            // Unset: today's behaviour, whatever else holds.
            (None, false, false, false, Ok(false)),
            (None, true, true, true, Ok(false)),
            // A build without `wdio-e2e`.
            (
                Some(READ_INSTALL_VALUE),
                false,
                true,
                false,
                Err(E::ReadInstallRequiresE2eBuild),
            ),
            (
                Some("yes"),
                false,
                true,
                false,
                Err(E::ReadInstallRequiresE2eBuild),
            ),
            // Any other value.
            (Some(""), true, true, false, Err(E::ReadInstallInvalid)),
            (
                Some("read-write"),
                true,
                true,
                false,
                Err(E::ReadInstallInvalid),
            ),
            (
                Some("Read-Only"),
                true,
                true,
                false,
                Err(E::ReadInstallInvalid),
            ),
            (
                Some(" read-only"),
                true,
                true,
                false,
                Err(E::ReadInstallInvalid),
            ),
            // No valid profile.
            (
                Some(READ_INSTALL_VALUE),
                true,
                false,
                false,
                Err(E::ProfileDirRequired),
            ),
            // Under CI.
            (
                Some(READ_INSTALL_VALUE),
                true,
                true,
                true,
                Err(E::ReadInstallInCi),
            ),
            // On.
            (Some(READ_INSTALL_VALUE), true, true, false, Ok(true)),
        ];
        for (value, e2e, profile, ci, expected) in cases {
            let value = value.map(std::ffi::OsStr::new);
            assert_eq!(decide_read_install(value, *e2e, *profile, *ci), *expected);
        }
        assert_eq!(decide_read_install(on, true, true, false), Ok(true));
        for (error, code) in [
            (
                E::ReadInstallRequiresE2eBuild,
                "storage_root/read_install_requires_e2e_build",
            ),
            (E::ReadInstallInvalid, "storage_root/read_install_invalid"),
            (E::ReadInstallInCi, "storage_root/read_install_in_ci"),
            (
                E::InstallSettingsMissing,
                "storage_root/install_settings_missing",
            ),
            (
                E::InstallSettingsUnreadable,
                "storage_root/install_settings_unreadable",
            ),
            (
                E::InstallSettingsInlineCredentials,
                "storage_root/install_settings_inline_credentials",
            ),
            (
                E::InstallSettingsMachineCredentials,
                "storage_root/install_settings_machine_credentials",
            ),
            (
                E::ReadInstallProfileHasSettings,
                "storage_root/read_install_profile_has_settings",
            ),
        ] {
            assert_eq!(error.to_string(), code);
        }
        // The process-wide answer is off in a test build.
        assert!(!read_install_mode());
    }

    /// The install's folders ignore the profile and create nothing.
    #[test]
    #[allow(unsafe_code)]
    fn install_roots_ignore_the_profile_and_create_nothing() {
        crate::user_data::in_private_test_process(|| {
            let profile = test_root::process_root().join("profile");
            // SAFETY: only this test runs in the child process.
            unsafe { std::env::set_var(PROFILE_DIR_ENV, &profile) };
            let credentials = install_credential_root().unwrap();
            let settings = install_settings_root().unwrap();
            assert_eq!(
                credentials,
                test_root::process_root().join("config").join("audio-graph")
            );
            assert_eq!(
                settings,
                test_root::process_root()
                    .join("config")
                    .join(DESKTOP_IDENTIFIER)
            );
            for root in [&credentials, &settings] {
                assert!(!root.starts_with(&profile));
                assert!(!root.try_exists().unwrap());
            }
        });
    }

    /// CI never sets the switch.
    #[test]
    fn no_workflow_names_the_read_install_switch() {
        fn visit(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if std::fs::read(&path)
                    .unwrap()
                    .windows(READ_INSTALL_ENV.len())
                    .any(|window| window == READ_INSTALL_ENV.as_bytes())
                {
                    found.push(path);
                }
            }
        }
        let github = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github");
        assert!(github.join("workflows").is_dir());
        let mut found = Vec::new();
        visit(&github, &mut found);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn data_override_is_absolute_or_a_closed_error() {
        let absolute = std::env::temp_dir().join("reed");
        assert_eq!(parse_data_override(None), Ok(None));
        assert_eq!(
            parse_data_override(Some(absolute.clone().into())),
            Ok(Some(absolute))
        );
        assert_eq!(
            parse_data_override(Some("".into())),
            Err(StorageRootError::DataDirEmpty)
        );
        for relative in [" ", ".", "..", "reed", "./reed", "reed/sedge", "~/reed"] {
            assert_eq!(
                parse_data_override(Some(relative.into())),
                Err(StorageRootError::DataDirRelative)
            );
        }
        // Relative to a drive's own directory, and to the current drive.
        #[cfg(windows)]
        for relative in ["C:reed", "\\reed", "/reed"] {
            assert_eq!(
                parse_data_override(Some(relative.into())),
                Err(StorageRootError::DataDirRelative)
            );
        }
        assert_eq!(
            String::from(StorageRootError::DataDirEmpty),
            "storage_root/data_dir_empty"
        );
        assert_eq!(
            String::from(StorageRootError::DataDirRelative),
            "storage_root/data_dir_relative"
        );
    }

    #[test]
    fn logs_root_uses_data_override_or_default_and_refuses_invalid_override() {
        let absolute = std::env::temp_dir().join("reed");
        let config = Some(PathBuf::from("H/config"));

        // Override set: resolves to <override>/logs regardless of config base.
        assert_eq!(
            logs_root_in(
                parse_data_override(Some(absolute.clone().into())),
                config.clone()
            ),
            Ok(absolute.join("logs"))
        );
        assert_eq!(
            logs_root_in(parse_data_override(Some(absolute.clone().into())), None),
            Ok(absolute.join("logs"))
        );

        // Override not set: resolves to <config>/audio-graph/logs.
        assert_eq!(
            logs_root_in(parse_data_override(None), config.clone()),
            Ok(PathBuf::from("H/config/audio-graph/logs"))
        );
        assert_eq!(
            logs_root_in(parse_data_override(None), None),
            Err(StorageRootError::ConfigUnavailable)
        );
        assert_eq!(
            logs_root_in(Ok(None), os_base::config()).ok(),
            dirs::config_dir().map(|base| base.join("audio-graph").join("logs"))
        );

        // Empty or relative override: closed error, never a fallback.
        assert_eq!(
            logs_root_in(parse_data_override(Some("".into())), config.clone()),
            Err(StorageRootError::DataDirEmpty)
        );
        for relative in [" ", ".", "..", "reed", "./reed", "reed/sedge", "~/reed"] {
            assert_eq!(
                logs_root_in(parse_data_override(Some(relative.into())), config.clone()),
                Err(StorageRootError::DataDirRelative)
            );
        }
        #[cfg(windows)]
        for relative in ["C:reed", "\\reed", "/reed"] {
            assert_eq!(
                logs_root_in(parse_data_override(Some(relative.into())), config.clone()),
                Err(StorageRootError::DataDirRelative)
            );
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn logs_root_env_override_set_unset_empty_and_relative() {
        crate::user_data::in_private_test_process(|| {
            let override_dir = PathBuf::from(std::env::var_os(DATA_DIR_ENV).unwrap());
            let default_logs = credential_root().unwrap().join("logs");

            assert_eq!(logs_root(), Ok(override_dir.join("logs")));

            // SAFETY: this private child process runs this one test.
            unsafe { std::env::remove_var(DATA_DIR_ENV) };
            assert_eq!(logs_root(), Ok(default_logs));

            // SAFETY: this private child process runs this one test.
            unsafe { std::env::set_var(DATA_DIR_ENV, "") };
            assert_eq!(logs_root(), Err(StorageRootError::DataDirEmpty));

            // SAFETY: this private child process runs this one test.
            unsafe { std::env::set_var(DATA_DIR_ENV, "relative-logs-dir") };
            assert_eq!(logs_root(), Err(StorageRootError::DataDirRelative));
        });
    }

    #[test]
    fn a_test_path_outside_the_temporary_folder_panics() {
        let outside = [
            std::env::temp_dir(),
            std::env::temp_dir().join("reed").join("..").join("sedge"),
            PathBuf::from("reed"),
        ];
        for path in outside {
            let panic = std::panic::catch_unwind(|| test_root::assert_temporary(&path))
                .expect_err("the path is refused");
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"storage_root/test_path_outside_temporary_root")
            );
        }
        test_root::assert_temporary(&std::env::temp_dir().join("reed").join("sedge"));
    }

    #[test]
    #[cfg(unix)]
    fn links_to_the_temporary_boundary_beyond_it_or_to_missing_paths_are_refused() {
        let dir =
            test_root::process_root().join(format!("audio-graph-link-{}", uuid::Uuid::new_v4()));
        let _cleanup = test_root::RemoveOnDrop(dir.clone());
        std::fs::create_dir(&dir).unwrap();
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        for (name, target) in [
            ("boundary", temporary.clone()),
            ("dangling", dir.join("missing")),
        ] {
            let link = dir.join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(std::panic::catch_unwind(|| test_root::assert_temporary(&link)).is_err());
        }
        if let Some(outside) = temporary.parent() {
            let link = dir.join("outside");
            std::os::unix::fs::symlink(outside, &link).unwrap();
            let missing = link.join(format!("missing-{}", uuid::Uuid::new_v4()));
            assert!(link.is_dir());
            assert!(!missing.try_exists().unwrap());
            for path in [&link, &missing] {
                assert!(!test_root::owns(path));
                let error = std::panic::catch_unwind(|| test_root::assert_owned(path))
                    .expect_err("a link escaping the temporary directory must be refused");
                assert_eq!(
                    error.downcast_ref::<&str>(),
                    Some(&"storage_root/test_path_outside_temporary_root")
                );
            }
        }
    }

    #[test]
    fn a_fixture_is_removed_when_its_test_panics() {
        let dir = std::env::temp_dir().join(format!("audio-graph-drop-{}", uuid::Uuid::new_v4()));
        let fixture = dir.clone();
        let panicked = std::panic::catch_unwind(move || {
            let _cleanup = test_root::RemoveOnDrop(fixture.clone());
            std::fs::create_dir_all(fixture.join("nested")).unwrap();
            std::fs::write(fixture.join("nested").join("willow"), b"leaf").unwrap();
            panic!("planted failure");
        });
        assert!(panicked.is_err());
        assert!(!dir.exists());
    }

    #[test]
    fn an_ambient_override_outside_the_temporary_folder_fails_loudly() {
        crate::user_data::in_private_test_process(|| {
            // SAFETY: this child process runs this one test.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(DATA_DIR_ENV, std::env::temp_dir());
            }
            let panic = std::panic::catch_unwind(crate::user_data::data_root)
                .expect_err("the temporary root itself is refused");
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"storage_root/test_path_outside_temporary_root")
            );
        });
    }

    #[test]
    fn an_inherited_temporary_sibling_cannot_open_writers() {
        const CHILD: &str = "AUDIOGRAPH_TEST_UNOWNED_SIBLING";
        if std::env::var_os(CHILD).is_some() {
            std::thread::spawn(|| {
                assert_eq!(
                    crate::user_data::data_root().unwrap_err(),
                    "storage_root/test_path_unowned"
                );
                let state = crate::state::AppState::new();
                assert!(state.transcript_event_writer.lock().unwrap().is_none());
            })
            .join()
            .unwrap();
            return;
        }

        let sibling =
            std::env::temp_dir().join(format!("audiograph-foreign-data-{}", uuid::Uuid::new_v4()));
        let _cleanup = test_root::RemoveOnDrop(sibling.clone());
        std::fs::create_dir(&sibling).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .env(DATA_DIR_ENV, &sibling)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read_dir(&sibling).unwrap().count(), 0);
    }

    #[test]
    fn an_owned_child_fixture_is_visible_to_writer_threads() {
        crate::user_data::in_private_test_process(|| {
            let fixture = data_root().unwrap();
            let path = std::thread::spawn(crate::user_data::sessions_index_path)
                .join()
                .unwrap()
                .unwrap();
            assert_eq!(path, fixture.join("sessions.json"));
            let state = crate::state::AppState::new();
            assert!(state.transcript_event_writer.lock().unwrap().is_some());
            assert!(
                crate::credentials::credentials_path()
                    .unwrap()
                    .starts_with(test_root::process_root())
            );
        });
    }
}
