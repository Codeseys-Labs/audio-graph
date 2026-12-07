//! Audio playback subsystem (Wave B / audio-graph-8d75 / ADR-0004 consumer).
//!
//! Plays PCM from a [`crate::tts::TtsEvent::AudioChunk`] stream out the
//! user's selected output device. Supports cancel (barge-in) within ~50 ms.
//!
//! ## Architecture
//!
//! ```text
//!  TtsProvider events → producer task → ringbuf::Producer → cpal callback → device
//!                                          ▲                  │
//!                                          │                  ▼ AtomicBool cancel
//!                                          └── push samples
//! ```
//!
//! - **`cpal::Stream`** is `!Send` on Windows (WASAPI/COM affinity). It
//!   lives on a **dedicated `std::thread`** — never in `tauri::State`,
//!   never inside a `tokio::spawn` task.
//! - **Communication** with the audio thread is via `crossbeam_channel`
//!   commands (`OpenStream`, `StopStream`).
//! - **Sample plumbing** producer→callback uses a per-stream
//!   [`ringbuf::HeapRb<i16>`] (SPSC, lock-free). The producer side lives
//!   on `AudioPlayer` behind an `Arc<Mutex<...>>`; the consumer side moves
//!   into the cpal callback closure on the audio thread.
//! - **Resampling** happens producer-side, before samples enter the ring
//!   buffer. The cpal callback only drains device-rate mono samples, handles
//!   cancel/silence, and converts to the host sample format.
//! - **Cancel/barge-in** is an `Arc<AtomicBool>`. When set, the callback
//!   drains the ring buffer and emits silence. Audible cut-off is bounded
//!   by one callback period (~10–20 ms typical).
//!
//! Opens queue on the single worker in submission order. Each caller's
//! two-second deadline includes its queue wait. Stop and barge-in revoke
//! all unsettled opens. Resume only unmutes an already published stream.
//!
//! The worker checks permission immediately before calling play. Revocation
//! can race that call. The ring stays private and empty until publication,
//! so a revoked stream gets no application samples and is dropped on the worker.
//! CPAL can also start callbacks during construction. A late stream can run
//! silently until its handle is returned and dropped. If the driver never
//! returns, playback stays unavailable for the rest of the process. New opens
//! receive retryable Busy for 30 seconds after revocation. After that, opens
//! report an unresponsive driver and recommend restarting the application.
//! If the driver eventually returns, the same worker can accept opens again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
};
use audioadapter_buffers::direct::SequentialSlice;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, BuildStreamError, DefaultStreamConfigError, DeviceNameError, PlayStreamError,
    SampleFormat, StreamConfig, StreamError,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rubato::{
    Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::audio::pcm::pcm_s16_to_f32_sample;

#[cfg(test)]
pub(crate) mod tests;

/// Public shape of an audio output device, exposed to the frontend so users
/// can pick one in settings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OutputDevice {
    /// Stable name returned by cpal. Use as the lookup key when the user
    /// picks a device.
    pub name: String,
    /// `true` if this device is the default for the host. Exactly one
    /// device is marked default so the UI can surface it as such.
    pub is_default: bool,
}

/// PCM stream parameters the playback subsystem expects from a producer.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackConfig {
    /// Source sample rate of the i16 LE samples being pushed (e.g. 24_000
    /// for Deepgram Aura linear16 at default settings).
    pub source_sample_rate: u32,
    /// Channel count of the source. The MVP requires 1 (mono); the device
    /// callback duplicates to stereo on N-channel devices.
    pub source_channels: u16,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            source_sample_rate: 24_000,
            source_channels: 1,
        }
    }
}

/// Closed failures from native audio playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlaybackError {
    #[error("no default output device")]
    NoDefaultDevice,
    #[error("requested output device not found")]
    DeviceNotFound,
    #[error("output device is no longer available")]
    DeviceUnavailable,
    #[error("output device format is unsupported")]
    NoSupportedFormat,
    #[error("invalid playback configuration")]
    InvalidConfiguration,
    #[error("playback stream build failed")]
    BuildStream,
    #[error("playback stream start failed")]
    PlayStream,
    #[error("playback stream failed")]
    Stream,
    #[error("playback resampling failed")]
    Resampler,
    #[error("playback open timed out")]
    Timeout,
    #[error("another playback open is in progress")]
    Busy,
    #[error("playback driver is unresponsive")]
    DriverUnresponsive,
    #[error("playback open was cancelled")]
    Cancelled,
    #[error("playback open panicked")]
    OpenPanicked,
    #[error("audio thread is not running")]
    ThreadDead,
}

