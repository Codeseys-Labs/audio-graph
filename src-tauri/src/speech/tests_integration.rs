//! Integration tests for the speech processor orchestration.
//!
//! Task #81 (loop 10, HIGH #3): the 2500-LOC `speech/mod.rs` had **zero**
//! integration tests. This suite covers both a real top-level speech
//! orchestrator fallback path and the lower-level diarization →
//! entity-extraction → temporal-knowledge-graph chain that
//! `emit_transcript_and_extract_with_meta` and `process_extraction_and_emit` wire up in
//! production.
//!
//! What these tests catch:
//! - Regression where the speaker label produced by diarization is not the
//!   same string the extractor tags as a `Person` entity in the graph (this
//!   would silently break the "who said what" relation).
//! - Regression where the transcript buffer overflow (500-item cap) stops
//!   working — a long session would leak memory.
//! - Regression where `TemporalKnowledgeGraph::process_extraction` stops
//!   accumulating across multiple segments.
//!
//! What these tests do NOT catch (future work):
//! - Whisper/cloud ASR segmentation boundary math.
//! - Backpressure propagation from extractors to the ASR input channel.
//! - AppHandle event listener ordering.
//! - LLM engine fallback chain (`try_native_llm` → `try_api_client` → rule-based).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::asr::assemblyai::AssemblyAiV3ParsedRevision;
use crate::audio::pipeline::ProcessedAudioChunk;
use crate::diarization::{
    DiarizationConfig, DiarizationInput, DiarizationWorker, DiarizedTranscript,
};
use crate::events::{AsrSpanRevisionPayload, AsrSpanStability, StageStatus};
use crate::graph::entities::GraphSnapshot;
use crate::graph::extraction::RuleBasedExtractor;
use crate::graph::temporal::TemporalKnowledgeGraph;
use crate::llm::{ApiClient, LlmExecutor, LlmSlot, MistralRsEngine, OpenRouterClient};
use crate::persistence::TranscriptEventWriter;
use crate::projection_scheduler::ProjectionSchedulers;
use crate::projections::TranscriptLedger;
use crate::settings::{AsrProvider, LlmProvider};
use crate::state::{ProjectionRuntimeHandle, TranscriptSegment};
use audio_graph_ipc_contract::runtime_diagnostic::{
    RuntimeDiagnostic, RuntimeDiagnosticContext, RuntimeErrorCode, RuntimeErrorDiagnostic,
    RuntimeOperation, RuntimeSafeRecoveryAction, RuntimeTransport,
};

use super::{
    SpeechChannels, SpeechConfig, SpeechShared, TARGET_FRAMES, TranscriptProcessingContext,
    emit_provider_span_revision_payload, normalize_assemblyai_v3_revision_for_side_effects,
    run_speech_processor,
};

fn unique_tempdir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = crate::storage_roots::test_root::process_root().join(format!(
        "audio-graph-speech-integration-{}-{}-{}-{}",
        label,
        std::process::id(),
        nanos,
        n
    ));
    fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

