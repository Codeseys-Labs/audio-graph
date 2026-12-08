//! Both engines linked into one executable. argv: <lw|wl|par> <work dir> <wav>. `par` runs both engines
//! overlapped on two threads of the one process.
//!
//! The earlier cached app *test* executable selected llama's ggml objects. Declaring the crates
//! explicitly, whisper first and llama second in separate groups, reproduces
//! that selection here (this does not prove the production link selects the same ggml) (rustfmt sorts adjacent `extern crate` lines; keep the
//! blank line). With `--features natural-order` cargo's own order is used and
//! the MSVC link fails with LNK2005 duplicates.
#[cfg(not(feature = "natural-order"))]
extern crate whisper_rs;

#[cfg(not(feature = "natural-order"))]
extern crate llama_cpp_2;

#[path = "../common.rs"]
mod common;
#[path = "../llama_run.rs"]
mod llama_run;
#[path = "../whisper_run.rs"]
mod whisper_run;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let work = std::path::Path::new(&args[2]);
    let wav = std::path::Path::new(&args[3]);
    match args[1].as_str() {
        "lw" => {
            llama_run::run(work);
            whisper_run::run(work, wav);
        }
        "wl" => {
            whisper_run::run(work, wav);
            llama_run::run(work);
        }
        "par" => std::thread::scope(|s| {
            let l = s.spawn(|| llama_run::run(work));
            let w = s.spawn(|| whisper_run::run(work, wav));
            l.join().unwrap();
            w.join().unwrap();
        }),
        m => panic!("mode must be lw, wl or par, got {m}"),
    }
    println!("PEAK_WS_BYTES={}", common::peak_working_set());
}