impl PlaybackError {
    pub fn to_runtime_diagnostic(self, operation: RuntimeOperation) -> RuntimeDiagnostic {
        let context =
            RuntimeDiagnosticContext::new(operation).with_transport(RuntimeTransport::Native);
        match self {
            Self::Timeout | Self::Busy => RuntimeErrorDiagnostic::new(
                if self == Self::Timeout {
                    RuntimeErrorCode::Timeout
                } else {
                    RuntimeErrorCode::CapacityExhausted
                },
                true,
                RuntimeSafeRecoveryAction::RetryAfterDelay,
                context,
            )
            .into(),
            Self::DriverUnresponsive => RuntimeErrorDiagnostic::new(
                RuntimeErrorCode::ProviderUnavailable,
                false,
                RuntimeSafeRecoveryAction::RestartApplication,
                context,
            )
            .into(),
            Self::Cancelled => RuntimeErrorDiagnostic::new(
                RuntimeErrorCode::Cancelled,
                false,
                RuntimeSafeRecoveryAction::None,
                context,
            )
            .into(),
            Self::NoDefaultDevice | Self::DeviceUnavailable => RuntimeErrorDiagnostic::new(
                RuntimeErrorCode::ProviderUnavailable,
                true,
                RuntimeSafeRecoveryAction::Retry,
                context,
            )
            .into(),
            Self::DeviceNotFound | Self::NoSupportedFormat | Self::InvalidConfiguration => {
                RuntimeErrorDiagnostic::invalid_configuration(context).into()
            }
            Self::BuildStream
            | Self::PlayStream
            | Self::Stream
            | Self::Resampler
            | Self::OpenPanicked
            | Self::ThreadDead => RuntimeDiagnostic::internal(context),
        }
    }
}

impl From<DefaultStreamConfigError> for PlaybackError {
    fn from(error: DefaultStreamConfigError) -> Self {
        match error {
            DefaultStreamConfigError::DeviceNotAvailable => Self::DeviceUnavailable,
            DefaultStreamConfigError::StreamTypeNotSupported => Self::NoSupportedFormat,
            _ => Self::BuildStream,
        }
    }
}

impl From<BuildStreamError> for PlaybackError {
    fn from(error: BuildStreamError) -> Self {
        match error {
            BuildStreamError::DeviceNotAvailable => Self::DeviceUnavailable,
            BuildStreamError::StreamConfigNotSupported => Self::NoSupportedFormat,
            _ => Self::BuildStream,
        }
    }
}

impl From<PlayStreamError> for PlaybackError {
    fn from(error: PlayStreamError) -> Self {
        match error {
            PlayStreamError::DeviceNotAvailable => Self::DeviceUnavailable,
            _ => Self::PlayStream,
        }
    }
}

fn log_stream_error(error: StreamError, operation: RuntimeOperation) {
    let error = match error {
        StreamError::BufferUnderrun => return,
        StreamError::DeviceNotAvailable => PlaybackError::DeviceUnavailable,
        _ => PlaybackError::Stream,
    };
    log::warn!(
        "cpal stream error: {}",
        error.to_runtime_diagnostic(operation)
    );
}

/// Default ring-buffer capacity in samples (mono i16). 192 000 ≈ 4 s of
/// 48 kHz, enough headroom for a slightly bursty producer without making
/// cancel-latency worse than ~20 ms (drain-on-cancel happens within one
/// callback period).
const DEFAULT_CAPACITY: usize = 192_000;

/// Dropping the caller's wait revokes that request, including on unwind.
struct OpenWaiter {
    attempt: Weak<OpenAttempt>,
    rx: Receiver<Result<(), PlaybackError>>,
    deadline: Instant,
}

impl OpenWaiter {
    fn wait(self) -> Result<(), PlaybackError> {
        // Only the queued command or worker owns the reply sender. A worker
        // that disappears before replying is distinguishable from a slow driver.
        match self.rx.recv_deadline(self.deadline) {
            Ok(result) => result,
            Err(RecvTimeoutError::Disconnected) => Err(PlaybackError::ThreadDead),
            Err(RecvTimeoutError::Timeout) => {
                // If publication won the race, its reply is already in the channel.
                if let Some(attempt) = self.attempt.upgrade() {
                    attempt.revoke();
                }
                self.rx.try_recv().unwrap_or(Err(PlaybackError::ThreadDead))
            }
        }
    }
}

impl Drop for OpenWaiter {
    fn drop(&mut self) {
        if let Some(attempt) = self.attempt.upgrade() {
            attempt.revoke();
        }
    }
}

/// Commands sent from any thread to the dedicated audio thread.
enum AudioCommand {
    Shutdown,
    /// Open / re-open the output stream against this device.
    /// `device_name = None` means "use the host default".
    OpenStream {
        device_name: Option<String>,
        config: PlaybackConfig,
        operation: RuntimeOperation,
        capacity: usize,
        attempt: Arc<OpenAttempt>,
    },
    StopStream,
    #[cfg(test)]
    Idle(Sender<()>),
}

const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
const REVOKED_WORKER_GRACE: Duration = Duration::from_secs(30);

struct OpenAttempt {
    deadline: Instant,
    phase: Mutex<OpenPhase>,
    on_worker: AtomicBool,
}

enum OpenPhase {
    Preparing(Sender<Result<(), PlaybackError>>),
    // The caller has its error. The device worker still owns cleanup.
    Revoked(Instant),
    Finished,
}