/// Review fix (adr0045/bf5d-deferred-retry): this file builds `SpeechShared`/
/// `TranscriptProcessingContext` inline, with real (non-mocked) LLM executor
/// state and a real `TranscriptEventWriter` — a genuine final ASR revision
/// driven through here reaches the SAME real dispatch tail production uses,
/// including `finish_projection_scheduler_job` -> `fail_*_in_flight`, which
/// arms a REAL wall-clock (~60s) deferred-retry clock thread
/// (`spawn_deferred_lane_observation`, ADR-0045 decision 3) on the very first
/// under-budget failure. With no LLM engine configured, generation always
/// fails here, so any test in this file that reaches a final revision arms
/// one. Unlike `speech::tests_status`'s `drain_app_writers`, this file has no
/// `AppState` to hang a shared cleanup helper off of — each test builds its
/// own fresh `projection_lane_stopping`/`projection_job_workers` Arcs inline.
/// Call this at the end of any such test with those two Arcs: it mirrors
/// `stop_capture_impl`'s real Stop path (set the flag, then wait for
/// self-deregistration) so a clock thread this test armed cannot outlive it
/// waiting out a real ~60s deadline against already-torn-down temp-dir state.
fn stop_and_drain_projection_lane(
    projection_lane_stopping: &Arc<AtomicBool>,
    projection_job_workers: &crate::state::ProjectionJobRegistry,
) {
    projection_lane_stopping.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let empty = projection_job_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty();
        if empty {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "projection job/clock threads did not drain within the test timeout"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct DataDirGuard {
    _home_lock: std::sync::MutexGuard<'static, ()>,
    prev_data_dir: Option<std::ffi::OsString>,
    prev_home: Option<std::ffi::OsString>,
    prev_userprofile: Option<std::ffi::OsString>,
}

#[test]
fn home_guard_isolates_session_storage_and_recovery() {
    crate::user_data::check_home_guard(DataDirGuard::set);
}

impl DataDirGuard {
    #[allow(unsafe_code)]
    fn set(dir: &Path) -> Self {
        let home_lock = crate::sessions::TEST_HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::storage_roots::test_root::assert_owned(dir);
        let prev_data_dir = std::env::var_os(crate::user_data::DATA_DIR_ENV);
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");
        unsafe {
            std::env::set_var(crate::user_data::DATA_DIR_ENV, dir);
            std::env::set_var("HOME", dir);
            std::env::set_var("USERPROFILE", dir);
        }
        Self {
            _home_lock: home_lock,
            prev_data_dir,
            prev_home,
            prev_userprofile,
        }
    }
}

impl Drop for DataDirGuard {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        unsafe {
            match &self.prev_data_dir {
                Some(value) => std::env::set_var(crate::user_data::DATA_DIR_ENV, value),
                None => std::env::remove_var(crate::user_data::DATA_DIR_ENV),
            }
            match &self.prev_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.prev_userprofile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }
}

fn wait_until(label: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {label}");
}

/// Build a `DiarizationInput` with synthetic audio at a given RMS amplitude.
/// The Simple diarization backend clusters by energy/ZCR features; picking
/// distinct amplitudes lets us control whether two inputs map to the same
/// speaker or not.
fn make_input(text: &str, start_s: f64, end_s: f64, amplitude: f32) -> DiarizationInput {
    // 0.5 s of audio at 16 kHz mono — enough for the Simple backend to
    // compute stable RMS / ZCR / spectral-centroid features.
    let num_samples = ((end_s - start_s) * 16_000.0) as usize;
    let audio: Vec<f32> = (0..num_samples)
        .map(|i| {
            // Alternating sign so zero-crossing-rate is non-trivial.
            if i % 2 == 0 { amplitude } else { -amplitude }
        })
        .collect();

    DiarizationInput {
        transcript: TranscriptSegment {
            id: uuid::Uuid::new_v4().to_string(),
            source_id: "integration-test".to_string(),
            speaker_id: None,
            speaker_label: None,
            text: text.to_string(),
            start_time: start_s,
            end_time: end_s,
            confidence: 0.95,
        },
        speech_audio: audio,
        speech_start_time: Duration::from_secs_f64(start_s),
        speech_end_time: Duration::from_secs_f64(end_s),
    }
}

/// Drive a single input through the diarize → extract → graph-update
/// mini-pipeline (the parts of `emit_transcript_and_extract_with_meta` /
/// `process_extraction_and_emit` that don't touch `AppHandle`).
fn process_one(
    worker: &mut DiarizationWorker,
    buffer: &Arc<RwLock<VecDeque<TranscriptSegment>>>,
    extractor: &RuleBasedExtractor,
    graph: &Arc<Mutex<TemporalKnowledgeGraph>>,
    input: DiarizationInput,
) -> DiarizedTranscript {
    // Step 1: diarize.
    let diarized = worker.process_input(input);

    // Step 2: ring-buffer append (500-item cap, matches
    // `emit_transcript_and_extract_with_meta` lines 364-370).
    if let Ok(mut buf) = buffer.write() {
        buf.push_back(diarized.segment.clone());
        if buf.len() > 500 {
            buf.pop_front();
        }
    }

    // Step 3: rule-based extraction using the diarized speaker label —
    // this is the contract between stages: the label flows through as the
    // Person entity key.
    let speaker = diarized
        .segment
        .speaker_label
        .clone()
        .unwrap_or_else(|| "Unknown".to_string());
    let extraction = extractor.extract(&speaker, &diarized.segment.text);

    // Step 4: graph update (matches `process_extraction_and_emit` lines
    // 258-263).
    if !extraction.entities.is_empty() {
        let mut g = graph.lock().expect("graph mutex poisoned");
        g.process_extraction(
            &extraction,
            diarized.segment.start_time,
            &speaker,
            &diarized.segment.id,
        );
    }

    diarized
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn speech_processor_missing_whisper_falls_back_to_diarization_only() {
    let dir = unique_tempdir("missing-whisper-fallback");
    let _guard = DataDirGuard::set(&dir);

    // Shared process-wide gtk app handle (seed audio-graph-65f0).
    let app_handle = super::shared_test_app_handle();
    let models_dir = dir.join("models");
    fs::create_dir(&models_dir).expect("create temp models dir");

    let (processed_tx, processed_rx) = crossbeam_channel::unbounded();
    let is_transcribing = Arc::new(AtomicBool::new(true));
    processed_tx
        .send(ProcessedAudioChunk {
            source_id: "integration-source".into(),
            data: vec![0.25; TARGET_FRAMES],
            sample_rate: 16_000,
            num_frames: TARGET_FRAMES,
            timestamp: Some(Duration::from_secs(0)),
            metadata: Default::default(),
        })
        .expect("send synthetic processed audio");
    drop(processed_tx);

    let transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> =
        Arc::new(RwLock::new(VecDeque::new()));
    let pipeline_status = crate::status::StatusAuthority::detached();
    let graph_snapshot = Arc::new(RwLock::new(GraphSnapshot::default()));
    let knowledge_graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
    let graph_extractor = Arc::new(RuleBasedExtractor::new());
    let llm_engine: Arc<Mutex<LlmSlot>> = Arc::default();
    let api_client: Arc<Mutex<Option<ApiClient>>> = Arc::new(Mutex::new(None));
    let mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>> = Arc::new(Mutex::new(None));
    let openrouter_client: Arc<Mutex<Option<OpenRouterClient>>> = Arc::new(Mutex::new(None));
    let llm_executor = LlmExecutor::new(
        llm_engine.clone(),
        api_client.clone(),
        openrouter_client.clone(),
        mistralrs_engine.clone(),
    );
    let transcript_event_writer = Arc::new(Mutex::new(Some(
        TranscriptEventWriter::spawn("test-session")
            .expect("fallback fixture needs a durable transcript writer"),
    )));
    let projection_job_workers = Arc::new(Mutex::new(Vec::new()));
    let projection_lane_stopping = Arc::new(AtomicBool::new(false));

    run_speech_processor(
        SpeechChannels {
            processed_rx,
            is_transcribing,
        },
        SpeechShared {
            workers: Arc::default(),
            transcript_buffer: transcript_buffer.clone(),
            transcript_producer: Arc::new(crate::persistence::TranscriptProducers::default())
                .register(Default::default()),
            transcript_writer: Arc::new(Mutex::new(None)),
            display_transcript_write_misses: Arc::new(AtomicU64::new(0)),
            retired_session_workers: Arc::new(Mutex::new(Vec::new())),
            transcript_event_writer: transcript_event_writer.clone(),
            transcript_ledger: Arc::new(Mutex::new(crate::projections::TranscriptLedger::new(
                "test-session",
            ))),
            speaker_timeline: Arc::new(Mutex::new(crate::projections::SpeakerTimeline::new(
                "test-session",
            ))),
            projection_schedulers: Arc::new(Mutex::new(
                crate::projection_scheduler::ProjectionSchedulers::new("test-session"),
            )),
            projection_runtime: crate::state::ProjectionRuntimeHandle::in_memory_for_tests(
                "test-session",
            ),
            projection_job_workers: projection_job_workers.clone(),
            projection_lane_stopping: projection_lane_stopping.clone(),
            active_session_id: Arc::new(RwLock::new("test-session".to_string())),
            pipeline_status: pipeline_status.clone(),
            app_handle,
            knowledge_graph,
            graph_snapshot,
            graph_extractor,
            llm_engine,
            local_resource_scheduler: crate::settings::compute::scheduler(),
            api_client,
            mistralrs_engine,
            llm_executor,
            pending_agent_proposals: Arc::new(Mutex::new(HashMap::new())),
            local_diarization: Default::default(),
            capture_manager: Default::default(),
            source_attribution: Default::default(),
        },
        SpeechConfig {
            local_compute: Default::default(),
            models_dir,
            vad_min_silence_ms: 300,
            vad_max_utterance_secs: 15,
            llm_provider: LlmProvider::default(),
            llm_allow_cloud_fallbacks: true,
            provider_content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
            diarization_mode: crate::settings::DiarizationMode::default(),
            audio_routing: Default::default(),
        },
        AsrProvider::LocalWhisper,
        "missing-whisper.bin".to_string(),
    );

    let writer = transcript_event_writer.lock().unwrap().take().unwrap();
    assert!(writer.shutdown_with_timeout(Duration::from_secs(3)));
    stop_and_drain_projection_lane(&projection_lane_stopping, &projection_job_workers);

    let buffer = transcript_buffer.read().expect("transcript buffer lock");
    assert_eq!(
        buffer.len(),
        1,
        "fallback should produce one placeholder segment"
    );
    let segment = buffer.front().expect("placeholder transcript segment");
    assert_eq!(segment.source_id, "integration-source");
    assert_eq!(segment.text, "[speech]");
    assert!(
        segment.speaker_id.is_some(),
        "diarization should assign speaker_id"
    );
    assert!(
        segment.speaker_label.is_some(),
        "diarization should assign speaker_label"
    );

    let status = pipeline_status.snapshot();
    let status = status.stages();
    let expected_diagnostic = RuntimeDiagnostic::Runtime(RuntimeErrorDiagnostic::new(
        RuntimeErrorCode::ProviderUnavailable,
        false,
        RuntimeSafeRecoveryAction::ChooseSupportedProvider,
        RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
            .with_transport(RuntimeTransport::Native),
    ));
    assert!(
        matches!(
            &status.asr,
            StageStatus::Error { diagnostic } if diagnostic == &expected_diagnostic
        ),
        "missing local model should mark ASR as an error, got {:?}",
        status.asr
    );
    // audio-graph-586b: this test's default-features build compiles neither
    // `diarization` nor `diarization-clustering`, so the honest selection
    // path in `make_diarization_config` reports the Simple fallback as
    // `Degraded` rather than a healthy-looking `Running` — the segment above
    // still gets a `speaker_id`/`speaker_label` (Simple ran), but the stage
    // status must say so, not hide it. See
    // `diarization_mode_provider_without_engine_compiled_reports_degradation`
    // in `speech::tests_status` for a config-only assertion on the exact
    // reason code (review follow-up: the previous pointer here,
    // `diarization_degradation_message`, named a test that never existed).
    //
    // `reason` is the stable `snake_case` wire code
    // (`DiarizationDegradationReason::as_wire_code`), NOT English prose —
    // review follow-up, audio-graph-586b: the original fix shipped hardcoded
    // English here, bypassing this crate's existing typed + translated
    // degradation vocabulary; the frontend now renders a real translation
    // keyed off this code in every locale.
    // The expected code is feature-dependent: the CI optional-feature smoke
    // compiles `diarization-clustering`, where the honest reason for a bare
    // test environment is the missing clustering assets, not a missing engine.
    #[cfg(feature = "diarization-clustering")]
    let expected_reason = "clustering_assets_not_downloaded";
    #[cfg(all(feature = "diarization", not(feature = "diarization-clustering")))]
    let expected_reason = "asset_not_downloaded";
    #[cfg(not(any(feature = "diarization", feature = "diarization-clustering")))]
    let expected_reason = "engine_not_compiled";
    let expected_code = if cfg!(any(
        feature = "diarization",
        feature = "diarization-clustering"
    )) {
        RuntimeErrorCode::ProviderUnavailable
    } else {
        RuntimeErrorCode::Unsupported
    };
    let expected_diagnostic = RuntimeErrorDiagnostic::new(
        expected_code,
        false,
        RuntimeSafeRecoveryAction::ReviewConfiguration,
        RuntimeDiagnosticContext::new(RuntimeOperation::Transcription)
            .with_transport(RuntimeTransport::Native),
    )
    .into();
    assert!(
        matches!(
            &status.diarization,
            StageStatus::Degraded { reason, diagnostic } if reason.as_wire_code() == expected_reason && diagnostic == &expected_diagnostic
        ),
        "a session whose configured diarization engine cannot run must report \
         Degraded {{ reason: {expected_reason:?} }}, not a healthy-looking \
         Running, got {:?}",
        status.diarization
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// audio-graph-653a findings 2 + 4 regression: `run_deepgram_event_receiver`
/// must keep processing drained `Transcript` events that arrive AFTER an idle
/// `recv_timeout` tick, and must only exit once `event_rx` actually
/// disconnects — never because some external flag went false. The pre-fix
/// version took an `is_transcribing: Arc<AtomicBool>` and (a) broke out of
/// the loop on the very next 500ms timeout tick once that flag cleared, and
/// (b) discarded an already-dequeued event outright if the flag had cleared
/// in between — both of which threw away exactly the drained tail-of-utterance
/// events the client-side close-drain fix (deepgram.rs) exists to recover.
/// This test proves neither failure mode survives: a second transcript sent
/// after a tick that is long enough to have tripped the old flag-check still
/// reaches the transcript buffer, and the thread only exits once the sender
/// side of `event_rx` is fully dropped.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_event_receiver_survives_an_idle_tick_and_exits_only_on_channel_close() {
    let data_dir = unique_tempdir("deepgram-event-receiver");
    let _guard = DataDirGuard::set(&data_dir);
    let app_handle = super::shared_test_app_handle();
    let session_id = "deepgram-event-receiver-session";
    let models_dir = std::env::temp_dir().join(format!(
        "audio-graph-deepgram-receiver-test-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&models_dir).expect("create temp models dir");

    let transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> =
        Arc::new(RwLock::new(VecDeque::new()));
    let pipeline_status = crate::status::StatusAuthority::detached();
    let graph_snapshot = Arc::new(RwLock::new(GraphSnapshot::default()));
    let knowledge_graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
    let graph_extractor = Arc::new(RuleBasedExtractor::new());
    let llm_engine: Arc<Mutex<LlmSlot>> = Arc::default();
    let api_client: Arc<Mutex<Option<ApiClient>>> = Arc::new(Mutex::new(None));
    let mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>> = Arc::new(Mutex::new(None));
    let openrouter_client: Arc<Mutex<Option<OpenRouterClient>>> = Arc::new(Mutex::new(None));
    let llm_executor = LlmExecutor::new(
        llm_engine.clone(),
        api_client.clone(),
        openrouter_client.clone(),
        mistralrs_engine.clone(),
    );
    // A real (not `None`) canonical writer -- `record_asr_span_revision_event`
    // refuses to advance the ledger (and therefore never pushes to
    // `transcript_buffer`) without one, matching the production wiring
    // `run_deepgram_speech_processor` provides.
    let transcript_event_writer = Arc::new(Mutex::new(TranscriptEventWriter::spawn(session_id)));
    assert!(
        transcript_event_writer.lock().unwrap().is_some(),
        "integration fixture requires an accepting canonical writer"
    );

    let projection_job_workers: crate::state::ProjectionJobRegistry =
        Arc::new(Mutex::new(Vec::new()));
    let projection_lane_stopping = Arc::new(AtomicBool::new(false));
    let shared = SpeechShared {
        workers: Arc::default(),
        transcript_buffer: transcript_buffer.clone(),
        transcript_producer: Arc::new(crate::persistence::TranscriptProducers::default())
            .register(Default::default()),
        transcript_writer: Arc::new(Mutex::new(None)),
        display_transcript_write_misses: Arc::new(AtomicU64::new(0)),
        retired_session_workers: Arc::new(Mutex::new(Vec::new())),
        transcript_event_writer,
        transcript_ledger: Arc::new(Mutex::new(crate::projections::TranscriptLedger::new(
            session_id,
        ))),
        speaker_timeline: Arc::new(Mutex::new(crate::projections::SpeakerTimeline::new(
            session_id,
        ))),
        projection_schedulers: Arc::new(Mutex::new(
            crate::projection_scheduler::ProjectionSchedulers::new(session_id),
        )),
        projection_runtime: crate::state::ProjectionRuntimeHandle::in_memory_for_tests(session_id),
        active_session_id: Arc::new(RwLock::new(session_id.to_string())),
        pipeline_status: pipeline_status.clone(),
        app_handle,
        knowledge_graph,
        graph_snapshot,
        graph_extractor,
        llm_engine,
        local_resource_scheduler: crate::settings::compute::scheduler(),
        api_client,
        mistralrs_engine,
        llm_executor,
        pending_agent_proposals: Arc::new(Mutex::new(HashMap::new())),
        local_diarization: Default::default(),
        capture_manager: Default::default(),
        source_attribution: Default::default(),
        projection_job_workers: projection_job_workers.clone(),
        projection_lane_stopping: projection_lane_stopping.clone(),
    };
    let config = SpeechConfig {
        local_compute: Default::default(),
        models_dir: models_dir.clone(),
        vad_min_silence_ms: 300,
        vad_max_utterance_secs: 15,
        llm_provider: LlmProvider::default(),
        llm_allow_cloud_fallbacks: true,
        provider_content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        diarization_mode: crate::settings::DiarizationMode::default(),
        audio_routing: Default::default(),
    };
    let source_id_hint = Arc::new(RwLock::new(Some("integration-source".to_string())));

    let (event_tx, event_rx) =
        crossbeam_channel::bounded::<crate::asr::deepgram::DeepgramEvent>(16);
    let receiver_thread = std::thread::spawn(move || {
        // `false`: no real `DeepgramConfig` is involved in this direct-drive
        // test, so there is no provider-native-diarization signal to thread
        // through — see the longer comment at the other call site in this
        // file for why `false` matches this suite's pre-existing behavior.
        super::run_deepgram_event_receiver(event_rx, shared, config, source_id_hint, 0, false);
    });

    let transcript_event =
        |text: &str, start: f64| crate::asr::deepgram::DeepgramEvent::Transcript {
            text: text.to_string(),
            confidence: 0.9,
            is_final: true,
            speech_final: true,
            start,
            duration: 0.5,
            words: Vec::new(),
            channel_scope: None,
        };

    event_tx
        .send(transcript_event("first drained tail", 0.0))
        .expect("send first transcript");
    wait_until("first drained transcript to land", || {
        transcript_buffer
            .read()
            .map(|buf| buf.len() == 1)
            .unwrap_or(false)
    });

    // Sleep well past one `recv_timeout(500ms)` tick. The pre-fix receiver
    // treated a cleared `is_transcribing` flag as its exit signal on exactly
    // this kind of idle tick; this test never sets any such flag at all —
    // the receiver must still be alive and processing afterward.
    std::thread::sleep(Duration::from_millis(700));

    event_tx
        .send(transcript_event("second drained tail", 1.0))
        .expect("send second transcript");
    wait_until("second drained transcript to land", || {
        transcript_buffer
            .read()
            .map(|buf| buf.len() == 2)
            .unwrap_or(false)
    });

    {
        let buffer = transcript_buffer.read().expect("transcript buffer lock");
        let texts: Vec<&str> = buffer.iter().map(|seg| seg.text.as_str()).collect();
        assert_eq!(texts, vec!["first drained tail", "second drained tail"]);
    }

    // Dropping the sender is the ONLY thing that should end the receiver
    // thread now — it must exit promptly once `event_rx` disconnects, and
    // must not have exited (or hung) before this point. Joined through a
    // bounded watcher (not a direct `.join()`) so a regression that hangs
    // the receiver fails this test instead of hanging the whole suite.
    drop(event_tx);
    let (join_done_tx, join_done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = join_done_tx.send(receiver_thread.join());
    });
    join_done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("event receiver thread must exit within 3s of the channel disconnecting")
        .expect("event receiver thread must exit cleanly once the channel disconnects");

    stop_and_drain_projection_lane(&projection_lane_stopping, &projection_job_workers);
    let _ = fs::remove_dir_all(&models_dir);
}

/// Load the raw wire message at `messages[index]` from a `fixtures/asr/`
/// event fixture and replay it through the real Deepgram message handler,
/// so a test drives the exact same parsing path production does instead of
/// hand-building a `DeepgramEvent` literal that can drift from the fixture
/// it claims to mirror.
fn load_deepgram_fixture_event(
    relative_path: &str,
    index: usize,
) -> crate::asr::deepgram::DeepgramEvent {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("asr")
        .join(relative_path);
    let body = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read fixture {}: {error}", path.display()));
    let fixture: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("failed to parse fixture {}: {error}", path.display()));
    let raw = fixture["messages"][index]["raw"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "{}: messages[{index}].raw missing/not a string",
                path.display()
            )
        });
    let (tx, rx) = crossbeam_channel::unbounded::<crate::asr::deepgram::DeepgramEvent>();
    crate::asr::deepgram::handle_server_message(raw, &tx);
    rx.try_recv()
        .unwrap_or_else(|_| panic!("{}: messages[{index}] produced no event", path.display()))
}

/// audio-graph-4aed: production diarization discarded per-word speaker
/// indices. `run_deepgram_event_receiver` derived a final's speaker from
/// `words.first()` alone, so a final whose words evidence a mid-final turn
/// change (Deepgram sets a per-WORD `speaker`, not a per-final one) was
/// attributed entirely to whichever speaker uttered the first word —
/// field-measured: ~18% turn recall, 97.6% of speech time collapsed onto one
/// speaker on a 2-person podcast.
///
/// Three checks, each driven through the real `run_deepgram_event_receiver`
/// thread:
///
/// 1. The exact multi-speaker final already covered by the
///    diarization-ledger normalizer fixture (message index 1 of
///    `fixtures/asr/deepgram/diarization_revisions.json` — the "hello world"
///    final, `hello` on speaker 0 followed by `world` on speaker 1) gets
///    replayed from that fixture file through the real Deepgram message
///    parser, not a hand-built literal, and must land as two segments with
///    coherent per-run span ids/revisions instead of one segment carrying
///    only `words.first()`'s speaker.
/// 2. A final whose words carry a `punctuated_word` (production sets
///    `punctuate=true`, so real words always do) must keep that
///    punctuation/capitalization in each split run's text, not fall back to
///    the raw lowercase `word` token.
/// 3. A final whose runs' word-starts round to the same span-id millisecond
///    must still get distinct span ids — group (1)'s and (2)'s span ids are
///    always naturally far enough apart in this fixture data to skip this
///    guard, so it needs its own crafted timestamps.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_multi_speaker_final_splits_into_per_run_segments() {
    let data_dir = unique_tempdir("deepgram-multi-speaker-final");
    let _guard = DataDirGuard::set(&data_dir);
    let app_handle = super::shared_test_app_handle();
    let session_id = "deepgram-multi-speaker-final-session";
    let models_dir = std::env::temp_dir().join(format!(
        "audio-graph-deepgram-multi-speaker-test-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&models_dir).expect("create temp models dir");

    let transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> =
        Arc::new(RwLock::new(VecDeque::new()));
    let pipeline_status = crate::status::StatusAuthority::detached();
    let graph_snapshot = Arc::new(RwLock::new(GraphSnapshot::default()));
    let knowledge_graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
    let graph_extractor = Arc::new(RuleBasedExtractor::new());
    let llm_engine: Arc<Mutex<LlmSlot>> = Arc::default();
    let api_client: Arc<Mutex<Option<ApiClient>>> = Arc::new(Mutex::new(None));
    let mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>> = Arc::new(Mutex::new(None));
    let openrouter_client: Arc<Mutex<Option<OpenRouterClient>>> = Arc::new(Mutex::new(None));
    let llm_executor = LlmExecutor::new(
        llm_engine.clone(),
        api_client.clone(),
        openrouter_client.clone(),
        mistralrs_engine.clone(),
    );
    let transcript_event_writer = Arc::new(Mutex::new(TranscriptEventWriter::spawn(session_id)));
    assert!(
        transcript_event_writer.lock().unwrap().is_some(),
        "integration fixture requires an accepting canonical writer"
    );

    let projection_job_workers: crate::state::ProjectionJobRegistry =
        Arc::new(Mutex::new(Vec::new()));
    let projection_lane_stopping = Arc::new(AtomicBool::new(false));
    let transcript_ledger = Arc::new(Mutex::new(crate::projections::TranscriptLedger::new(
        session_id,
    )));
    let shared = SpeechShared {
        workers: Arc::default(),
        transcript_buffer: transcript_buffer.clone(),
        transcript_producer: Arc::new(crate::persistence::TranscriptProducers::default())
            .register(Default::default()),
        transcript_writer: Arc::new(Mutex::new(None)),
        display_transcript_write_misses: Arc::new(AtomicU64::new(0)),
        retired_session_workers: Arc::new(Mutex::new(Vec::new())),
        transcript_event_writer,
        transcript_ledger: transcript_ledger.clone(),
        speaker_timeline: Arc::new(Mutex::new(crate::projections::SpeakerTimeline::new(
            session_id,
        ))),
        projection_schedulers: Arc::new(Mutex::new(
            crate::projection_scheduler::ProjectionSchedulers::new(session_id),
        )),
        projection_runtime: crate::state::ProjectionRuntimeHandle::in_memory_for_tests(session_id),
        active_session_id: Arc::new(RwLock::new(session_id.to_string())),
        pipeline_status: pipeline_status.clone(),
        app_handle,
        knowledge_graph,
        graph_snapshot,
        graph_extractor,
        llm_engine,
        local_resource_scheduler: crate::settings::compute::scheduler(),
        api_client,
        mistralrs_engine,
        llm_executor,
        pending_agent_proposals: Arc::new(Mutex::new(HashMap::new())),
        local_diarization: Default::default(),
        capture_manager: Default::default(),
        source_attribution: Default::default(),
        projection_job_workers: projection_job_workers.clone(),
        projection_lane_stopping: projection_lane_stopping.clone(),
    };
    let config = SpeechConfig {
        local_compute: Default::default(),
        models_dir: models_dir.clone(),
        vad_min_silence_ms: 300,
        vad_max_utterance_secs: 15,
        llm_provider: LlmProvider::default(),
        llm_allow_cloud_fallbacks: true,
        provider_content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
        diarization_mode: crate::settings::DiarizationMode::default(),
        audio_routing: Default::default(),
    };
    let source_id = "integration-source".to_string();
    let source_id_hint = Arc::new(RwLock::new(Some(source_id.clone())));

    let (event_tx, event_rx) =
        crossbeam_channel::bounded::<crate::asr::deepgram::DeepgramEvent>(16);
    // max_speakers = 0 ("no cap") so the raw Deepgram speaker indices pass
    // through unchanged (0 -> "Speaker 0", 1 -> "Speaker 1").
    let receiver_thread = std::thread::spawn(move || {
        // `false`: no real `DeepgramConfig` is involved in this direct-drive
        // test, so there is no provider-native-diarization signal to thread
        // through — see the longer comment at the other call site in this
        // file for why `false` matches this suite's pre-existing behavior.
        super::run_deepgram_event_receiver(event_rx, shared, config, source_id_hint, 0, false);
    });

    // --- Check 1: fixture-sourced multi-speaker final --------------------
    // `messages[1]` in the diarization-ledger normalizer fixture is the
    // "hello world" final: start=1.0, duration=1.5, hello@[1.0,1.5) speaker
    // 0, world@[1.5,2.5) speaker 1, confidence=0.75. Loaded from the fixture
    // file and replayed through the real parser (`handle_server_message`),
    // not hand-built, so this test tracks fixture drift instead of a
    // manual copy of it.
    let fixture_event = load_deepgram_fixture_event("deepgram/diarization_revisions.json", 1);
    event_tx
        .send(fixture_event)
        .expect("send fixture multi-speaker final");

    wait_until(
        "fixture multi-speaker final to split into two segments",
        || {
            transcript_buffer
                .read()
                .map(|buf| buf.len() == 2)
                .unwrap_or(false)
        },
    );

    {
        let buffer = transcript_buffer.read().expect("transcript buffer lock");
        let segments: Vec<&TranscriptSegment> = buffer.iter().collect();
        assert_eq!(
            segments.len(),
            2,
            "a mid-final speaker change must split into two segments, not collapse onto \
             words.first()'s speaker"
        );

        assert_eq!(segments[0].text, "hello");
        assert_eq!(segments[0].speaker_label.as_deref(), Some("Speaker 0"));
        assert_eq!(segments[0].start_time, 1.0);
        assert_eq!(segments[0].end_time, 1.5);

        assert_eq!(segments[1].text, "world");
        assert_eq!(
            segments[1].speaker_label.as_deref(),
            Some("Speaker 1"),
            "run 1's words must not be silently attributed to run 0's speaker"
        );
        assert_eq!(segments[1].start_time, 1.5);
        assert_eq!(segments[1].end_time, 2.5);
    }

    // Span-id / revision coherence: two independent spans, not one span
    // silently overwritten by the second run. Run 0 keeps the
    // `provider_start_span_id` convention keyed on the final's own start
    // (so a live interim at that span would have been closed out exactly as
    // the single-run path does); run 1 is a brand-new span keyed on its own
    // later start time. Both are first revisions with nothing superseded,
    // since no interim ever announced either span before this final.
    {
        let ledger = transcript_ledger.lock().expect("ledger lock");
        assert_eq!(
            ledger.latest_spans.len(),
            2,
            "two split runs must produce two independently addressable ledger spans"
        );
        let by_span_id = |id: &str| {
            ledger
                .latest_spans
                .iter()
                .find(|span| span.span_id == id)
                .unwrap_or_else(|| panic!("ledger missing expected span_id {id}"))
        };
        let run0_span_id = super::provider_start_span_id("deepgram", &source_id, 1.0);
        let run1_span_id = super::provider_start_span_id("deepgram", &source_id, 1.5);
        assert_ne!(
            run0_span_id, run1_span_id,
            "split runs must never collide on the same span_id"
        );

        let run0 = by_span_id(&run0_span_id);
        assert_eq!(run0.revision_number, 1);
        assert_eq!(run0.supersedes, None);
        assert_eq!(run0.speaker_label.as_deref(), Some("Speaker 0"));

        let run1 = by_span_id(&run1_span_id);
        assert_eq!(run1.revision_number, 1);
        assert_eq!(run1.supersedes, None);
        assert_eq!(run1.speaker_label.as_deref(), Some("Speaker 1"));
    }

    // --- Check 2: punctuated_word fidelity across a split -----------------
    // Production connects with `punctuate=true`, so real words always carry
    // a `punctuated_word`. Reuses the same "hello"/"world" tokens as check 1
    // (capitalized/punctuated, not new transcript content) at a distinct
    // start so its span ids can't collide with check 1's.
    let punctuated_word = |word: &str, punctuated: &str, start: f64, end: f64, speaker: u32| {
        crate::asr::deepgram::DeepgramWord {
            word: word.to_string(),
            punctuated_word: Some(punctuated.to_string()),
            start,
            end,
            confidence: 0.75,
            speaker: Some(speaker),
        }
    };
    event_tx
        .send(crate::asr::deepgram::DeepgramEvent::Transcript {
            text: "Hello world.".to_string(),
            confidence: 0.75,
            is_final: true,
            speech_final: false,
            start: 10.0,
            duration: 1.0,
            words: vec![
                punctuated_word("hello", "Hello", 10.0, 10.5, 0),
                punctuated_word("world", "world.", 10.5, 11.0, 1),
            ],
            channel_scope: None,
        })
        .expect("send punctuated multi-speaker final");

    wait_until("punctuated final to split into two more segments", || {
        transcript_buffer
            .read()
            .map(|buf| buf.len() == 4)
            .unwrap_or(false)
    });

    {
        let buffer = transcript_buffer.read().expect("transcript buffer lock");
        let segments: Vec<&TranscriptSegment> = buffer.iter().collect();
        assert_eq!(
            segments[2].text, "Hello",
            "split-run text must use punctuated_word, not the raw lowercase word token"
        );
        assert_eq!(
            segments[3].text, "world.",
            "split-run text must use punctuated_word, not the raw lowercase word token"
        );
    }

    // --- Check 3: millisecond-quantization span-id collision guard -------
    // `hello` ends at 20.0002 and `world` starts at 20.0004 — both round to
    // the same span-id millisecond (20000) as the final's own `start`
    // (20.0), which run 0 already claims. Without a guard, run 1's naive
    // `provider_start_span_id` would collide with run 0's and silently
    // supersede it in the ledger.
    event_tx
        .send(crate::asr::deepgram::DeepgramEvent::Transcript {
            text: "hello world".to_string(),
            confidence: 0.75,
            is_final: true,
            speech_final: false,
            start: 20.0,
            duration: 0.01,
            words: vec![
                punctuated_word("hello", "hello", 20.0, 20.0002, 0),
                punctuated_word("world", "world", 20.0004, 20.01, 1),
            ],
            channel_scope: None,
        })
        .expect("send millisecond-tied multi-speaker final");

    wait_until(
        "millisecond-tied final to split into two more segments",
        || {
            transcript_buffer
                .read()
                .map(|buf| buf.len() == 6)
                .unwrap_or(false)
        },
    );

    {
        let ledger = transcript_ledger.lock().expect("ledger lock");
        let naive_run1_span_id = super::provider_start_span_id("deepgram", &source_id, 20.0004);
        let run0_span_id = super::provider_start_span_id("deepgram", &source_id, 20.0);
        assert_eq!(
            naive_run1_span_id, run0_span_id,
            "test setup sanity check: both runs must quantize to the same millisecond \
             for this to actually exercise the collision guard"
        );

        let matching: Vec<_> = ledger
            .latest_spans
            .iter()
            .filter(|span| span.span_id == run0_span_id)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "run 1 must not silently overwrite run 0's ledger span when their \
             millisecond-quantized starts collide"
        );
        assert_eq!(matching[0].revision_number, 1);
        assert_eq!(matching[0].supersedes, None);

        let bumped_run1 = ledger
            .latest_spans
            .iter()
            .find(|span| span.span_id != run0_span_id && span.start_time > 20.0003)
            .expect("run 1 must land on a distinct, disambiguated span_id");
        assert_eq!(bumped_run1.revision_number, 1);
        assert_eq!(bumped_run1.supersedes, None);
    }

    drop(event_tx);
    let (join_done_tx, join_done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = join_done_tx.send(receiver_thread.join());
    });
    join_done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("event receiver thread must exit within 3s of the channel disconnecting")
        .expect("event receiver thread must exit cleanly once the channel disconnects");

    stop_and_drain_projection_lane(&projection_lane_stopping, &projection_job_workers);
    let _ = fs::remove_dir_all(&models_dir);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn assemblyai_unformatted_final_waits_for_formatted_final_side_effects() {
    let data_dir = unique_tempdir("assemblyai-formatted-final");
    let _guard = DataDirGuard::set(&data_dir);
    // Shared process-wide gtk app handle (seed audio-graph-65f0).
    let app_handle = super::shared_test_app_handle();
    let session_id = "assemblyai-formatted-final-session";

    let transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> =
        Arc::new(RwLock::new(VecDeque::new()));
    let transcript_ledger = Arc::new(Mutex::new(TranscriptLedger::new(session_id)));
    let speaker_timeline = Arc::new(Mutex::new(crate::projections::SpeakerTimeline::new(
        session_id,
    )));
    let projection_schedulers = Arc::new(Mutex::new(ProjectionSchedulers::new(session_id)));
    let pipeline_status = crate::status::StatusAuthority::detached();
    let graph_snapshot = Arc::new(RwLock::new(GraphSnapshot::default()));
    let knowledge_graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
    let graph_extractor = Arc::new(RuleBasedExtractor::new());
    let llm_engine: Arc<Mutex<LlmSlot>> = Arc::default();
    let api_client: Arc<Mutex<Option<ApiClient>>> = Arc::new(Mutex::new(None));
    let mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>> = Arc::new(Mutex::new(None));
    let openrouter_client: Arc<Mutex<Option<OpenRouterClient>>> = Arc::new(Mutex::new(None));
    let llm_executor = LlmExecutor::new(
        llm_engine.clone(),
        api_client.clone(),
        openrouter_client,
        mistralrs_engine.clone(),
    );
    let pending_agent_proposals = Arc::new(Mutex::new(HashMap::new()));
    let active_session_id = Arc::new(RwLock::new(session_id.to_string()));
    // This provider-finalization fixture uses real storage. Bound a hang while
    // allowing for a saturated disk; the production deadline has dedicated tests.
    let _bound = crate::persistence::TestLiveAckBound::set(std::time::Duration::from_secs(60));
    let transcript_event_writer = Arc::new(Mutex::new(TranscriptEventWriter::spawn(session_id)));
    assert!(
        transcript_event_writer.lock().unwrap().is_some(),
        "integration fixture requires an accepting canonical writer"
    );
    let projection_job_workers: crate::state::ProjectionJobRegistry =
        Arc::new(Mutex::new(Vec::new()));
    let projection_lane_stopping = Arc::new(AtomicBool::new(false));
    let ctx = TranscriptProcessingContext {
        workers: Arc::default(),
        asr_provider: "assemblyai",
        streaming_asr_terminated: Arc::new(AtomicBool::new(false)),
        active_session_id,
        transcript_buffer: transcript_buffer.clone(),
        _transcript_producer: Arc::new(crate::persistence::TranscriptProducers::default())
            .register(Default::default()),
        transcript_writer: Arc::new(Mutex::new(None)),
        display_transcript_write_misses: Arc::new(AtomicU64::new(0)),
        transcript_event_writer: transcript_event_writer.clone(),
        transcript_ledger: transcript_ledger.clone(),
        speaker_timeline,
        projection_schedulers: projection_schedulers.clone(),
        projection_runtime: ProjectionRuntimeHandle::in_memory_for_tests(session_id),
        projection_job_workers: projection_job_workers.clone(),
        projection_lane_stopping: projection_lane_stopping.clone(),
        pipeline_status,
        app_handle,
        llm_engine,
        api_client,
        mistralrs_engine,
        llm_executor,
        llm_provider: LlmProvider::default(),
        llm_allow_cloud_fallbacks: true,
        graph_extractor,
        knowledge_graph,
        graph_snapshot,
        pending_agent_proposals: pending_agent_proposals.clone(),
        pending_extraction: Arc::new(Mutex::new(None)),
        source_attribution: Default::default(),
    };
    let extraction_count = Arc::new(AtomicU64::new(0));
    let graph_update_count = Arc::new(AtomicU64::new(0));

    fn revision(
        revision_number: u64,
        text: &str,
        is_final: bool,
        turn_is_formatted: bool,
    ) -> AssemblyAiV3ParsedRevision {
        AssemblyAiV3ParsedRevision {
            payload: AsrSpanRevisionPayload {
                span_id: "assemblyai:mic-1:turn-0".to_string(),
                provider: "assemblyai".to_string(),
                source_id: "mic-1".to_string(),
                provider_item_id: Some("turn-0".to_string()),
                transcript_segment_id: is_final.then(|| "turn-0@final".to_string()),
                speaker_id: Some("A".to_string()),
                speaker_label: Some("Speaker A".to_string()),
                channel: None,
                text: text.to_string(),
                start_time: 0.0,
                end_time: 1.3,
                confidence: 0.97,
                is_final,
                stability: if is_final {
                    AsrSpanStability::Final
                } else {
                    AsrSpanStability::Partial
                },
                revision_number,
                supersedes: (revision_number > 1)
                    .then(|| format!("assemblyai:mic-1:turn-0@rev{}", revision_number - 1)),
                turn_id: Some("turn-0".to_string()),
                end_of_turn: is_final,
                raw_event_ref: Some(format!("assemblyai.v3.turn.{}", revision_number + 2)),
                capture_latency_ms: None,
                asr_latency_ms: None,
                received_at_ms: 1_700_000_000_000 + revision_number,
            },
            turn_is_formatted,
            end_of_turn_confidence: Some(0.97),
        }
    }

    let mut partial = revision(1, "Who owns this", false, false);
    normalize_assemblyai_v3_revision_for_side_effects(&mut partial);
    assert!(emit_provider_span_revision_payload(
        partial.payload,
        None,
        None,
        &ctx,
        0,
        &extraction_count,
        &graph_update_count,
    ));

    let mut unformatted_final = revision(2, "Who owns this action item", true, false);
    normalize_assemblyai_v3_revision_for_side_effects(&mut unformatted_final);
    assert!(
        !unformatted_final.payload.is_final,
        "unformatted AssemblyAI final must be downgraded before side effects"
    );
    assert!(
        !unformatted_final.payload.end_of_turn,
        "unformatted AssemblyAI final must not trigger projection observation"
    );
    assert!(emit_provider_span_revision_payload(
        unformatted_final.payload,
        None,
        None,
        &ctx,
        0,
        &extraction_count,
        &graph_update_count,
    ));

    assert_eq!(
        transcript_buffer.read().unwrap().len(),
        0,
        "partial and unformatted final must not append transcript rows"
    );
    {
        let schedulers = projection_schedulers.lock().unwrap();
        assert_eq!(
            schedulers.notes().metrics().jobs_started,
            0,
            "unformatted final must not start notes projection"
        );
        assert_eq!(
            schedulers.graph().metrics().jobs_started,
            0,
            "unformatted final must not start graph projection"
        );
    }
    assert_eq!(
        pending_agent_proposals.lock().unwrap().len(),
        0,
        "unformatted final must not spawn live-assist proposals"
    );

    let mut formatted_final = revision(3, "Who owns this action item?", true, true);
    normalize_assemblyai_v3_revision_for_side_effects(&mut formatted_final);
    assert!(emit_provider_span_revision_payload(
        formatted_final.payload,
        None,
        None,
        &ctx,
        1,
        &extraction_count,
        &graph_update_count,
    ));

    {
        let buffer = transcript_buffer.read().unwrap();
        assert_eq!(buffer.len(), 1, "formatted final appends one row");
        assert_eq!(buffer[0].id, "turn-0@final");
        assert_eq!(buffer[0].text, "Who owns this action item?");
    }
    {
        let ledger = transcript_ledger.lock().unwrap();
        assert_eq!(ledger.accepted_event_count, 3);
        assert_eq!(ledger.latest_spans.len(), 1);
        assert_eq!(ledger.latest_spans[0].revision_number, 3);
        assert!(ledger.latest_spans[0].is_final);
    }
    {
        let schedulers = projection_schedulers.lock().unwrap();
        assert_eq!(
            schedulers.notes().metrics().jobs_started,
            1,
            "only the formatted final should start notes projection"
        );
        assert_eq!(
            schedulers.graph().metrics().jobs_started,
            1,
            "only the formatted final should start graph projection"
        );
    }
    wait_until("single formatted-final live-assist proposal", || {
        pending_agent_proposals.lock().unwrap().len() == 1
    });
    assert_eq!(
        pending_agent_proposals.lock().unwrap().len(),
        1,
        "formatted final should spawn exactly one proposal"
    );

    if let Some(writer) = transcript_event_writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        assert!(writer.shutdown_with_timeout(Duration::from_secs(2)));
    }

    stop_and_drain_projection_lane(&projection_lane_stopping, &projection_job_workers);
    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn diarize_extract_graph_chain_accumulates_entities() {
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);
    let buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> = Arc::new(RwLock::new(VecDeque::new()));
    let extractor = RuleBasedExtractor::new();
    let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));

    // Same amplitude → same speaker across all segments, exercising the
    // "speaker persists across segments" branch of the Simple backend.
    let amp = 0.3;
    let segments_text = [
        "Alice Johnson met Bob Smith at Google Inc yesterday.",
        "They discussed the project deadline in San Francisco.",
        "Carol Davis joined them from Microsoft Corporation.",
        "The meeting was held in New York with Acme Technologies.",
        "Everyone agreed on the new \"machine learning\" initiative.",
    ];

    for (i, text) in segments_text.iter().enumerate() {
        let start = i as f64 * 2.0;
        let input = make_input(text, start, start + 2.0, amp);
        process_one(&mut worker, &buffer, &extractor, &graph, input);
    }

    // Assertion 1: transcript buffer got every segment.
    let buf_len = buffer.read().unwrap().len();
    assert_eq!(
        buf_len,
        segments_text.len(),
        "transcript buffer should contain all 5 segments, got {}",
        buf_len
    );

    // Assertion 2: every buffered segment has a speaker label assigned by
    // diarization (the chain's job).
    for seg in buffer.read().unwrap().iter() {
        assert!(
            seg.speaker_id.is_some(),
            "segment {} missing speaker_id after diarization",
            seg.id
        );
        assert!(
            seg.speaker_label.is_some(),
            "segment {} missing speaker_label after diarization",
            seg.id
        );
    }

    // Assertion 3: same-amplitude audio should collapse to a single speaker,
    // proving the diarization worker's state actually persists across calls
    // in the way the real loop depends on.
    let speakers: std::collections::HashSet<String> = buffer
        .read()
        .unwrap()
        .iter()
        .filter_map(|s| s.speaker_id.clone())
        .collect();
    assert_eq!(
        speakers.len(),
        1,
        "identical audio across 5 segments should map to 1 speaker, got {:?}",
        speakers
    );

    // Assertion 4: the knowledge graph accumulated multiple entity types
    // from the text across all 5 segments.
    let snapshot = graph.lock().unwrap().snapshot();
    assert!(
        snapshot.stats.total_nodes >= 5,
        "graph should accumulate ≥5 entities across 5 entity-rich segments, got {}",
        snapshot.stats.total_nodes
    );

    // Assertion 5: at least one Organization and one Location made it in —
    // proves the extractor's output is being fed to the graph, not just the
    // Person-from-speaker fallback.
    let entity_types: std::collections::HashSet<String> = snapshot
        .nodes
        .iter()
        .map(|n| n.entity_type.clone())
        .collect();
    assert!(
        entity_types.contains("Organization"),
        "graph should include at least one Organization entity, got types: {:?}",
        entity_types
    );
    assert!(
        entity_types.contains("Location"),
        "graph should include at least one Location entity, got types: {:?}",
        entity_types
    );

    // Assertion 6: the speaker label from diarization is the Person entity
    // key in the graph. This is the cross-stage contract that would silently
    // break if someone renamed the speaker_label format.
    let speaker_label = buffer
        .read()
        .unwrap()
        .front()
        .and_then(|s| s.speaker_label.clone())
        .expect("first segment should have a speaker label");
    let has_speaker_person = snapshot
        .nodes
        .iter()
        .any(|n| n.entity_type == "Person" && n.name == speaker_label);
    assert!(
        has_speaker_person,
        "diarization speaker_label '{}' should appear as a Person node; \
         graph persons: {:?}",
        speaker_label,
        snapshot
            .nodes
            .iter()
            .filter(|n| n.entity_type == "Person")
            .map(|n| &n.name)
            .collect::<Vec<_>>()
    );
}

