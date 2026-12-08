//! Whisper-only binary: links whisper.cpp's ggml and nothing from llama.
#[path = "../common.rs"]
mod common;
#[path = "../whisper_run.rs"]
mod whisper_run;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    whisper_run::run(
        std::path::Path::new(&args[1]),
        std::path::Path::new(&args[2]),
    );
    println!("PEAK_WS_BYTES={}", common::peak_working_set());
}
