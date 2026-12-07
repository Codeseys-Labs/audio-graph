//! Streaming synthesis interface. Transport and playback belong to adapters.

use crate::{AuthorizedDispatch, CancellationToken, DataMovementReceipt, RuntimeDiagnostic};
use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsEncoding {
    #[default]
    Linear16,
    Mulaw,
    Alaw,
}

impl TtsEncoding {
    pub fn wire_name(&self) -> &'static str {
        match self {
            Self::Linear16 => "linear16",
            Self::Mulaw => "mulaw",
            Self::Alaw => "alaw",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsConfig {
    pub voice: String,
    pub sample_rate: u32,
    #[serde(default)]
    pub encoding: TtsEncoding,
    #[serde(default = "default_speed")]
    pub speed: f32,
}

fn default_speed() -> f32 {
    1.0
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            voice: "aura-asteria-en".to_owned(),
            sample_rate: 24_000,
            encoding: TtsEncoding::Linear16,
            speed: 1.0,
        }
    }
}

impl TtsConfig {
    pub fn with_clamped_speed(mut self) -> Self {
        if !self.speed.is_finite() {
            self.speed = 1.0;
        }
        self.speed = self.speed.clamp(0.7, 1.5);
        self
    }
}

#[derive(Debug, Clone)]
pub struct TtsSessionRequest {
    pub auth: AuthorizedDispatch,
    pub config: TtsConfig,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TtsEvent {
    AudioChunk {
        samples: Vec<i16>,
        sample_rate: u32,
    },
    Status(TtsStatus),
    /// A fatal event ends playback; warnings may share the same diagnostic code.
    Error {
        fatal: bool,
        diagnostic: RuntimeDiagnostic,
    },
}

impl std::fmt::Debug for TtsEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AudioChunk { sample_rate, .. } => f
                .debug_struct("AudioChunk")
                .field("sample_rate", sample_rate)
                .finish_non_exhaustive(),
            Self::Status(status) => f.debug_tuple("Status").field(status).finish(),
            Self::Error { fatal, diagnostic } => f
                .debug_struct("Error")
                .field("fatal", fatal)
                .field("diagnostic", diagnostic)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TtsStatus {
    Connected,
    Flushed { sequence: u64 },
    Cleared,
    Metadata,
    Disconnected,
    Reconnecting { attempt: u32, backoff_secs: u64 },
    Reconnected,
}

pub type TtsEventStream = Pin<Box<dyn Stream<Item = TtsEvent> + Send>>;

#[async_trait]
pub trait TtsSession: Send {
    fn speak(&self, text: &str) -> Result<(), RuntimeDiagnostic>;
    fn flush(&self) -> Result<(), RuntimeDiagnostic>;
    /// Queue barge-in synchronously, without waiting for transport or inference (<50ms).
    fn clear(&self) -> Result<(), RuntimeDiagnostic>;
    /// Initiate graceful shutdown without waiting.
    fn close(&self) -> Result<(), RuntimeDiagnostic>;
    /// Drain and close the session, returning content-free movement accounting.
    async fn finish(&mut self) -> Result<DataMovementReceipt, RuntimeDiagnostic>;
    fn take_events(&mut self) -> Option<TtsEventStream>;
}

#[async_trait]
pub trait TtsProvider: Send + Sync {
    async fn open_session(
        &self,
        req: TtsSessionRequest,
        cancel: CancellationToken,
    ) -> Result<Box<dyn TtsSession>, RuntimeDiagnostic>;
}