/// Regression pin for audio-graph-4b52, scoped to what it actually drives:
/// `process_one` (this file) reimplements the parts of
/// `emit_transcript_and_extract_with_meta` / `process_extraction_and_emit`
/// that don't touch `AppHandle` — it is a test harness, not the production
/// call chain (`spawn_extraction_task` → `process_extraction_and_emit` →
/// `apply_extraction_result_if_current` → `process_extraction`,
/// `speech/mod.rs`). This test pins THAT HARNESS's own contract: it must
/// keep calling `process_extraction` with the segment's raw `start_time`
/// (session-relative seconds) completely unconverted, so if `process_one`
/// ever drifts out of sync with the real chain by adding a conversion, this
/// catches it.
///
/// The claim that the REAL production path is unmodified by the
/// audio-graph-4b52 manual-proposal fix is established independently, by
/// `git diff` showing zero lines touched in `speech/mod.rs` (the manual-write
/// fix lives entirely in `commands.rs` / `projections.rs`) — not by this
/// test. A future edit that "symmetrically" adds a ledger conversion inside
/// `speech/mod.rs`'s real chain (e.g. at `process_extraction`'s call site
/// around line 1521) would double-convert the live path into garbage
/// without this test going red, since it never calls that chain.
#[test]
fn live_speech_path_timestamp_passes_through_unconverted() {
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);
    let buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> = Arc::new(RwLock::new(VecDeque::new()));
    let extractor = RuleBasedExtractor::new();
    let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));

    // A small, unambiguously session-relative start time (a few seconds into
    // the session) — nowhere near epoch scale (~1.7e9).
    let start_s = 42.5;
    let input = make_input(
        "Dana Scully briefed the team at Quantico.",
        start_s,
        start_s + 2.0,
        0.4,
    );
    process_one(&mut worker, &buffer, &extractor, &graph, input);

    let snapshot = graph.lock().unwrap().snapshot();
    assert!(
        !snapshot.nodes.is_empty(),
        "expected at least one entity extracted from the segment"
    );
    for node in &snapshot.nodes {
        assert_eq!(
            node.first_seen, start_s,
            "live path node '{}' first_seen must equal the segment's raw \
             start_time ({start_s}) unconverted, got {}",
            node.name, node.first_seen
        );
        assert_eq!(
            node.last_seen, start_s,
            "live path node '{}' last_seen must equal the segment's raw \
             start_time ({start_s}) unconverted, got {}",
            node.name, node.last_seen
        );
    }
}