impl OpenAttempt {
    fn revoke(&self) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if let OpenPhase::Preparing(reply) = &*phase {
            let now = Instant::now();
            let reason = if now >= self.deadline {
                PlaybackError::Timeout
            } else {
                PlaybackError::Cancelled
            };
            let _ = reply.send(Err(reason));
            *phase = OpenPhase::Revoked(now);
        }
    }

    fn may_start(&self) -> bool {
        let phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        matches!(*phase, OpenPhase::Preparing(_)) && Instant::now() < self.deadline
    }

    // Only the worker finishes an admitted request. Publishing the producer
    // and answering success share the same critical section as revocation.
    // No driver call or driver destructor may run under this lock.
    fn finish(
        &self,
        now: impl FnOnce() -> Instant,
        publish: impl FnOnce() -> Result<(), PlaybackError>,
    ) {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if let OpenPhase::Preparing(reply) = &*phase {
            let now = now();
            if now >= self.deadline {
                let _ = reply.send(Err(PlaybackError::Timeout));
                *phase = OpenPhase::Revoked(now);
            } else {
                let _ = reply.send(publish());
                *phase = OpenPhase::Finished;
            }
        }
        // For an attempt already on the worker, revocation keeps admission
        // busy through stream destruction. A revoked queued attempt is skipped.
    }

    fn admission_error(&self, now: Instant) -> Option<PlaybackError> {
        if !self.on_worker.load(Ordering::Acquire) {
            return None;
        }
        let phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        let OpenPhase::Revoked(since) = *phase else {
            return None;
        };
        Some(
            if now.saturating_duration_since(since) >= REVOKED_WORKER_GRACE {
                PlaybackError::DriverUnresponsive
            } else {
                PlaybackError::Busy
            },
        )
    }
}

