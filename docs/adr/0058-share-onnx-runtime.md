---
status: accepted
date: 2026-12-07
---

# ADR-0058: Share ONNX Runtime

## Context and Problem Statement

Laya and Sortformer use the Rust `ort` wrapper; sherpa-onnx supplies
streaming ASR and clustering diarization through its C API. The legacy
native linkage forced an XOR between the diarization features. This
decision supersedes only that clause of [ADR-0017](0017-unbounded-speaker-diarization.md),
not its algorithms or routing behavior. See #712 and the
[local inference design](../designs/local-hardware-accelerated-inference-2026-12-05.md).

## Decision Drivers

- One mapped native runtime for the optional engines.
- Preserve existing model behavior, CPU/default builds and zero-egress
  local-compute.
- Avoid maintaining a patched native library or adding a downloader.

## Considered Options

- Keep the static sherpa and Sortformer link modes and isolate incompatible
  engines in separate processes. This preserves self-contained binaries
  but retains the feature conflict or requires a new IPC boundary.
- Use the published shared sherpa library and dynamically load the same
  ONNX Runtime through `ort`. This retains the existing integrations and
  removes duplicate runtime linkage, but adds native deployment requirements.

## Decision Outcome

Choose the shared library. Cargo pins `ort = 2.0.0-rc.12` (API 24) once;
parakeet-rs 0.3.6 forwards `load-dynamic` without its default static mode.
sherpa-onnx 1.13.4's `shared` mode links both its C API and ONNX Runtime.
Its upstream CMake inputs pin 1.27.0 on Windows x64, Linux x64 and macOS
arm64/x64. The same release supplies the older C API 24 required by
`ort`; do not substitute 1.24.4 into a sherpa build, which requires API 27.

`LocalComputeRuntime::onnx()` adopts the existing native image if linked
sherpa already caused the OS to map it. Otherwise it resolves an explicit
`ORT_DYLIB_PATH`, the executable's directory or absolute entries of the
platform library search environment. An explicit override is authoritative.
During implicit discovery, validate each existing file in order and take
the first compatible image. Use absolute system directories for the final
Linux and macOS lookups (see README). A bare name delegates the choice to
ELF runpaths or dyld before validation can run. Exclude the working
directory, including directory aliases, from the search-environment and
system entries, and reject relative mapped-image names. The executable's
directory is exempt, because an app started from its own folder has it as
the working directory. On macOS, an empty or relative dyld entry, or one
naming the working directory, disables the entire implicit search because
dyld can redirect absolute requests using the library's versioned filename.
An exhausted search reports the count, first failure if present, and
the `ORT_DYLIB_PATH` remedy. `ORT_DYLIB_PATH` must be absolute: a
relative value is refused, because it would be resolved against the working
directory, and an empty value counts as unset. It commits the Rust ORT
environment with telemetry disabled, once per process, caching success or a
typed failure. A conflicting explicit path is refused rather than loading a
second image. The error keeps the searched paths as private evidence;
neither the public IPC diagnostic nor the error's text exposes paths or
native error prose.
Sherpa constructors also pass through the guard before their first model
call; any build with sherpa requires the native C API 27, even if Laya and
Sortformer are not compiled.
The loader validates the native image and C API before calling
`ort::init_from`: rc.12's error construction itself calls the ORT API,
which can deadlock on a failed dynamic-library initialization.

### Consequences

- **Positive:** Laya and Sortformer share one Rust ORT initialization and
  can compose with sherpa's shared library.
- **Negative:** Optional native builds require a compatible library before
  running. Sherpa's native import is eager: absent/unloadable sherpa or ORT
  libraries can prevent process startup before Rust can emit diagnostics.
  A typed missing-library error is available for lazy Rust-only consumers,
  not for failures in the OS executable loader. Laya reports it to the
  frontend; diarization lanes and the clustering readiness probe write it
  to the log. Showing these failures in the UI is tracked in #799.
- **Negative:** Runtime provisioning, signing, accelerator library profiles,
  and clean-machine distribution remain #324; no app-side downloader is
  introduced and these feature builds remain opt-in.
- **Neutral:** This is not a change to models, clustering, streaming
  behavior, or product selectability. A build with both diarization
  engines chooses clustering when its models are on disk and otherwise a
  ready Sortformer; builds with one engine choose as before.

## More Information

- [Development build instructions](../../README.md#optional-onnx-engines).
- Upstream sources: [sherpa 1.13.4 CMake inputs](https://github.com/k2-fsa/sherpa-onnx/tree/v1.13.4/cmake),
  [sherpa-onnx-sys 1.13.4 build script](https://docs.rs/crate/sherpa-onnx-sys/1.13.4/source/build.rs),
  [parakeet-rs 0.3.6 manifest](https://docs.rs/crate/parakeet-rs/0.3.6/source/Cargo.toml),
  [ort 2.0.0-rc.12 loader](https://docs.rs/crate/ort/2.0.0-rc.12/source/src/lib.rs).
