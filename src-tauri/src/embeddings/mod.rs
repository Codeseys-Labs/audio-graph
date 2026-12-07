//! Semantic embedding adapters. No product dispatch or index storage yet.
pub mod route;

mod http;
pub use http::{EmbeddingHttpConfig, EmbeddingHttpProvider, EmbeddingPrefixes};
