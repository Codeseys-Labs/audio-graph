#![cfg(feature = "onnx-runtime")]

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode};
use audio_graph_local_compute::LocalComputeRuntime;

// Run in separate test processes; the initialization result is process-lifetime.
#[test]
#[ignore = "requires a provisioned ONNX Runtime; CI runs this with --include-ignored"]
fn runtime_is_shared_by_two_callers() {
    let first = LocalComputeRuntime::onnx().unwrap();
    let second = std::thread::spawn(|| LocalComputeRuntime::onnx().unwrap())
        .join()
        .unwrap();
    assert!(std::ptr::eq(first, second));
    assert!(first.library_path().is_absolute());
    assert!(std::sync::Arc::ptr_eq(
        &ort::environment::Environment::current().unwrap(),
        &ort::environment::Environment::current().unwrap(),
    ));
}

#[test]
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[ignore = "requires ORT_DYLIB_PATH to identify a provisioned ONNX Runtime"]
fn implicit_search_reaches_the_provisioned_library() {
    if let Some(expected) = std::env::var_os("AG_TEST_EXPECTED_ORT") {
        let actual = LocalComputeRuntime::onnx().unwrap();
        assert!(same_file::is_same_file(actual.library_path(), expected).unwrap());
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let child = scratch.path().join(executable.file_name().unwrap());
    std::fs::copy(executable, &child).unwrap();
    let library = std::path::PathBuf::from(std::env::var_os("ORT_DYLIB_PATH").unwrap());
    let name = format!(
        "{}onnxruntime{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    std::fs::write(
        scratch.path().join(name),
        b"invalid executable-adjacent candidate",
    )
    .unwrap();
    let cwd = scratch.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    #[cfg(windows)]
    let var = "PATH";
    #[cfg(target_os = "linux")]
    let var = "LD_LIBRARY_PATH";
    #[cfg(target_os = "macos")]
    let var = "DYLD_FALLBACK_LIBRARY_PATH";
    let output = std::process::Command::new(child)
        .args([
            "--ignored",
            "--exact",
            "implicit_search_reaches_the_provisioned_library",
        ])
        .current_dir(cwd)
        .env_remove("ORT_DYLIB_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
        .env(var, library.parent().unwrap())
        .env("AG_TEST_EXPECTED_ORT", &library)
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

#[test]
#[ignore = "requires ORT_DYLIB_PATH to identify a provisioned ONNX Runtime"]
fn override_must_match_the_mapped_library() {
    if let Some(library) = std::env::var_os("AG_TEST_PRELOAD_ORT") {
        // SAFETY: the parent supplies the same verified runtime as the
        // two-caller test. Keep it mapped while discovery checks the override.
        #[cfg(unix)]
        let _library = unsafe {
            use libloading::os::unix::{Library, RTLD_GLOBAL, RTLD_NOW};
            Library::open(Some(library), RTLD_GLOBAL | RTLD_NOW).unwrap()
        };
        #[cfg(windows)]
        let _library = unsafe { libloading::Library::new(library).unwrap() };
        assert_eq!(
            LocalComputeRuntime::onnx().unwrap_err().reason(),
            "ORT_DYLIB_PATH differs from the already-loaded ONNX Runtime"
        );
        return;
    }
    let executable = std::env::current_exe().unwrap();
    let output = std::process::Command::new(&executable)
        .args([
            "--ignored",
            "--exact",
            "override_must_match_the_mapped_library",
        ])
        .env(
            "AG_TEST_PRELOAD_ORT",
            std::env::var_os("ORT_DYLIB_PATH").unwrap(),
        )
        .env("ORT_DYLIB_PATH", &executable)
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

#[test]
fn explicit_missing_runtime_is_typed() {
    if std::env::var_os("AG_TEST_MISSING_ORT").is_none() {
        let executable = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(&executable);
        child
            .args(["--exact", "explicit_missing_runtime_is_typed"])
            .env("AG_TEST_MISSING_ORT", "1");
        for path in [
            executable.with_extension("absent-onnx-runtime"),
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
        ] {
            let output = child.env("ORT_DYLIB_PATH", path).output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let error = LocalComputeRuntime::onnx().unwrap_err();
    let RuntimeDiagnostic::Runtime(diagnostic) = error.diagnostic() else {
        panic!("expected runtime diagnostic");
    };
    assert_eq!(diagnostic.code, RuntimeErrorCode::InvalidConfiguration);
    assert!(error.to_string().contains("ONNX Runtime"));
    // The file that was tried is kept as evidence and stays out of the text:
    // the text is the fixed reason and nothing else.
    assert!(!error.searched().is_empty());
    assert_eq!(
        error.to_string(),
        format!("ONNX Runtime: {}", error.reason())
    );
    assert!(std::ptr::eq(
        error,
        LocalComputeRuntime::onnx().unwrap_err()
    ));
}

/// Run `test` again in a child process whose `ORT_DYLIB_PATH` is `value`, so
/// its process-lifetime result is its own. The child sees `marker` set.
fn rerun_with_override(test: &str, marker: &str, value: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(marker, "1")
        .env("ORT_DYLIB_PATH", value)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_relative_override_is_refused() {
    if std::env::var_os("AG_TEST_RELATIVE_ORT").is_none() {
        // The name a user would copy from `ort`'s documentation. Resolved
        // against the working directory it could name a file put there by
        // someone else.
        let name = format!(
            "{}onnxruntime{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        rerun_with_override(
            "a_relative_override_is_refused",
            "AG_TEST_RELATIVE_ORT",
            &name,
        );
        return;
    }
    let error = LocalComputeRuntime::onnx().unwrap_err();
    assert_eq!(error.reason(), "ORT_DYLIB_PATH is not an absolute path");
}

#[test]
fn an_empty_override_counts_as_unset() {
    if std::env::var_os("AG_TEST_EMPTY_ORT").is_none() {
        rerun_with_override("an_empty_override_counts_as_unset", "AG_TEST_EMPTY_ORT", "");
        return;
    }
    // What the search then finds depends on the machine. Whatever it is, the
    // override is not what failed.
    if let Err(error) = LocalComputeRuntime::onnx() {
        assert!(
            !error.reason().starts_with("ORT_DYLIB_PATH"),
            "{}",
            error.reason()
        );
    }
}
