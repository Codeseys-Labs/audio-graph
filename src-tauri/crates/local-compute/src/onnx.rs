//! Process-wide native ONNX Runtime initialization. No model or library downloads.

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorDiagnostic, RuntimeOperation,
    RuntimeTransport,
};
use std::{
    ffi::CStr,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

/// Why the shared ONNX Runtime is not available to this process.
///
/// The public diagnostic and the error's text hold no local path, so both can
/// go to a log or the frontend. The files that were looked at are private
/// evidence ([`Self::searched`], and `Debug`).
#[derive(Debug)]
pub struct OnnxRuntimeError {
    searched: Vec<PathBuf>,
    reason: &'static str,
    exhausted_search: bool,
}

impl OnnxRuntimeError {
    fn single(searched: Vec<PathBuf>, reason: &'static str) -> Self {
        Self {
            searched,
            reason,
            exhausted_search: false,
        }
    }

    pub fn diagnostic(&self) -> RuntimeDiagnostic {
        RuntimeErrorDiagnostic::invalid_configuration(
            RuntimeDiagnosticContext::new(RuntimeOperation::ProviderReadiness)
                .with_transport(RuntimeTransport::Native),
        )
        .into()
    }

    /// What was wrong, as one of a fixed set of texts. Names no path.
    pub fn reason(&self) -> &'static str {
        self.reason
    }

    /// The files that were looked at. Local paths: for a developer at a
    /// debugger or in a test, never for a log or the frontend.
    pub fn searched(&self) -> &[PathBuf] {
        &self.searched
    }
}

impl fmt::Display for OnnxRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ONNX Runtime: ")?;
        if self.exhausted_search {
            write!(f, "candidates tried: {}; ", self.searched.len())?;
            if !self.searched.is_empty() {
                f.write_str("first failure: ")?;
            }
        }
        f.write_str(self.reason)?;
        if self.exhausted_search {
            f.write_str(". Set ORT_DYLIB_PATH to an absolute library path.")?;
        }
        Ok(())
    }
}

impl std::error::Error for OnnxRuntimeError {}

pub struct SharedOnnxRuntime {
    library: PathBuf,
    already_mapped: bool,
    _environment: Arc<ort::environment::Environment>,
}

impl fmt::Debug for SharedOnnxRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedOnnxRuntime")
            .field("library", &self.library)
            .finish_non_exhaustive()
    }
}

impl SharedOnnxRuntime {
    pub fn library_path(&self) -> &Path {
        &self.library
    }

    /// True when the loader adopted an existing process image (e.g. sherpa).
    pub fn reused_loaded_image(&self) -> bool {
        self.already_mapped
    }
}

/// All Rust ONNX consumers must call this before constructing a session.
pub struct LocalComputeRuntime;

static ONNX: OnceLock<Result<SharedOnnxRuntime, OnnxRuntimeError>> = OnceLock::new();

impl LocalComputeRuntime {
    /// Resolve the already-linked sherpa image first, otherwise an explicit
    /// ORT_DYLIB_PATH, then the executable directory and platform library-path
    /// directories, then absolute system directories on Linux and macOS. A relative
    /// ORT_DYLIB_PATH is refused, and an empty one counts as unset.
    /// An explicit override must agree with an already loaded image.
    ///
    /// Both success and failure are process-lifetime decisions: changing the
    /// library or recovering from a failed initialization requires a restart.
    pub fn onnx() -> Result<&'static SharedOnnxRuntime, &'static OnnxRuntimeError> {
        ONNX.get_or_init(initialize).as_ref()
    }
}

fn initialize() -> Result<SharedOnnxRuntime, OnnxRuntimeError> {
    let (validated, already_mapped) = resolve()?;
    let library = validated.path;
    let failure = |reason| OnnxRuntimeError::single(vec![library.clone()], reason);
    // Also guard against an unexpected panic in environment initialization.
    let environment = std::panic::catch_unwind(|| {
        let builder = ort::init_from(&library).map_err(|_| "library load or ABI check failed")?;
        if !builder.with_telemetry(false).commit() {
            return Err("ORT environment was configured before LocalComputeRuntime");
        }
        ort::environment::Environment::current().map_err(|_| "environment creation failed")
    })
    .map_err(|_| failure("ORT initialization failed"))?
    .map_err(failure)?;
    Ok(SharedOnnxRuntime {
        library,
        already_mapped,
        _environment: environment,
    })
}

