//! Local diarization as a consumer of the processed-audio bus (#702).
//!
//! The local neural engines (rolling-window clustering, Sortformer) used to be
//! fed from inside the ASR workers with the ASR accumulation windows. Those
//! windows repeat their last 0.5 s, so the diarization clock ran a third fast,
//! and only the accumulator-based providers had a feed at all.
//!
//! Here the engines are fed by their own bus consumer
//! (`ProcessedAudioConsumerStage::Diarization`): every 16 kHz chunk of every
//! capture source, once, in order, on a lane of its own. The feed is the same
//! whichever ASR provider transcribes, and a lane's clock is its source's
//! capture clock — the clock transcript segments of that source are stamped
//! with — so a transcript is labelled by plain time overlap.
//!
//! One [`LocalDiarizationSession`] runs per speech session. It owns the
//! `diarization-bus` thread, which reads the consumer queue, routes chunks to
//! per-source lanes ([`crate::diarization::bus`]), and shuts the lanes down
//! when the session ends. Lanes publish their spans to
//! [`LocalDiarizationSpans`], which the ASR workers read through
//! [`LocalLaneLabels`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError};

use crate::asr::TranscriptTiming;
use crate::audio::pipeline::ProcessedAudioChunk;
use crate::diarization::bus::{
    ClockInterval, ClockStretch, DiarizationBusStats, DiarizationLane, LaneOpenError,
    LocalDiarizationSpans, PerSourceDiarizationRouter,
};
use crate::diarization::{DiarizationBackend, DiarizationConfig, SessionSpeakerSpan};
use crate::projections::SpeakerTimeline;
use crate::settings::{AsrProvider, DiarizationMode};
use crate::state::TranscriptSegment;

use super::{AccumulatedSegment, SpeechConfig, SpeechShared};

/// How long the consumer waits for a chunk before re-checking its stop flags.
const BUS_POLL: Duration = Duration::from_millis(100);

/// Chunks still queued at stop that are fed before the lanes shut down (~4 s
/// of audio). Bounds how long a stop waits on a consumer that fell behind.
const STOP_DRAIN_CHUNKS: usize = 128;

/// Provider tag of every local lane's span revisions. The local-lane identity
/// scheme (`identity::local_cluster_key`) is keyed to it.
#[cfg_attr(
    not(any(feature = "diarization", feature = "diarization-clustering")),
    allow(dead_code)
)]
const LOCAL_LANE_PROVIDER: &str = "local_clustering";

/// The diarization consumer's end of the processed-audio bus.
#[derive(Clone)]
pub(crate) struct DiarizationBusTap {
    /// The consumer's bounded per-source queue.
    pub rx: Receiver<ProcessedAudioChunk>,
    /// The dispatcher queues diarization audio only while this is set.
    pub active: Arc<AtomicBool>,
}

impl DiarizationBusTap {
    /// Open the queue for a transcription that is about to be admitted.
    ///
    /// Call it before the transcription is published. The dispatcher queues
    /// diarization audio only while transcription runs *and* this gate is
    /// open, so with the gate already open the publish opens the ASR queue
    /// and this one on the same chunk. Opened only later, by the consumer
    /// thread once it runs, the audio dispatched in between reaches ASR and
    /// never the lanes.
    fn admit(&self) -> DiarizationAdmission {
        // Audio left over from an earlier session is not this session's.
        while self.rx.try_recv().is_ok() {}
        self.active.store(true, Ordering::Release);
        DiarizationAdmission {
            active: self.active.clone(),
            armed: true,
        }
    }
}

/// The diarization queue, held open between a transcription's admission and
/// its speech session taking over ([`DiarizationBusTap::admit`]).
///
/// Dropped before the speech session exists (the start failed, or was undone),
/// it closes the queue again. Once the session runs it is handed over, and the
/// session closes the queue: when its consumer leaves, or at once if it starts
/// no consumer.
pub(crate) struct DiarizationAdmission {
    active: Arc<AtomicBool>,
    armed: bool,
}

impl DiarizationAdmission {
    /// The speech session is running and owns the queue from here.
    pub(crate) fn hand_over(mut self) {
        self.armed = false;
    }
}

impl Drop for DiarizationAdmission {
    fn drop(&mut self) {
        if self.armed {
            self.active.store(false, Ordering::Release);
        }
    }
}

/// Open the diarization queue for a transcription about to be admitted, if
/// its session will run local lanes: the diarization policy asks for them next
/// to `provider`, and a neural engine is compiled in with its model ready.
/// `None` leaves the queue closed, as it stays for every session without a
/// local lane.
pub(crate) fn admit_local_diarization(
    app: &crate::state::AppState,
    provider: &AsrProvider,
    mode: DiarizationMode,
    models_dir: &std::path::Path,
) -> Option<DiarizationAdmission> {
    if !local_lanes_wanted(mode, LocalDiarizationHost::for_provider(provider)) {
        return None;
    }
    let tap = LocalDiarizationShared::for_app(app).bus?;
    let (config, _) = super::make_diarization_config(models_dir, mode);
    is_neural(&config.backend).then(|| tap.admit())
}

/// What a speech session shares with its local diarization lanes.
#[derive(Clone, Default)]
pub(crate) struct LocalDiarizationShared {
    /// `None` when the consumer is not registered (unit tests that build a
    /// `SpeechShared` by hand): no local lane runs.
    pub bus: Option<DiarizationBusTap>,
    /// Spans the lanes have published, for transcript labelling.
    pub spans: LocalDiarizationSpans,
    /// Set while this speech session has a consumer running, so a fallback
    /// path entered later in the same session does not start a second one.
    claimed: Arc<AtomicBool>,
}

impl LocalDiarizationShared {
    pub(crate) fn for_app(app: &crate::state::AppState) -> Self {
        Self {
            bus: app
                .diarization_audio_rx
                .clone()
                .map(|rx| DiarizationBusTap {
                    rx,
                    active: app.diarization_bus_active.clone(),
                }),
            spans: LocalDiarizationSpans::default(),
            claimed: Arc::default(),
        }
    }
}

/// What kind of transcription path a session's local lanes run next to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalDiarizationHost {
    /// A path whose transcripts carry no provider speakers and are labelled
    /// from the local lanes (Local Whisper, the cloud batch API, and the
    /// diarization-only fallback).
    LocalLabels,
    /// A streaming provider that may attribute speakers itself.
    StreamingProvider,
}

impl LocalDiarizationHost {
    pub(crate) fn for_provider(provider: &AsrProvider) -> Self {
        match provider {
            AsrProvider::LocalWhisper | AsrProvider::Api { .. } => Self::LocalLabels,
            // Sherpa and Moonshine reach the diarization-only fallback when
            // their runtime is unavailable; that fallback starts its own lanes.
            AsrProvider::AwsTranscribe { .. }
            | AsrProvider::DeepgramStreaming { .. }
            | AsrProvider::AssemblyAI { .. }
            | AsrProvider::Soniox { .. }
            | AsrProvider::OpenAiRealtimeTranscription { .. }
            | AsrProvider::SherpaOnnx { .. }
            | AsrProvider::Moonshine { .. } => Self::StreamingProvider,
        }
    }
}

/// Whether local lanes run for this diarization policy next to this host.
///
/// `Local` and `Hybrid` ask for local diarization, so the lanes run next to
/// every provider. `Provider` leaves speakers to the provider where there is
/// one; the paths with no provider speakers keep their local lanes, as before.
/// `Off` never runs a neural engine, and neither does `SourceOnly`: its
/// speakers are the capture sources (`diarization::source_topology`).
pub(crate) fn local_lanes_wanted(mode: DiarizationMode, host: LocalDiarizationHost) -> bool {
    match mode {
        DiarizationMode::Off | DiarizationMode::SourceOnly => false,
        DiarizationMode::Local | DiarizationMode::Hybrid => true,
        DiarizationMode::Provider => host == LocalDiarizationHost::LocalLabels,
    }
}

fn is_neural(backend: &DiarizationBackend) -> bool {
    !matches!(backend, DiarizationBackend::Simple)
}

/// The config for the per-utterance `DiarizationWorker` an ASR worker runs.
///
/// The neural engines are streaming: they are fed by the bus consumer only,
/// never per ASR window (overlapping windows from every source into one
/// engine). So the per-utterance worker always runs the Simple heuristic; its
/// label is the fallback a local lane's label replaces once the lane has
/// covered the transcript's time.
pub(crate) fn per_utterance_diarization_config(config: DiarizationConfig) -> DiarizationConfig {
    if is_neural(&config.backend) {
        DiarizationConfig::default()
    } else {
        config
    }
}

