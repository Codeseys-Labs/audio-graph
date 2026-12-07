# Silero VAD / tract compatibility and resource probe

Issue: [#704](https://github.com/Codeseys-Labs/audio-graph/issues/704). Baseline: `ac51c620`.

## Result

Silero VAD v6.3 **runs correctly** on tract-onnx 0.23.11 (default features disabled), on Windows x64/MSVC with Rust 1.96.0. Inference allocates per active frame both in `Tensor::from_shape` in our adapter and internally in tract. The model runs inline on the local ASR accumulator thread or the live diarization worker, not in the capture callback. The linear-algebra dependency uses native build tooling.

| Check | Observed | Target |
|---|---:|---:|
| Maximum absolute probability difference (20 consecutive frames) | < 0.000001 | Numerical parity |
| Warm model execution, 1,000 frames | 0.0974 ms/frame | < 0.5 ms/frame |
| Rust global allocator calls inside reused tract runner | 96/frame (min = max = 96) | 0/frame |
| Process working set before loading | 4,751,360 bytes | — |
| Process working set after warm execution | 13,574,144 bytes | < 10 MB |
| Incremental working set | 8,822,784 bytes | < 10 MB |

Working set includes executable pages, the fixture, model, and runtime scratch. The increment is the measured overhead in this standalone process, not a bound on RSS in the application. A repeat measured 0.1050 ms/frame and the same allocation count. Model inference ran on the calling CPU thread; the probe dependency tree had no Rayon, networking, TLS, Tauri or ORT dependency. No GPU or audio device was used.

## Pin and provenance

- [Silero v6.3](https://github.com/snakers4/silero-vad/tree/63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01), commit `63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01`.
- [16 kHz opset 15 asset](https://raw.githubusercontent.com/snakers4/silero-vad/63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01/src/silero_vad/data/silero_vad_16k_op15.onnx), 1,250,932 bytes, SHA-256 `59892301a48e373121ff29ef512598b4e5ff7ebba1a461e05d490fb3c21b354b`.
- [MIT license](https://github.com/snakers4/silero-vad/blob/63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01/LICENSE), copyright 2020-present Silero Team.
- [Upstream inference wrapper](https://github.com/snakers4/silero-vad/blob/63d4a2a7bfce8cd9bb39ed8fa0afcb5236d73e01/src/silero_vad/utils_vad.py): 512 new samples plus 64 previous samples, recurrent state `[2, 1, 128]`, scalar `i64` sample-rate input. Use the returned state and the last 64 samples of the input for the next frame.
- [tract-onnx 0.23.11](https://docs.rs/crate/tract-onnx/0.23.11) (MIT OR Apache-2.0), using the 16 kHz-specific graph; only this release/model pair was tested.

## Reference values

Fixture: `src-tauri/fixtures/source_separation/audio/librispeech-1320-122617-0022-3s.wav`, mono 16 kHz PCM16. Normalize samples by dividing by 32768. Initial recurrent state and context are zeros. Reference computed using Python ONNX Runtime 1.23.2 (`CPUExecutionProvider`) outside the app; it is not an application dependency.

| Frame | ORT probability | tract probability |
|---:|---:|---:|
| 0 | 0.08451709 | 0.08451706 |
| 1 | 0.05652577 | 0.056525797 |
| 2 | 0.07536104 | 0.07536119 |
| 3 | 0.10424688 | 0.104246885 |
| 4 | 0.38995951 | 0.3899597 |
| 5 | 0.32440633 | 0.3244064 |
| 6 | 0.70259941 | 0.7025995 |
| 7 | 0.99470496 | 0.9947049 |
| 8 | 0.98101985 | 0.9810199 |
| 9 | 0.98685759 | 0.9868576 |
| 10 | 0.99770260 | 0.9977026 |
| 11 | 0.99868214 | 0.99868214 |
| 12 | 0.99949884 | 0.99949884 |
| 13 | 0.99973071 | 0.9997307 |
| 14 | 0.99989831 | 0.9998983 |
| 15 | 0.99989140 | 0.9998914 |
| 16 | 0.99965572 | 0.9996557 |
| 17 | 0.99978471 | 0.9997847 |
| 18 | 0.99966240 | 0.9996624 |
| 19 | 0.99964505 | 0.99964505 |

## Reproduction

Use an isolated Cargo binary outside the workspace, with `tract-onnx = { version = "=0.23.11", default-features = false }`. Download the pinned model as `silero.onnx` and extract the fixture's PCM payload as `pcm.bin` using Python's standard `wave` module. Build in release mode.

The core probe (the measurement used a counting wrapper around `std::alloc::System`; count only calls during `runner.run`, after constructing its inputs):

```rust
use tract_onnx::prelude::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
struct Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn main() -> TractResult<()> {
    let model = tract_onnx::onnx().model_for_path("silero.onnx")?
        .with_input_fact(0, f32::fact([1, 576]).into())?
        .with_input_fact(1, f32::fact([2, 1, 128]).into())?
        .with_input_fact(2, i64::fact([0usize; 0]).into())?
        .into_optimized()?.into_runnable()?;
    let mut state: TValue = Tensor::zero::<f32>(&[2, 1, 128])?.into();
    let pcm = std::fs::read("pcm.bin")?;
    let samples: Vec<f32> = pcm.chunks_exact(2)
        .map(|x| i16::from_le_bytes([x[0], x[1]]) as f32 / 32768.)
        .collect();
    let mut input = [0f32; 576];
    for frame in samples.chunks_exact(512).take(20) {
        input[64..].copy_from_slice(frame);
        let out = model.run(tvec!(
            Tensor::from_shape(&[1, 576], &input)?.into(),
            state, tensor0(16000i64).into()
        ))?;
        println!("{}", out[0].to_plain_array_view::<f32>()?.iter().next().unwrap());
        state = out[1].clone();
        input.copy_within(512..576, 0);
    }
    let mut runner = model.spawn()?;
    let frame: TValue = Tensor::from_shape(&[1, 576], &input)?.into();
    let sr: TValue = tensor0(16000i64).into();
    for _ in 0..50 {
        state = runner.run(tvec!(frame.clone(), state, sr.clone()))?[1].clone();
    }
    let mut min = usize::MAX;
    let mut max = 0;
    let mut sum = 0;
    let mut elapsed = std::time::Duration::ZERO;
    for _ in 0..1000 {
        let inputs = tvec!(frame.clone(), state, sr.clone());
        let before = ALLOCS.load(Relaxed);
        let start = std::time::Instant::now();
        let out = runner.run(inputs)?;
        elapsed += start.elapsed();
        let n = ALLOCS.load(Relaxed) - before;
        min = min.min(n);
        max = max.max(n);
        sum += n;
        state = out[1].clone();
    }
    println!("allocations/frame min={min} max={max} mean={}, ms/frame={}",
        sum as f64 / 1000., elapsed.as_secs_f64());
    Ok(())
}
```

## Constraints and next decision

- Even a pre-spawned `SimpleState` and reusable input survived 50 warmup runs but made 96 allocation calls on every measured inference. [The tract plan implementation](https://docs.rs/crate/tract-core/0.23.11/source/src/plan.rs) reuses operator state but does not provide a caller-owned output arena; [the optimized matrix multiply](https://docs.rs/crate/tract-core/0.23.11/source/src/ops/matmul/optimized.rs) allocates an output tensor inside evaluation. Moving this work to a non-realtime inference worker can keep audio handoff allocation-free but does not make active-frame inference allocation-free.
- [tract-linalg 0.23.11's build script](https://docs.rs/crate/tract-linalg/0.23.11/source/build.rs) uses `cc`, the MSVC assembler/linker tools on Windows, and optional C SVE kernels on AArch64. The build dependency is unconditional and there is no Cargo feature to disable all these native build paths. This is distinct from linking ORT or a C++ inference runtime; neither was used here.
- If the requirements mean **allocation-free audio handoff, allocations allowed in the inference worker**, and **no new C++ inference runtime, native tract kernels acceptable**, the demonstrated pin is a viable candidate. Otherwise a tract runtime change or a revised backend choice is required. No alternate runtime is authorized by #704.

The production integration uses this pin and the existing model downloader, and falls back to fixed-window local ASR or energy-only diarization when Silero is unavailable. No model binary is checked in. The remaining tract deviations are reported against #704 rather than claiming literal zero allocations inside inference or zero native build tooling.