// Keep the preflight handle mapped through ort::init_from. rc.12 may
// recursively enter its global Once while constructing a loader error.
#[derive(Debug)]
struct ValidatedLibrary {
    path: PathBuf,
    _handle: libloading::Library,
}

fn validate_library(path: &Path) -> Result<ValidatedLibrary, &'static str> {
    if !path.is_absolute() {
        return Err("library path is not absolute");
    }
    // SAFETY: The path has been explicitly provisioned by the developer or
    // resolved from the native loader environment; it is a trusted library.
    // The handle keeps symbols and their API table valid during the checks.
    unsafe {
        let library = libloading::Library::new(path).map_err(|_| "library load failed")?;
        let get_base: libloading::Symbol<
            unsafe extern "system" fn() -> *const ort::sys::OrtApiBase,
        > = library
            .get(b"OrtGetApiBase")
            .map_err(|_| "library does not export OrtGetApiBase")?;
        #[cfg(target_os = "macos")]
        {
            // dyld may redirect an absolute request to another image. Never
            // tell ort to initialize a path different from the one validated.
            let mapped = symbol_path(*get_base as *const libc::c_void)
                .filter(|p| p.is_absolute())
                .ok_or("loaded library path is not absolute")?;
            if !same_file::is_same_file(path, mapped).unwrap_or(false) {
                return Err("loaded library differs from the selected candidate");
            }
        }
        let base = get_base().as_ref().ok_or("null ORT API base")?;
        let version = (base.GetVersionString)();
        if version.is_null() {
            return Err("missing ORT version");
        }
        let version = CStr::from_ptr(version).to_string_lossy();
        let minor = version
            .split('.')
            .nth(1)
            .and_then(|n| n.parse::<u32>().ok());
        let (required_api, incompatible) = if cfg!(feature = "sherpa-onnx-runtime") {
            (27, "ONNX Runtime does not support sherpa's C API 27")
        } else {
            (ort::MINOR_VERSION, "ONNX Runtime does not support C API 24")
        };
        if minor.is_none_or(|n| n < required_api) || (base.GetApi)(required_api).is_null() {
            return Err(incompatible);
        }
        Ok(ValidatedLibrary {
            path: path.to_owned(),
            _handle: library,
        })
    }
}

/// The library `ORT_DYLIB_PATH` names, when it names one.
///
/// An empty value is the same as none, as it is to `ort`. A relative one is
/// refused: it would be resolved against the working directory, which is
/// chosen by whatever started the app (a shortcut, a file association), so a
/// library left in that directory would be loaded in place of the intended
/// one.
fn explicit_library() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    let Some(value) = std::env::var_os("ORT_DYLIB_PATH").filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(OnnxRuntimeError::single(
            vec![path],
            "ORT_DYLIB_PATH is not an absolute path",
        ));
    }
    Ok(Some(path))
}

fn resolve() -> Result<(ValidatedLibrary, bool), OnnxRuntimeError> {
    resolve_with(validate_library)
}

fn mapped_absolute_path(loaded: PathBuf) -> Result<PathBuf, OnnxRuntimeError> {
    if !loaded.is_absolute() {
        return Err(OnnxRuntimeError::single(
            vec![loaded],
            "loaded library path is not absolute",
        ));
    }
    loaded.canonicalize().map_err(|_| {
        OnnxRuntimeError::single(
            vec![loaded],
            "loaded library has no resolvable absolute path",
        )
    })
}

fn is_working_directory(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        // stat can identify a directory without opening it for reading.
        use std::os::unix::fs::MetadataExt;
        let candidate = std::fs::metadata(path)?;
        let cwd = std::fs::metadata(".")?;
        Ok((candidate.dev(), candidate.ino()) == (cwd.dev(), cwd.ino()))
    }
    #[cfg(not(unix))]
    same_file::is_same_file(path, ".")
}

