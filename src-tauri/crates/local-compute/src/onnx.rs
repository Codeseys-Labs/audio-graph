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
        f.write_str(self.reason)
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
    /// directories, then the system loader on Linux and macOS. A relative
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
        // ort first tries executable-relative paths for a bare name. Give it
        // the image the native loader actually chose, even if an incompatible
        // copy exists beside the executable.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            symbol_path(*get_base as *const libc::c_void)
                .and_then(|p| p.canonicalize().ok())
                .ok_or("system loader returned no resolvable library path")?
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let path = path.to_owned();
        Ok(ValidatedLibrary {
            path,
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

fn validate_one(path: PathBuf) -> Result<ValidatedLibrary, OnnxRuntimeError> {
    validate_library(&path).map_err(|reason| OnnxRuntimeError::single(vec![path], reason))
}

fn resolve() -> Result<(ValidatedLibrary, bool), OnnxRuntimeError> {
    let override_path = explicit_library()?;
    if let Some(loaded) = loaded_path()? {
        let resolved = loaded.canonicalize().map_err(|_| {
            OnnxRuntimeError::single(
                vec![loaded],
                "loaded library has no resolvable absolute path",
            )
        })?;
        if let Some(path) = override_path
            && path.canonicalize().ok().as_ref() != Some(&resolved)
        {
            return Err(OnnxRuntimeError::single(
                vec![path, resolved],
                "ORT_DYLIB_PATH differs from the already-loaded ONNX Runtime",
            ));
        }
        return Ok((validate_one(resolved)?, true));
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
        return Ok((validate_one(resolved)?, false));
    }
    let name = format!(
        "{}onnxruntime{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mut locations = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        locations.push(dir.join(&name));
    }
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
            locations.extend(
                std::env::split_paths(&paths)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&name)),
            );
        }
    }
    let candidates = locations
        .into_iter()
        .filter_map(|p| p.canonicalize().ok().filter(|p| p.is_file()));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let candidates = candidates.chain(std::iter::once(PathBuf::from(name)));
    first_valid(candidates, validate_library).map(|library| (library, false))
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
        reason: first_failure.unwrap_or("library not found (set ORT_DYLIB_PATH)"),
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
        let system_library = PathBuf::from("kernel32.dll");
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
            "ONNX Runtime: candidates tried: 2; first failure: library load failed"
        );
    }
}
