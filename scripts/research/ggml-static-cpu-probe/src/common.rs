//! Shared helpers: ggml registry inventory, WAV parsing, timing, peak memory.
#![allow(dead_code)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::Path;

unsafe extern "C" {
    fn ggml_version() -> *const c_char;
    fn ggml_backend_dev_count() -> usize;
    fn ggml_backend_dev_get(i: usize) -> *mut c_void;
    fn ggml_backend_dev_name(d: *mut c_void) -> *const c_char;
    fn ggml_backend_dev_type(d: *mut c_void) -> c_int;
}

/// Print the GGML version and device registry visible to *this* binary and
/// assert every device is CPU (type 0). Which ggml copy answers depends on the
/// link: that is the point of the probe.
pub fn inventory() {
    unsafe {
        println!(
            "GGML_VERSION={}",
            CStr::from_ptr(ggml_version()).to_string_lossy()
        );
        let n = ggml_backend_dev_count();
        assert!(n > 0);
        for i in 0..n {
            let d = ggml_backend_dev_get(i);
            let name = CStr::from_ptr(ggml_backend_dev_name(d)).to_string_lossy();
            let ty = ggml_backend_dev_type(d);
            println!("DEVICE={name} TYPE={ty}");
            assert_eq!(ty, 0, "probe requires CPU-only registry");
        }
    }
}

/// 16 kHz mono 16-bit PCM WAV -> f32 samples. Walks RIFF chunks (the pinned
/// fixture carries a LIST chunk before `data`).
pub fn read_wav(path: &Path) -> Vec<f32> {
    let b = std::fs::read(path).unwrap();
    assert!(&b[0..4] == b"RIFF" && &b[8..12] == b"WAVE");
    let (mut at, mut fmt_ok) = (12, false);
    while at + 8 <= b.len() {
        let id = &b[at..at + 4];
        let len = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &b[at + 8..(at + 8 + len).min(b.len())];
        if id == b"fmt " {
            let tag = u16::from_le_bytes([body[0], body[1]]);
            let ch = u16::from_le_bytes([body[2], body[3]]);
            let hz = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes([body[14], body[15]]);
            assert_eq!((tag, ch, hz, bits), (1, 1, 16000, 16), "need 16 kHz mono s16");
            fmt_ok = true;
        } else if id == b"data" {
            assert!(fmt_ok);
            return body
                .chunks_exact(2)
                .map(|x| i16::from_le_bytes([x[0], x[1]]) as f32 / 32768.0)
                .collect();
        }
        at += 8 + len + (len & 1);
    }
    panic!("no data chunk");
}

#[cfg(windows)]
pub fn peak_working_set() -> u64 {
    #[repr(C)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        peak_ws: usize,
        _rest: [usize; 7],
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(p: isize, c: *mut Counters, cb: u32) -> i32;
    }
    unsafe {
        let mut c: Counters = std::mem::zeroed();
        c.cb = std::mem::size_of::<Counters>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
            c.peak_ws as u64
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
pub fn peak_working_set() -> u64 {
    0
}
