#![cfg(feature = "onnx-runtime")]

use audio_graph_ipc_contract::runtime_diagnostic::{RuntimeDiagnostic, RuntimeErrorCode};
use audio_graph_local_compute::LocalComputeRuntime;

// Run in separate test processes; the initialization result is process-lifetime.
#[test]
fn runtime_is_shared_by_two_callers() {
    if std::env::var_os("ORT_DYLIB_PATH").is_none() {
        return;
    }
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
    assert!(error.to_string().contains("searched"));
    assert!(std::ptr::eq(
        error,
        LocalComputeRuntime::onnx().unwrap_err()
    ));
}
