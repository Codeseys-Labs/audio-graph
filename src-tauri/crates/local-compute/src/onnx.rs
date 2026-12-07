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
}

impl OnnxRuntimeError {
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
        write!(f, "ONNX Runtime: {}", self.reason)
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
    /// directories. The current working directory is never searched: a
    /// relative ORT_DYLIB_PATH is refused, and an empty one counts as unset.
    /// An explicit override must agree with an already loaded image.
    ///
    /// Both success and failure are process-lifetime decisions: changing the
    /// library or recovering from a failed initialization requires a restart.
    pub fn onnx() -> Result<&'static SharedOnnxRuntime, &'static OnnxRuntimeError> {
        ONNX.get_or_init(initialize).as_ref()
    }
}

fn initialize() -> Result<SharedOnnxRuntime, OnnxRuntimeError> {
    let (library, already_mapped) = resolve()?;
    let failure = |reason| OnnxRuntimeError {
        searched: vec![library.clone()],
        reason,
    };
    // rc.12 attempts to build an ORT status from the very API it is loading
    // on the loader's error paths, which can recursively enter the global
    // library Once. Preflight the image and hold it mapped through init_from
    // so missing/unloadable/ABI-incompatible inputs never reach that path.
    let _validated_library = validate_library(&library).map_err(failure)?;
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

fn validate_library(path: &Path) -> Result<libloading::Library, &'static str> {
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
        Ok(library)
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
        return Err(OnnxRuntimeError {
            searched: vec![path],
            reason: "ORT_DYLIB_PATH is not an absolute path",
        });
    }
    Ok(Some(path))
}

fn resolve() -> Result<(PathBuf, bool), OnnxRuntimeError> {
    let override_path = explicit_library()?;
    if let Some(loaded) = loaded_path()? {
        let resolved = loaded.canonicalize().map_err(|_| OnnxRuntimeError {
            searched: vec![loaded.clone()],
            reason: "loaded library has no resolvable absolute path",
        })?;
        if let Some(path) = override_path
            && path.canonicalize().ok().as_ref() != Some(&resolved)
        {
            return Err(OnnxRuntimeError {
                searched: vec![path, resolved],
                reason: "ORT_DYLIB_PATH differs from the already-loaded ONNX Runtime",
            });
        }
        return Ok((resolved, true));
    }
    if let Some(path) = override_path {
        return path
            .canonicalize()
            .ok()
            .filter(|p| p.is_file())
            .map(|p| (p, false))
            .ok_or_else(|| OnnxRuntimeError {
                searched: vec![path],
                reason: "ORT_DYLIB_PATH does not identify a library file",
            });
    }
    let name = format!(
        "{}onnxruntime{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mut searched = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        searched.push(dir.join(&name));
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
            searched.extend(
                std::env::split_paths(&paths)
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(&name)),
            );
        }
    }
    searched
        .iter()
        .find_map(|p| p.canonicalize().ok().filter(|p| p.is_file()))
        .map(|p| (p, false))
        .ok_or(OnnxRuntimeError {
            searched,
            reason: "library not found (set ORT_DYLIB_PATH)",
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
        return Err(OnnxRuntimeError {
            searched: vec!["onnxruntime.dll".into()],
            reason: "unable to identify the already-loaded ONNX Runtime path",
        });
    }
    Ok(Some(PathBuf::from(std::ffi::OsString::from_wide(
        &buffer[..len],
    ))))
}

#[cfg(unix)]
fn loaded_path() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: dlsym only looks up an existing symbol, dladdr identifies its
    // mapped object's filename, and the path is copied before returning.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"OrtGetApiBase".as_ptr());
        if symbol.is_null() {
            return Ok(None);
        }
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(symbol, &mut info) == 0 || info.dli_fname.is_null() {
            return Err(OnnxRuntimeError {
                searched: vec!["OrtGetApiBase".into()],
                reason: "unable to identify the already-loaded ONNX Runtime path",
            });
        }
        Ok(Some(PathBuf::from(std::ffi::OsStr::from_bytes(
            CStr::from_ptr(info.dli_fname).to_bytes(),
        ))))
    }
}

#[cfg(not(any(windows, unix)))]
fn loaded_path() -> Result<Option<PathBuf>, OnnxRuntimeError> {
    Ok(None)
}
