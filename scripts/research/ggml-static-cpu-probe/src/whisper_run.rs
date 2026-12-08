use crate::common::{inventory, read_wav};
use std::path::Path;
use std::time::Instant;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// ggml-tiny.en, CPU only, greedy, temperature 0, fixed 3 s fixture.
pub fn run(work: &Path, wav: &Path) {
    println!("WHISPER_BEGIN");
    let samples = read_wav(wav);
    assert_eq!(samples.len(), 48000);
    let t0 = Instant::now();
    let mut cp = WhisperContextParameters::default();
    cp.use_gpu(false);
    let ctx = WhisperContext::new_with_params(work.join("tiny.bin"), cp).unwrap();
    inventory();
    let mut state = ctx.create_state().unwrap();
    println!("WHISPER_LOAD_MS={}", t0.elapsed().as_millis());
    let t1 = Instant::now();
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_n_threads(2);
    params.set_language(Some("en"));
    params.set_temperature(0.0);
    params.set_temperature_inc(0.0);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_print_special(false);
    state.full(params, &samples).unwrap();
    assert!(state.full_n_segments() > 0);
    for i in 0..state.full_n_segments() {
        let s = state.get_segment(i).unwrap();
        println!(
            "WHISPER_SEGMENT={}:{}:{:?}",
            s.start_timestamp(),
            s.end_timestamp(),
            s.to_str().unwrap()
        );
    }
    println!("WHISPER_INFER_MS={}", t1.elapsed().as_millis());
    println!("WHISPER_END");
}
