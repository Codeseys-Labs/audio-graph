# Two static ggml consumers in one Windows process (CPU probe)

Research only, for [#826](https://github.com/Codeseys-Labs/audio-graph/issues/826) / [#825](https://github.com/Codeseys-Labs/audio-graph/issues/825).
Not part of the app, CI, release, or any feature default. The Cargo project is detached from every
workspace (`[workspace]` in `Cargo.toml`); nothing here builds unless you run the commands below.

It links `llama-cpp-2` (LFM2-350M-Extract Q4_K_M) and `whisper-rs` (`ggml-tiny.en`) - the exact crate
versions and lockfile entries of `src-tauri` at `f23fac8d` - into three standalone executables:

| exe | links | ggml that answers |
| --- | --- | --- |
| `llama` | llama.cpp only | 0.13.1 |
| `whisper` | whisper.cpp only | 0.9.5 |
| `both` | both crates, forced crate order (see note) | 0.13.1 (llama's) for the whole process |

CPU only (`n_gpu_layers=0`, `use_gpu=false`, registry asserted to contain only CPU devices), 2 threads per
engine, greedy decoding, fixed prompt, fixed 3 s LibriSpeech fixture
(`src-tauri/fixtures/source_separation/audio/librispeech-6930-75918-0000-3s.wav`). No audio capture, network
inference, or credentials. The extraction prompt is compiled straight from `src-tauri/src/ontology.rs`.

**Link-order note.** The forced `extern crate` order in `src/bin/both.rs` reproduces the GGML selection observed in
the earlier *cached app test executable* (llama's ggml objects, whisper's own only for `whisper.obj`). It does not
prove that the production app's natural link selects the same GGML; that needs the final-app link map (#825).

## Reproduce (Windows x64, MSVC, Rust 1.95.0 via `rust-toolchain.toml`, CMake, LLVM/libclang for bindgen)

From this directory. `--work` (or `AG_PROBE_WORK`) defaults to `%TEMP%\ag-ggml-probe`; keep it short, cmake
native builds are MAX_PATH-sensitive.

```sh
python run.py fetch                       # downloads + verifies the two pinned models (~307 MB)
python run.py build --profile dev         # `cargo build --locked`                                    (mixed CRT)
python run.py build --profile dev-crt     # + `--config profile.dev.build-override.debug-assertions=false`
python run.py build --profile release     # `cargo build --locked --release`
python run.py imports  --profile release  # which CRT/STL DLLs each exe imports (needs llvm-readobj or dumpbin)
python run.py isolated --profile release  # llama.exe and whisper.exe, each alone
python run.py repro lw --profile release  # both.exe: llama then whisper in ONE process
python run.py repro wl --profile release  # both.exe: whisper then llama
python run.py repro par --profile release # both.exe: both engines overlapped on two threads
python run.py mitigation --profile release # isolated subprocesses: sequential, then concurrent
```

Runner-only regression checks: `python -m unittest test_run.py` (no native builds, models or network).

Model pins (revision-pinned URLs, from `src-tauri/src/models/pins.json`; size and SHA-256 are checked before every run):

| file | bytes | SHA-256 |
| --- | --- | --- |
| `lfm.gguf` (LFM2-350M-Extract-Q4_K_M) | 229,310,080 | `687a31c3e7864647aa181e1feb156e4e5da33978c174d7dbf0d289f6014a5621` |
| `tiny.bin` (ggml-tiny.en) | 77,704,715 | `921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f` |
| fixture WAV (in repo) | 96,078 | `8e27de5020bcf2ac5ce3a24968a4350d4b25c713c6e93967f1155e53d85cb55d` |

The harness starts children with a scrubbed environment (`SystemRoot`, `System32` on `PATH`, scratch
`TEMP`, `OMP_NUM_THREADS=2`) and `CREATE_NO_WINDOW`. It does not interact with native assertion dialogs;
an unresponsive child is terminated and reaped at the timeout. It records exit code, timeout, wall time,
peak working set, per-engine hashes, and a `completed` flag requiring exit 0 and complete nonempty
output for every expected engine. `isolated`, `repro`, and `mitigation` exit nonzero if any required
child fails or is incomplete; `mitigation` also exits nonzero on unequal output. Its parity field is
`null` when either side has an unsuccessful child, rather than comparing equally empty output.
Logs (`*.out`, `*.err`) stay in the work directory and contain local paths; do not paste them without scrubbing.

## Build variants

| variant | command | Rust code | native C/C++ and CRT linked |
| --- | --- | --- | --- |
| `dev` | `cargo build` | debug | `llama.exe`/`both.exe`: **`ucrtbased.dll` + `VCRUNTIME140D.dll`**; `whisper.exe`: release UCRT |
| `dev-crt` | `cargo build --config profile.dev.build-override.debug-assertions=false` | debug | release UCRT everywhere |
| `release` | `cargo build --release` | release | release UCRT everywhere |

`dev-crt` changes **only** how build scripts are compiled; it is the controlled single-variable rebuild. Every
object file in the llama native archives is `RuntimeLibrary=MD_DynamicRelease` in all three variants
(`llvm-readobj --coff-directives`); the debug CRT enters the link a different way, below.

## Results (Windows 11 x64, 16 logical cores, other work running; 3 repetitions where timed)

Single-engine runs, every variant: exit 0. LLaMA: 212 tokens/EOG, two byte-identical repeats, output hash
`253e30d4b8ca91e7`. Whisper: one segment `0:300` (10 ms units) `" Concord returned to its place amidst the
tent."`, hash `605d4c3c15175aa4`. Same hashes in every variant, every mode below that exits 0.

**Same process (`both.exe`), one run per cell**

| variant | `lw` (llama->whisper) | `wl` (whisper->llama) |
| --- | --- | --- |
| `dev` | llama completes (matching hash), whisper dies in model load: **`0x80000003`** at 8.5 s | **`0x80000003`** at 0.5 s, before any inference completes |
| `dev-crt` | exit 0, both engines match isolated hashes, 441 MiB peak | exit 0, same hashes, 441 MiB |
| `release` | exit 0, same hashes, 440 MiB | exit 0, same hashes, 441 MiB |

Overlapped on two threads of one process (`repro par`, three runs per variant): `dev` **`0x80000003`** 3/3
(0.7-0.95 s); `dev-crt` exit 0 3/3 (9.1-18.7 s, 586 MiB, same hashes); `release` exit 0 3/3 (10.1-11.3 s,
585 MiB, same hashes). Three runs of a 3 s clip and two threads each say nothing about races under load.

The earlier `dev` measurement observed a debug-CRT assertion dialog. It is preserved as historical
evidence, not an automated dialog-handling feature of the current runner:

```text
Debug Assertion Failed!
File: minkernel\crts\ucrt\src\appcrt\lowio\read.cpp
Line: 381
Expression: _osfile(fh) & FOPEN
```

The earlier native assertion measurements were taken before the runner's bounded cleanup changes.

**Why (observed, then inferred).** `llama-cpp-sys-2` 0.1.151 `build.rs` emits
`cargo:rustc-link-lib=dylib=msvcrtd` under `cfg!(debug_assertions)`, which is true when Cargo compiles the
*build script* with the dev profile's defaults. rustc then passes `msvcrtd.lib` ahead of `/defaultlib:msvcrt`, so
the linker binds every CRT import in the executable, including the `/MD` whisper.cpp objects, to
`ucrtbased.dll`, while `MSVCP140.dll` (release STL) in the same process keeps using `ucrtbase.dll`. Observed:
the `dev` `llama.exe`/`both.exe` import `ucrtbased.dll`/`VCRUNTIME140D.dll`; `whisper.exe` imports only the
release UCRT; the assertion is the debug UCRT rejecting a file descriptor it did not open; flipping only the
build-script flag (`dev-crt`) removes the debug CRT from all three executables and the failure with it.
**[INFERENCE]** the exact call chain (a descriptor created by the release runtime and read through the debug
one during whisper's model load); it was not stepped in a debugger.

The controlled standalone probe supports the debug-profile CRT mismatch explanation. Its release
variant did not exhibit that failure; this is not evidence about the final desktop release executable
or a guarantee that two GGML consumers can share a process.

**Mitigation baseline: two isolated subprocesses**, same two fixtures. Children exit 0 in every run; the
concurrent runs' per-engine output hashes equal the sequential runs' (`parity_concurrent_equals_sequential: true`
in 9/9 runs). Wall time, seconds, three repetitions each:

| variant | sequential (llama, then whisper) | concurrent (both started together) | llama alone / concurrent | whisper alone / concurrent | peak working set |
| --- | --- | --- | --- | --- | --- |
| `dev` | 9.8, 9.95, 10.4 | 8.21, 8.25, 8.26 | 8.05-8.75 / 8.21-8.26 | 1.58-1.65 / 1.64-1.71 | llama 572 MiB, whisper 227 MiB |
| `dev-crt` | 18.3, 19.5, 20.7 | 10.4, 10.4, 13.3 | 8.2-9.3 / 8.7-12.5 | 10.0-12.4 / 10.4-13.3 | llama 440 MiB, whisper 228 MiB |
| `release` | 18.1, 18.1, 20.3 | 10.4, 10.6, 12.5 | 8.0-10.1 / 8.8-10.7 | 9.8-10.2 / 10.4-12.4 | llama 440 MiB, whisper 227 MiB |

Concurrency barely slows either child in `dev` and costs up to ~50 % in the noisiest run elsewhere
(2 threads each on 16 logical cores). The sum of isolated concurrent child peaks (~668 MiB for
`dev-crt`/`release`) is an upper bound on their combined simultaneous working set, not a measured
combined peak. The same-process **overlapping** measurements were 586/585 MiB respectively; the
~441 MiB peak is for serial same-process runs. Timings are noisy (shared machine), not a benchmark.

**Side finding (observed, not root-caused upstream).** In `dev-crt` and `release`, the isolated `whisper.exe`
takes ~10 s instead of ~1.6 s: `whisper-rs-sys` 0.15.0 builds its ggml with no `/O2`
(`CMAKE_CXX_FLAGS_RELEASE` is replaced by `/utf-8 -nologo -MD -Brepro -W0`; the `ggml-cpu` compile command
has `/arch:AVX512` but no `/O2`), whereas the `dev` profile keeps it. In `both.exe` whisper runs on llama's
optimized ggml and takes ~0.49 s for the same output. The build flags are observed (no `CFLAGS` override
was set for these builds); the dev-versus-release timing gap is attributed to them but was not isolated further.
A build selecting Whisper's own release GGML objects could inherit the missing optimization;
whether the final app does so remains unverified (#825, #828).

## What this does and does not establish

- Establishes (Windows x64, CPU, these two crates/fixtures): same-process dual linking with the forced
  crate order runs both engines to completion in either order with outputs identical to the single-engine runs,
  provided the CRT is consistent; the earlier failure is the debug/release CRT mix from `llama-cpp-sys-2`'s
  `msvcrtd` link under dev-profile build scripts; isolated subprocesses give identical outputs concurrently.
- Reachability in the app (**[INFERENCE], app not run**): the app's own dev profile compiles `llama-cpp-sys-2`'s
  build script with debug assertions, so a Windows `cargo tauri dev` / `cargo test` binary linking both engines
  should bind the same debug CRT next to the release `MSVCP140.dll`, and the same assertion is expected to be
  reachable there. Release builds are not shown to be affected. The cached debug test PE from #825 imports
  `ucrtbased.dll`, consistent with this, but no app run was made.
- Does **not** establish: the final Tauri app link (its map/PE are not reproduced here); `natural` dependency
  order still fails (`cargo build --release --features natural-order --bin both`: 533 LNK2005, LNK1169) so the explicit
  order is load-bearing and fragile; whisper.cpp (ggml 0.9.5 sources) runs on llama's ggml 0.13.1 here without a
  visible problem for one 3 s clip, which is not an ABI guarantee; GPU backends; stress or long-running overlap;
  Linux (GNU ld archive-member and duplicate-symbol rules differ) or macOS (Metal, ld64): the CRT mix above is
  MSVC-specific and the link provenance on those targets is unmeasured.
