//! Provider-independent contracts. No transport implementation or credentials.

pub mod core;
pub mod realtime;
pub mod tts;

pub use core::*;
