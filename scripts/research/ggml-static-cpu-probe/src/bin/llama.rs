//! Llama-only binary: links llama.cpp's ggml and nothing from whisper.
#[path = "../common.rs"]
mod common;
#[path = "../llama_run.rs"]
mod llama_run;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    llama_run::run(std::path::Path::new(&args[1]));
    println!("PEAK_WS_BYTES={}", common::peak_working_set());
}