#[test]
fn transcript_buffer_ring_buffer_evicts_oldest_past_500() {
    // This exercises the overflow tail of `emit_transcript_and_extract_with_meta`
    // (lines 364-370). Without this, a long recording session silently
    // leaks memory.
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);
    let buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> = Arc::new(RwLock::new(VecDeque::new()));
    let extractor = RuleBasedExtractor::new();
    let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));

    // Push 502 segments — 2 more than the cap. Text is minimal to keep
    // extraction cheap (we're not asserting graph contents here).
    for i in 0..502_usize {
        let start = i as f64 * 0.5;
        let input = make_input("hello there", start, start + 0.5, 0.3);
        process_one(&mut worker, &buffer, &extractor, &graph, input);
    }

    let buf = buffer.read().unwrap();
    assert_eq!(
        buf.len(),
        500,
        "ring buffer should cap at 500, got {}",
        buf.len()
    );

    // The *oldest* 2 should have been popped — verify by start_time
    // monotonicity: the first remaining segment must start after the 2nd
    // pushed segment (start=0.5).
    let first_remaining_start = buf.front().unwrap().start_time;
    assert!(
        first_remaining_start >= 1.0,
        "oldest segment should be evicted, first remaining start_time = {} \
         (expected ≥ 1.0)",
        first_remaining_start
    );
}