fn resolve_with<T>(
    mut validate: impl FnMut(&Path) -> Result<T, &'static str>,
) -> Result<(T, bool), OnnxRuntimeError> {
    let override_path = explicit_library()?;
    if let Some(loaded) = loaded_path()? {
        let resolved = mapped_absolute_path(loaded)?;
        if let Some(path) = override_path
            && path.canonicalize().ok().as_ref() != Some(&resolved)
        {
            return Err(OnnxRuntimeError::single(
                vec![path, resolved],
                "ORT_DYLIB_PATH differs from the already-loaded ONNX Runtime",
            ));
        }
        return validate(&resolved)
            .map(|image| (image, true))
            .map_err(|reason| OnnxRuntimeError::single(vec![resolved], reason));
    }
    if let Some(path) = override_path {
        let resolved = path
            .canonicalize()
            .ok()
            .filter(|p| p.is_file())
            .ok_or_else(|| {
                OnnxRuntimeError::single(
                    vec![path],
                    "ORT_DYLIB_PATH does not identify a library file",
                )
            })?;
        return validate(&resolved)
            .map(|image| (image, false))
            .map_err(|reason| OnnxRuntimeError::single(vec![resolved], reason));
    }
    let name = format!(
        "{}onnxruntime{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    // The executable's own directory is where a packaged copy lives. It stays
    // a candidate when it is also the working directory, which is how an app
    // started from its own folder runs.
    let beside_executable = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent()?.join(&name).canonicalize().ok())
        .filter(|path| path.is_file());
    let mut locations = Vec::new();
    #[cfg(windows)]
    let path_vars = ["PATH"];
    #[cfg(target_os = "linux")]
    let path_vars = ["LD_LIBRARY_PATH"];
    #[cfg(target_os = "macos")]
    let path_vars = ["DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"];
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let path_vars: [&str; 0] = [];
    for var in path_vars {
        if let Some(paths) = std::env::var_os(var) {
            // dyld can apply its environment overrides even to an absolute
            // dlopen path. Refuse implicit discovery if it could redirect a
            // validated candidate through an unsafe directory.
            #[cfg(target_os = "macos")]
            if std::env::split_paths(&paths).any(|dir| {
                !dir.is_absolute()
                    || is_working_directory(&dir).unwrap_or(false)
                    || dir.join(&name).canonicalize().is_ok_and(|path| {
                        path.parent()
                            .is_none_or(|p| is_working_directory(p).unwrap_or(true))
                    })
            }) {
                return Err(OnnxRuntimeError {
                    searched: Vec::new(),
                    reason: "unsafe dyld search directory",
                    exhausted_search: true,
                });
            }
            locations.extend(
                std::env::split_paths(&paths)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&name)),
            );
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    for dir in [
        "/usr/local/lib",
        #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
        "/usr/lib/x86_64-linux-gnu",
        #[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "gnu"))]
        "/usr/lib/aarch64-linux-gnu",
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        "/usr/lib64",
        "/usr/lib",
        #[cfg(target_os = "linux")]
        "/lib",
    ] {
        locations.push(Path::new(dir).join(&name));
    }
    // Compare directory identity so an absolute alias of the working
    // directory cannot reintroduce it. Skip on identity lookup failure.
    let searched = locations.into_iter().filter_map(|p| {
        if is_working_directory(p.parent()?).ok()? {
            return None;
        }
        let path = p.canonicalize().ok()?;
        (path.is_file() && !is_working_directory(path.parent()?).ok()?).then_some(path)
    });
    let candidates = beside_executable.into_iter().chain(searched);
    first_valid(candidates, validate).map(|library| (library, false))
}

fn first_valid<T>(
    candidates: impl IntoIterator<Item = PathBuf>,
    mut validate: impl FnMut(&Path) -> Result<T, &'static str>,
) -> Result<T, OnnxRuntimeError> {
    let mut searched = Vec::new();
    let mut first_failure = None;
    for candidate in candidates {
        match validate(&candidate) {
            Ok(library) => return Ok(library),
            Err(reason) => {
                first_failure.get_or_insert(reason);
            }
        }
        searched.push(candidate);
    }
    Err(OnnxRuntimeError {
        searched,
        reason: first_failure.unwrap_or("library not found"),
        exhausted_search: true,
    })
}

// sherpa-onnx-sys links its C API and ONNX Runtime normally. The OS may
// already have mapped ONNX Runtime before any Rust code runs. Resolve that
// actual image, rather than dlopen'ing a second copy from a guessed directory.
#[cfg(windows)]
fn loaded_path() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    use std::os::windows::ffi::OsStringExt;
    use windows::{
        Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
        core::w,
    };
    // SAFETY: GetModuleHandleW borrows an existing process module; the native
    // import keeps it mapped. GetModuleFileNameW writes into a bounded buffer.
    let Ok(module) = (unsafe { GetModuleHandleW(w!("onnxruntime.dll")) }) else {
        return Ok(None);
    };
    let mut buffer = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(OnnxRuntimeError::single(
            vec!["onnxruntime.dll".into()],
            "unable to identify the already-loaded ONNX Runtime path",
        ));
    }
    Ok(Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..len],
    ))))
}