/// Output-device list helper. Read-only; safe to call from any thread.
///
/// First entry (if any) is the host's default device.
//
// `DeviceTrait::name()` is deprecated in cpal 0.17 in favour of
// `description()`/`id()`, but device selection elsewhere (set_output_device)
// matches on this exact name string. Keep `name()` until the whole
// device-identity path migrates to the new `id()` API together.
#[allow(deprecated)]
pub fn list_output_devices() -> Vec<OutputDevice> {
    let host = cpal::default_host();
    let default_name = host
        .default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();
    match host.output_devices() {
        Ok(iter) => iter
            .filter_map(|d| d.name().ok())
            .map(|name| {
                let is_default = name == default_name;
                OutputDevice { name, is_default }
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Handle exposed via `tauri::State`. Cheaply cloneable.
#[derive(Clone)]
pub struct AudioPlayer {
    cmd_tx: Arc<Sender<AudioCommand>>,
    openings: Arc<Mutex<Vec<Weak<OpenAttempt>>>>,
    /// Producer side of the active ring buffer. Replaced on each
    /// `open_*` so each stream gets its own SPSC pair (mirrors what the
    /// audio thread is reading from).
    producer: Arc<std::sync::Mutex<Option<PlaybackProducer>>>,
    /// Set to `true` to cancel in-flight audio. Audio thread observes
    /// every callback (~10 ms).
    cancel: Arc<AtomicBool>,
    capacity: usize,
}

impl AudioPlayer {
    /// Spawn the audio thread but do NOT open a stream. Producers can call
    /// `push_samples` but the bytes are dropped (no producer registered)
    /// until `open_default`/`open_named` succeeds.
    pub fn new() -> Self {
        let (player, cmd_rx) = Self::channel(DEFAULT_CAPACITY);
        let producer = player.producer.clone();
        let cancel = player.cancel.clone();
        // A weak sender allows the last player to close the request channel.
        let shutdown = Arc::downgrade(&player.cmd_tx);
        crate::worker_group::process_workers()
            .spawn_service(
                "audio-player",
                move || {
                    audio_thread_main(cmd_rx, producer, cancel, build_stream, |stream| {
                        stream.play().map_err(Into::into)
                    })
                },
                move || {
                    if let Some(tx) = shutdown.upgrade() {
                        let _ = tx.send(AudioCommand::Shutdown);
                    }
                },
            )
            .expect("audio thread spawn");
        player
    }

    #[cfg(test)]
    fn with_capacity<S>(
        capacity: usize,
        build: impl FnMut(
            Option<String>,
            PlaybackConfig,
            RuntimeOperation,
            HeapCons<i16>,
            Arc<AtomicBool>,
        ) -> Result<BuiltPlaybackStream<S>, PlaybackError>
        + Send
        + 'static,
        play: impl FnMut(&S) -> Result<(), PlaybackError> + Send + 'static,
    ) -> (Self, std::thread::JoinHandle<()>) {
        let (player, cmd_rx) = Self::channel(capacity);
        let producer = player.producer.clone();
        let cancel = player.cancel.clone();
        let worker = std::thread::Builder::new()
            .name("audio-player".into())
            .spawn(move || audio_thread_main(cmd_rx, producer, cancel, build, play))
            .expect("audio thread spawn");
        (player, worker)
    }

    fn channel(capacity: usize) -> (Self, Receiver<AudioCommand>) {
        let (cmd_tx, rx) = unbounded();
        (
            Self {
                cmd_tx: Arc::new(cmd_tx),
                openings: Arc::default(),
                producer: Arc::default(),
                cancel: Arc::default(),
                capacity,
            },
            rx,
        )
    }

    /// Open the host's default output device with the given source config.
    pub fn open_default(&self, config: PlaybackConfig) -> Result<(), PlaybackError> {
        self.open_default_for(config, RuntimeOperation::ProviderRequest)
    }

    /// Open the default device and associate subsequent diagnostics with its caller.
    pub(crate) fn open_default_for(
        &self,
        config: PlaybackConfig,
        operation: RuntimeOperation,
    ) -> Result<(), PlaybackError> {
        self.open_inner(None, config, operation)
    }

    /// Open a specific device by name (as listed by [`list_output_devices`]).
    pub fn open_named(&self, name: String, config: PlaybackConfig) -> Result<(), PlaybackError> {
        self.open_inner(Some(name), config, RuntimeOperation::ProviderRequest)
    }

    fn open_inner(
        &self,
        device_name: Option<String>,
        config: PlaybackConfig,
        operation: RuntimeOperation,
    ) -> Result<(), PlaybackError> {
        self.enqueue_open(device_name, config, operation, Instant::now(), OPEN_TIMEOUT)?
            .wait()
    }

    fn enqueue_open(
        &self,
        device_name: Option<String>,
        config: PlaybackConfig,
        operation: RuntimeOperation,
        submitted: Instant,
        timeout: Duration,
    ) -> Result<OpenWaiter, PlaybackError> {
        validate_playback_config(config)?;
        let (reply, rx) = bounded(1);
        let deadline = submitted + timeout;
        let attempt = Arc::new(OpenAttempt {
            deadline,
            phase: Mutex::new(OpenPhase::Preparing(reply)),
            on_worker: AtomicBool::new(false),
        });
        let waiter = OpenWaiter {
            attempt: Arc::downgrade(&attempt),
            rx,
            deadline,
        };
        {
            let mut openings = self.openings.lock().unwrap_or_else(|p| p.into_inner());
            openings.retain(|entry| entry.strong_count() != 0);
            if let Some(error) = openings
                .iter()
                .filter_map(Weak::upgrade)
                .find_map(|open| open.admission_error(submitted))
            {
                return Err(error);
            }
            openings.push(waiter.attempt.clone());
            self.cmd_tx
                .send(AudioCommand::OpenStream {
                    device_name,
                    config,
                    operation,
                    capacity: self.capacity,
                    attempt,
                })
                .map_err(|_| PlaybackError::ThreadDead)?;
        }
        Ok(waiter)
    }

    /// Stop the active stream and revoke all unsettled opens.
    pub fn stop(&self) -> Result<(), PlaybackError> {
        let mut producer = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        let openings = self.openings.lock().unwrap_or_else(|p| p.into_inner());
        for attempt in openings.iter().filter_map(Weak::upgrade) {
            attempt.revoke();
        }
        *producer = None;
        self.cmd_tx
            .send(AudioCommand::StopStream)
            .map_err(|_| PlaybackError::ThreadDead)
    }

    /// Push source-rate mono samples into the active playback stream. Returns
    /// the number of device-rate mono samples written to the ring buffer.
    /// Returns 0 if no stream is open or cancel is set.
    pub fn push_samples(&self, samples: &[i16]) -> usize {
        if self.cancel.load(Ordering::SeqCst) {
            return 0;
        }
        let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        match slot.as_mut() {
            None => 0,
            Some(producer) => producer.push_source_samples(samples),
        }
    }

    /// Flush producer-side resampler state into the active ring buffer.
    /// Returns the number of device-rate mono samples queued.
    pub fn flush_samples(&self) -> usize {
        if self.cancel.load(Ordering::SeqCst) {
            let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(producer) = slot.as_mut() {
                producer.reset();
            }
            return 0;
        }
        let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        match slot.as_mut() {
            None => 0,
            Some(producer) => producer.flush(),
        }
    }

    /// Set the cancel flag. Audio thread will drain the buffer + emit
    /// silence until [`Self::resume`] is called.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let mut slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        {
            let openings = self.openings.lock().unwrap_or_else(|p| p.into_inner());
            for attempt in openings.iter().filter_map(Weak::upgrade) {
                attempt.revoke();
            }
            // An open which published while we were acquiring the slot may
            // have reset the callback flag.
            self.cancel.store(true, Ordering::SeqCst);
        }
        if let Some(producer) = slot.as_mut() {
            producer.reset();
        }
    }

    /// Clear the cancel flag.
    pub fn resume(&self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    /// Whether the cancel flag is currently set (barge-in / flush in effect).
    /// Diagnostic accessor — lets the converse runtime + tests observe that a
    /// `StopPlayback` action actually tripped cancellation without reaching
    /// into the private flag.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Free samples available in the active ring buffer. Returns 0 if no
    /// stream is open.
    ///
    /// **Units**: this is `HeapProd::vacant_len()`, measured in
    /// **device-rate** (post-resample) mono samples. A caller comparing this
    /// against a **source-rate** sample count (e.g. a fixture chunk length)
    /// will under-reserve whenever `source_sample_rate != device_sample_rate`
    /// — use [`Self::sample_rates`] to convert first.
    pub fn free_samples(&self) -> usize {
        let slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        slot.as_ref().map(PlaybackProducer::vacant_len).unwrap_or(0)
    }

    /// `(source_sample_rate, device_sample_rate)` of the currently open
    /// stream, i.e. the ratio [`Self::push_samples`] resamples by before
    /// writing into the ring buffer that [`Self::free_samples`] measures.
    /// `None` if no stream is open. Callers that gate on `free_samples()`
    /// before pushing a source-rate chunk must scale that chunk's length by
    /// `device_sample_rate / source_sample_rate` first, or they will
    /// under-reserve ring space and `push_samples`'s resampled output will be
    /// silently truncated by the ring buffer.
    pub fn sample_rates(&self) -> Option<(u32, u32)> {
        let slot = self.producer.lock().unwrap_or_else(|p| p.into_inner());
        slot.as_ref().map(PlaybackProducer::sample_rates)
    }
}

fn validate_playback_config(config: PlaybackConfig) -> Result<(), PlaybackError> {
    if config.source_sample_rate == 0 || config.source_channels != 1 {
        return Err(PlaybackError::InvalidConfiguration);
    }
    Ok(())
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

// The final AudioPlayer drops the last command sender. The worker then
// releases its stream on its own thread. Dropping a clone cannot stop it.
fn audio_thread_main<S>(
    cmd_rx: Receiver<AudioCommand>,
    producer: Arc<Mutex<Option<PlaybackProducer>>>,
    cancel: Arc<AtomicBool>,
    mut build: impl FnMut(
        Option<String>,
        PlaybackConfig,
        RuntimeOperation,
        HeapCons<i16>,
        Arc<AtomicBool>,
    ) -> Result<BuiltPlaybackStream<S>, PlaybackError>,
    mut play: impl FnMut(&S) -> Result<(), PlaybackError>,
) {
    let mut active = None;
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AudioCommand::OpenStream {
                device_name,
                config,
                operation,
                capacity,
                attempt,
            } => {
                // Do all fallible work with a private, empty ring. Even a host
                // which starts callbacks inside build cannot receive user PCM.
                let opened = crate::crash_handler::catch_redacted_panic(
                    crate::crash_handler::RedactedPanicOp::PlaybackOpen,
                    || {
                        if !attempt.may_start() {
                            return Err(PlaybackError::Cancelled);
                        }
                        attempt.on_worker.store(true, Ordering::Release);
                        *producer.lock().unwrap_or_else(|p| p.into_inner()) = None;
                        drop(active.take());
                        if !attempt.may_start() {
                            return Err(PlaybackError::Cancelled);
                        }
                        let (prod, cons) = HeapRb::<i16>::new(capacity).split();
                        let built = build(device_name, config, operation, cons, cancel.clone())?;
                        if !attempt.may_start() {
                            return Err(PlaybackError::Cancelled);
                        }
                        let prepared = PlaybackProducer::new(
                            prod,
                            config.source_sample_rate,
                            built.device_sample_rate,
                            operation,
                        )?;
                        if !attempt.may_start() {
                            return Err(PlaybackError::Cancelled);
                        }
                        // A revocation after the check can race entry into play.
                        // finish still fences publication of the producer.
                        play(&built.stream)?;
                        let mut stream = Some(built.stream);
                        let mut prepared = Some(prepared);
                        let mut slot = producer.lock().unwrap_or_else(|p| p.into_inner());
                        attempt.finish(Instant::now, || {
                            active = stream.take();
                            *slot = prepared.take();
                            cancel.store(false, Ordering::SeqCst);
                            Ok(())
                        });
                        // A revoked stream drops here, after the locks and on its owner thread.
                        Ok(())
                    },
                )
                .unwrap_or(Err(PlaybackError::OpenPanicked));
                if let Err(error) = opened {
                    attempt.finish(Instant::now, || Err(error));
                }
            }
            AudioCommand::Shutdown => break,
            AudioCommand::StopStream => drop(active.take()),
            #[cfg(test)]
            AudioCommand::Idle(reply) => {
                let _ = reply.send(());
            }
        }
    }
}

struct BuiltPlaybackStream<S = cpal::Stream> {
    stream: S,
    device_sample_rate: u32,
}

#[allow(deprecated)] // see list_output_devices: name()-based device matching
fn build_stream(
    device_name: Option<String>,
    config: PlaybackConfig,
    operation: RuntimeOperation,
    consumer: HeapCons<i16>,
    cancel: Arc<AtomicBool>,
) -> Result<BuiltPlaybackStream, PlaybackError> {
    let host = cpal::default_host();
    let device = match device_name {
        None => host
            .default_output_device()
            .ok_or(PlaybackError::NoDefaultDevice)?,
        Some(name) => find_named_output(
            host.output_devices()
                .map_err(|_| PlaybackError::BuildStream)?,
            &name,
            |device| device.name(),
        )?,
    };

    let supported = device.default_output_config()?;
    let sample_format = supported.sample_format();
    let device_channels = supported.channels();
    let device_sample_rate = supported.sample_rate();
    let stream_config = StreamConfig {
        channels: device_channels,
        sample_rate: supported.sample_rate(),
        buffer_size: BufferSize::Default,
    };
    let source_channels = config.source_channels.max(1);
    let err_cb = move |error| log_stream_error(error, operation);

    // Three branches because cpal's build_output_stream is sample-format-
    // generic — we have to materialise the right type. Each branch shares
    // the same `pull_pcm` helper that drains the ringbuf consumer.
    let stream = match sample_format {
        SampleFormat::I16 => {
            let mut state =
                CallbackState::new(consumer, cancel.clone(), source_channels, device_channels);
            device.build_output_stream(
                &stream_config,
                move |data: &mut [i16], _info| {
                    state.fill_i16(data);
                },
                err_cb,
                None,
            )?
        }
        SampleFormat::F32 => {
            let mut state =
                CallbackState::new(consumer, cancel.clone(), source_channels, device_channels);
            device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _info| {
                    state.fill_f32(data);
                },
                err_cb,
                None,
            )?
        }
        SampleFormat::U16 => {
            let mut state =
                CallbackState::new(consumer, cancel.clone(), source_channels, device_channels);
            device.build_output_stream(
                &stream_config,
                move |data: &mut [u16], _info| {
                    state.fill_u16(data);
                },
                err_cb,
                None,
            )?
        }
        _ => return Err(PlaybackError::NoSupportedFormat),
    };

    Ok(BuiltPlaybackStream {
        stream,
        device_sample_rate,
    })
}

fn find_named_output<D>(
    mut devices: impl Iterator<Item = D>,
    requested: &str,
    name: impl Fn(&D) -> Result<String, DeviceNameError>,
) -> Result<D, PlaybackError> {
    devices
        .find(|device| name(device).is_ok_and(|candidate| candidate == requested))
        .ok_or(PlaybackError::DeviceNotFound)
}

struct PlaybackProducer {
    prod: HeapProd<i16>,
    resampler: Option<MonoI16OutputResampler>,
    operation: RuntimeOperation,
    source_rate: u32,
    device_rate: u32,
}

impl PlaybackProducer {
    fn new(
        prod: HeapProd<i16>,
        source_rate: u32,
        output_rate: u32,
        operation: RuntimeOperation,
    ) -> Result<Self, PlaybackError> {
        let resampler = if source_rate == output_rate {
            None
        } else {
            Some(MonoI16OutputResampler::new(source_rate, output_rate)?)
        };
        Ok(Self {
            prod,
            resampler,
            operation,
            source_rate,
            device_rate: output_rate,
        })
    }

    fn push_source_samples(&mut self, samples: &[i16]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        match self.resampler.as_mut() {
            None => self.prod.push_slice(samples),
            Some(resampler) => {
                let mut output = Vec::new();
                if let Err(err) = resampler.process(samples, &mut output) {
                    log::warn!(
                        "playback resampling failed: {}",
                        err.to_runtime_diagnostic(self.operation)
                    );
                    resampler.reset();
                    return 0;
                }
                self.prod.push_slice(&output)
            }
        }
    }

    fn flush(&mut self) -> usize {
        let Some(resampler) = self.resampler.as_mut() else {
            return 0;
        };
        let mut output = Vec::new();
        if let Err(err) = resampler.finish(&mut output) {
            log::warn!(
                "playback resampler flush failed: {}",
                err.to_runtime_diagnostic(self.operation)
            );
            resampler.reset();
            return 0;
        }
        self.prod.push_slice(&output)
    }

    fn reset(&mut self) {
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
    }

    fn vacant_len(&self) -> usize {
        self.prod.vacant_len()
    }

    fn sample_rates(&self) -> (u32, u32) {
        (self.source_rate, self.device_rate)
    }
}

const PLAYBACK_RESAMPLER_CHUNK_SIZE: usize = 1024;
const PLAYBACK_RESAMPLER_FLUSH_LIMIT: usize = 64;

struct MonoI16OutputResampler {
    source_rate: u32,
    output_rate: u32,
    resampler: Async<f32>,
    input_buffer: Vec<f32>,
    scratch_input: Vec<f32>,
    output_delay_remaining: usize,
    source_frames_seen: usize,
    output_frames_emitted: usize,
}

impl MonoI16OutputResampler {
    fn new(source_rate: u32, output_rate: u32) -> Result<Self, PlaybackError> {
        if source_rate == 0 || output_rate == 0 {
            return Err(PlaybackError::Resampler);
        }

        let resampler = Self::build_resampler(source_rate, output_rate)?;
        let output_delay_remaining = resampler.output_delay();
        Ok(Self {
            source_rate,
            output_rate,
            resampler,
            input_buffer: Vec::with_capacity(PLAYBACK_RESAMPLER_CHUNK_SIZE * 2),
            scratch_input: Vec::with_capacity(PLAYBACK_RESAMPLER_CHUNK_SIZE),
            output_delay_remaining,
            source_frames_seen: 0,
            output_frames_emitted: 0,
        })
    }

    fn process(&mut self, samples: &[i16], output: &mut Vec<i16>) -> Result<usize, PlaybackError> {
        self.source_frames_seen = self.source_frames_seen.saturating_add(samples.len());
        self.input_buffer
            .extend(samples.iter().copied().map(i16_to_unit_f32));
        let before = output.len();
        while self.input_buffer.len() >= self.resampler.input_frames_next() {
            self.process_next_block(None, output)?;
        }
        Ok(output.len() - before)
    }

    fn finish(&mut self, output: &mut Vec<i16>) -> Result<usize, PlaybackError> {
        let before = output.len();
        let target = self.expected_output_frames();
        if target == 0 {
            self.reset();
            return Ok(0);
        }

        if !self.input_buffer.is_empty() {
            let partial_len = self.input_buffer.len();
            self.process_next_block(Some(partial_len), output)?;
        }

        let mut flushes = 0usize;
        while self.output_frames_emitted < target {
            self.process_next_block(Some(0), output)?;
            flushes += 1;
            if flushes > PLAYBACK_RESAMPLER_FLUSH_LIMIT {
                self.reset();
                return Err(PlaybackError::Resampler);
            }
        }

        self.reset();
        Ok(output.len() - before)
    }

    fn reset(&mut self) {
        self.resampler.reset();
        self.input_buffer.clear();
        self.scratch_input.clear();
        self.output_delay_remaining = self.resampler.output_delay();
        self.source_frames_seen = 0;
        self.output_frames_emitted = 0;
    }

    fn process_next_block(
        &mut self,
        partial_len: Option<usize>,
        output: &mut Vec<i16>,
    ) -> Result<(), PlaybackError> {
        let needed = self.resampler.input_frames_next();
        self.scratch_input.clear();
        match partial_len {
            Some(valid) => {
                self.scratch_input.append(&mut self.input_buffer);
                self.scratch_input.resize(needed, 0.0);
                debug_assert!(valid <= needed);
            }
            None => {
                self.scratch_input.extend(self.input_buffer.drain(..needed));
            }
        }

        let input_adapter = SequentialSlice::new(&self.scratch_input, 1, needed)
            .map_err(|_| PlaybackError::Resampler)?;
        let mut block = vec![0.0_f32; self.resampler.output_frames_next()];
        let output_frames = block.len();
        let mut output_adapter = SequentialSlice::new_mut(&mut block, 1, output_frames)
            .map_err(|_| PlaybackError::Resampler)?;
        let indexing = partial_len.map(|valid| Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(valid),
            active_channels_mask: None,
        });
        self.resampler
            .process_into_buffer(&input_adapter, &mut output_adapter, indexing.as_ref())
            .map_err(|_| PlaybackError::Resampler)?;

        self.append_output_block(&block, output);
        Ok(())
    }

    fn append_output_block(&mut self, block: &[f32], output: &mut Vec<i16>) {
        let skip = self.output_delay_remaining.min(block.len());
        self.output_delay_remaining -= skip;
        let target = self.expected_output_frames();
        let remaining = target.saturating_sub(self.output_frames_emitted);
        let take = remaining.min(block.len().saturating_sub(skip));
        output.extend(
            block[skip..skip + take]
                .iter()
                .copied()
                .map(unit_f32_to_i16),
        );
        self.output_frames_emitted += take;
    }

    fn expected_output_frames(&self) -> usize {
        expected_resampled_frame_count(self.source_frames_seen, self.source_rate, self.output_rate)
    }

    fn build_resampler(source_rate: u32, output_rate: u32) -> Result<Async<f32>, PlaybackError> {
        let params = SincInterpolationParameters {
            sinc_len: 256,
            f_cutoff: 0.95,
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 256,
            window: WindowFunction::BlackmanHarris2,
        };
        Async::<f32>::new_sinc(
            output_rate as f64 / source_rate as f64,
            2.0,
            &params,
            PLAYBACK_RESAMPLER_CHUNK_SIZE,
            1,
            FixedAsync::Input,
        )
        .map_err(|_| PlaybackError::Resampler)
    }
}