#[test]
fn two_speakers_produce_distinct_person_nodes() {
    // Drives the branch of the chain where diarization assigns different
    // speakers to different audio, and those distinct labels both end up
    // in the graph as separate Person nodes.
    let (tx, _rx) = crossbeam_channel::unbounded();
    let config = DiarizationConfig {
        // Low threshold so distinct amplitudes trigger a new speaker.
        similarity_threshold: 0.3,
        ..DiarizationConfig::default()
    };
    let mut worker = DiarizationWorker::new(config, tx);
    let buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> = Arc::new(RwLock::new(VecDeque::new()));
    let extractor = RuleBasedExtractor::new();
    let graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));

    // Quiet DC vs loud alternating — copied from the diarization unit
    // tests' known-good distinct-speaker recipe.
    let quiet = make_input("First speaker turn", 0.0, 0.5, 0.05);
    process_one(&mut worker, &buffer, &extractor, &graph, quiet);

    let loud_alternating_audio: Vec<f32> = (0..8_000)
        .map(|i| if i % 2 == 0 { 0.8 } else { -0.8 })
        .collect();
    let loud = DiarizationInput {
        transcript: TranscriptSegment {
            id: uuid::Uuid::new_v4().to_string(),
            source_id: "integration-test".to_string(),
            speaker_id: None,
            speaker_label: None,
            text: "Second speaker turn".to_string(),
            start_time: 1.0,
            end_time: 1.5,
            confidence: 0.95,
        },
        speech_audio: loud_alternating_audio,
        speech_start_time: Duration::from_secs_f64(1.0),
        speech_end_time: Duration::from_secs_f64(1.5),
    };
    process_one(&mut worker, &buffer, &extractor, &graph, loud);

    // Collect the two speaker labels assigned.
    let labels: Vec<String> = buffer
        .read()
        .unwrap()
        .iter()
        .filter_map(|s| s.speaker_label.clone())
        .collect();
    assert_eq!(labels.len(), 2, "both segments should have labels");
    assert_ne!(
        labels[0], labels[1],
        "distinct audio should produce distinct speaker labels, got {:?}",
        labels
    );

    // Both labels should appear as Person nodes in the graph.
    let snapshot = graph.lock().unwrap().snapshot();
    let person_names: std::collections::HashSet<String> = snapshot
        .nodes
        .iter()
        .filter(|n| n.entity_type == "Person")
        .map(|n| n.name.clone())
        .collect();
    for label in &labels {
        assert!(
            person_names.contains(label),
            "speaker label '{}' should be a Person node; persons: {:?}",
            label,
            person_names
        );
    }
}

// ---------------------------------------------------------------------------
// audio-graph-e70e: interim-only span promotion
// ---------------------------------------------------------------------------
//
// Field evidence: a session lost 14 spans / 96 words that received interims
// but never a final — nothing receiver-side retained them, so they never
// persisted. These tests drive the real `run_deepgram_event_receiver` thread
// (never a hand-rolled substitute) and check both:
// - `transcript_buffer`: the backend's flat ring-buffer, one row per
//   `emit_transcript_and_extract_with_meta` call. It is NOT deduped across
//   revisions (that's a frontend job — `winningAsrRevisionsBySpan` /
//   `isStaleAsrRevision` in `store/index.ts`, audio-graph-a35a) — a late
//   final after a promotion legitimately adds a SECOND raw row here, and
//   that is correct, not a regression.
// - `transcript_ledger.latest_spans`: the deduped, one-row-per-`span_id`
//   source of truth (`TranscriptLedger::apply_event` replaces in place). A
//   promotion must not duplicate a ledger entry, and a late final for an
//   already-promoted span must SUPERSEDE it there, not add a second entry.

/// Shared harness for the tests in this section: builds the same
/// `SpeechShared`/`SpeechConfig` pair `deepgram_multi_speaker_final_splits_into_per_run_segments`
/// builds inline, and spawns the real `run_deepgram_event_receiver` thread
/// against it. Extracted into a struct (rather than copied per test, as the
/// rest of this file does) because this section needs 6 variations on the
/// same setup to cover the distinct promotion-trigger/dedup behaviors.
struct DeepgramReceiverHarness {
    event_tx: Option<crossbeam_channel::Sender<crate::asr::deepgram::DeepgramEvent>>,
    receiver_thread: Option<std::thread::JoinHandle<()>>,
    transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>>,
    transcript_ledger: Arc<Mutex<TranscriptLedger>>,
    /// Real display-transcript writer slot (audio-graph-64e3), mirroring
    /// `AppState::transcript_writer` exactly — the other tests in this file
    /// leave this `Arc::new(Mutex::new(None))` for their whole run because
    /// they never exercise the display-write path at all. Tests that need
    /// to model the writer becoming unavailable mid-drain (the field
    /// evidence's actual mechanism) call `clear_transcript_writer`.
    transcript_writer: Arc<Mutex<Option<crate::persistence::TranscriptWriter>>>,
    /// See `AppState::display_transcript_write_misses`.
    display_transcript_write_misses: Arc<AtomicU64>,
    projection_job_workers: crate::state::ProjectionJobRegistry,
    projection_lane_stopping: Arc<AtomicBool>,
    source_id: String,
    session_id: String,
    models_dir: PathBuf,
    _data_dir_guard: DataDirGuard,
}

