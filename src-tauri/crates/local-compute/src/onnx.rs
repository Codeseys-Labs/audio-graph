//! Process-wide native ONNX Runtime initialization. No model or library downloads.

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorDiagnostic, RuntimeOperation,
    RuntimeTransport,
};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

/// Private loader evidence; the public diagnostic intentionally excludes local paths.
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
}

impl fmt::Display for OnnxRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ONNX Runtime: {}; searched {:?}",
            self.reason, self.searched
        )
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
    /// directories. Never search the current working directory implicitly.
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
    // ort's loader returns ordinary errors for missing symbols/old versions;
    // it also asserts on a null C API pointer. Do not unwind into consumers.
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

fn resolve() -> Result<(PathBuf, bool), OnnxRuntimeError> {
    let override_path = std::env::var_os("ORT_DYLIB_PATH").map(PathBuf::from);
    if let Some(loaded) = loaded_path() {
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
fn loaded_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::{
        Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW},
        core::w,
    };
    // SAFETY: GetModuleHandleW borrows an existing process module; the native
    // import keeps it mapped. GetModuleFileNameW writes into a bounded buffer.
    let module = unsafe { GetModuleHandleW(w!("onnxruntime.dll")) }.ok()?;
    let mut buffer = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buffer) } as usize;
    (len > 0 && len < buffer.len())
        .then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])))
}

#[cfg(unix)]
fn loaded_path() -> Option<PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    // SAFETY: dlsym only looks up an existing symbol, dladdr identifies its
    // mapped object's filename, and the path is copied before returning.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"OrtGetApiBase".as_ptr());
        if symbol.is_null() {
            return None;
        }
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
fn loaded_path() -> Option<PathBuf> {
    None
}