fn expected_resampled_frame_count(
    source_frames: usize,
    source_rate: u32,
    output_rate: u32,
) -> usize {
    if source_frames == 0 || source_rate == 0 || output_rate == 0 {
        return 0;
    }
    ((source_frames as u128 * output_rate as u128).div_ceil(source_rate as u128)) as usize
}

fn i16_to_unit_f32(sample: i16) -> f32 {
    if sample == i16::MIN {
        -1.0
    } else {
        sample as f32 / i16::MAX as f32
    }
}

fn unit_f32_to_i16(sample: f32) -> i16 {
    let clamped = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if clamped >= 0.0 {
        (clamped * i16::MAX as f32) as i16
    } else {
        (clamped * -(i16::MIN as f32)) as i16
    }
}

/// Mono frames the callback can pull from the ring per pass. Typical host
/// callbacks ask for 64 to 4096 frames, so one pass covers them; a larger
/// request is served in several passes over the same scratch.
const CALLBACK_SCRATCH_FRAMES: usize = 8_192;

/// Per-stream state living inside the cpal callback closure. Owns the
/// consumer side of the ring buffer + a clone of the cancel flag.
///
/// Everything here runs on the realtime audio thread, so it must not touch
/// the heap: the scratch is allocated once in [`CallbackState::new`] and is a
/// boxed slice, which cannot grow.
struct CallbackState {
    consumer: HeapCons<i16>,
    cancel: Arc<AtomicBool>,
    source_channels: u16,
    device_channels: u16,
    scratch: Box<[i16]>,
}