impl DeepgramReceiverHarness {
    fn new(label: &str, max_speakers: u32) -> Self {
        let data_dir = unique_tempdir(label);
        let data_dir_guard = DataDirGuard::set(&data_dir);
        let app_handle = super::shared_test_app_handle();
        let session_id = format!("{label}-session");
        let models_dir =
            std::env::temp_dir().join(format!("audio-graph-{label}-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&models_dir).expect("create temp models dir");

        let transcript_buffer: Arc<RwLock<VecDeque<TranscriptSegment>>> =
            Arc::new(RwLock::new(VecDeque::new()));
        let pipeline_status = crate::status::StatusAuthority::detached();
        let graph_snapshot = Arc::new(RwLock::new(GraphSnapshot::default()));
        let knowledge_graph = Arc::new(Mutex::new(TemporalKnowledgeGraph::new()));
        let graph_extractor = Arc::new(RuleBasedExtractor::new());
        let llm_engine: Arc<Mutex<LlmSlot>> = Arc::default();
        let api_client: Arc<Mutex<Option<ApiClient>>> = Arc::new(Mutex::new(None));
        let mistralrs_engine: Arc<Mutex<Option<MistralRsEngine>>> = Arc::new(Mutex::new(None));
        let openrouter_client: Arc<Mutex<Option<OpenRouterClient>>> = Arc::new(Mutex::new(None));
        let llm_executor = LlmExecutor::new(
            llm_engine.clone(),
            api_client.clone(),
            openrouter_client,
            mistralrs_engine.clone(),
        );
        let transcript_event_writer =
            Arc::new(Mutex::new(TranscriptEventWriter::spawn(&session_id)));
        assert!(
            transcript_event_writer.lock().unwrap().is_some(),
            "integration fixture requires an accepting canonical writer"
        );

        let projection_job_workers: crate::state::ProjectionJobRegistry =
            Arc::new(Mutex::new(Vec::new()));
        let projection_lane_stopping = Arc::new(AtomicBool::new(false));
        let transcript_ledger = Arc::new(Mutex::new(TranscriptLedger::new(session_id.clone())));
        // audio-graph-64e3: a REAL writer, not the `Arc::new(Mutex::new(None))`
        // every other harness-driven test in this file uses — those tests
        // never look at the display transcript, but this section's tests
        // need a genuine writer whose slot can be cleared mid-drain to model
        // the field-evidence race.
        let transcript_writer = Arc::new(Mutex::new(crate::persistence::TranscriptWriter::spawn(
            &session_id,
        )));
        assert!(
            transcript_writer.lock().unwrap().is_some(),
            "integration fixture requires an accepting display-transcript writer"
        );
        let display_transcript_write_misses = Arc::new(AtomicU64::new(0));
        let shared = SpeechShared {
            workers: Arc::default(),
            transcript_buffer: transcript_buffer.clone(),
            transcript_producer: Arc::new(crate::persistence::TranscriptProducers::default())
                .register(Default::default()),
            transcript_writer: transcript_writer.clone(),
            display_transcript_write_misses: display_transcript_write_misses.clone(),
            retired_session_workers: Arc::new(Mutex::new(Vec::new())),
            transcript_event_writer,
            transcript_ledger: transcript_ledger.clone(),
            speaker_timeline: Arc::new(Mutex::new(crate::projections::SpeakerTimeline::new(
                session_id.clone(),
            ))),
            projection_schedulers: Arc::new(Mutex::new(
                crate::projection_scheduler::ProjectionSchedulers::new(session_id.clone()),
            )),
            projection_runtime: crate::state::ProjectionRuntimeHandle::in_memory_for_tests(
                &session_id,
            ),
            active_session_id: Arc::new(RwLock::new(session_id.clone())),
            pipeline_status: pipeline_status.clone(),
            app_handle,
            knowledge_graph,
            graph_snapshot,
            graph_extractor,
            llm_engine,
            local_resource_scheduler: crate::settings::compute::scheduler(),
            api_client,
            mistralrs_engine,
            llm_executor,
            pending_agent_proposals: Arc::new(Mutex::new(HashMap::new())),
            local_diarization: Default::default(),
            capture_manager: Default::default(),
            source_attribution: Default::default(),
            projection_job_workers: projection_job_workers.clone(),
            projection_lane_stopping: projection_lane_stopping.clone(),
        };
        let config = SpeechConfig {
            local_compute: Default::default(),
            models_dir: models_dir.clone(),
            vad_min_silence_ms: 300,
            vad_max_utterance_secs: 15,
            llm_provider: LlmProvider::default(),
            llm_allow_cloud_fallbacks: true,
            provider_content_egress_policy: crate::asr::ProviderContentEgressPolicy::allow(),
            diarization_mode: crate::settings::DiarizationMode::default(),
            audio_routing: Default::default(),
        };
        let source_id = "integration-source".to_string();
        let source_id_hint = Arc::new(RwLock::new(Some(source_id.clone())));

        let (event_tx, event_rx) =
            crossbeam_channel::bounded::<crate::asr::deepgram::DeepgramEvent>(16);
        let receiver_thread = std::thread::spawn(move || {
            // `false`: this test drives the receiver directly with a raw
            // event channel, bypassing `run_deepgram_speech_processor` (and
            // its real `DeepgramConfig::enable_diarization`), so there is no
            // actual provider-native-diarization signal to thread through —
            // matches this suite's pre-existing behavior of always letting
            // the local-engine probe's own reason apply.
            super::run_deepgram_event_receiver(
                event_rx,
                shared,
                config,
                source_id_hint,
                max_speakers,
                false,
            );
        });

        Self {
            event_tx: Some(event_tx),
            receiver_thread: Some(receiver_thread),
            transcript_buffer,
            transcript_ledger,
            transcript_writer,
            display_transcript_write_misses,
            projection_job_workers,
            projection_lane_stopping,
            source_id,
            session_id,
            models_dir,
            _data_dir_guard: data_dir_guard,
        }
    }

    /// Model the field-evidence race (audio-graph-64e3): the display-
    /// transcript writer becomes unavailable while the receiver thread is
    /// still mid-drain. Shuts the writer down (bounded, matching
    /// `rotate_session`'s own graceful-shutdown posture) and leaves the slot
    /// `None`, so any final sent afterward is accepted by the ledger but
    /// counted as a display-transcript miss instead of persisted.
    fn clear_transcript_writer(&self) {
        let taken = self
            .transcript_writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(writer) = taken {
            assert!(
                writer.shutdown_with_timeout(Duration::from_secs(3)),
                "transcript writer must flush and join within the test's bounded shutdown"
            );
        }
    }

    /// Row count of the display transcript's `<session>.jsonl` currently on
    /// disk. Only meaningful after `clear_transcript_writer` (or
    /// `disconnect_and_join`, which flushes everything still pending) has
    /// ensured the writer's `BufWriter` has actually flushed — reading while
    /// the writer thread might still hold unflushed bytes would under-count.
    fn display_transcript_row_count(&self) -> usize {
        let path = crate::user_data::transcript_path(&self.session_id)
            .expect("resolve display transcript path");
        crate::persistence::load_jsonl::<TranscriptSegment>(&path)
            .expect("read display transcript jsonl")
            .len()
    }

    /// Row count of the speaker/diarization ledger's `<session>.speaker.jsonl`
    /// currently on disk — the field evidence's "ledger accepted it" side.
    fn speaker_ledger_row_count(&self) -> usize {
        crate::persistence::load_diarization_span_revisions(&self.session_id)
            .expect("read speaker ledger jsonl")
            .len()
    }

    fn send(&self, event: crate::asr::deepgram::DeepgramEvent) {
        self.event_tx
            .as_ref()
            .expect("harness already disconnected")
            .send(event)
            .expect("send deepgram event");
    }

    fn wait_for_buffer_len(&self, label: &str, len: usize) {
        wait_until(label, || {
            self.transcript_buffer
                .read()
                .map(|buf| buf.len() == len)
                .unwrap_or(false)
        });
    }

    /// Drop the event sender and wait for the receiver thread to exit —
    /// drives the audio-graph-e70e session-end pending-interim flush and
    /// guarantees (like the pre-existing idle-tick test's join pattern) that
    /// every already-sent event has been fully processed before returning.
    fn disconnect_and_join(&mut self) {
        self.event_tx.take();
        let Some(receiver_thread) = self.receiver_thread.take() else {
            return;
        };
        let (join_done_tx, join_done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = join_done_tx.send(receiver_thread.join());
        });
        join_done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("event receiver thread must exit within 3s of the channel disconnecting")
            .expect("event receiver thread must exit cleanly once the channel disconnects");
    }
}

impl Drop for DeepgramReceiverHarness {
    fn drop(&mut self) {
        self.disconnect_and_join();
        stop_and_drain_projection_lane(
            &self.projection_lane_stopping,
            &self.projection_job_workers,
        );
        let _ = fs::remove_dir_all(&self.models_dir);
    }
}

fn interim_event(
    text: &str,
    start: f64,
    duration: f64,
    confidence: f32,
) -> crate::asr::deepgram::DeepgramEvent {
    crate::asr::deepgram::DeepgramEvent::Transcript {
        text: text.to_string(),
        confidence,
        is_final: false,
        speech_final: false,
        start,
        duration,
        words: Vec::new(),
        channel_scope: None,
    }
}

fn final_event(
    text: &str,
    start: f64,
    duration: f64,
    confidence: f32,
) -> crate::asr::deepgram::DeepgramEvent {
    crate::asr::deepgram::DeepgramEvent::Transcript {
        text: text.to_string(),
        confidence,
        is_final: true,
        speech_final: true,
        start,
        duration,
        words: Vec::new(),
        channel_scope: None,
    }
}

/// Pinned behavior: a span that only ever receives interims (no final) must
/// be promoted into exactly one durable `TranscriptSegment` once the session
/// ends, using the LATEST (highest-revision) retained interim's text — not
/// the first — and carrying a distinct provenance marker so a promoted
/// segment is auditable as such.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_interim_only_span_promoted_at_disconnect() {
    let mut harness = DeepgramReceiverHarness::new("e70e-disconnect-promote", 0);

    // Two interims for the SAME span (start=0.0): the second is a refined
    // superset of the first. No final for this span is ever sent.
    harness.send(interim_event("the quick", 0.0, 0.6, 0.6));
    harness.send(interim_event("the quick fox", 0.0, 1.0, 0.9));

    harness.disconnect_and_join();

    let expected_span_id = super::provider_start_span_id("deepgram", &harness.source_id, 0.0);

    {
        let buffer = harness.transcript_buffer.read().unwrap();
        assert_eq!(
            buffer.len(),
            1,
            "the interim-only span must be promoted into exactly one TranscriptSegment \
             at session end, got {} segments",
            buffer.len()
        );
        assert_eq!(
            buffer[0].text, "the quick fox",
            "promotion must use the highest-revision (latest) retained interim, not the first"
        );
        assert_eq!(buffer[0].start_time, 0.0);
        assert_eq!(buffer[0].end_time, 1.0);
    }

    let ledger = harness.transcript_ledger.lock().unwrap();
    assert_eq!(ledger.latest_spans.len(), 1);
    let span = ledger
        .latest_spans
        .iter()
        .find(|s| s.span_id == expected_span_id)
        .expect("promoted span must keep the same span_id its interims used");
    assert!(span.is_final, "promoted span must be marked final");
    // Two interims were sent for this span, so the interim path's own
    // `next_span_revision` calls already advanced the ledger to revision 2
    // (one per interim) before promotion runs its own `next_span_revision`
    // call, landing on revision 3.
    assert_eq!(
        span.revision_number, 3,
        "promotion must supersede the interims' own revisions (1, 2), not collide with them"
    );
    assert_eq!(
        span.supersedes.as_deref(),
        Some(format!("{expected_span_id}@rev2").as_str())
    );
    assert_eq!(
        span.raw_event_ref.as_deref(),
        Some("deepgram.results.interim-promoted"),
        "promoted segment must carry a distinct provenance marker from a genuine final"
    );
}

/// Pinned behavior: a span whose final DOES arrive must never also be
/// promoted — the retained interim must be cleared, not left to be
/// (re)promoted at session end, which would duplicate the row.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_span_with_final_is_not_promoted_no_duplicate() {
    let mut harness = DeepgramReceiverHarness::new("e70e-final-clears-pending", 0);

    harness.send(interim_event("the quick", 0.0, 0.6, 0.6));
    harness.send(final_event("the quick fox", 0.0, 1.0, 0.9));

    harness.disconnect_and_join();

    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer.len(),
        1,
        "the span's own final must be the only segment; the interim must not \
         ALSO be promoted at disconnect (got {} segments)",
        buffer.len()
    );
    assert_eq!(buffer[0].text, "the quick fox");
    drop(buffer);

    let ledger = harness.transcript_ledger.lock().unwrap();
    assert_eq!(ledger.latest_spans.len(), 1);
    assert_eq!(
        ledger.latest_spans[0].raw_event_ref.as_deref(),
        Some("deepgram.results.final"),
        "the surviving span must be the genuine final, not a promoted interim"
    );
}

/// Pinned behavior: a final for a LATER span is proof that an earlier
/// pending span (whose retained interim ended well before it) will never
/// get its own final — Deepgram emits `Transcript` events in temporal order.
/// That earlier span must be promoted immediately (mid-session), not only
/// at session end.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_past_range_final_promotes_earlier_pending_span_mid_session() {
    let mut harness = DeepgramReceiverHarness::new("e70e-past-range-promote", 0);

    // Span A: interim only, end_time = 1.0. Never gets a final.
    harness.send(interim_event("alpha span", 0.0, 1.0, 0.8));
    // Span B: a final whose start (5.0) is well past A's end + margin —
    // this must promote A BEFORE B's own segment is appended.
    harness.send(final_event("bravo span", 5.0, 1.0, 0.8));

    harness.wait_for_buffer_len("past-range promotion of A plus B's own final", 2);

    let span_a_id = super::provider_start_span_id("deepgram", &harness.source_id, 0.0);
    let span_b_id = super::provider_start_span_id("deepgram", &harness.source_id, 5.0);

    {
        let buffer = harness.transcript_buffer.read().unwrap();
        assert_eq!(buffer.len(), 2);
        assert_eq!(
            buffer[0].text, "alpha span",
            "the past-range-promoted span must land BEFORE the triggering final's own segment"
        );
        assert_eq!(buffer[1].text, "bravo span");
    }

    {
        let ledger = harness.transcript_ledger.lock().unwrap();
        assert_eq!(ledger.latest_spans.len(), 2);
        let span_a = ledger
            .latest_spans
            .iter()
            .find(|s| s.span_id == span_a_id)
            .expect("span A must be in the ledger");
        assert_eq!(
            span_a.raw_event_ref.as_deref(),
            Some("deepgram.results.interim-promoted")
        );
        let span_b = ledger
            .latest_spans
            .iter()
            .find(|s| s.span_id == span_b_id)
            .expect("span B must be in the ledger");
        assert_eq!(
            span_b.raw_event_ref.as_deref(),
            Some("deepgram.results.final")
        );
    }

    // Disconnecting now must NOT promote span A a second time — it was
    // already removed from the pending map when the past-range trigger
    // fired.
    harness.disconnect_and_join();
    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer.len(),
        2,
        "session-end flush must not re-promote a span the past-range trigger already handled"
    );
}

/// Pinned behavior (the double-emission hazard): a late final that arrives
/// for a span AFTER it has already been promoted must SUPERSEDE the
/// promoted ledger entry in place, not add a second one — the promotion's
/// revision bookkeeping (`next_span_revision`, keep-alive) exists precisely
/// so `final_span_revision` computes a strictly higher revision for the late
/// final, matching the transcript ledger's replace-on-higher-revision rule.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_late_final_after_promotion_supersedes_not_duplicates() {
    let mut harness = DeepgramReceiverHarness::new("e70e-late-final-supersede", 0);

    // Span A promoted via the past-range trigger (see the test above).
    harness.send(interim_event("alpha span", 0.0, 1.0, 0.8));
    harness.send(final_event("bravo span", 5.0, 1.0, 0.8));
    harness.wait_for_buffer_len("A promoted, B final lands", 2);

    let span_a_id = super::provider_start_span_id("deepgram", &harness.source_id, 0.0);
    {
        let ledger = harness.transcript_ledger.lock().unwrap();
        assert_eq!(ledger.latest_spans.len(), 2, "sanity: A promoted + B final");
        let span_a = ledger
            .latest_spans
            .iter()
            .find(|s| s.span_id == span_a_id)
            .expect("span A must be promoted before the late final arrives");
        assert_eq!(span_a.revision_number, 2, "sanity: promotion's revision");
    }

    // A late, corrected final for span A itself arrives after promotion.
    harness.send(final_event("alpha span corrected", 0.0, 1.2, 0.95));
    harness.wait_for_buffer_len(
        "late final for A appends its own raw row (backend buffer is not deduped)",
        3,
    );

    let ledger = harness.transcript_ledger.lock().unwrap();
    assert_eq!(
        ledger.latest_spans.len(),
        2,
        "the late final must SUPERSEDE span A's promoted ledger entry, not add a third \
         span — this is the load-bearing dedup surface, not the raw transcript_buffer"
    );
    let span_a = ledger
        .latest_spans
        .iter()
        .find(|s| s.span_id == span_a_id)
        .expect("span A must still be present, now superseded");
    assert!(span_a.is_final);
    assert_eq!(span_a.text, "alpha span corrected");
    assert_eq!(
        span_a.raw_event_ref.as_deref(),
        Some("deepgram.results.final"),
        "the genuine final must win over the promoted interim's provenance marker"
    );
    assert_eq!(
        span_a.revision_number, 3,
        "the late final must compute a strictly higher revision than the promotion (2)"
    );
    assert_eq!(
        span_a.supersedes.as_deref(),
        Some(format!("{span_a_id}@rev2").as_str())
    );
    drop(ledger);

    // Session end must not disturb this outcome further.
    harness.disconnect_and_join();
    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(buffer.len(), 3);
    let ledger = harness.transcript_ledger.lock().unwrap();
    assert_eq!(ledger.latest_spans.len(), 2);
}