/// Labels transcripts from the spans the local lanes have published.
#[derive(Clone)]
pub(crate) struct LocalLaneLabels {
    spans: LocalDiarizationSpans,
    timeline: Arc<Mutex<SpeakerTimeline>>,
}

impl LocalLaneLabels {
    pub(crate) fn for_shared(shared: &SpeechShared) -> Self {
        Self {
            spans: shared.local_diarization.spans.clone(),
            timeline: shared.speaker_timeline.clone(),
        }
    }

    /// `(speaker_id, speaker_label)` of the lane speaker that overlaps the
    /// transcript `[start, end]` (seconds on `source_id`'s capture clock, in
    /// the stretch `stretch` of it that the transcript's audio came from) the
    /// most. `None` when the source has no lane or the lane has not covered
    /// that time of that stretch yet (an engine lags live audio by up to its
    /// window; once the source's clock restarts, the lane's spans are of
    /// another stretch and do not count). `None` too when `stretch` is: the
    /// transcript's audio is not all of one stretch, so it has no time on any
    /// one of them, and it keeps the label it has.
    pub(crate) fn label(
        &self,
        source_id: &str,
        stretch: Option<ClockStretch>,
        start: f64,
        end: f64,
    ) -> Option<(String, String)> {
        self.label_covering(source_id, stretch, &[(start, end)])
    }

    /// [`Self::label`] for a transcript whose audio was captured in several
    /// disjoint stretches of time: the lane speaker who overlaps `intervals`
    /// the most, summed over them and over nothing between them.
    fn label_covering(
        &self,
        source_id: &str,
        stretch: Option<ClockStretch>,
        intervals: &[(f64, f64)],
    ) -> Option<(String, String)> {
        let speaker = self
            .spans
            .overlap_speaker_in(source_id, stretch?, intervals)?;
        let (id, mut label) = crate::identity::local_cluster_key(source_id, speaker);
        let timeline = self
            .timeline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(current) = crate::identity::forward_local_label(&timeline, source_id, &id) {
            label = current.to_owned();
        }
        Some((id, label))
    }

    /// [`Self::label`] for a transcript of `segment`, the accumulated audio
    /// an ASR was given, with times as `timing` says.
    ///
    /// The segment's PCM has no samples for capture time the source skipped
    /// or this reader's queue dropped. The lane's spans are on the capture
    /// clock and cover that time too: the lane had the audio the ASR did
    /// not. So the transcript is matched against the stretches of the
    /// capture clock its audio was captured in
    /// ([`AccumulatedSegment::transcript_capture_intervals`]) and not the one
    /// span from its first to its last: a speaker heard only in audio the ASR
    /// never transcribed did not say the transcript's words.
    pub(crate) fn label_transcript(
        &self,
        segment: &AccumulatedSegment,
        transcript: &TranscriptSegment,
        timing: TranscriptTiming,
    ) -> Option<(String, String)> {
        let intervals = segment.transcript_capture_intervals(transcript, timing);
        self.label_covering(&transcript.source_id, segment.clock_stretch, &intervals)
    }
}

/// The id of a local lane's span revision.
///
/// A lane's first clock interval keeps the plain id. A later one — the source's
/// capture clock restarted — adds the interval, so the same speaker over the
/// same time range of the new clock is a new span and not a conflicting
/// revision of the old one. Within one interval the id depends on the span
/// alone, so a span published again keeps its id.
#[cfg_attr(
    not(any(feature = "diarization", feature = "diarization-clustering")),
    allow(dead_code)
)]
fn local_lane_span_id(
    timeline_id: &str,
    span: &SessionSpeakerSpan,
    speaker_id: Option<&str>,
    interval: ClockInterval,
) -> String {
    let id = super::diarization_span_revision_id(
        LOCAL_LANE_PROVIDER,
        timeline_id,
        span.start,
        span.end,
        speaker_id,
    );
    if interval.epoch == 0 {
        id
    } else {
        format!("{id}:clock-{}", interval.epoch)
    }
}

struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Read the consumer queue into per-source lanes until the session stops.
///
/// Returns the opened lanes (for shutdown) and the session's counters.
#[cfg_attr(
    not(any(feature = "diarization", feature = "diarization-clustering")),
    allow(dead_code)
)]
fn run_bus_consumer<L: DiarizationLane>(
    tap: &DiarizationBusTap,
    stop: &AtomicBool,
    is_transcribing: &AtomicBool,
    mut open_lane: impl FnMut(&str) -> Result<L, LaneOpenError>,
) -> (Vec<L>, DiarizationBusStats) {
    // Audio left over from an earlier session is not this session's. When the
    // queue was opened at admission (`DiarizationBusTap::admit`) that was
    // dealt with there, and what is queued now is this session's first audio.
    if !tap.active.load(Ordering::Acquire) {
        while tap.rx.try_recv().is_ok() {}
        tap.active.store(true, Ordering::Release);
    }
    let mut router = PerSourceDiarizationRouter::new();
    // Close the gate before an unwinding router waits for its children.
    let _gate = ClearOnDrop(&tap.active);
    loop {
        if stop.load(Ordering::Relaxed) || !is_transcribing.load(Ordering::Relaxed) {
            break;
        }
        match tap.rx.recv_timeout(BUS_POLL) {
            Ok(chunk) => {
                router.route(&chunk, &mut open_lane);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Close the gate, then feed what was already queued so the last seconds of
    // the session are diarized too.
    tap.active.store(false, Ordering::Relaxed);
    for chunk in tap.rx.try_iter().take(STOP_DRAIN_CHUNKS) {
        router.route(&chunk, &mut open_lane);
    }

    let stats = router.stats();
    (router.into_lanes(), stats)
}

/// A running local diarization consumer. Dropping it stops the consumer and
/// waits for its lanes to shut down.
#[cfg_attr(
    not(any(feature = "diarization", feature = "diarization-clustering")),
    allow(dead_code)
)]
pub(crate) struct LocalDiarizationSession {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalDiarizationSession {
    /// Start the session's local lanes, if the diarization policy asks for
    /// them next to `host`, a neural engine is compiled in with its model
    /// ready, and this speech session has not started them already.
    pub(crate) fn start(
        shared: &SpeechShared,
        config: &SpeechConfig,
        host: LocalDiarizationHost,
        is_transcribing: &Arc<AtomicBool>,
    ) -> Option<Self> {
        let session = Self::start_wanted(shared, config, host, is_transcribing);
        if session.is_none()
            && let Some(tap) = &shared.local_diarization.bus
            && !shared.local_diarization.claimed.load(Ordering::Acquire)
        {
            // No consumer reads the queue in this session. One opened at
            // admission must not leave the dispatcher filling it.
            tap.active.store(false, Ordering::Release);
        }
        session
    }

    fn start_wanted(
        shared: &SpeechShared,
        config: &SpeechConfig,
        host: LocalDiarizationHost,
        is_transcribing: &Arc<AtomicBool>,
    ) -> Option<Self> {
        if !local_lanes_wanted(config.diarization_mode, host) {
            return None;
        }
        let tap = shared.local_diarization.bus.clone()?;
        let (diarization_config, _) =
            super::make_diarization_config(&config.models_dir, config.diarization_mode);
        if !is_neural(&diarization_config.backend) {
            return None;
        }
        Self::spawn(
            shared,
            diarization_config.backend,
            config.local_compute.clone(),
            tap,
            is_transcribing,
        )
    }

    #[cfg(any(feature = "diarization", feature = "diarization-clustering"))]
    fn spawn(
        shared: &SpeechShared,
        backend: DiarizationBackend,
        local_compute: crate::settings::LocalComputeSettings,
        tap: DiarizationBusTap,
        is_transcribing: &Arc<AtomicBool>,
    ) -> Option<Self> {
        let claimed = shared.local_diarization.claimed.clone();
        if claimed.swap(true, Ordering::AcqRel) {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let spawned = std::thread::Builder::new()
            .name("diarization-bus".to_string())
            .spawn({
                let shared = shared.clone();
                let stop = stop.clone();
                let is_transcribing = is_transcribing.clone();
                let claimed = claimed.clone();
                move || {
                    let _claim = ClearOnDrop(&claimed);
                    let session_id = shared.projection_runtime.current_session_id();
                    let (lanes, stats) =
                        run_bus_consumer(&tap, &stop, &is_transcribing, |source_id| {
                            engine::open_lane(
                                &backend,
                                &local_compute,
                                &shared,
                                &session_id,
                                source_id,
                            )
                        });
                    let lane_count = lanes.len();
                    for lane in lanes {
                        lane.finish();
                    }
                    // Counts only: no source ids, no audio.
                    log::info!(
                        "Diarization bus: session ended (lanes={lane_count}, fed_chunks={}, \
                         fed_samples={}, gap_events={}, gap_samples={}, clock_resets={}, \
                         rejected_chunks={}, unserved_chunks={})",
                        stats.fed_chunks,
                        stats.fed_samples,
                        stats.gap_events,
                        stats.gap_samples,
                        stats.clock_resets,
                        stats.rejected_chunks,
                        stats.unserved_chunks,
                    );
                }
            });
        match spawned {
            Ok(thread) => {
                log::info!("Diarization bus: per-source consumer started");
                Some(Self {
                    stop,
                    thread: Some(thread),
                })
            }
            Err(_) => {
                log::warn!("Diarization bus: consumer thread unavailable; no local lanes");
                claimed.store(false, Ordering::Release);
                None
            }
        }
    }

    /// No neural engine is compiled into this build, so no backend reaches
    /// here; kept so `start` reads the same in every build.
    #[cfg(not(any(feature = "diarization", feature = "diarization-clustering")))]
    fn spawn(
        _shared: &SpeechShared,
        _backend: DiarizationBackend,
        _local_compute: crate::settings::LocalComputeSettings,
        _tap: DiarizationBusTap,
        _is_transcribing: &Arc<AtomicBool>,
    ) -> Option<Self> {
        None
    }
}

impl Drop for LocalDiarizationSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The clustering worker owns the output sender. Stop it before joining the
/// publisher, which finishes by draining that channel.
#[cfg(any(feature = "diarization-clustering", test))]
struct ClusteringThreads {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    emit: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(feature = "diarization-clustering", test))]
impl ClusteringThreads {
    fn start(
        spawn_worker: impl FnOnce(Arc<AtomicBool>) -> std::io::Result<std::thread::JoinHandle<()>>,
        spawn_emitter: impl FnOnce() -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker = spawn_worker(stop.clone())?;
        let mut threads = Self {
            stop,
            worker: Some(worker),
            emit: None,
        };
        threads.emit = Some(spawn_emitter()?);
        Ok(threads)
    }
}

#[cfg(any(feature = "diarization-clustering", test))]
impl Drop for ClusteringThreads {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in [self.worker.take(), self.emit.take()].into_iter().flatten() {
            let _ = thread.join();
        }
    }
}

/// The engines behind a lane. Compiled only with a neural diarization feature.
#[cfg(any(feature = "diarization", feature = "diarization-clustering"))]
mod engine {
    use std::sync::{Arc, Mutex, RwLock};

    use tauri::{AppHandle, Emitter};

    use crate::diarization::bus::{ClockInterval, DiarizationLane, LocalDiarizationSpans};
    use crate::diarization::{ClusteringSpeakerStats, DiarizationBackend, SessionSpeakerSpan};
    use crate::events;
    use crate::graph::entities::GraphSnapshot;
    use crate::graph::temporal::TemporalKnowledgeGraph;
    use crate::projections::{SpeakerTimeline, TranscriptLedger};

    use super::super::{
        DiarizationDispatchContext, SpeechShared, TauriDiarizationEventSink, current_unix_millis,
        emit_and_dispatch_diarization_span_revision,
    };
    use super::{LOCAL_LANE_PROVIDER, local_lane_span_id};

    /// The engine that diarizes one source.
    enum LaneEngine {
        #[cfg(feature = "diarization-clustering")]
        Clustering(clustering::ClusteringLane),
        // Boxed: several times the size of the clustering lane, which is only
        // handles to its worker threads.
        #[cfg(feature = "diarization")]
        Sortformer(Box<sortformer::SortformerLane>),
    }

    /// One source's lane.
    pub(super) struct LocalLane {
        engine: LaneEngine,
        spans: LocalDiarizationSpans,
        source_id: String,
    }

    impl DiarizationLane for LocalLane {
        fn set_clock(&mut self, position: u64, interval: ClockInterval) {
            // Spans of an earlier stretch of this clock generation stop
            // labelling transcripts now, not when the engine next reports.
            self.spans.begin_interval(&self.source_id, interval);
            match &mut self.engine {
                #[cfg(feature = "diarization-clustering")]
                LaneEngine::Clustering(lane) => lane.set_clock(position, interval),
                #[cfg(feature = "diarization")]
                LaneEngine::Sortformer(lane) => lane.set_clock(position, interval),
            }
        }

        fn push(&mut self, samples: &[f32]) {
            match &mut self.engine {
                #[cfg(feature = "diarization-clustering")]
                LaneEngine::Clustering(lane) => lane.push(samples),
                #[cfg(feature = "diarization")]
                LaneEngine::Sortformer(lane) => lane.push(samples),
            }
        }
    }

    impl LocalLane {
        /// End of session: let the engine emit what it still holds and stop.
        pub(super) fn finish(self) {
            match self.engine {
                #[cfg(feature = "diarization-clustering")]
                LaneEngine::Clustering(lane) => drop(lane),
                #[cfg(feature = "diarization")]
                LaneEngine::Sortformer(lane) => lane.finish(),
            }
        }
    }

    /// Open the configured engine for this source. Admission pressure is
    /// retryable while the source continues using Simple fallback labels.
    pub(super) fn open_lane(
        backend: &DiarizationBackend,
        local_compute: &crate::settings::LocalComputeSettings,
        shared: &SpeechShared,
        session_id: &str,
        source_id: &str,
    ) -> Result<LocalLane, crate::diarization::bus::LaneOpenError> {
        #[cfg(not(feature = "diarization"))]
        let _ = local_compute;
        let emitter = LocalSpanEmitter::new(shared, session_id, source_id);
        let engine = match backend {
            #[cfg(feature = "diarization-clustering")]
            DiarizationBackend::Clustering {
                segmentation_model,
                embedding_model,
                threshold,
            } => {
                // Asked first, so a library that cannot be loaded is reported
                // as that and not as a model the engine rejected. The result
                // is cached for the process; the engine asks again for free.
                audio_graph_local_compute::LocalComputeRuntime::onnx()
                    .map_err(crate::diarization::bus::LaneOpenError::RuntimeUnavailable)?;
                clustering::ClusteringLane::open(
                    segmentation_model,
                    embedding_model,
                    *threshold,
                    emitter,
                )
                .map(LaneEngine::Clustering)
                .ok_or(crate::diarization::bus::LaneOpenError::Permanent(
                    "Clustering unavailable",
                ))
            }
            #[cfg(feature = "diarization")]
            DiarizationBackend::Sortformer { model_path } => sortformer::SortformerLane::open(
                model_path,
                local_compute,
                &shared.local_resource_scheduler,
                emitter,
            )
            .map(|lane| LaneEngine::Sortformer(Box::new(lane))),
            _ => Err(crate::diarization::bus::LaneOpenError::Permanent(
                "No neural backend",
            )),
        }?;
        Ok(LocalLane {
            engine,
            spans: shared.local_diarization.spans.clone(),
            source_id: source_id.to_owned(),
        })
    }

    /// Publishes one lane's spans: a `local_clustering` diarization span
    /// revision into the speaker timeline, the span into the shared registry
    /// for transcript labelling, and `SPEAKER_DETECTED` with running stats.
    pub(super) struct LocalSpanEmitter {
        app_handle: AppHandle,
        speaker_timeline: Arc<Mutex<SpeakerTimeline>>,
        knowledge_graph: Arc<Mutex<TemporalKnowledgeGraph>>,
        graph_snapshot: Arc<RwLock<GraphSnapshot>>,
        transcript_ledger: Arc<Mutex<TranscriptLedger>>,
        spans: LocalDiarizationSpans,
        session_id: String,
        source_id: String,
        stats: ClusteringSpeakerStats,
    }

    impl LocalSpanEmitter {
        fn new(shared: &SpeechShared, session_id: &str, source_id: &str) -> Self {
            Self {
                app_handle: shared.app_handle.clone(),
                speaker_timeline: shared.speaker_timeline.clone(),
                knowledge_graph: shared.knowledge_graph.clone(),
                graph_snapshot: shared.graph_snapshot.clone(),
                transcript_ledger: shared.transcript_ledger.clone(),
                spans: shared.local_diarization.spans.clone(),
                session_id: session_id.to_owned(),
                source_id: source_id.to_owned(),
                stats: ClusteringSpeakerStats::new(),
            }
        }

        /// Speakers this lane has published so far.
        pub(super) fn speaker_count(&self) -> usize {
            self.stats.len()
        }

        /// Publish one span (seconds on the source's capture clock, in clock
        /// interval `interval`). `raw_event_ref` names where in the engine's
        /// output it came from.
        pub(super) fn emit(
            &mut self,
            span: SessionSpeakerSpan,
            interval: ClockInterval,
            raw_event_ref: String,
        ) {
            let source_id = self.source_id.as_str();
            let timeline_id = if source_id.is_empty() {
                "session"
            } else {
                source_id
            };
            let (speaker_id, speaker_label) =
                if span.global_speaker == crate::diarization::stabilize::UNKNOWN_SPEAKER {
                    (None, None)
                } else {
                    let (id, label) =
                        crate::identity::local_cluster_key(source_id, span.global_speaker);
                    (Some(id), Some(label))
                };

            let event_sink = TauriDiarizationEventSink {
                app_handle: &self.app_handle,
            };
            let dispatch = DiarizationDispatchContext {
                event_sink: &event_sink,
                speaker_timeline: &self.speaker_timeline,
                knowledge_graph: &self.knowledge_graph,
                graph_snapshot: &self.graph_snapshot,
                transcript_ledger: &self.transcript_ledger,
                session_id: &self.session_id,
            };
            let admission = emit_and_dispatch_diarization_span_revision(
                &dispatch,
                events::DiarizationSpanRevisionPayload {
                    identity: None,
                    span_id: local_lane_span_id(
                        timeline_id,
                        &span,
                        speaker_id.as_deref(),
                        interval,
                    ),
                    provider: LOCAL_LANE_PROVIDER.to_string(),
                    timeline_id: timeline_id.to_owned(),
                    source_id: (!source_id.is_empty()).then(|| source_id.to_owned()),
                    speaker_id: speaker_id.clone(),
                    speaker_label: speaker_label.clone(),
                    channel: None,
                    start_time: span.start,
                    end_time: span.end,
                    confidence: None,
                    is_final: false,
                    stability: events::DiarizationSpanStability::Provisional,
                    revision_number: 1,
                    supersedes: None,
                    basis_asr_span_ids: Vec::new(),
                    basis_transcript_segment_ids: Vec::new(),
                    raw_event_ref: Some(raw_event_ref),
                    capture_latency_ms: None,
                    asr_latency_ms: None,
                    received_at_ms: current_unix_millis(),
                },
            );
            if !admission.accepted {
                return;
            }
            self.spans.record(source_id, interval, span);

            let duration = (span.end - span.start).max(0.0);
            if let Some(mut info) = self.stats.record(span.global_speaker, duration)
                && let (Some(id), Some(label)) = (speaker_id, speaker_label)
            {
                info.id = id;
                info.label = self
                    .speaker_timeline
                    .lock()
                    .ok()
                    .and_then(|timeline| {
                        crate::identity::forward_local_label(&timeline, source_id, &info.id)
                            .map(str::to_owned)
                    })
                    .unwrap_or(label);
                let _ = self.app_handle.emit(events::SPEAKER_DETECTED, &info);
                log::debug!(
                    "Local diarization lane: SPEAKER_DETECTED {} (segments={}, total={:.1}s)",
                    span.global_speaker,
                    info.segment_count,
                    info.total_speaking_time,
                );
            }
        }
    }

    /// Rolling-window clustering lane (ADR-0017 / B16): the offline diarizer
    /// re-run on a trailing window by `LiveDiarizationWorker` on its own thread,
    /// fed through an SPSC ring, with a second thread publishing its spans.
    #[cfg(feature = "diarization-clustering")]
    pub(super) mod clustering {
        use std::path::Path;

        use super::super::ClusteringThreads;
        use super::LocalSpanEmitter;
        use crate::diarization::SessionSpeakerSpan;
        use crate::diarization::bus::{ClockInterval, samples_to_seconds};
        use crate::diarization::worker::{
            DEFAULT_HOP_SECS, DEFAULT_MIN_START_SECS, DEFAULT_WINDOW_SECS, DiarizationFeed,
            LiveDiarizationWorker, StableSegment,
        };

        pub(in super::super) struct ClusteringLane {
            feed: DiarizationFeed,
            _threads: ClusteringThreads,
        }

        impl ClusteringLane {
            pub(super) fn open(
                segmentation_model: &Path,
                embedding_model: &Path,
                threshold: f32,
                emitter: LocalSpanEmitter,
            ) -> Option<Self> {
                let (worker, feed) = match LiveDiarizationWorker::new(
                    segmentation_model,
                    embedding_model,
                    threshold,
                    DEFAULT_WINDOW_SECS,
                    DEFAULT_HOP_SECS,
                    DEFAULT_MIN_START_SECS,
                ) {
                    Ok(pair) => pair,
                    Err(_) => {
                        log::warn!("Clustering diarization worker unavailable");
                        return None;
                    }
                };

                let (seg_tx, seg_rx) = crossbeam_channel::unbounded::<StableSegment>();
                let Ok(threads) = ClusteringThreads::start(
                    |stop| worker.spawn(seg_tx, stop),
                    || {
                        std::thread::Builder::new()
                            .name("diarization-clustering-emit".into())
                            .spawn(move || run_emit_loop(seg_rx, emitter))
                    },
                ) else {
                    log::warn!("Clustering diarization threads unavailable");
                    return None;
                };

                log::info!(
                    "Clustering diarization lane opened (window={DEFAULT_WINDOW_SECS}s, \
                     hop={DEFAULT_HOP_SECS}s, threshold={threshold})."
                );
                Some(Self {
                    feed,
                    _threads: threads,
                })
            }

            pub(super) fn set_clock(&mut self, position: u64, interval: ClockInterval) {
                self.feed.set_clock(position, interval);
            }

            /// Never blocks: a full ring drops samples and counts them, and
            /// the lane clock still advances over them.
            pub(super) fn push(&mut self, samples: &[f32]) {
                self.feed.push(samples);
            }
        }

        /// Publish each span the worker emits. The worker has already placed
        /// it on the source's capture clock, from the positions of the PCM its
        /// window held, and cut it wherever that clock moved.
        fn run_emit_loop(
            seg_rx: crossbeam_channel::Receiver<StableSegment>,
            mut emitter: LocalSpanEmitter,
        ) {
            while let Ok(seg) = seg_rx.recv() {
                if seg.end_sample <= seg.start_sample {
                    continue;
                }
                emitter.emit(
                    SessionSpeakerSpan {
                        start: samples_to_seconds(seg.start_sample),
                        end: samples_to_seconds(seg.end_sample),
                        global_speaker: seg.global_speaker,
                    },
                    seg.interval,
                    format!("window_start_sample:{}", seg.window_start_sample),
                );
            }
            log::info!(
                "Clustering diarization lane closed ({} speaker(s) seen)",
                emitter.speaker_count()
            );
        }
    }

    /// Streaming Sortformer lane: one engine per source, run on the bus
    /// consumer's thread as the source's chunks arrive.
    #[cfg(feature = "diarization")]
    pub(super) mod sortformer {
        use std::path::Path;

        use super::LocalSpanEmitter;
        use crate::diarization::bus::{
            ClockInterval, DIARIZATION_BUS_SAMPLE_RATE, FeedFailureBudget, StreamClockMap,
            StreamSpeakerSpan, samples_to_seconds,
        };
        use crate::diarization::{SessionSpeakerSpan, SortformerStream};

        pub(in super::super) struct SortformerLane {
            /// `None` once the lane has stopped after inference kept failing.
            stream: Option<SortformerStream>,
            clock: StreamClockMap,
            emitter: LocalSpanEmitter,
            failures: FeedFailureBudget,
        }

        impl SortformerLane {
            pub(super) fn open(
                model_path: &Path,
                local_compute: &crate::settings::LocalComputeSettings,
                scheduler: &audio_graph_local_compute::LocalResourceScheduler,
                emitter: LocalSpanEmitter,
            ) -> Result<Self, crate::diarization::bus::LaneOpenError> {
                let stream = SortformerStream::new(model_path, local_compute, scheduler)?;
                log::info!("Sortformer diarization lane opened");
                // The engine reports spans of the window it holds: one
                // inference window, plus what was fed while a failed
                // run was retried. A second covers the latter.
                let retain = stream
                    .window_samples()
                    .saturating_add(u64::from(DIARIZATION_BUS_SAMPLE_RATE));
                Ok(Self {
                    stream: Some(stream),
                    clock: StreamClockMap::new(retain),
                    emitter,
                    failures: FeedFailureBudget::default(),
                })
            }

            pub(super) fn set_clock(&mut self, position: u64, interval: ClockInterval) {
                self.clock.set_clock(position, interval);
            }

            pub(super) fn push(&mut self, samples: &[f32]) {
                let Some(stream) = self.stream.as_mut() else {
                    return;
                };
                self.clock.advance(samples.len() as u64);
                match stream.feed(samples) {
                    Ok(spans) => {
                        self.failures.succeeded();
                        self.emit(&spans);
                    }
                    // The engine buffered the samples before it failed, and
                    // the next feed runs over them again: nothing is resent.
                    // It lets go of a window only after a run succeeds, so an
                    // engine that keeps failing would buffer the rest of the
                    // session. After a few failures in a row the lane stops.
                    Err(_) => {
                        if self.failures.failed() {
                            log::warn!(
                                "Sortformer diarization lane: inference keeps failing; the lane \
                                 is stopped and its source keeps the fallback labels"
                            );
                            self.stream = None;
                        } else if self.failures.total() == 1 {
                            log::warn!("Sortformer diarization lane: inference failed");
                        }
                    }
                }
            }

            pub(super) fn finish(mut self) {
                if let Some(Ok(spans)) = self.stream.as_mut().map(SortformerStream::flush) {
                    self.emit(&spans);
                }
                log::info!(
                    "Sortformer diarization lane closed ({} speaker(s) seen, {} failed feed(s){})",
                    self.emitter.speaker_count(),
                    self.failures.total(),
                    if self.stream.is_none() {
                        ", stopped early"
                    } else {
                        ""
                    }
                );
            }

            fn emit(&mut self, spans: &[StreamSpeakerSpan]) {
                for span in spans {
                    // One piece per stretch of contiguous audio the span
                    // covers; a part whose anchor is gone is not published.
                    for piece in self.clock.span_to_clock(span.start_sample, span.end_sample) {
                        self.emitter.emit(
                            SessionSpeakerSpan {
                                start: samples_to_seconds(piece.start),
                                end: samples_to_seconds(piece.end),
                                global_speaker: span.speaker,
                            },
                            piece.interval,
                            format!("sortformer_stream_sample:{}", span.start_sample),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::consumer::ProcessedAudioConsumerRegistry;
    use crate::audio::pipeline::{PROCESSED_AUDIO_CHUNK_FRAMES, PROCESSED_AUDIO_SAMPLE_RATE_HZ};
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    const CHUNK: usize = PROCESSED_AUDIO_CHUNK_FRAMES;
    const SR: usize = PROCESSED_AUDIO_SAMPLE_RATE_HZ as usize;

    /// A lane that keeps its clock the way an engine does — moved when told,
    /// advanced by what it is fed — and counts what it was fed. Clones share
    /// one lane.
    #[derive(Clone, Default)]
    struct CountingLane {
        clock: Arc<AtomicU64>,
        first_position: Arc<Mutex<Option<u64>>>,
        fed: Arc<Mutex<Vec<f32>>>,
    }

    impl CountingLane {
        fn clock(&self) -> u64 {
            self.clock.load(Ordering::Relaxed)
        }
    }

    impl DiarizationLane for CountingLane {
        fn set_clock(&mut self, position: u64, _interval: ClockInterval) {
            self.first_position.lock().unwrap().get_or_insert(position);
            self.clock.store(position, Ordering::Relaxed);
        }

        fn push(&mut self, samples: &[f32]) {
            self.clock
                .fetch_add(samples.len() as u64, Ordering::Relaxed);
            self.fed.lock().unwrap().extend_from_slice(samples);
        }
    }

    fn chunk(source: &str, index: u64, sample: f32) -> ProcessedAudioChunk {
        ProcessedAudioChunk {
            source_id: source.into(),
            data: vec![sample; CHUNK],
            sample_rate: PROCESSED_AUDIO_SAMPLE_RATE_HZ,
            num_frames: CHUNK,
            timestamp: Some(Duration::from_millis(index * 32)),
            metadata: Default::default(),
        }
    }

    /// The registry wiring `AppState` uses: the consumer is fed only while
    /// transcription runs and a session's consumer has opened the gate.
    struct Bus {
        registry: ProcessedAudioConsumerRegistry,
        tap: DiarizationBusTap,
        is_transcribing: Arc<AtomicBool>,
    }

    fn bus() -> Bus {
        let registry = ProcessedAudioConsumerRegistry::new();
        let is_transcribing = Arc::new(AtomicBool::new(true));
        let active = Arc::new(AtomicBool::new(false));
        let rx = registry
            .register_diarization({
                let is_transcribing = is_transcribing.clone();
                let active = active.clone();
                Arc::new(move || {
                    is_transcribing.load(Ordering::Relaxed) && active.load(Ordering::Relaxed)
                })
            })
            .unwrap();
        Bus {
            registry,
            tap: DiarizationBusTap { rx, active },
            is_transcribing,
        }
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn worker_lifecycle_second_source_unwind_fences_restart_until_lane_children_exit() {
        struct Lane(#[allow(dead_code)] ClusteringThreads);
        impl DiarizationLane for Lane {
            fn set_clock(&mut self, _: u64, _: ClockInterval) {}
            fn push(&mut self, _: &[f32]) {}
        }
        let generation = crate::worker_group::WorkerGeneration::default();
        let workers = generation.current();
        let bus = bus();
        let tap = bus.tap.clone();
        let transcribing = bus.is_transcribing.clone();
        let (release, held) = std::sync::mpsc::channel();
        let (failing, failed) = std::sync::mpsc::channel();
        let (stopping, stopped) = std::sync::mpsc::channel();
        workers
            .spawn_thread("diarization-bus-fixture", move || {
                let mut held = Some(held);
                let mut stopping = Some(stopping);
                run_bus_consumer(&tap, &AtomicBool::new(false), &transcribing, |source| {
                    let (done, draining) = std::sync::mpsc::channel::<()>();
                    if source == "second" {
                        failing.send(()).unwrap();
                        panic!("second source failed to initialize");
                    }
                    let held = held.take().unwrap();
                    let stopping = stopping.take().unwrap();
                    ClusteringThreads::start(
                        move |stop| {
                            std::thread::Builder::new().spawn(move || {
                                stopping.send(stop.clone()).unwrap();
                                let _ = held.recv();
                                drop(done);
                            })
                        },
                        move || {
                            std::thread::Builder::new().spawn(move || {
                                let _ = draining.recv();
                            })
                        },
                    )
                    .map(Lane)
                    .map_err(|_| LaneOpenError::Permanent("spawn"))
                });
            })
            .unwrap();
        wait_until("bus admission", || bus.tap.active.load(Ordering::Acquire));
        bus.registry.dispatch(chunk("first", 0, 0.1));
        let stop = stopped.recv_timeout(Duration::from_secs(5)).unwrap();
        bus.registry.dispatch(chunk("second", 0, 0.2));
        failed.recv_timeout(Duration::from_secs(5)).unwrap();
        let joined =
            crate::shared_runtime::block_on(workers.drain_session(Duration::from_millis(100)));
        let fenced = generation.begin().is_err();
        let signalled = stop.load(Ordering::Relaxed);
        release.send(()).unwrap();
        assert!(crate::shared_runtime::block_on(
            workers.drain_session(Duration::from_secs(5))
        ));
        assert!(
            signalled && fenced && !joined,
            "stop={signalled} fenced={fenced} joined={joined}"
        );
        generation.begin().unwrap();
    }

    #[test]
    fn worker_lifecycle_emitter_start_failure_joins_the_worker() {
        let (finished, joined) = std::sync::mpsc::channel();
        let result = ClusteringThreads::start(
            |stop| {
                std::thread::Builder::new().spawn(move || {
                    wait_until("worker stop on partial startup", || {
                        stop.load(Ordering::Relaxed)
                    });
                    finished.send(()).unwrap();
                })
            },
            || Err(std::io::Error::other("emitter spawn failed")),
        );
        assert!(result.is_err());
        joined.try_recv().unwrap();
    }

    /// Run the consumer on a thread over `feed`, then stop it. Returns the
    /// lanes by source id and the session counters.
    fn run_session(
        bus: &Bus,
        feed: impl FnOnce(&ProcessedAudioConsumerRegistry),
    ) -> (HashMap<String, CountingLane>, DiarizationBusStats) {
        let stop = Arc::new(AtomicBool::new(false));
        let lanes = Arc::new(Mutex::new(HashMap::<String, CountingLane>::new()));
        let consumer = std::thread::spawn({
            let tap = bus.tap.clone();
            let stop = stop.clone();
            let is_transcribing = bus.is_transcribing.clone();
            let lanes = lanes.clone();
            move || {
                run_bus_consumer(&tap, &stop, &is_transcribing, |source_id| {
                    let lane = CountingLane::default();
                    lanes
                        .lock()
                        .unwrap()
                        .insert(source_id.to_owned(), lane.clone());
                    Ok(lane)
                })
                .1
            }
        });
        wait_until("the consumer to open the gate", || {
            bus.tap.active.load(Ordering::Relaxed)
        });
        feed(&bus.registry);
        wait_until("the consumer to drain its queue", || bus.tap.rx.is_empty());
        stop.store(true, Ordering::Relaxed);
        let stats = consumer.join().unwrap();
        let lanes = lanes.lock().unwrap().clone();
        (lanes, stats)
    }

    /// The regression #702 is about. Thirty seconds of continuous audio must
    /// move the diarization clock by thirty seconds. Fed with the ASR
    /// accumulator's windows instead — what the ASR workers used to do — the
    /// same audio is presented as 2.0 s windows that each repeat the previous
    /// 0.5 s, so a clock counting them runs 2.0 / 1.5 = 1.33x fast.
    #[test]
    fn continuous_audio_moves_the_diarization_clock_by_its_own_duration() {
        const SECONDS: usize = 30;
        let chunks: Vec<ProcessedAudioChunk> = (0..(SECONDS * SR / CHUNK) as u64 + 1)
            .map(|index| chunk("mic", index, 0.1))
            .collect();
        let audio_samples = chunks.len() * CHUNK;

        // The bus consumer: every sample once.
        let bus = bus();
        let (lanes, stats) = run_session(&bus, |registry| {
            for chunk in &chunks {
                registry.dispatch(chunk.clone());
            }
        });
        let lane = &lanes["mic"];
        assert_eq!(lane.fed.lock().unwrap().len(), audio_samples);
        assert_eq!(
            lane.clock(),
            audio_samples as u64,
            "N seconds of audio is N seconds of diarization clock"
        );
        assert_eq!(*lane.first_position.lock().unwrap(), Some(0));
        assert_eq!(stats.fed_samples, audio_samples as u64);
        assert_eq!((stats.gap_events, stats.clock_resets), (0, 0));

        // The old feed: the accumulator's overlapping windows.
        let mut accumulators = HashMap::new();
        let mut windows = 0usize;
        let mut window_samples = 0usize;
        for chunk in &chunks {
            for segment in super::super::feed_source_accumulator(&mut accumulators, chunk) {
                windows += 1;
                window_samples += segment.audio.len();
            }
        }
        // The audio those windows actually cover: each window after the first
        // starts 0.5 s inside the previous one.
        let covered = window_samples - (windows - 1) * super::super::OVERLAP_FRAMES;
        assert!(covered <= audio_samples);
        let inflation = window_samples as f64 / covered as f64;
        assert!(
            inflation > 1.25,
            "the accumulator feed still overlaps (x{inflation:.3}); if it no longer does, \
             this comparison is out of date"
        );
        // The bus feed has none of it.
        assert_eq!(lane.clock() as usize, audio_samples);
    }

    #[test]
    fn each_source_gets_its_own_lane_on_its_own_capture_clock() {
        let bus = bus();
        let (lanes, stats) = run_session(&bus, |registry| {
            for index in 0..100u64 {
                registry.dispatch(chunk("mic", index, 0.25));
                registry.dispatch(chunk("system", 5_000 + index, -0.5));
            }
        });

        assert_eq!(lanes.len(), 2);
        let mic = &lanes["mic"];
        let system = &lanes["system"];
        assert!(mic.fed.lock().unwrap().iter().all(|sample| *sample == 0.25));
        assert!(
            system
                .fed
                .lock()
                .unwrap()
                .iter()
                .all(|sample| *sample == -0.5)
        );
        assert_eq!(mic.clock(), 100 * CHUNK as u64);
        assert_eq!(system.clock(), 5_100 * CHUNK as u64);
        assert_eq!(stats.fed_chunks, 200);
        assert_eq!(stats.gap_events, 0);
    }

    #[test]
    fn audio_dropped_from_a_full_queue_moves_the_clock_without_being_fed() {
        use crate::audio::consumer::DIARIZATION_CONSUMER_CAPACITY;

        let bus = bus();
        let overflow = 40usize;
        let total = DIARIZATION_CONSUMER_CAPACITY + overflow;
        // Fill the queue past its capacity before the consumer reads any of
        // it: the oldest chunks are dropped.
        bus.tap.active.store(true, Ordering::Relaxed);
        bus.registry.dispatch(chunk("mic", 0, 0.1));
        let mut lanes = Vec::new();
        let mut router = PerSourceDiarizationRouter::<CountingLane>::new();
        let first = bus.tap.rx.try_recv().unwrap();
        router.route(&first, |_| {
            let lane = CountingLane::default();
            lanes.push(lane.clone());
            Ok(lane)
        });
        for index in 1..=total as u64 {
            bus.registry.dispatch(chunk("mic", index, 0.1));
        }
        for queued in bus.tap.rx.try_iter() {
            router.route(&queued, |_| Err(LaneOpenError::Permanent("unavailable")));
        }

        let lane = &lanes[0];
        assert_eq!(
            lane.fed.lock().unwrap().len(),
            (1 + DIARIZATION_CONSUMER_CAPACITY) * CHUNK,
            "only the audio that survived the queue is fed"
        );
        assert_eq!(
            lane.clock(),
            (1 + total) as u64 * CHUNK as u64,
            "the clock still covers the dropped audio"
        );
        assert_eq!(router.stats().gap_events, 1);
        assert_eq!(router.stats().gap_samples, (overflow * CHUNK) as u64);
    }

    #[test]
    fn the_gate_is_open_only_while_a_session_reads_the_queue() {
        let bus = bus();
        // No session: nothing is queued for diarization.
        assert_eq!(
            bus.registry.dispatch(chunk("mic", 0, 0.1)).delivered_chunks,
            0
        );
        assert!(bus.tap.rx.is_empty());

        let (lanes, _) = run_session(&bus, |registry| {
            assert_eq!(registry.dispatch(chunk("mic", 1, 0.1)).delivered_chunks, 1);
        });
        assert_eq!(lanes["mic"].fed.lock().unwrap().len(), CHUNK);

        // The session ended: the gate is shut again.
        assert!(!bus.tap.active.load(Ordering::Relaxed));
        assert_eq!(
            bus.registry.dispatch(chunk("mic", 2, 0.1)).delivered_chunks,
            0
        );
    }

    #[test]
    fn audio_left_from_an_earlier_session_is_not_fed() {
        let bus = bus();
        bus.tap.active.store(true, Ordering::Relaxed);
        for index in 0..5 {
            bus.registry.dispatch(chunk("mic", index, 0.9));
        }
        bus.tap.active.store(false, Ordering::Relaxed);
        assert_eq!(bus.tap.rx.len(), 5);

        let (lanes, stats) = run_session(&bus, |registry| {
            registry.dispatch(chunk("mic", 100, 0.1));
        });
        let fed = lanes["mic"].fed.lock().unwrap().clone();
        assert_eq!(fed.len(), CHUNK);
        assert!(fed.iter().all(|sample| *sample == 0.1));
        assert_eq!(stats.fed_chunks, 1);
    }

    /// CodeRabbit state.rs:1087. Transcription is published before the speech
    /// session's consumer thread runs; a chunk dispatched in between reached
    /// ASR and was skipped for diarization.
    #[test]
    fn audio_dispatched_between_admission_and_the_consumers_start_is_fed() {
        let bus = bus();
        // An earlier session left audio in the queue.
        bus.tap.active.store(true, Ordering::Relaxed);
        for index in 0..3 {
            bus.registry.dispatch(chunk("mic", index, 0.9));
        }
        bus.tap.active.store(false, Ordering::Relaxed);
        bus.is_transcribing.store(false, Ordering::Relaxed);
        assert_eq!(bus.tap.rx.len(), 3);

        // The start command: open the queue, then publish the transcription.
        let admission = bus.tap.admit();
        assert!(
            bus.tap.rx.is_empty(),
            "stale audio is gone before admission"
        );
        assert_eq!(
            bus.registry
                .dispatch(chunk("mic", 99, 0.9))
                .delivered_chunks,
            0,
            "nothing is queued before the transcription is published"
        );
        bus.is_transcribing.store(true, Ordering::Relaxed);

        // The first chunk after the publish: ASR gets it, and so do the lanes,
        // though no consumer thread exists yet.
        assert_eq!(
            bus.registry
                .dispatch(chunk("mic", 100, 0.1))
                .delivered_chunks,
            1
        );

        // The speech session starts and takes the queue over.
        admission.hand_over();
        assert!(bus.tap.active.load(Ordering::Relaxed));
        let (lanes, stats) = run_session(&bus, |registry| {
            registry.dispatch(chunk("mic", 101, 0.1));
        });

        let lane = &lanes["mic"];
        let fed = lane.fed.lock().unwrap().clone();
        assert_eq!(fed.len(), 2 * CHUNK, "the first chunk was not skipped");
        assert!(fed.iter().all(|sample| *sample == 0.1));
        assert_eq!(
            *lane.first_position.lock().unwrap(),
            Some(100 * CHUNK as u64),
            "the lane starts at the capture position ASR starts at"
        );
        assert_eq!((stats.fed_chunks, stats.gap_events), (2, 0));
        assert!(!bus.tap.active.load(Ordering::Relaxed));
    }

    #[test]
    fn an_admission_no_session_takes_over_closes_the_queue_again() {
        let bus = bus();
        let admission = bus.tap.admit();
        assert!(bus.tap.active.load(Ordering::Relaxed));
        // The start failed before its speech thread ran.
        drop(admission);
        assert!(!bus.tap.active.load(Ordering::Relaxed));
        assert_eq!(
            bus.registry.dispatch(chunk("mic", 0, 0.1)).delivered_chunks,
            0
        );
    }

    #[test]
    fn a_new_clock_interval_gives_the_same_span_a_new_id() {
        let span = SessionSpeakerSpan {
            start: 5.0,
            end: 7.0,
            global_speaker: 2,
        };
        let id = |interval| local_lane_span_id("mic", &span, Some("speaker"), interval);
        let first = id(ClockInterval::default());
        assert_eq!(
            first,
            super::super::diarization_span_revision_id(
                LOCAL_LANE_PROVIDER,
                "mic",
                5.0,
                7.0,
                Some("speaker")
            ),
            "a lane whose clock never restarted keeps the plain id"
        );
        assert_eq!(
            first,
            id(ClockInterval::default()),
            "a span published again in the same interval keeps its id"
        );

        // The mic's clock restarts and the same speaker covers 5–7 s again.
        let restarted = id(ClockInterval {
            generation: 1,
            restart: 0,
            epoch: 1,
        });
        assert_ne!(restarted, first);
        // A second restart under the same generation is a third interval.
        let again = id(ClockInterval {
            generation: 1,
            restart: 1,
            epoch: 2,
        });
        assert_ne!(again, restarted);
        assert_ne!(again, first);
    }

    #[test]
    fn the_consumer_stops_when_transcription_stops() {
        let bus = bus();
        let stop = Arc::new(AtomicBool::new(false));
        let consumer = std::thread::spawn({
            let tap = bus.tap.clone();
            let stop = stop.clone();
            let is_transcribing = bus.is_transcribing.clone();
            move || {
                run_bus_consumer(&tap, &stop, &is_transcribing, |_| {
                    Ok(CountingLane::default())
                })
                .1
            }
        });
        wait_until("the consumer to open the gate", || {
            bus.tap.active.load(Ordering::Relaxed)
        });
        bus.is_transcribing.store(false, Ordering::Relaxed);
        let stats = consumer.join().unwrap();
        assert_eq!(stats, DiarizationBusStats::default());
        assert!(!bus.tap.active.load(Ordering::Relaxed));
    }

    #[test]
    fn lanes_run_next_to_every_provider_when_local_diarization_is_asked_for() {
        use LocalDiarizationHost::{LocalLabels, StreamingProvider};
        let providers = [
            (AsrProvider::LocalWhisper, LocalLabels),
            (
                AsrProvider::Api {
                    endpoint: String::new(),
                    api_key: String::new(),
                    model: String::new(),
                },
                LocalLabels,
            ),
            (
                AsrProvider::AssemblyAI {
                    api_key: String::new(),
                    enable_diarization: true,
                },
                StreamingProvider,
            ),
        ];
        for (provider, host) in &providers {
            assert_eq!(LocalDiarizationHost::for_provider(provider), *host);
        }

        for host in [LocalLabels, StreamingProvider] {
            assert!(!local_lanes_wanted(DiarizationMode::Off, host));
            // #703: the capture sources are the speakers; no lane runs.
            assert!(!local_lanes_wanted(DiarizationMode::SourceOnly, host));
            assert!(local_lanes_wanted(DiarizationMode::Local, host));
            assert!(local_lanes_wanted(DiarizationMode::Hybrid, host));
        }
        // `Provider` leaves speakers to a provider that has them.
        assert!(local_lanes_wanted(DiarizationMode::Provider, LocalLabels));
        assert!(!local_lanes_wanted(
            DiarizationMode::Provider,
            StreamingProvider
        ));
    }

    #[test]
    fn the_per_utterance_worker_never_runs_a_neural_engine() {
        let simple = per_utterance_diarization_config(DiarizationConfig::default());
        assert!(matches!(simple.backend, DiarizationBackend::Simple));

        let sortformer =
            per_utterance_diarization_config(DiarizationConfig::sortformer("model.onnx".into()));
        assert!(matches!(sortformer.backend, DiarizationBackend::Simple));
        assert_eq!(
            sortformer.max_speakers,
            DiarizationConfig::default().max_speakers
        );

        let clustering = per_utterance_diarization_config(DiarizationConfig::clustering(
            "seg.onnx".into(),
            "emb.onnx".into(),
            0.5,
        ));
        assert!(matches!(clustering.backend, DiarizationBackend::Simple));
        assert_eq!(
            clustering.max_speakers,
            DiarizationConfig::default().max_speakers,
            "the unbounded clustering cap does not leak into the Simple worker"
        );
    }

    /// CodeRabbit speech/mod.rs:7465. The window an ASR is given holds the
    /// audio of 0-0.512 s and of 1.024-2.528 s, joined end to end: half a
    /// second of capture time is missing from the PCM. The ASR places its
    /// words 1.2-1.4 s into that PCM, which is 1.712-1.912 s on the capture
    /// clock the lane's spans are on.
    #[test]
    fn a_transcript_after_a_capture_gap_is_labelled_at_its_capture_time() {
        let labels = LocalLaneLabels {
            spans: LocalDiarizationSpans::default(),
            timeline: Arc::new(Mutex::new(SpeakerTimeline::new("session"))),
        };
        let lane_span = |start, end, global_speaker| SessionSpeakerSpan {
            start,
            end,
            global_speaker,
        };
        let live = ClockInterval::default();
        labels.spans.record("mic", live, lane_span(1.15, 1.45, 3));
        labels.spans.record("mic", live, lane_span(1.65, 1.95, 7));

        let mut accumulator = super::super::AudioAccumulator::new();
        let mut segments = Vec::new();
        for index in (0..16).chain(32..79) {
            segments.extend(accumulator.feed(&chunk("mic", index, 0.1)));
        }
        assert_eq!(segments.len(), 1, "one full window");
        let segment = segments.remove(0);
        assert_eq!(segment.start_time, Duration::ZERO);
        assert_eq!(
            segment.capture_gaps,
            vec![super::super::CaptureGap {
                at: 8_192,
                missing: 8_192
            }]
        );

        let intervals = segment.capture_intervals(1.2, 1.4);
        assert_eq!(intervals.len(), 1, "no gap inside the transcript");
        let (start, end) = intervals[0];
        assert!((start - 1.712).abs() < 1e-9, "start is {start}");
        assert!((end - 1.912).abs() < 1e-9, "end is {end}");

        let transcript = TranscriptSegment {
            id: "after-the-gap".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "after the gap".into(),
            start_time: 1.2,
            end_time: 1.4,
            confidence: 1.0,
        };
        assert_eq!(
            labels
                .label_transcript(&segment, &transcript, TranscriptTiming::PcmOffsets)
                .unwrap(),
            crate::identity::local_cluster_key("mic", 7),
            "the speaker of 1.712-1.912 s of capture time"
        );
        assert_eq!(
            labels
                .label("mic", segment.clock_stretch, 1.2, 1.4)
                .unwrap(),
            crate::identity::local_cluster_key("mic", 3),
            "the PCM offsets as they are would find whoever spoke at 1.2-1.4 s"
        );

        // A transcript from before the gap is where the ASR put it.
        let early = TranscriptSegment {
            start_time: 0.1,
            end_time: 0.4,
            ..transcript
        };
        assert_eq!(segment.capture_intervals(0.1, 0.4), vec![(0.1, 0.4)]);
        assert_eq!(
            labels.label_transcript(&segment, &early, TranscriptTiming::PcmOffsets),
            None
        );
    }

    /// Lane labels over an empty span store, and a way to record a span.
    fn lane_labels() -> LocalLaneLabels {
        LocalLaneLabels {
            spans: LocalDiarizationSpans::default(),
            timeline: Arc::new(Mutex::new(SpeakerTimeline::new("session"))),
        }
    }

    fn record_span(labels: &LocalLaneLabels, start: f64, end: f64, global_speaker: u32) {
        labels.spans.record(
            "mic",
            ClockInterval::default(),
            SessionSpeakerSpan {
                start,
                end,
                global_speaker,
            },
        );
    }

    fn transcript_at(start_time: f64, end_time: f64) -> TranscriptSegment {
        TranscriptSegment {
            id: "transcript".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "words".into(),
            start_time,
            end_time,
            confidence: 0.9,
        }
    }

    /// CodeRabbit speech/mod.rs:7565. A cloud response with text and no
    /// `segments` gives its transcript the segment's own bounds, here 0 s and
    /// 7.016 s. Those are capture times already. The window has a 5 s gap
    /// 1.984 s in; mapped like an offset into the PCM, the end went on
    /// another 5 s, to 12.016 s, and the transcript was matched against
    /// whoever spoke for the five seconds after the window.
    #[test]
    fn a_transcript_of_the_whole_segment_is_not_shifted_by_the_segments_gaps() {
        let mut accumulator = super::super::AudioAccumulator::new();
        let mut segments = Vec::new();
        for index in 0..62 {
            segments.extend(accumulator.feed(&chunk("mic", index, 0.1)));
        }
        let mut late = chunk("mic", 0, 0.1);
        late.timestamp = Some(Duration::from_millis(6_984));
        segments.extend(accumulator.feed(&late));
        assert_eq!(segments.len(), 1, "one full window");
        let segment = segments.remove(0);
        assert_eq!(segment.start_time, Duration::ZERO);
        assert_eq!(segment.end_time, Duration::from_millis(7_016));
        assert_eq!(
            segment.capture_gaps,
            vec![super::super::CaptureGap {
                at: 62 * CHUNK,
                missing: 80_000
            }]
        );

        // What `asr::cloud` makes of a response without `segments`.
        let transcript = transcript_at(
            segment.start_time.as_secs_f64(),
            segment.end_time.as_secs_f64(),
        );
        let intervals =
            segment.transcript_capture_intervals(&transcript, TranscriptTiming::WholeSegment);
        assert_eq!(intervals.len(), 2, "the audio before the gap and after it");
        for (got, want) in intervals.iter().zip([(0.0, 1.984), (6.984, 7.016)]) {
            assert!(
                (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
                "{got:?} is not {want:?}"
            );
        }
        // The bounds read as PCM offsets: the end lands 5 s past the window.
        let shifted = segment.capture_intervals(transcript.start_time, transcript.end_time);
        let shifted_end = shifted.last().unwrap().1;
        assert!((shifted_end - 12.016).abs() < 1e-9, "end is {shifted_end}");

        let labels = lane_labels();
        // Speaker 3 is in the window's audio; 7 spoke through the gap and 9
        // after the window, both for longer.
        record_span(&labels, 0.0, 1.984, 3);
        record_span(&labels, 2.0, 6.9, 7);
        record_span(&labels, 7.1, 11.9, 9);
        assert_eq!(
            labels
                .label_transcript(&segment, &transcript, TranscriptTiming::WholeSegment)
                .unwrap(),
            crate::identity::local_cluster_key("mic", 3)
        );
    }

    /// CodeRabbit speech/mod.rs:1923. The lane heard A for 0-0.512 s, B for
    /// 0.512-2.048 s and A again for 2.048-3.584 s. The ASR queue dropped
    /// 0.512-2.048 s, so the ASR's window is A's audio alone, joined end to
    /// end, and a transcript 0.4-0.8 s into it is A's words. On the capture
    /// clock those words run from 0.4 s to 2.336 s; one span that long is
    /// mostly B, who is only in the audio the ASR never had.
    #[test]
    fn a_speaker_heard_only_in_audio_the_asr_dropped_does_not_label_the_transcript() {
        let (a, b) = (3, 7);
        let labels = lane_labels();
        record_span(&labels, 0.0, 0.512, a);
        record_span(&labels, 0.512, 2.048, b);
        record_span(&labels, 2.048, 3.584, a);

        let mut accumulator = super::super::AudioAccumulator::new();
        let mut segments = Vec::new();
        for index in (0..16).chain(64..111) {
            segments.extend(accumulator.feed(&chunk("mic", index, 0.1)));
        }
        assert_eq!(segments.len(), 1, "one full window");
        let segment = segments.remove(0);
        assert_eq!(segment.start_time, Duration::ZERO);
        assert_eq!(
            segment.capture_gaps,
            vec![super::super::CaptureGap {
                at: 16 * CHUNK,
                missing: 48 * CHUNK as u64
            }]
        );

        let transcript = transcript_at(0.4, 0.8);
        let intervals =
            segment.transcript_capture_intervals(&transcript, TranscriptTiming::PcmOffsets);
        assert_eq!(intervals.len(), 2, "the dropped audio is in neither");
        for (got, want) in intervals.iter().zip([(0.4, 0.512), (2.048, 2.336)]) {
            assert!(
                (got.0 - want.0).abs() < 1e-9 && (got.1 - want.1).abs() < 1e-9,
                "{got:?} is not {want:?}"
            );
        }
        assert_eq!(
            labels
                .label_transcript(&segment, &transcript, TranscriptTiming::PcmOffsets)
                .unwrap(),
            crate::identity::local_cluster_key("mic", a)
        );
        assert_eq!(
            labels
                .label("mic", segment.clock_stretch, 0.4, 2.336)
                .unwrap(),
            crate::identity::local_cluster_key("mic", b),
            "the one span from first word to last is mostly the dropped audio"
        );
    }

    #[test]
    fn transcripts_are_labelled_from_their_own_sources_lane() {
        let labels = LocalLaneLabels {
            spans: LocalDiarizationSpans::default(),
            timeline: Arc::new(Mutex::new(SpeakerTimeline::new("session"))),
        };
        let stretch = |generation| {
            Some(ClockStretch {
                generation,
                restart: 0,
            })
        };
        assert_eq!(
            labels.label("mic", stretch(0), 10.0, 12.0),
            None,
            "no lane yet"
        );

        let span = SessionSpeakerSpan {
            start: 10.0,
            end: 12.0,
            global_speaker: 2,
        };
        labels.spans.record("mic", ClockInterval::default(), span);
        let (id, label) = labels.label("mic", stretch(0), 10.5, 11.5).unwrap();
        assert_eq!(
            (id.clone(), label),
            crate::identity::local_cluster_key("mic", 2)
        );
        assert!(id.starts_with("local-cluster:"));
        assert_eq!(
            labels.label("mic", stretch(0), 30.0, 31.0),
            None,
            "not covered yet"
        );
        assert_eq!(
            labels.label("system", stretch(0), 10.5, 11.5),
            None,
            "another source's lane does not label this one"
        );

        // The mic's capture clock restarts. A transcript of the new clock at
        // the same seconds is not this speaker's until the lane says so.
        assert_eq!(
            labels.label("mic", stretch(1), 10.5, 11.5),
            None,
            "a span of the old clock does not label the new one"
        );
        labels.spans.record(
            "mic",
            ClockInterval {
                generation: 1,
                restart: 0,
                epoch: 1,
            },
            SessionSpeakerSpan {
                global_speaker: 5,
                ..span
            },
        );
        assert_eq!(
            labels.label("mic", stretch(1), 10.5, 11.5).unwrap(),
            crate::identity::local_cluster_key("mic", 5)
        );
        assert_eq!(
            labels.label("mic", stretch(0), 10.5, 11.5).unwrap(),
            crate::identity::local_cluster_key("mic", 2),
            "a late transcript of the old clock keeps the old clock's speaker"
        );
        assert_eq!(
            labels.label("mic", None, 10.5, 11.5),
            None,
            "a transcript with no one stretch of the clock keeps its own label"
        );
    }
}