impl CallbackState {
    fn new(
        consumer: HeapCons<i16>,
        cancel: Arc<AtomicBool>,
        source_channels: u16,
        device_channels: u16,
    ) -> Self {
        Self {
            consumer,
            cancel,
            source_channels,
            device_channels,
            scratch: vec![0i16; CALLBACK_SCRATCH_FRAMES].into_boxed_slice(),
        }
    }

    /// Pull up to `frames` mono source samples into the scratch and return
    /// them. The result holds `frames.min(CALLBACK_SCRATCH_FRAMES)` samples:
    /// what the ring had, then silence. On cancel, drop everything pending
    /// and return silence.
    fn pull_mono(&mut self, frames: usize) -> &[i16] {
        let mono = &mut self.scratch[..frames.min(CALLBACK_SCRATCH_FRAMES)];
        let filled = if self.cancel.load(Ordering::SeqCst) {
            // Drop whatever's queued so subsequent resume() doesn't play
            // stale samples. `i16` has no destructor, so this only moves the
            // read index.
            self.consumer.clear();
            0
        } else {
            self.consumer.pop_slice(mono)
        };
        // The scratch still holds the previous pass, so an underrun must be
        // silenced explicitly.
        mono[filled..].fill(0);
        mono
    }

    fn fill_i16(&mut self, data: &mut [i16]) {
        self.fill_with(data, write_interleaved_i16);
    }