/// Pinned behavior: a retained interim that carries per-word speaker data
/// spanning a turn boundary must be split into per-run segments on
/// promotion, exactly like a genuine multi-speaker final (audio-graph-4aed)
/// — not collapsed onto the first word's speaker.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_multi_speaker_interim_promotion_splits_into_per_run_segments() {
    let mut harness = DeepgramReceiverHarness::new("e70e-multi-speaker-promote", 0);

    let word =
        |word: &str, start: f64, end: f64, speaker: u32| crate::asr::deepgram::DeepgramWord {
            word: word.to_string(),
            punctuated_word: None,
            start,
            end,
            confidence: 0.8,
            speaker: Some(speaker),
        };

    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "hello world".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 1.0,
        duration: 1.5,
        words: vec![word("hello", 1.0, 1.5, 0), word("world", 1.5, 2.5, 1)],
        channel_scope: None,
    });

    harness.disconnect_and_join();

    let run0_span_id = super::provider_start_span_id("deepgram", &harness.source_id, 1.0);
    let run1_span_id = super::provider_start_span_id("deepgram", &harness.source_id, 1.5);

    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer.len(),
        2,
        "a mid-interim speaker change must split into two promoted segments"
    );
    assert_eq!(buffer[0].text, "hello");
    assert_eq!(buffer[0].speaker_label.as_deref(), Some("Speaker 0"));
    assert_eq!(buffer[1].text, "world");
    assert_eq!(
        buffer[1].speaker_label.as_deref(),
        Some("Speaker 1"),
        "run 1's words must not be silently attributed to run 0's speaker"
    );
    drop(buffer);

    let ledger = harness.transcript_ledger.lock().unwrap();
    assert_eq!(ledger.latest_spans.len(), 2);
    let run0 = ledger
        .latest_spans
        .iter()
        .find(|s| s.span_id == run0_span_id)
        .expect("run 0 must keep the pending span's own span_id");
    // Mirrors the real final path's multi-run convention exactly: EVERY run
    // (including run 0) gets a `:run{index}` suffix in the multi-speaker
    // branch — only the single-run branch omits it.
    assert_eq!(
        run0.raw_event_ref.as_deref(),
        Some("deepgram.results.interim-promoted:run0")
    );
    let run1 = ledger
        .latest_spans
        .iter()
        .find(|s| s.span_id == run1_span_id)
        .expect("run 1 must land on its own new span_id");
    assert_eq!(
        run1.raw_event_ref.as_deref(),
        Some("deepgram.results.interim-promoted:run1")
    );
}

/// Pinned behavior: promotion consumes a `speaker_map` remap slot exactly
/// like a genuine final (audio-graph-4aed review — interims deliberately do
/// not). Proven here by capping `max_speakers=1` across TWO separately
/// promoted spans: the second span's raw speaker id is over the cap and must
/// collapse onto the first span's remapped speaker, showing the SAME shared
/// `speaker_map`/`last_speaker` state used by a genuine final path is
/// threaded through every promotion in the session-end flush loop.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_promoted_interim_speaker_consumes_shared_speaker_cap() {
    let mut harness = DeepgramReceiverHarness::new("e70e-speaker-cap-promote", 1);

    let word = |word: &str, speaker: u32| crate::asr::deepgram::DeepgramWord {
        word: word.to_string(),
        punctuated_word: None,
        start: 0.0,
        end: 0.5,
        confidence: 0.8,
        speaker: Some(speaker),
    };

    // Two disjoint interim-only spans, raw speakers 0 and 1, neither ever
    // finalized. Promoted at disconnect in start-time order (0.0 then 2.0).
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "first speaker".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 0.0,
        duration: 0.5,
        words: vec![word("hi", 0)],
        channel_scope: None,
    });
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "second speaker".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 2.0,
        duration: 0.5,
        words: vec![word("yo", 1)],
        channel_scope: None,
    });

    harness.disconnect_and_join();

    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(buffer.len(), 2);
    assert_eq!(
        buffer[0].speaker_label.as_deref(),
        Some("Speaker 0"),
        "raw speaker 0 promotes into the first (and only, max_speakers=1) cap slot"
    );
    assert_eq!(
        buffer[1].speaker_label.as_deref(),
        Some("Speaker 0"),
        "raw speaker 1 is over the cap and must collapse onto the last-seen speaker, \
         proving promotion consumes the SAME shared speaker_map/last_speaker state \
         a genuine final would (not a fresh/reset one per promotion)"
    );
}

/// Pinned behavior (review finding, minor): when ONE final proves multiple
/// pending spans stale at once, they must be promoted in ascending `start`
/// order -- `HashMap` iteration order is randomized per process, so without
/// an explicit sort the promotion order (and therefore speaker-cap slot
/// assignment, transcript_buffer row order, and extraction context windows)
/// would be nondeterministic across identical replays of the same event
/// stream. Tested directly against the pure helper (not through the
/// receiver thread) so this is deterministic regardless of `HashMap`'s own
/// iteration order for any given run -- five distinct, non-monotonically
/// inserted spans make a coincidental pass under a "no sort" mutation
/// vanishingly unlikely (1/120).
#[test]
fn past_range_pending_span_ids_orders_by_start_ascending() {
    let mut pending: HashMap<String, super::PendingInterimSpan> = HashMap::new();
    let starts = [4.0, 0.5, 2.5, 1.5, 3.5];
    for start in starts {
        let span_id = super::provider_start_span_id("deepgram", "src", start);
        pending.insert(
            span_id,
            super::PendingInterimSpan {
                connection: 0,
                source_id: "src".to_string(),
                channel: None,
                text: format!("span at {start}"),
                start,
                end_time: start + 0.1,
                confidence: 0.9,
                words: Vec::new(),
                retained_at: std::time::Instant::now(),
            },
        );
    }

    let ordered = super::past_range_pending_span_ids(&pending, "current-final-span", None, 100.0);

    let mut sorted_starts = starts;
    sorted_starts.sort_by(|a, b| a.total_cmp(b));
    let expected: Vec<String> = sorted_starts
        .iter()
        .map(|start| super::provider_start_span_id("deepgram", "src", *start))
        .collect();
    assert_eq!(
        ordered, expected,
        "past-range promotions must be sorted by start time, mirroring the \
         disconnect flush's explicit sort, so multi-span promotion order is \
         deterministic across replays"
    );
}

/// Pinned behavior (major review finding): a span that receives interims
/// but never gets a final -- where no LATER final ever arrives either, so
/// the past-range trigger never fires -- must still be promoted before
/// session end once it has gone `PENDING_INTERIM_MAX_AGE_SECS` without an
/// update. Without this heartbeat trigger, a run of consecutive
/// interim-only spans (finals stop arriving entirely) or the tail after the
/// session's last final defer entirely to the session-end burst; this test
/// exercises exactly the case the past-range trigger structurally cannot
/// cover (it only runs inside the `is_final` branch).
///
/// Deliberately does NOT call `disconnect_and_join` before asserting: if the
/// age-based trigger were missing or broken, this test would time out
/// waiting for a mid-session promotion that never happens, rather than
/// silently passing via the (unrelated, already-tested) disconnect flush.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_stale_pending_promoted_by_heartbeat_without_next_final() {
    let mut harness = DeepgramReceiverHarness::new("e70e-heartbeat-promote", 0);

    harness.send(interim_event("stalled utterance", 1.0, 0.5, 0.85));

    // No final, and no later span, ever arrives -- only the age-based
    // heartbeat (500ms idle tick, PENDING_INTERIM_MAX_AGE_SECS threshold)
    // can promote this. Poll with a bespoke deadline longer than
    // `wait_until`'s fixed 3s, since PENDING_INTERIM_MAX_AGE_SECS is 5s.
    let deadline = std::time::Instant::now() + Duration::from_secs(9);
    loop {
        if harness
            .transcript_buffer
            .read()
            .map(|buf| buf.len() == 1)
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the age-based heartbeat trigger to promote a \
             stalled interim-only span with no final and no later span ever arriving"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    {
        let buffer = harness.transcript_buffer.read().unwrap();
        assert_eq!(buffer[0].text, "stalled utterance");
    }

    let span_id = super::provider_start_span_id("deepgram", &harness.source_id, 1.0);
    {
        let ledger = harness.transcript_ledger.lock().unwrap();
        let span = ledger
            .latest_spans
            .iter()
            .find(|s| s.span_id == span_id)
            .expect("heartbeat-promoted span must be in the ledger");
        assert_eq!(
            span.raw_event_ref.as_deref(),
            Some("deepgram.results.interim-promoted"),
            "heartbeat promotion must go through the same promotion path as \
             the past-range/disconnect triggers, not a bespoke one"
        );
    }

    // Disconnecting now must not re-promote it a second time.
    harness.disconnect_and_join();
    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer.len(),
        1,
        "session-end flush must not re-promote a span the heartbeat trigger already handled"
    );
}

/// Pinned behavior (major review finding, scope-honesty lens): past-range
/// promotion runs BEFORE the triggering final's own
/// `group_words_by_speaker`/`remap_deepgram_speaker` call, so a promoted
/// span can claim a speaker-cap slot the triggering final would otherwise
/// have claimed for itself -- changing that final's own speaker label
/// relative to a replay of the same event stream without this feature. This
/// is intentional, not a regression (see `promote_pending_interim`'s doc
/// comment): the promoted span is provably earlier in time than the
/// triggering final, so claiming its cap slot first keeps the cap's
/// "first-seen" heuristic aligned with true chronological speech order
/// rather than mere final-arrival order. Previously untested in this exact
/// direction --
/// `deepgram_promoted_interim_speaker_consumes_shared_speaker_cap` only
/// proves shared state across two *promotions*, never promotion-then-final.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_past_range_promotion_claims_speaker_slot_before_triggering_final() {
    let harness = DeepgramReceiverHarness::new("e70e-promotion-steals-slot", 2);

    let word = |word: &str, speaker: u32| crate::asr::deepgram::DeepgramWord {
        word: word.to_string(),
        punctuated_word: None,
        start: 0.0,
        end: 1.0,
        confidence: 0.8,
        speaker: Some(speaker),
    };

    // Pending span with Deepgram's over-segmented raw speaker 7 -- never
    // finalized.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "pending speaker".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 0.0,
        duration: 1.0,
        words: vec![word("pending", 7)],
        channel_scope: None,
    });
    // A final for a LATER span, whose own raw speaker id (0) has never
    // appeared before in this session. Past-range promotion of the pending
    // span above fires first, before this final's own remap.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "triggering final".to_string(),
        confidence: 0.8,
        is_final: true,
        speech_final: true,
        start: 5.0,
        duration: 1.0,
        words: vec![word("triggering", 0)],
        channel_scope: None,
    });

    harness.wait_for_buffer_len("promotion of the pending span plus the triggering final", 2);

    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer[0].text, "pending speaker",
        "the promoted pending span must be appended BEFORE the triggering final's own \
         segment (it is processed first, ahead of the final's own remap)"
    );
    assert_eq!(
        buffer[0].speaker_label.as_deref(),
        Some("Speaker 0"),
        "the earlier (chronologically) promoted span claims the first cap slot"
    );
    assert_eq!(buffer[1].text, "triggering final");
    assert_eq!(
        buffer[1].speaker_label.as_deref(),
        Some("Speaker 1"),
        "the triggering final's own raw speaker 0 is forced into the SECOND cap slot \
         because the earlier pending span's promotion already claimed the first one -- \
         this final would have gotten \"Speaker 0\" if promotion had not run first"
    );
}