#[cfg(unix)]
fn loaded_path() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    // SAFETY: dlsym only looks up an existing symbol, dladdr identifies its
    // mapped object's filename, and the path is copied before returning.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"OrtGetApiBase".as_ptr());
        if symbol.is_null() {
            return Ok(None);
        }
        symbol_path(symbol).map(Some).ok_or_else(|| {
            OnnxRuntimeError::single(
                vec!["OrtGetApiBase".into()],
                "unable to identify the already-loaded ONNX Runtime path",
            )
        })
    }
}

#[cfg(unix)]
fn symbol_path(symbol: *const libc::c_void) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: callers hold the symbol's library mapped. Copy its filename
    // while the pointer provided by dladdr is valid.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(symbol, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(
            CStr::from_ptr(info.dli_fname).to_bytes(),
        )))
    }
}

#[cfg(not(any(windows, unix)))]
fn loaded_path() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_mapped_name_is_rejected_before_canonicalization() {
        let error = mapped_absolute_path(PathBuf::from("Cargo.toml")).unwrap_err();
        assert_eq!(error.reason(), "loaded library path is not absolute");
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn resolver_enumerates_only_safe_candidates_in_order() {
        const MARKER: &str = "AG_TEST_RESOLVER_DIR";
        let name = format!(
            "{}onnxruntime{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        if let Some(root) = std::env::var_os(MARKER) {
            let root = PathBuf::from(root);
            // Record exactly what the production resolver hands to the loader.
            // All fixture files are plain text. No native initializer runs.
            let error = resolve_with::<()>(|_| Err("fixture rejected")).unwrap_err();
            #[cfg(target_os = "macos")]
            if std::env::var_os("AG_TEST_UNSAFE_DYLD").is_some() {
                assert!(error.searched().is_empty());
                assert_eq!(error.reason(), "unsafe dyld search directory");
                return;
            }
            let expected = ["exe", "first", "second"]
                .map(|dir| root.join(dir).join(&name).canonicalize().unwrap());
            assert!(error.searched().starts_with(&expected), "{error:?}");
            assert!(
                !error
                    .searched()
                    .contains(&root.join("outside-marker").canonicalize().unwrap())
            );
            for path in error.searched() {
                assert!(path.is_absolute());
                assert!(!path.starts_with(root.join("cwd").canonicalize().unwrap()));
            }
            assert!(error.to_string().contains("ORT_DYLIB_PATH"));
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in ["exe", "first", "second", "cwd", "cwd/relative"] {
            let dir = root.join(dir);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(&name), b"candidate marker").unwrap();
        }
        std::fs::write(root.join("outside-marker"), b"candidate marker").unwrap();
        #[cfg(target_os = "linux")]
        {
            let marker = root.join("cwd").join(&name);
            let inside = root.join("cwd/inside-marker");
            std::fs::rename(&marker, &inside).unwrap();
            let other = root.join("other");
            std::fs::create_dir(&other).unwrap();
            std::os::unix::fs::symlink(inside, other.join(&name)).unwrap();
            std::os::unix::fs::symlink(root.join("outside-marker"), marker).unwrap();
        }
        #[cfg(target_os = "macos")]
        std::fs::rename(
            root.join("cwd").join(&name),
            root.join("cwd/libonnxruntime.1.27.0.dylib"),
        )
        .unwrap();
        let executable = std::env::current_exe().unwrap();
        let child = root.join("exe").join(executable.file_name().unwrap());
        std::fs::copy(executable, &child).unwrap();
        let mut command = std::process::Command::new(child);
        command
            .current_dir(root.join("cwd"))
            .args([
                "--exact",
                "onnx::tests::resolver_enumerates_only_safe_candidates_in_order",
            ])
            .env_remove("ORT_DYLIB_PATH")
            .env(MARKER, root);
        #[cfg(windows)]
        let var = "PATH";
        #[cfg(target_os = "linux")]
        let var = "LD_LIBRARY_PATH";
        #[cfg(target_os = "macos")]
        let var = "DYLD_FALLBACK_LIBRARY_PATH";
        #[cfg(target_os = "macos")]
        command.env_remove("DYLD_LIBRARY_PATH");
        for unsafe_entry in [
            None,
            Some(PathBuf::new()),
            Some(PathBuf::from(".")),
            Some(PathBuf::from("relative")),
            #[cfg(target_os = "macos")]
            Some(root.join("cwd")),
        ] {
            let mut paths = vec![root.join("first"), root.join("second")];
            #[cfg(target_os = "linux")]
            paths.push(root.join("other"));
            #[cfg(not(target_os = "macos"))]
            paths.push(root.join("cwd"));
            if let Some(entry) = unsafe_entry {
                paths.push(entry);
                #[cfg(target_os = "macos")]
                command.env("AG_TEST_UNSAFE_DYLD", "1");
            }
            let output = command
                .env(var, std::env::join_paths(paths).unwrap())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cwd = root.join("cwd");
            let original = std::fs::metadata(&cwd).unwrap().permissions();
            let paths = std::env::join_paths([root.join("first"), root.join("second")]).unwrap();
            std::fs::set_permissions(&cwd, std::fs::Permissions::from_mode(0o111)).unwrap();
            let result = command
                .env_remove("AG_TEST_UNSAFE_DYLD")
                .env(var, paths)
                .output();
            std::fs::set_permissions(&cwd, original).unwrap();
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn copy_beside_the_executable_is_tried_when_started_from_its_own_directory() {
        const MARKER: &str = "AG_TEST_EXE_DIR_IS_CWD";
        const TEST: &str =
            "onnx::tests::copy_beside_the_executable_is_tried_when_started_from_its_own_directory";
        let name = format!(
            "{}onnxruntime{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        if std::env::var_os(MARKER).is_some() {
            // The fixture file is plain text. No native initializer runs.
            let error = resolve_with::<()>(|_| Err("fixture rejected")).unwrap_err();
            let executable = std::env::current_exe().unwrap();
            let beside = executable.parent().unwrap().join(&name);
            assert_eq!(
                error.searched().first(),
                Some(&beside.canonicalize().unwrap()),
                "{error:?}"
            );
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(&name), b"candidate marker").unwrap();
        let executable = std::env::current_exe().unwrap();
        let child = temp.path().join(executable.file_name().unwrap());
        std::fs::copy(executable, &child).unwrap();
        let mut command = std::process::Command::new(child);
        command
            .current_dir(temp.path())
            .args(["--exact", TEST])
            .env_remove("ORT_DYLIB_PATH")
            .env(MARKER, "1");
        #[cfg(target_os = "macos")]
        command
            .env_remove("DYLD_LIBRARY_PATH")
            .env_remove("DYLD_FALLBACK_LIBRARY_PATH");
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn skips_old_runtime_and_stops_at_first_compatible_candidate() {
        let candidates = ["old", "compatible", "later"].map(PathBuf::from);
        let chosen = first_valid(candidates, |p| match p.to_str().unwrap() {
            "old" => Err("ONNX Runtime does not support C API 24"),
            "compatible" => Ok(p.to_owned()),
            _ => panic!("continued after a compatible runtime"),
        });
        assert_eq!(chosen.unwrap(), Path::new("compatible"));
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn skips_a_loadable_library_without_ort_get_api_base() {
        // This OS library loads successfully but does not export the ORT API.
        #[cfg(windows)]
        let system_library =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/kernel32.dll");
        #[cfg(unix)]
        let system_library = symbol_path(libc::getpid as *const libc::c_void).unwrap();
        let compatible = PathBuf::from("compatible");
        let chosen = first_valid([system_library.clone(), compatible.clone()], |p| {
            if p == system_library {
                let reason = validate_library(p).unwrap_err();
                assert_eq!(reason, "library does not export OrtGetApiBase");
                Err(reason)
            } else {
                Ok(p.to_owned())
            }
        });
        assert_eq!(chosen.unwrap(), compatible);
    }

    #[test]
    fn exhausted_search_reports_count_and_first_failure_without_paths() {
        let empty = first_valid::<()>([], |_| unreachable!()).unwrap_err();
        assert_eq!(
            empty.to_string(),
            "ONNX Runtime: candidates tried: 0; library not found. Set ORT_DYLIB_PATH to an absolute library path."
        );
        let candidates = ["private/first", "private/second"].map(PathBuf::from);
        let error = first_valid(candidates.clone(), |p| {
            Err::<(), _>(if p == candidates[0] {
                "library load failed"
            } else {
                "null ORT API base"
            })
        })
        .unwrap_err();
        assert_eq!(error.searched(), &candidates);
        assert_eq!(
            error.to_string(),
            "ONNX Runtime: candidates tried: 2; first failure: library load failed. Set ORT_DYLIB_PATH to an absolute library path."
        );
    }
}