    fn fill_f32(&mut self, data: &mut [f32]) {
        self.fill_with(data, write_interleaved_f32);
    }

    fn fill_u16(&mut self, data: &mut [u16]) {
        self.fill_with(data, write_interleaved_u16);
    }

    /// Fill one device buffer, at most [`CALLBACK_SCRATCH_FRAMES`] frames per
    /// pass so an oversized host buffer never needs a larger scratch.
    fn fill_with<T>(&mut self, data: &mut [T], write: fn(&mut [T], &[i16], u16, u16)) {
        let (source_channels, device_channels) = (self.source_channels, self.device_channels);
        if device_channels == 0 {
            return;
        }
        for block in data.chunks_mut(CALLBACK_SCRATCH_FRAMES * usize::from(device_channels)) {
            let mono = self.pull_mono(block.len() / usize::from(device_channels));
            write(block, mono, source_channels, device_channels);
        }
    }
}

/// Spread mono source samples across N device channels by duplication.
/// Source stereo (2-channel) is downmixed to mono averaging in the producer
/// path; this MVP doesn't handle source_channels > 1 specially — caller is
/// expected to feed mono.
fn write_interleaved_i16(out: &mut [i16], mono: &[i16], _src_ch: u16, dev_ch: u16) {
    for (frame_idx, &sample) in mono.iter().enumerate() {
        for ch in 0..dev_ch as usize {
            let idx = frame_idx * dev_ch as usize + ch;
            if idx < out.len() {
                out[idx] = sample;
            }
        }
    }
}

fn write_interleaved_f32(out: &mut [f32], mono: &[i16], _src_ch: u16, dev_ch: u16) {
    for (frame_idx, &sample) in mono.iter().enumerate() {
        // The shared full-scale conversion: `i16::MIN` is exactly -1.0 and
        // `i16::MAX` exactly 1.0, so the device never sees an over-range sample.
        let f = pcm_s16_to_f32_sample(sample);
        for ch in 0..dev_ch as usize {
            let idx = frame_idx * dev_ch as usize + ch;
            if idx < out.len() {
                out[idx] = f;
            }
        }
    }
}

fn write_interleaved_u16(out: &mut [u16], mono: &[i16], _src_ch: u16, dev_ch: u16) {
    for (frame_idx, &sample) in mono.iter().enumerate() {
        let u = (sample as i32 + 32_768) as u16;
        for ch in 0..dev_ch as usize {
            let idx = frame_idx * dev_ch as usize + ch;
            if idx < out.len() {
                out[idx] = u;
            }
        }
    }
}