/// Pinned behavior (review findings, minor #2/#8): the implementer's report
/// characterizes `pending_interims_by_span.remove(&span_id)` on a final as
/// "defense in depth" whose disabling "is rejected before any buffer/counter
/// side effect". True for the buffer, not for `speaker_map`:
/// `remap_deepgram_speaker` (and the `asr_count`/diarization counters) run
/// BEFORE the ledger's stale-revision rejection inside a promotion attempt,
/// so if clear-on-final were missing, a phantom re-promotion of the SAME
/// span's stale pre-final interim would still consume/corrupt shared
/// speaker-cap state even though its own segment write is correctly
/// rejected. This test makes that consequence observable -- and therefore
/// kill-able by a mutation removing the clear-on-final line -- via a LATER,
/// unrelated span's speaker label.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_final_clears_pending_before_it_can_corrupt_speaker_cap() {
    let mut harness = DeepgramReceiverHarness::new("e70e-clear-on-final-cap-safety", 3);

    let word = |word: &str, speaker: u32| crate::asr::deepgram::DeepgramWord {
        word: word.to_string(),
        punctuated_word: None,
        start: 0.0,
        end: 1.0,
        confidence: 0.8,
        speaker: Some(speaker),
    };

    // Span A: an interim with raw speaker 7, immediately followed by A's OWN
    // final (same start => same span_id) with raw speaker 0. Correct code
    // clears A's pending entry right here, so raw speaker 7 is never
    // remapped.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "a interim".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 0.0,
        duration: 1.0,
        words: vec![word("a", 7)],
        channel_scope: None,
    });
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "a final".to_string(),
        confidence: 0.9,
        is_final: true,
        speech_final: true,
        start: 0.0,
        duration: 1.0,
        words: vec![word("a", 0)],
        channel_scope: None,
    });
    harness.wait_for_buffer_len("A's own final lands", 1);

    // Span C: interim-only, raw speaker 9, never finalized -- promoted at
    // disconnect.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "c interim".to_string(),
        confidence: 0.8,
        is_final: false,
        speech_final: false,
        start: 3.0,
        duration: 1.0,
        words: vec![word("c", 9)],
        channel_scope: None,
    });

    harness.disconnect_and_join();

    let buffer = harness.transcript_buffer.read().unwrap();
    assert_eq!(
        buffer.len(),
        2,
        "A's final plus C's promotion; A's stale interim must not ALSO be promoted"
    );
    assert_eq!(buffer[0].speaker_label.as_deref(), Some("Speaker 0"));
    assert_eq!(
        buffer[1].speaker_label.as_deref(),
        Some("Speaker 1"),
        "raw speaker 7 from A's cleared interim must NOT have consumed a cap slot -- \
         if `pending_interims_by_span.remove` on A's final were missing, A's stale \
         interim (raw 7) would be promoted-then-rejected at session end but would \
         still remap raw 7 into slot 1 first, pushing C's raw 9 to slot 2 (\"Speaker 2\")"
    );
}

// ---------------------------------------------------------------------------
// audio-graph-64e3: a final that reaches the receiver while the display-
// transcript writer is unavailable lands in the speaker ledger but is
// silently skipped on the display transcript -- unless the miss is counted.
// ---------------------------------------------------------------------------
//
// Field evidence (session c95d21e6): 6 finalized spans reached
// `.speaker.jsonl` (107 rows) but never reached the display transcript's
// `<session>.jsonl` (101 rows), with no WARN anywhere and both counts under
// the SAME session id. This test reproduces the divergence directly (via
// `clear_transcript_writer`) rather than through the specific production
// mechanism that empties the slot -- `ctx.transcript_writer` is a
// `std::sync::Mutex`, so a real `rotate_session` race would BLOCK a
// concurrent caller on `.lock()` and then hand it `Some(new writer)`, not
// `None`; the production path that leaves the slot `None` while the OLD
// session id is still published is `lib.rs`'s `graceful_shutdown` (quit
// while transcribing), see its doc comment. What this test pins is the
// counting behavior itself -- a final can always reach the ledger via
// `record_asr_span_revision_event_and_observe_projection` and STILL miss the
// display writer whenever `ctx.transcript_writer`'s slot is empty, and that
// miss is now counted via `AppState::display_transcript_write_misses`
// instead of vanishing with no signal at all.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_final_after_writer_cleared_reaches_ledger_but_is_counted_as_display_miss() {
    let mut harness = DeepgramReceiverHarness::new("64e3-display-write-miss", 0);

    let word = |word: &str, speaker: u32| crate::asr::deepgram::DeepgramWord {
        word: word.to_string(),
        punctuated_word: None,
        start: 0.0,
        end: 1.0,
        confidence: 0.9,
        speaker: Some(speaker),
    };

    // Final #1: writer is present -- both the ledger and the display
    // transcript must accept it, and the miss counter must stay at 0.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "first final".to_string(),
        confidence: 0.9,
        is_final: true,
        speech_final: true,
        start: 0.0,
        duration: 1.0,
        words: vec![word("first", 0)],
        channel_scope: None,
    });
    harness.wait_for_buffer_len("first final lands", 1);

    assert_eq!(
        harness
            .display_transcript_write_misses
            .load(Ordering::SeqCst),
        0,
        "a final persisted while the writer is present must not be counted as a miss"
    );

    // Model the race: the display-transcript writer becomes unavailable
    // while the receiver thread is still running (the exact window
    // `stop_capture_impl`'s missing join on the deepgram receiver used to
    // leave open for a racing `rotate_session`).
    harness.clear_transcript_writer();

    // Final #2: writer is gone. The ledger write is independent of the
    // display writer's slot (it opens `.speaker.jsonl` fresh per call by
    // session id), so it must still succeed; the display write must miss and
    // be counted, not silently dropped.
    harness.send(crate::asr::deepgram::DeepgramEvent::Transcript {
        text: "second final".to_string(),
        confidence: 0.9,
        is_final: true,
        speech_final: true,
        start: 2.0,
        duration: 1.0,
        words: vec![word("second", 0)],
        channel_scope: None,
    });
    harness.wait_for_buffer_len("second final lands", 2);

    harness.disconnect_and_join();

    assert_eq!(
        harness.speaker_ledger_row_count(),
        2,
        "the speaker ledger must have accepted BOTH finals -- its persistence is not \
         gated on the display-transcript writer's slot"
    );
    assert_eq!(
        harness.display_transcript_row_count(),
        1,
        "the display transcript must be missing exactly the final that arrived after the \
         writer was cleared -- this is the field-evidence divergence, reproduced"
    );
    assert_eq!(
        harness
            .display_transcript_write_misses
            .load(Ordering::SeqCst),
        1,
        "the miss must be counted exactly once so `stop_capture_impl` can surface it as a \
         `transcript.display_rows_missing_at_stop` WARN instead of it vanishing silently"
    );
}

/// audio-graph-64e3: no-hang pin for `join_worker_with_bounded_wait`'s bound,
/// AND a behavioral pin of the fencing fix itself: on timeout the handle must
/// be retained in `retired_workers`, not detached. Detaching (the pre-fix
/// behavior) is exactly what let a still-draining Deepgram receiver escape
/// `ensure_session_workers_quiesced`'s fence entirely, since the outer
/// `run_deepgram_speech_processor` thread routinely joins within
/// `stop_capture_impl`'s own 3s bound even while the receiver is still
/// draining (see the doc comment on the join call site in `mod.rs`) --
/// so relying on that OUTER join to transitively fence the receiver was
/// false. This test proves the fencing lives in THIS helper instead.
///
/// `run_deepgram_speech_processor` calls this helper to join the event
/// receiver before returning (closing the gap that used to let
/// `stop_capture_impl` release `session_lifecycle` while the receiver was
/// still mid-drain). Stop must stay fast even if the receiver is wedged, so
/// this also pins that the wait truly returns AT the bound rather than
/// blocking for however long the worker actually takes.
#[test]
fn join_worker_with_bounded_wait_returns_at_the_bound_when_the_thread_is_slow() {
    let handle = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(500));
    });
    let retired: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let started = std::time::Instant::now();
    let joined = super::join_worker_with_bounded_wait(
        handle,
        Duration::from_millis(50),
        "slow-worker-test",
        &retired,
    );
    let elapsed = started.elapsed();
    assert!(
        !joined,
        "a thread that outlives the bound must be reported as not joined"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "the wait must return at (approximately) the 50ms bound, not block for anywhere \
         near the worker's full 500ms sleep -- got {elapsed:?}"
    );
    assert_eq!(
        retired.lock().unwrap().len(),
        1,
        "a handle that outlives the bound must be spilled into `retired_workers` (the SAME \
         idiom `join_worker_with_timeout` uses in commands.rs) instead of being detached, so \
         `ensure_session_workers_quiesced` fences the next Start/New Session on it"
    );
}

/// Companion to the no-hang pin above: a worker that finishes well inside the
/// bound must be joined (not just timed out and detached), must NOT be
/// spilled into `retired_workers`, and must not make the caller wait
/// anywhere near the full bound either.
#[test]
fn join_worker_with_bounded_wait_joins_promptly_when_the_thread_finishes_quickly() {
    let handle = std::thread::spawn(|| {});
    let retired: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let started = std::time::Instant::now();
    let joined = super::join_worker_with_bounded_wait(
        handle,
        Duration::from_secs(2),
        "fast-worker-test",
        &retired,
    );
    let elapsed = started.elapsed();
    assert!(
        joined,
        "a thread that finishes well inside the bound must be reported as joined"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "a thread that finishes almost immediately must not make the caller wait anywhere \
         near the full 2s bound -- got {elapsed:?}"
    );
    assert_eq!(
        retired.lock().unwrap().len(),
        0,
        "a promptly-joined handle must not be left in retired_workers -- only a genuine \
         timeout spills into the fencing vec"
    );
}

/// audio-graph-64e3: source-order pin (same technique as
/// `stop_capture_impl_logs_abandoned_deferred_retries_strictly_after_the_drain`
/// in `commands.rs`) that `run_deepgram_speech_processor` actually joins the
/// event receiver, and does so AFTER disconnecting/dropping the client --
/// not before. Joining before disconnect would just hang forever (the
/// receiver only exits once `event_rx` observes every sender gone), and
/// omitting the join entirely reopens the exact gap this ticket closes: a
/// `new_session_cmd` racing in right after `stop_capture_impl` returns can
/// rotate `transcript_writer` while the receiver is still mid-drain. A
/// behavioral pin of this exact ordering would require a live network
/// connection to Deepgram (`DeepgramStreamingClient::connect()`), which is
/// why this suite otherwise drives `run_deepgram_event_receiver` directly
/// via `DeepgramReceiverHarness` instead of the full sender+receiver
/// function -- source inspection is the cheapest mutation-proof available
/// for the sender-loop wiring specifically.
#[test]
fn run_deepgram_speech_processor_joins_the_event_receiver_after_disconnecting_the_client() {
    let source = include_str!("mod.rs");
    let body_start = source
        .find("pub(crate) fn run_deepgram_speech_processor(")
        .expect("run_deepgram_speech_processor must exist in speech/mod.rs");
    let body_end = source[body_start..]
        .find("fn join_worker_with_bounded_wait(")
        .map(|relative| body_start + relative)
        .expect("join_worker_with_bounded_wait must follow run_deepgram_speech_processor");
    let body = &source[body_start..body_end];

    let disconnect_pos = body
        .find("runtime.block_on(client.close());")
        .expect("run_deepgram_speech_processor must close the client");
    let drop_pos = body
        .find("drop(client);")
        .expect("run_deepgram_speech_processor must explicitly drop the client before joining");
    let join_pos = body.find("join_worker_with_bounded_wait(").expect(
        "run_deepgram_speech_processor must join the event receiver handle before returning",
    );

    assert!(
        disconnect_pos < drop_pos && drop_pos < join_pos,
        "the ordering must be close() -> drop(client) -> join -- dropping the client is \
         what makes `event_rx` observe every sender gone, which is what lets the join's \
         bounded wait actually resolve instead of always hitting its timeout"
    );
}

/// audio-graph-64e3: behavioral pin for `persist_display_transcript_segment`,
/// the helper shared by `emit_transcript_and_extract_with_meta`'s streaming
/// tail AND `run_speech_processor_diarization_only`'s local-diarization
/// display write. Exercising the helper directly (rather than only through
/// the full ASR-worker loop, which needs a real diarization model to drive)
/// gives real behavioral coverage of the second display-write site's miss
/// counting, not just the source-inspection style pin the streaming tail
/// otherwise relies on.
#[test]
fn persist_display_transcript_segment_counts_a_miss_only_when_the_writer_slot_is_empty() {
    let data_dir = unique_tempdir("64e3-persist-display-segment");
    let _guard = DataDirGuard::set(&data_dir);
    let session_id = "64e3-persist-display-segment-session";

    let segment = TranscriptSegment {
        id: uuid::Uuid::new_v4().to_string(),
        source_id: "integration-test".to_string(),
        speaker_id: None,
        speaker_label: None,
        text: "hello".to_string(),
        start_time: 0.0,
        end_time: 1.0,
        confidence: 0.9,
    };

    // No writer present: must count a miss and report `false`.
    let empty_writer: Arc<Mutex<Option<crate::persistence::TranscriptWriter>>> =
        Arc::new(Mutex::new(None));
    let misses = Arc::new(AtomicU64::new(0));
    let persisted = super::persist_display_transcript_segment(&empty_writer, &misses, &segment);
    assert!(
        !persisted,
        "an empty writer slot must be reported as not persisted"
    );
    assert_eq!(
        misses.load(Ordering::SeqCst),
        1,
        "an empty writer slot must count exactly one miss"
    );

    // A real writer present: must persist and must NOT count a miss.
    let real_writer = crate::persistence::TranscriptWriter::spawn(session_id);
    assert!(
        real_writer.is_some(),
        "integration fixture requires an accepting display-transcript writer"
    );
    let writer_slot = Arc::new(Mutex::new(real_writer));
    let misses = Arc::new(AtomicU64::new(0));
    let persisted = super::persist_display_transcript_segment(&writer_slot, &misses, &segment);
    assert!(persisted, "a present writer must be reported as persisted");
    assert_eq!(
        misses.load(Ordering::SeqCst),
        0,
        "a present writer must not count a miss"
    );

    if let Some(writer) = writer_slot.lock().unwrap().take() {
        assert!(writer.shutdown_with_timeout(Duration::from_secs(3)));
    }
}
