---
status: proposed
date: 2026-12-07
---

# ADR-0059: Isolate dynamic GGML engines

## Context and Problem Statement

[#821](https://github.com/Codeseys-Labs/audio-graph/issues/821) blocks
[#713](https://github.com/Codeseys-Labs/audio-graph/issues/713) in the
[local acceleration epic #691](https://github.com/Codeseys-Labs/audio-graph/issues/691).
The desired dynamic CPU/Vulkan modules and optional CUDA pack cannot be
introduced by enabling a Cargo feature. The current `local-ml` build links
two static GGML archive families with different private ABI layouts; the
actual symbol-resolution/link map has not been audited for each target.
Two names in one executable do not establish independent native runtimes,
and a plugin API version is not an exact build identity. This evidence
uses master `3299d681` and published upstream sources observed on
2026-12-07, not a new dependency lock or a release build.

Preserve [ADR-0007](0007-feature-gate-local-ml.md)'s cloud-only and current
default paths, [ADR-0012](0012-turn-gated-incremental-prefill-llama-cpp.md)'s
persistent llama actor/context and the existing STT semantics. Unlike
[ADR-0058](0058-share-onnx-runtime.md), which has a qualified shared ONNX
Runtime API overlap, GGML does not have a demonstrated compatible native
runtime across the two locked consumers. The following proposal narrows the
in-process GGML assumption of the
[local inference design](../designs/local-hardware-accelerated-inference-2026-12-05.md)
for the dynamic runtime only; it does not replace the current static engines.

## Decision Drivers

- A wrong, missing or corrupt backend must fail before loading native code;
  CPU-only and cloud-only startup must not depend on GPU libraries or drivers.
- Exact native source, generated headers, compiler, target and options must
  agree across a core and its modules. A semver, SONAME or plugin API integer
  alone cannot establish that agreement.
- Local LLM model/context reuse, STT queue/timing and resource admission
  remain backend-owned. No network service, credentials or content egress.
- Independent engine upgrades, narrowly reviewable changes, and comparable
  evidence on Windows x64, Linux x64 and macOS take precedence over saving a
  duplicate core or eliminating an IPC boundary.

## Evidence

### Published versions, not assumed ABI compatibility

| Consumer | Locked Rust sys crate / GGML | Latest published Rust sys crate / vendored GGML | Latest tagged C++ release / vendored GGML |
| --- | --- | --- | --- |
| llama | `0.1.151` / `0.13.1` | `0.1.161` / `0.26.0` | [v1.1.1](https://github.com/ggml-org/llama.cpp/tree/1579b02545274244eb159d204218d8dfab37baf0) / `1.2.0` |
| Whisper | `0.15.0` / `0.9.5` (whisper.cpp 1.8.3) | `0.15.0` / `0.9.5` | [v1.9.6](https://github.com/ggml-org/whisper.cpp/tree/96ec4d9823e9d0211944172da35f9f29134af990) / `1.0.0` |
| transcribe (candidate; not a dependency) | — | `0.6.0` / `1.1.0` | [v0.6.0](https://github.com/handy-computer/transcribe.cpp/tree/fcdf11ce393741db1bf7a84c9d3b6d74c6684866) / `1.1.0` |
| Standalone GGML | — | — | [v1.2.0](https://github.com/ggml-org/ggml/tree/4b326040f9303c302abf1ab9703261be2286b167) |

Crates.io version endpoints and archive SHA-256 checksums were checked for
`llama-cpp-2`, `llama-cpp-sys-2` 0.1.161 (crate VCS
`e7af607ebd5ec2932709ef918c17cca2f9b0fce4`), `whisper-rs` 0.16.0,
`whisper-rs-sys` 0.15.0 (VCS `7558e1b72f54f2f22a53589afb77e65681834c36`),
and `transcribe-cpp` / `transcribe-cpp-sys` 0.6.0 (VCS
`fcdf11ce393741db1bf7a84c9d3b6d74c6684866`). Source versions come from
`ggml/CMakeLists.txt` in those exact archives; C++ release versions come
from the pinned release commits. The latest llama release and standalone
GGML 1.2.0 have byte-identical `CMakeLists.txt`, `ggml.h`,
`ggml-backend.h`, and private `ggml-backend-impl.h`; this is a promising
candidate source pin, not proof their entire builds are identical.

On Windows x64, compiled and ran an independent C++17 header probe per
source (`g++` 12.2.0, same compiler/architecture, no plugins loaded):

| Source | Plugin API | `sizeof(buffer_type_i)` | `sizeof(buffer_i)` | `offsetof(cpy_tensor)` | `sizeof(backend_i)` | `offsetof(cpy_tensor_async)` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Locked llama 0.13.1 (prior #713 probe; subset) | 2 | — | 88 | 64 | 128 | 48 |
| Locked/current Whisper Rust 0.9.5 | 2 | 48 | 72 | 48 | 112 | 32 |
| Current llama Rust 0.26.0 | 3 | 64 | 88 | 64 | 128 | 48 |
| Current transcribe Rust 1.1.0 | 3 | 64 | 112 | 64 | 128 | 48 |
| Whisper C++ release 1.0.0 | 3 | 64 | 112 | 64 | 128 | 48 |
| Standalone 1.2.0 (also latest llama release header) | 3 | 64 | 112 | 64 | 128 | 48 |

For example, transcribe's API-3 buffer table adds `set_tensor_n`,
`get_tensor_n`, `cpy_tensor_n` after the existing callbacks; current llama
Rust's API-3 table has no such fields. Equal layouts in the last three rows
are not evidence of identical types, semantics or source: their private
headers have distinct SHA-256 values (prefixes `229b91576b13`,
`7693def12dcc`, `559808cf0ebe`). The same plugin must never be tried against
another row just because the integer matches.

Primary sources: private headers in
[locked llama](https://docs.rs/crate/llama-cpp-sys-2/0.1.151/source/llama.cpp/ggml/src/ggml-backend-impl.h),
[current llama](https://docs.rs/crate/llama-cpp-sys-2/0.1.161/source/llama.cpp/ggml/src/ggml-backend-impl.h),
[Whisper Rust](https://docs.rs/crate/whisper-rs-sys/0.15.0/source/whisper.cpp/ggml/src/ggml-backend-impl.h),
[Whisper release](https://github.com/ggml-org/whisper.cpp/blob/96ec4d9823e9d0211944172da35f9f29134af990/ggml/src/ggml-backend-impl.h),
[transcribe](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/ggml/src/ggml-backend-impl.h), and
[standalone](https://github.com/ggml-org/ggml/blob/4b326040f9303c302abf1ab9703261be2286b167/src/ggml-backend-impl.h).

### Source and build contracts

- Both C++ engines support a `find_package(ggml REQUIRED)` seam
  ([llama release](https://github.com/ggml-org/llama.cpp/blob/1579b02545274244eb159d204218d8dfab37baf0/CMakeLists.txt),
  [Whisper release](https://github.com/ggml-org/whisper.cpp/blob/96ec4d9823e9d0211944172da35f9f29134af990/CMakeLists.txt)).
  A single exact source is therefore worth reconsidering, but **not** by
  exchanging binaries. `g++ -std=c++17 -fsyntax-only -DWHISPER_VERSION=\"probe\"`
  with the Whisper include/src directories and only the designated GGML
  `include` directory returned exit 0 for `src/whisper.cpp` from locked
  Whisper 1.8.3 against its own 0.9.5, locked llama 0.13.1, current llama
  Rust 0.26.0 and standalone 1.2.0 headers, and from release Whisper 1.9.6
  against its own 1.0.0 and standalone 1.2.0 headers. These six source-only
  checks neither link nor exercise the model, other translation units or
  generated Rust bindings.
- [Current llama sys 0.1.161](https://docs.rs/crate/llama-cpp-sys-2/0.1.161/source/Cargo.toml)
  now exposes `system-ggml` / `system-ggml-static`, and its
  [build script](https://docs.rs/crate/llama-cpp-sys-2/0.1.161/source/build.rs)
  publishes `DEP_LLAMA_GGML_CMAKE_DIR` for a vendored build. This is progress,
  not turnkey sharing: bindgen still includes its vendored headers (lines
  551–555); the system path unconditionally emits link directives for
  `ggml`, `ggml-base`, and `ggml-cpu` (1471–1475), while dynamic-all-variants
  uses variant-specific modules. Audit actual CMake package selections and
  bindings, not just enabling both features. Dynamic mode still defines an
  absolute build-output backend directory, and Vulkan has explicit Rust link
  directives. The latest sys crate is not the latest upstream C++ release.
- [Whisper sys 0.15.0 build script](https://docs.rs/crate/whisper-rs-sys/0.15.0/source/build.rs)
  still builds static and emits static dependencies on whisper, ggml,
  ggml-base, ggml-cpu and configured accelerators. `GGML_BACKEND_DL` requires
  shared libraries. `WHISPER_USE_SYSTEM_GGML` exists in CMake, but no
  corresponding Cargo feature or dynamic link path (aside from its special
  SYCL mode). An engine or binding change and correct generated headers are
  needed even for a per-engine dynamic build. In particular the Whisper
  model path's `make_buft_list` assumes a CPU device before dereferencing
  its registry; preflight CPU before invoking Whisper.
- [Transcribe sys 0.6.0](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/Cargo.toml)
  has real `dynamic-backends` → `shared`, with a native build manifest,
  x86 CPU variant builds and runtime artifact directories
  ([build script](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/bindings/rust/sys/build.rs)).
  It still builds its own GGML (`add_subdirectory(ggml)` in
  [CMake](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/CMakeLists.txt)).
  Its newer C API has package-relative default and explicit directory init,
  and `transcribe_init_backends_ex` can set a CPU-only mask before registry
  creation. The mask always includes CPU-family backends and can be narrowed
  by environment. `transcribe_init_backends` still calls
  `ggml_backend_load_all_from_path`, whose external-path hook is active when
  allowed by the filter; neither directory scanning nor the mask verifies
  exact module bytes. See [header](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/include/transcribe.h),
  [initialization](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/src/transcribe.cpp),
  [registry](https://docs.rs/crate/transcribe-cpp-sys/0.6.0/source/ggml/src/ggml-backend-reg.cpp).
  Keep it in [#313](https://github.com/Codeseys-Labs/audio-graph/issues/313)'s
  ASR bake-off: model support, streaming timestamps/revisions, accuracy,
  latency, lifecycle and content-policy parity need separate evidence. It is
  not a drop-in fix for the native ABI conflict.
- Current llama's
  [registry](https://docs.rs/crate/llama-cpp-sys-2/0.1.161/source/llama.cpp/ggml/src/ggml-backend-reg.cpp)
  still reads `GGML_BACKEND_PATH` after explicit-directory scanning and
  searches its build directory, executable directory and CWD on implicit
  scan. [`llama_backend_init` and capability queries](https://docs.rs/crate/llama-cpp-sys-2/0.1.161/source/llama.cpp/src/llama.cpp)
  scan implicitly when the registry is empty. The point of a verified
  explicit-file loader is to make this path impossible, including if load
  fails. `ggml_backend_load(path)` returns a registry handle but does not
  validate an artifact identity, and a Windows absolute `LoadLibraryW` path
  does not constrain transitive dependency resolution by itself.

## Considered Options

1. **One exact-source GGML core in the app.** Pin the complete source (e.g.
   locked llama 0.13.1 or a coordinated upgrade to standalone 1.2.0), build
   it once, regenerate both FFI bindings against its headers, build both
   engines against that exact installed CMake package, and use a reviewed
   exact-file loader. Benefits: one registry/core, simpler resource inventory,
   no IPC overhead. Source checks above support feasibility, but there is
   currently no demonstrated full Rust/CMake build, import closure, or dual
   model run. Requires a maintained Whisper binding/link change, coordinated
   requalification for every engine upgrade, process-global backend state,
   and explicit handling of mandatory core startup imports. A native abort
   still kills the desktop session.
2. **Per-engine persistent native workers, one pinned source and module set
   per worker.** Each child sees exactly one ABI, independent registry and
   model lifecycle. The desktop does not eagerly import the dynamic native
   cores; a native abort becomes a bounded local-engine error rather than
   terminating the app (ADR-0012 records an actual uncatchable llama.cpp
   SIGABRT). Costs: separate core artifacts, IPC, process supervision,
   memory accounting and packaging changes. Whisper still needs the
   binding/link change, but does not have to follow llama's GGML upgrades.
   The CPU substrate probe establishes single-core explicit loading and
   execution in separate processes; it does not compare worker IPC with
   a shared exact-source core or demonstrate two cores in one process.
3. **Two independently pinned, symbol-namespaced cores in the app.**
   Preserve independent engine upgrades and avoid IPC by giving each
   native core and its modules genuinely separate exported/imported
   symbols, registries, dependencies and generated bindings. Renaming
   library files or using platform-specific local loader visibility alone
   does not establish that isolation. A full symbol namespace/build and
   link-map audit could establish feasibility, but none was performed
   here; it would need maintenance across both upstreams and every target
   and would not contain a native abort. Reconsider only with demonstrated
   dual-model execution, symbol isolation and measured IPC advantage.
4. **Keep today's static engines and defer dynamic GGML entirely.** Avoids
   introducing a new dynamic-plugin ABI, packaging or IPC migration. It
   does not resolve the existing overlapping static archive symbols;
   which definitions are present/used in the shipped image is unverified
   and may vary by linker and target. Retains baked-in accelerator
   dependencies and cannot satisfy #713's optional module pack. This is
   the shipping posture until the replacement is qualified; audit the
   current link map and dual-consumer baseline rather than claim it safe.

## Decision Outcome

Propose **option 2**, preserving option 4 as the shipping default until the
qualification gates below pass. This is a containment and maintenance
decision, not a measured performance comparison. Upstream llama/Whisper/
GGML/transcribe source headers have converged on some API-3 layouts; the
published Rust crates lag and equal layouts alone do not prove equal
builds. Revisit option 1 if maintained bindings can build both engines
against one exact pin without a long-lived coupled fork, with identical
approved artifacts, clean startup and two concurrent model fixtures.
Revisit option 3 only with a proven per-target symbol namespace.
Do not substitute library-name renaming, static-link symbol ordering,
`RTLD_LOCAL`, API version checks, DLL search-path overrides or a
user-supplied module path for either qualification.

A worker is a dedicated long-lived local executable, launched lazily by the
Rust backend for an admitted engine/profile. It is not a service on a
network socket and does not own capture, policy, credentials, downloads,
model selection or graph writes. Use inherited anonymous pipes or an
app-owned equivalent with bounded framed requests, explicit protocol and
build identity, request IDs, cancellation, and bounded queues/timeouts.
One llama worker retains its model/context on its actor, with existing
per-call isolation and priority; one Whisper worker retains its native
context and consumes source-timed PCM across the existing STT queue seam.
The parent owns resource reservations until unload or confirmed process
exit, handles EOF/crash as a typed failure, and does not silently select
another profile. No content or model path in worker diagnostics, no
inherited credentials; prove policy and zero-egress boundaries separately.

### Inventory and admission boundary

Today [`llm/engine.rs`](../../src-tauri/src/llm/engine.rs) enumerates llama
GPU devices before `ggml_admit`; [`speech/mod.rs`](../../src-tauri/src/speech/mod.rs)
enumerates Whisper GPU-only ordinals. [`settings/compute.rs`](../../src-tauri/src/settings/compute.rs)
maps these different binding-local indices into an `ExecutionProfile` and
`ResidentLease`. The [local compute doctor](../../src-tauri/src/commands/local_compute.rs)
projects from OS inventory and compiled capabilities; its prediction is
not proof of native registration or placement.

Keep OS driver/adapter inventory and scheduling in the parent. After an
approved manifest preflight, the host admits a bounded probe/bootstrap
reservation before launching a content-free worker with only the allowed
backend modules. The worker enumerates its own registered devices and
returns a typed capability report keyed by protocol/engine/build and
worker-generation identity: backend kind, binding-local device ordinal,
stable physical adapter identity where verifiable, device type and
capabilities. It never receives audio, prompts, credentials or a model
before the parent selects a profile and reserves model resources. Parent
admission correlates the report with OS inventory and settings; an
unverified physical identity is not permission to satisfy an explicit
adapter pin. Native ordinal values are scoped to the reporting worker,
never reused across engines or generations. The worker must validate the
selected device against the same inventory before loading, report actual
model placement/offload, and fail with a typed diagnostic on mismatch.
Release the probe reservation on teardown or confirmed worker exit.

The doctor must distinguish predicted/eligible, probed/registered and
actual loaded placement, including absent or stale reports. Cache only
validated reports keyed by verified build, worker generation and hardware
inventory; invalidate on process exit or inventory change. Passive status
polls never launch an unapproved worker or load a model; explicit local
probe/admission refreshes the report. Preserve the scheduler's existing
preference order, memory and thread accounting, and the absence of silent
profile fallback. No host GGML import solely to enumerate devices.

### Supervision and cancellation boundary

The existing actor ownership is the starting point, not an implemented
process supervisor. Each worker has a parent-owned control channel and
OS containment/liveness mechanism. Only the intended pipe handles/descriptors
and a minimized environment cross launch. On Windows qualify a Job Object
with kill-on-close and assignment before worker execution; on Linux qualify
parent-death notification with the race between spawn and registration
closed, plus process-group cleanup; on macOS qualify an independent
control-channel EOF/liveness watchdog able to terminate a worker even when
the inference thread is blocked. No detached descendants. These are pilot
requirements, not evidence that existing code implements them.

Cancellation names a request, attempts cooperative native cancellation,
and acknowledges only after the call has stopped and no later result can
escape the request fence. If the engine cannot stop within the declared
deadline, the supervisor terminates and reaps the entire worker
containment group, invalidates its generation and returns a typed
cancel/timeout/crash status; all outstanding work is resolved exactly once.
Reservations remain charged until native unload/teardown is confirmed or
the process has exited, including on parent shutdown. Reopen only after
that fence; no orphaned native worker or stale model handle.

Before launch/open, resolve a fixed app-owned resource root and exact
engine/target/build ID from trusted manifest data, never from environment,
CWD, server response or arbitrary input. Verify the expected inventory,
file hashes and identity of core, module and non-system transitive
libraries before native loading, with protected immutable publication
(no writable race between validation and mapping). A missing/wrong core
must not be loaded. Enforce the platform's dependency search boundary and
verify actual loaded-image identities. Load only approved absolute plugin
files with `ggml_backend_load`, check the CPU registry and device, and
only then call native consumer init; on failure stop the worker before any
implicit discovery. Review/patch any remaining implicit registry paths so
an empty registry cannot trigger scans. Keep modules mapped as long as
contexts/devices exist; use process exit for full cleanup. No arbitrary
library `PATH`, `LD_LIBRARY_PATH`, `DYLD_*`, `GGML_BACKEND_PATH` or CWD
lookup; environment sanitization is an additional guard, not the native
loader contract.

### Contained CPU substrate probe (Windows x64; observed, not a shipped worker)

Separate scratch directories from the two exact locked sys archives
(`llama-cpp-sys-2 0.1.151`, SHA-256
`23c676b02f8f2bdd9d7df7bcca0bd176b27964440998e7aa31c6fe32552964d0`,
`whisper-rs-sys 0.15.0`, SHA-256
`6986c0fe081241d391f09b9a071fbcbb59720c3563628c3c829057cf69f2a56f`;
crates.io checksum-verified). CMake 4.2.3, Visual Studio 18 2026 x64,
Release, MSBuild 18.11.1. Configured the **engine roots** with
`-DBUILD_SHARED_LIBS=ON -DGGML_BACKEND_DL=ON -DGGML_CPU_ALL_VARIANTS=OFF
-DGGML_NATIVE=OFF -DGGML_SSE42=OFF -DGGML_AVX=OFF -DGGML_AVX2=OFF
-DGGML_BMI2=OFF -DGGML_FMA=OFF -DGGML_F16C=OFF -DGGML_OPENMP=OFF
-DGGML_VULKAN=OFF -DGGML_CUDA=OFF -DGGML_METAL=OFF -DGGML_BLAS=OFF
-DGGML_BUILD_TESTS=OFF -DGGML_BUILD_EXAMPLES=OFF` and disabled the engine
apps/tools/common/server/examples/tests/CURL. The stripped crate archives
cannot configure GGML as standalone (`ggml.pc.in` missing); the llama root
also needs `LLAMA_BUILD_APP=OFF`. Both corrected native configurations
returned 0. Both `cmake --build <build> --config Release --target ggml
 ggml-cpu --parallel 2` returned 0. No engine library/model or Rust desktop
build was performed.

Actual binaries and PE imports (`objdump -p`) for these bounded builds:

| Core/module | llama source bytes / SHA-256 | Whisper source bytes / SHA-256 |
| --- | --- | --- |
| `ggml-base.dll` | 652800 / `cc58c1d4783807ee7f1d48404f7441a678251f8c3bcab86b02466bae53448dfb` | 551936 / `741b60dcd3e5d1c970faa3a1ae7571f89273b7bfa796a1de623fa1cd716ec67e` |
| `ggml.dll` | 67584 / `3432e5f5707ef3bb3f1f14ab92b7b6cfca5e52fbbbbeb05b71d3e58ffab5aefc` | 68096 / `1420fc378032f5b917121868b1cf390d2ee0d547bd142678d9c86fb34246474f` |
| `ggml-cpu.dll` | 777216 / `79e78e9bd82f5e62c35e4cf05f6a35c881ddca6c228fdd9dd55b556e9169afce` | 672256 / `43fc935ad78bb4cd08ec2fabee1c9282207185814201013c43be0c480a873012` |

Both cores and both CPU modules import `ggml-base.dll` (the base itself
has no engine imports); all three import system/CRT dependencies:
`KERNEL32`, `MSVCP140`, `VCRUNTIME140`, `VCRUNTIME140_1`, UCRT API sets;
CPU modules additionally import `ADVAPI32`. No CUDA or Vulkan imports in
these six PE import tables. These are build observations, not a portable
release manifest or reproducible binary hashes.

Six independent Python 3.10 x64 child subprocesses exercised the exact
public C API using `ctypes`. For each engine, copied its three built files
into a temporary approved directory; placed the other engine's files in
CWD and set `GGML_BACKEND_PATH` to its CPU DLL as a decoy. The scratch
program compared the expected three SHA-256 values before any native
call; on positive cases set `SetDefaultDllDirectories` to system32 only,
preloaded the approved base and registry by absolute paths with
`LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`, asserted
neither was previously mapped, then called **only** `ggml_backend_load`
with the approved CPU file. Checked 0 → 1 registries and devices, CPU
registry name and CPU device init, allocated a GGML graph (F32 scalars
2 and 3, `ggml_add`, `ggml_backend_graph_compute`, read back 5), and freed
buffer/context/backend. Checked the actual mapped paths of all three DLLs
via `GetModuleHandleW`/`GetModuleFileNameW`. The wrong-build test replaced
only the approved CPU module with the other engine's real API-2 CPU DLL;
no incompatible DLL was ever executed.

| Cases (each engine separately) | Result |
| --- | --- |
| Approved files, decoy CWD and `GGML_BACKEND_PATH` | exit 0, `CPU registry=1 devices=1 result=5 mapped=approved` |
| Expected CPU DLL missing, decoy still present | exit 20, `missing:ggml-cpu.dll` before mapping |
| CPU DLL wrong exact build, same API version | exit 21, `wrong-build:ggml-cpu.dll` before mapping |

This establishes that both locked GGML sources can build and execute an
ABI-matched dynamic baseline CPU module in separate processes without
implicit discovery for these calls. It does **not** establish a secure
production loader (the scratch directories were controlled; no concurrent
mutation or signed package tested), actual llama/Whisper inference, old
CPU hardware, default or cloud-only app startup, or GPU capability. The
scratch code did not touch user models, content, credentials, release
workflows or product configuration.

### Platform inventory and qualification gates

| Target | Required core and module inventory to verify | Evidence still required |
| --- | --- | --- |
| Windows x64 | Per worker `llama.dll` (possibly `llama-common`, `llama-common-base` for current default features) or `whisper.dll`, `ggml.dll`, `ggml-base.dll`, approved CPU module(s), MSVC/UCRT runtime. No optional GPU import in worker/core. Explicit Win32 scoped DLL resolution (absolute files and approved dependency directory/system32); inspect normal and delay imports. | Actual engine imports, native/Rust binding build, clean-machine load without SDKs or GPU loader/driver; generic CPU variant. Only core/module PE imports and scalar graph proven here. |
| Linux x64 | Per worker versioned engine/ggml/base `.so` and SONAME links, CPU `.so` modules. Inspect `DT_NEEDED`, RPATH/RUNPATH (`$ORIGIN` relative to approved resources), GLIBC/GLIBCXX baseline, dependencies, actual mapped images. | Build and run on distro baseline; sanitized launch environment, no discovery outside manifest; deb/AppImage startup and offline tests. No Linux build/run observed. |
| macOS arm64/x64 | Per architecture engine/core `.dylib` with correct install names, `@loader_path`/controlled `@rpath`, CPU modules `.so` (GGML module naming on Darwin), actual arch slices, signing and notarization; preserve embedded Metal path until replacement proven. | Per-target build and run, `otool -L`, loaded-image audit, Gatekeeper/hardened-runtime tests and correct executable/resource layout. No macOS build/run observed. |

Native target linkage follows the two locked `ggml/src/CMakeLists.txt`
files ([llama](https://docs.rs/crate/llama-cpp-sys-2/0.1.151/source/llama.cpp/ggml/src/CMakeLists.txt),
[Whisper](https://docs.rs/crate/whisper-rs-sys/0.15.0/source/whisper.cpp/ggml/src/CMakeLists.txt));
platform loader rules: [Windows DLL search](https://learn.microsoft.com/en-us/windows/win32/dlls/dynamic-link-library-search-order),
[Windows SetDefaultDllDirectories](https://learn.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-setdefaultdlldirectories),
[Linux ld.so](https://man7.org/linux/man-pages/man8/ld.so.8.html),
[Apple run-path dependent libraries](https://developer.apple.com/library/archive/documentation/DeveloperTools/Conceptual/DynamicLibraries/100-Articles/RunpathDependentLibraries.html).
The [release workflow](../../.github/workflows/release.yml) currently ships
Windows NSIS plus a raw standalone EXE, Linux AppImage/deb plus a raw
standalone ELF, and a universal macOS DMG/`.app.tar.gz`. The
[release artifact inventory](../../scripts/release-artifacts.mjs) expects
those specific deliverables; [`tauri.conf.json`](../../src-tauri/tauri.conf.json)
has no sidecar or GGML resource path. A multi-file dynamic worker runtime
does not fit the existing raw single-file contract. Preserve those static
standalone assets until a separate packaging decision explicitly chooses
worker-backed bundles and/or a versioned portable archive (or a verified
single-file distribution mechanism). A standalone without the approved
pack must continue the existing supported mode or diagnose unavailability,
not secretly download or discover a native library.

For macOS, qualify either universal helper binaries and matching native
slices or explicitly architecture-specific approved resources within the
universal app; include helpers and native libraries in signing, notarization
and the artifact inventory. Linux/Windows bundles need the same exact
engine/target/build resource contract and complete transitive closure as
their portable counterpart. Test install/uninstall, upgrade/rollback and
offline launch with missing optional packs; no packaging or workflow
changes are authorized by this proposed ADR. ARM64 CPU variant/OS
qualification is separate; do not extrapolate x64 outcomes.

Bounded next pilot, opt-in scratch/dev composition only:

1. Pin both engine source archives plus toolchain, build options, generated
   bindings and exact artifact manifests. Audit current static link maps
   and symbol provenance on each target and run the existing dual-engine
   baseline; do not infer which GGML copy wins from Cargo order. Implement
   the explicit loader, worker protocol and bounded probe admission in
   isolated dev executables; verify actual imports and absence of eager
   engine/optional backends in the host. Test missing core, missing CPU,
   wrong build, corrupt file, unexpected dependency, invalid identity,
   decoy CWD/environment, and failure before native init; prove mapped
   image paths. Verify typed device inventory, binding ordinal/physical
   adapter mapping, explicit pin refusal, re-probe on restart and stale
   report rejection. No fallback scanning. Repeat on the three target
   families above, using a generic CPU floor; variants only after proving
   selection on appropriate hardware.
2. Use small hash-pinned public/synthetic fixtures: the existing
   `AG_LLM_TEST_MODEL` LFM2 extraction fixture plus fixed prompt/seed and
   tiny Whisper model plus known 16 kHz WAV. No live audio or credentials.
   Force CPU (`n_gpu_layers=0`, Whisper `use_gpu=false`), verify registered
   CPU and actual placement, compare expected deterministic extraction and
   transcript against existing paths. Run both workers concurrently, reuse
   llama context across calls, check PCM timing/order, cancellation,
   unload, crash/EOF, and reservation lifetime. Inject worker abort,
   native hang, cancel during model load/inference, parent abrupt exit
   and restart; prove bounded termination/reaping, no orphan or descendant
   process, no late replies and no premature reservation release on each
   target. Verify actual placement, no other registry/module and no
   network access. This is the missing **consumer** proof.
3. Test host startup with neither worker pack, cloud-only feature build and
   unchanged default build; unavailable local lane reports the expected
   diagnostic and never starts the unapproved worker. Run existing model
   lifecycle and scheduler tests plus independent review. Record CPU
   bootstrap/load/IPC time and resident memory relative to static baseline.
   No default feature flip, release/CI edits or installer changes as part
   of #821.
4. #713 owns the remaining packaging/acceleration gates. First verify
   installed CPU-only and Vulkan-capable targets on actual hardware and
   clean machines without SDKs, optional GPU drivers or backend modules.
   Then qualify a signed, hash-pinned, atomic optional CUDA 13 pack per
   engine/build/target, with exact toolkit, SM list, driver floor and
   transitive dependency closure. NVML major >=580 is necessary, not proof
   of registration, placement or execution. Test missing/old driver,
   corrupt/absent dependencies, and real offload on supported hardware;
   sign/notarize the artifacts and measure startup and bundle size. Until
   those gates pass, do not advertise or ship dynamic GPU acceleration.

### Consequences

- Positive: independent pinned native ABI and lifecycle per worker, with
  native failures contained from the desktop process and no coordinated
  engine upgrade solely to align GGML. Worker absence can be diagnosed
  without a mandatory native import in the desktop.
- Negative: process/IPC latency, native artifact duplication, worker
  supervision and resources/signing/distribution; measure latencies and
  memory in the bounded pilot. The broader in-process consolidation remains
  unchanged for static engines and non-GGML consumers.
- Neutral: still proposed. No runtime selectability, default feature, model
  catalog, release or CI change. #821 remains open for actual consumer and
  startup qualification; #713 remains open for GPU and packaging evidence.
