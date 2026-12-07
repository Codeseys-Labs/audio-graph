//! #703: `DiarizationMode::SourceOnly` across the ASR paths, and Deepgram's
//! source-mapped multichannel answers through the session's channel map.

use super::super::{
    AsrRevisionMeta, ChannelSpeakerScope, DeepgramSourceRouting, SourceAttribution,
    SourceChannelRefusal, diarize_utterance, emit_transcript_and_extract_with_meta,
    run_deepgram_event_receiver_routed, run_soniox_event_receiver, shared_to_transcript_context,
    source_mapped_channel_map,
};
use super::*;
use crate::asr::deepgram::{ChannelScope, DeepgramEvent, DeepgramWord};
use crate::audio::multichannel_mux::{ChannelMap, ChannelMapError, SourceLane};
use crate::diarization::source_topology::SOURCE_TOPOLOGY_PROVIDER;
use crate::diarization::{DiarizationConfig, DiarizationInput, DiarizationWorker};
use crate::identity::ClusterRef;
use crate::settings::{AsrProvider, AudioRoutingPolicy, DiarizationMode};
use crate::state::AudioChannelProvenanceKind::{self, *};
use std::time::Duration;

fn fixture(relative: &str) -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(relative);
    serde_json::from_str(&std::fs::read_to_string(&path).expect("fixture")).expect("fixture parses")
}

fn text(value: &serde_json::Value, key: &str) -> String {
    value[key].as_str().expect(key).to_string()
}

fn number(value: &serde_json::Value, key: &str) -> f64 {
    value[key].as_f64().expect(key)
}

fn fixture_sources(fixture: &serde_json::Value) -> Vec<(String, AudioChannelProvenanceKind)> {
    serde_json::from_value::<Vec<serde_json::Value>>(fixture["sources"].clone())
        .expect("sources")
        .iter()
        .map(|source| {
            (
                text(source, "source_id"),
                serde_json::from_value(source["provenance"].clone()).expect("provenance"),
            )
        })
        .collect()
}

/// Runs `check` on a fresh session with its own data directory.
fn with_session(label: &str, check: impl FnOnce(&AppState, &Path)) {
    let _lock = crate::sessions::TEST_HOME_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = unique_tempdir(label);
    let _guard = DataDirGuard::set(&dir);
    let app = AppState::new();
    app.projection_lane_stopping.store(true, Ordering::SeqCst);
    check(&app, &dir);
    drain_app_writers(&app);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── SourceOnly ──────────────────────────────────────────────────────────

/// Replays the overlapping microphone + remote transcripts of
/// `fixtures/source_topology/mic_remote_overlap.json` through the shared
/// transcript tail as each ASR path would hand them over, in `SourceOnly`.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn source_only_attributes_overlapping_mic_and_remote_to_their_sources_on_every_asr_path() {
    let fixture = fixture("source_topology/mic_remote_overlap.json");
    let sources = fixture_sources(&fixture);
    let transcripts = fixture["transcripts"].as_array().expect("transcripts");
    let expected = fixture["expected_speakers"]
        .as_array()
        .expect("expected_speakers");

    // Local Whisper, cloud batch, and two streaming providers. AssemblyAI is
    // the one whose turns otherwise carry speaker revisions of their own.
    for provider in ["local_whisper", "cloud_api", "deepgram", "assemblyai"] {
        with_session(&format!("source-only-{provider}"), |app, _| {
            let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
            shared.source_attribution = SourceAttribution::with_sources(sources.clone());
            let ctx = shared_to_transcript_context(shared, LlmProvider::default(), false, provider);
            let extractions = Arc::new(AtomicU64::new(0));
            let updates = Arc::new(AtomicU64::new(0));

            for (index, transcript) in transcripts.iter().enumerate() {
                let source_id = text(transcript, "source_id");
                let (start_time, end_time) = (
                    number(transcript, "start_time"),
                    number(transcript, "end_time"),
                );
                // The path hands the transcript over with a speaker of its
                // own, on a provider timeline: none of it may survive.
                let segment = TranscriptSegment {
                    id: format!("{provider}-segment-{index}"),
                    source_id: source_id.clone(),
                    speaker_id: Some("Speaker 9".into()),
                    speaker_label: Some("Speaker 9".into()),
                    text: text(transcript, "text"),
                    start_time,
                    end_time,
                    confidence: 0.9,
                };
                let meta = AsrRevisionMeta {
                    speaker_id: Some("provider-speaker-9".into()),
                    speaker_label: Some("Speaker 9".into()),
                    speaker_timeline_id: Some("provider-timeline".into()),
                    ..final_only_revision_meta(provider, &source_id, start_time, end_time)
                };
                assert!(
                    emit_transcript_and_extract_with_meta(
                        segment,
                        None,
                        &ctx,
                        index as u64 + 1,
                        index as u64 + 1,
                        &extractions,
                        &updates,
                        meta,
                    ),
                    "{provider}: transcript {index} accepted"
                );
            }

            let events = load_transcript_events(&app.current_session_id()).unwrap();
            let timeline = app.speaker_timeline.lock().unwrap();
            assert_eq!(timeline.latest_spans.len(), expected.len(), "{provider}");
            // Nothing but the capture topology attributed anything: no
            // provider speaker, no local cluster.
            assert!(
                timeline
                    .latest_spans
                    .iter()
                    .all(|span| span.provider == SOURCE_TOPOLOGY_PROVIDER),
                "{provider}"
            );

            let mut clusters = Vec::new();
            for speaker in expected {
                let source_id = text(speaker, "source_id");
                let event = events
                    .iter()
                    .find(|event| event.is_final && event.source_id == source_id)
                    .unwrap_or_else(|| panic!("{provider}: final transcript of {source_id}"));
                assert_eq!(event.provider, provider);
                assert_eq!(
                    event.speaker_id.as_deref(),
                    Some(text(speaker, "speaker_id").as_str()),
                    "{provider}"
                );
                assert_eq!(
                    event.speaker_label.as_deref(),
                    Some(text(speaker, "speaker_label").as_str()),
                    "{provider}"
                );
                // The provenance the attribution rests on travels with it.
                assert_eq!(
                    event.channel.as_deref(),
                    Some(text(speaker, "channel").as_str()),
                    "{provider}"
                );

                let span = timeline
                    .latest_spans
                    .iter()
                    .find(|span| span.source_id.as_deref() == Some(source_id.as_str()))
                    .unwrap_or_else(|| panic!("{provider}: speaker span of {source_id}"));
                assert_eq!(span.provider, text(speaker, "provider"));
                // The lane's stretch, then the transcript it attributes.
                assert_eq!(
                    span.span_id,
                    format!("{}:{}", text(speaker, "span_id_stretch"), event.span_id),
                    "{provider}"
                );
                assert_eq!(span.timeline_id, source_id);
                assert_eq!(span.speaker_id, event.speaker_id);
                assert_eq!(span.speaker_label, event.speaker_label);
                assert_eq!(span.channel, event.channel);
                assert_eq!(span.basis_asr_span_ids, vec![event.span_id.clone()]);
                clusters.push((
                    ClusterRef::origin(span).expect("lane cluster"),
                    span.start_time,
                    span.end_time,
                ));
            }
            // Two speakers, speaking at once, each on their own lane.
            let [
                (first, first_start, first_end),
                (second, second_start, second_end),
            ] = clusters.as_slice()
            else {
                panic!("the fixture has two lanes");
            };
            assert_ne!(first, second, "{provider}");
            assert!(
                first_start < second_end && second_start < first_end,
                "{provider}: the lanes overlap in time"
            );
            drop(timeline);
            drop(ctx);
        });
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn source_only_never_names_a_mixed_or_unknown_source_as_one_speaker() {
    with_session("source-only-mixed", |app, _| {
        let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
        shared.source_attribution =
            SourceAttribution::with_sources([("system", Mixed), ("mic", Physical)]);
        let ctx = shared_to_transcript_context(shared, LlmProvider::default(), false, "deepgram");
        let extractions = Arc::new(AtomicU64::new(0));
        let updates = Arc::new(AtomicU64::new(0));
        // A loopback device, the mixer's own stream, and an id nothing knows.
        let sources = [
            "system",
            crate::audio::mixer::MIXED_SOURCE_ID,
            "deepgram-stream",
        ];
        for (index, source_id) in sources.iter().enumerate() {
            let start_time = index as f64;
            assert!(emit_transcript_and_extract_with_meta(
                TranscriptSegment {
                    id: format!("segment-{index}"),
                    source_id: source_id.to_string(),
                    speaker_id: None,
                    speaker_label: None,
                    text: "several people talking".into(),
                    start_time,
                    end_time: start_time + 0.5,
                    confidence: 0.9,
                },
                None,
                &ctx,
                index as u64 + 1,
                0,
                &extractions,
                &updates,
                final_only_revision_meta("deepgram", source_id, start_time, start_time + 0.5),
            ));
        }
        let timeline = app.speaker_timeline.lock().unwrap();
        let span = |source_id: &str| {
            timeline
                .latest_spans
                .iter()
                .find(|span| span.source_id.as_deref() == Some(source_id))
                .unwrap_or_else(|| panic!("span of {source_id}"))
                .clone()
        };
        for source_id in ["system", crate::audio::mixer::MIXED_SOURCE_ID] {
            let span = span(source_id);
            assert_eq!(span.provider, SOURCE_TOPOLOGY_PROVIDER);
            assert_eq!(span.channel.as_deref(), Some("mixed"));
            let label = span.speaker_label.expect("lane label");
            assert!(label.starts_with("Mixed audio ["), "{label}");
            assert!(!label.contains("Speaker"), "{label}");
        }
        let stray = span("deepgram-stream");
        assert_eq!(stray.channel.as_deref(), Some("unknown"));
        assert!(
            stray
                .speaker_label
                .expect("lane label")
                .starts_with("Unverified source [")
        );
        drop(timeline);
        drop(ctx);
    });
}

#[test]
fn source_only_asks_no_engine_for_a_speaker() {
    let (tx, _rx) = crossbeam_channel::unbounded();
    let mut worker = DiarizationWorker::new(DiarizationConfig::default(), tx);
    let input = || DiarizationInput {
        transcript: TranscriptSegment {
            id: "segment".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "hello".into(),
            start_time: 0.0,
            end_time: 1.0,
            confidence: 0.9,
        },
        // Loud enough for the RMS/ZCR heuristic to assign a speaker.
        speech_audio: (0..16_000)
            .map(|index| if index % 40 < 20 { 0.4 } else { -0.4 })
            .collect(),
        speech_start_time: Duration::ZERO,
        speech_end_time: Duration::from_secs(1),
    };

    // Every other mode: the per-utterance heuristic runs, as before.
    let heuristic = diarize_utterance(&mut worker, &SourceAttribution::default(), input());
    assert!(heuristic.segment.speaker_id.is_some());
    assert!(heuristic.speaker_info.is_some());

    // SourceOnly: the transcript leaves untouched, for the tail to attribute.
    let source_only = SourceAttribution::with_sources([("mic", Physical)]);
    let untouched = diarize_utterance(&mut worker, &source_only, input());
    assert_eq!(untouched.segment.speaker_id, None);
    assert_eq!(untouched.segment.speaker_label, None);
    assert!(untouched.speaker_info.is_none());
}

#[test]
fn source_only_loads_no_engine_and_reports_no_degradation() {
    // Not even with every model asset in place: nothing is probed.
    let models_dir = unique_tempdir("mode-source-only");
    let (config, degradation) = make_diarization_config(&models_dir, DiarizationMode::SourceOnly);
    assert!(matches!(
        config.backend,
        crate::diarization::DiarizationBackend::Simple
    ));
    assert_eq!(degradation, None);
    let _ = std::fs::remove_dir_all(&models_dir);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao App construction must run on the macOS main thread"
)]
fn source_only_admits_no_local_diarization_lane() {
    crate::user_data::in_private_test_process(|| {
        let app = AppState::new();
        let models_dir = unique_tempdir("admit-source-only");
        let providers = [
            AsrProvider::LocalWhisper,
            AsrProvider::Api {
                endpoint: "https://example.invalid/v1".into(),
                api_key: "key".into(),
                model: "whisper-1".into(),
            },
            AsrProvider::AssemblyAI {
                api_key: "key".into(),
                enable_diarization: true,
            },
        ];
        for provider in &providers {
            assert!(
                super::super::admit_local_diarization(
                    &app,
                    provider,
                    DiarizationMode::SourceOnly,
                    &models_dir,
                )
                .is_none()
            );
        }
        let _ = std::fs::remove_dir_all(&models_dir);
    });
}

// ── Source-mapped multichannel: the decision ────────────────────────────

fn mic_and_zoom() -> Option<HashMap<String, AudioChannelProvenanceKind>> {
    Some(HashMap::from([
        ("zoom".to_string(), AppProcessDerived),
        ("mic".to_string(), Physical),
    ]))
}

#[test]
fn sources_get_channels_only_when_everything_about_them_is_proven() {
    use AudioRoutingPolicy::{MixedMono, SourceMappedMultichannel};

    // The default routing is the mixed mono stream, whatever the sources.
    assert_eq!(
        source_mapped_channel_map(MixedMono, "asr.deepgram", true, mic_and_zoom()),
        Err(SourceChannelRefusal::NotRequested)
    );

    // Opted in, on Deepgram's Nova endpoint, with two verified lanes.
    let map = source_mapped_channel_map(
        SourceMappedMultichannel,
        "asr.deepgram",
        true,
        mic_and_zoom(),
    )
    .expect("a proven channel map");
    assert_eq!(
        map,
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source("zoom", AppProcessDerived),
            ],
            2,
        )
        .unwrap()
    );
    assert_eq!(map.entry(0).unwrap().source_id, "mic");
    assert_eq!(map.entry(1).unwrap().source_id, "zoom");

    // Flux is not proven to answer per channel.
    assert_eq!(
        source_mapped_channel_map(
            SourceMappedMultichannel,
            "asr.deepgram",
            false,
            mic_and_zoom()
        ),
        Err(SourceChannelRefusal::EndpointUnproven)
    );
    // The sources could not be read.
    assert_eq!(
        source_mapped_channel_map(SourceMappedMultichannel, "asr.deepgram", true, None),
        Err(SourceChannelRefusal::SourcesUnavailable)
    );
    // One source is not two lanes.
    assert_eq!(
        source_mapped_channel_map(
            SourceMappedMultichannel,
            "asr.deepgram",
            true,
            Some(HashMap::from([("mic".to_string(), Physical)])),
        ),
        Err(SourceChannelRefusal::Lanes(ChannelMapError::TooFewLanes {
            lanes: 1
        }))
    );
    // A source of unknown provenance is not a lane.
    assert!(matches!(
        source_mapped_channel_map(
            SourceMappedMultichannel,
            "asr.deepgram",
            true,
            Some(HashMap::from([
                ("mic".to_string(), Physical),
                ("something".to_string(), Unknown),
            ])),
        ),
        Err(SourceChannelRefusal::Lanes(
            ChannelMapError::UnverifiedProvenance { .. }
        ))
    ));
}

#[test]
fn every_provider_whose_adapter_is_mono_keeps_the_mixed_stream() {
    for descriptor in crate::provider_registry::provider_registry() {
        if descriptor.id == "asr.deepgram" {
            continue;
        }
        assert_eq!(
            source_mapped_channel_map(
                AudioRoutingPolicy::SourceMappedMultichannel,
                descriptor.id,
                true,
                mic_and_zoom(),
            ),
            Err(SourceChannelRefusal::ProviderUnproven),
            "{}",
            descriptor.id
        );
    }
    // The ones the issue names, by name.
    for provider in ["asr.assemblyai", "asr.openai_realtime", "asr.soniox"] {
        assert!(
            !crate::provider_registry::descriptor_by_id(provider)
                .audio_input
                .expect("audio input")
                .supports_multichannel,
            "{provider}"
        );
    }
}

#[test]
fn a_refusal_names_no_source() {
    let refusal = source_mapped_channel_map(
        AudioRoutingPolicy::SourceMappedMultichannel,
        "asr.deepgram",
        true,
        Some(HashMap::from([
            ("mic".to_string(), Physical),
            ("private-device-name".to_string(), Unknown),
        ])),
    )
    .unwrap_err();
    assert!(!refusal.to_string().contains("private-device-name"));
}

// ── Source-mapped multichannel: routing an answer to its source ─────────

fn two_channel_map() -> ChannelMap {
    ChannelMap::from_lanes(
        [
            SourceLane::per_source("zoom", AppProcessDerived),
            SourceLane::per_source("mic", Physical),
        ],
        2,
    )
    .unwrap()
}

#[test]
fn a_multichannel_event_reaches_only_the_source_on_the_channel_it_names() {
    let routing = DeepgramSourceRouting::Multichannel(two_channel_map());
    let mic = routing.source(Some((0, 2))).expect("channel 0");
    assert_eq!(mic.source_id, "mic");
    assert_eq!(mic.channel.as_deref(), Some("ch0/2:physical"));
    assert_eq!(mic.channel_index, Some(0));
    let zoom = routing.source(Some((1, 2))).expect("channel 1");
    assert_eq!(zoom.source_id, "zoom");
    assert_eq!(zoom.channel.as_deref(), Some("ch1/2:app_process_derived"));

    // No channel, a channel past the map, or a stream of another width:
    // the event has no source. It is not given to a lane by default.
    assert!(routing.source(None).is_none());
    assert!(routing.source(Some((2, 2))).is_none());
    assert!(routing.source(Some((0, 3))).is_none());
    assert!(routing.source(Some((1, 4))).is_none());
}

#[test]
fn a_mono_session_is_routed_as_it_always_was() {
    let hint = Arc::new(RwLock::new(None::<String>));
    let routing = DeepgramSourceRouting::Mono(Arc::clone(&hint));
    let before = routing.source(None).unwrap();
    assert_eq!(before.source_id, "deepgram-stream");
    assert_eq!(before.channel, None);
    assert_eq!(before.channel_index, None);

    *hint.write().unwrap() = Some("mic".into());
    // A channel marker means nothing to a mono session.
    let after = routing.source(Some((1, 2))).unwrap();
    assert_eq!(after.source_id, "mic");
    assert_eq!(after.channel, None);
}

#[test]
fn two_channels_speaker_zero_are_two_speakers() {
    let word = |speaker| DeepgramWord {
        word: "hello".into(),
        punctuated_word: None,
        start: 0.0,
        end: 0.5,
        confidence: 0.9,
        speaker,
    };
    let mut scope = ChannelSpeakerScope::default();
    let mut zoom = vec![word(Some(0)), word(Some(1)), word(None)];
    let mut mic = vec![word(Some(0))];
    scope.scope_words(Some(1), &mut zoom);
    scope.scope_words(Some(0), &mut mic);
    let speakers = |words: &[DeepgramWord]| words.iter().map(|w| w.speaker).collect::<Vec<_>>();
    assert_eq!(speakers(&zoom), [Some(0), Some(1), None]);
    assert_eq!(speakers(&mic), [Some(2)]);

    // The numbering is stable for the session.
    let mut again = vec![word(Some(1)), word(Some(0))];
    scope.scope_words(Some(1), &mut again);
    assert_eq!(speakers(&again), [Some(1), Some(0)]);

    // A mono session's speakers are left as the provider numbered them.
    let mut mono = vec![word(Some(7))];
    scope.scope_words(None, &mut mono);
    assert_eq!(speakers(&mono), [Some(7)]);
}

// ── Source-mapped multichannel: the replay ──────────────────────────────

struct MultichannelReplay {
    map: ChannelMap,
    events: Vec<DeepgramEvent>,
    expected_finals: Vec<serde_json::Value>,
}

fn multichannel_replay() -> MultichannelReplay {
    let fixture = fixture("asr/deepgram/multichannel_overlap.json");
    let map: ChannelMap = serde_json::from_value(fixture["channel_map"].clone()).expect("map");
    let (tx, rx) = crossbeam_channel::unbounded();
    for message in fixture["messages"].as_array().expect("messages") {
        crate::asr::deepgram::handle_server_message(message["raw"].as_str().expect("raw"), &tx);
    }
    drop(tx);
    MultichannelReplay {
        map,
        events: rx.iter().collect(),
        expected_finals: fixture["expected_finals"]
            .as_array()
            .expect("expected_finals")
            .clone(),
    }
}

/// Feeds the replayed events to the session's event receiver.
fn receive(
    app: &AppState,
    dir: &Path,
    replay: &MultichannelReplay,
    attribution: SourceAttribution,
    provider_diarization: bool,
) {
    receive_events(
        app,
        dir,
        DeepgramSourceRouting::Multichannel(replay.map.clone()),
        replay.events.iter().cloned(),
        attribution,
        provider_diarization,
    );
}

/// Feeds `events` to a session's event receiver, then closes its channel.
fn receive_events(
    app: &AppState,
    dir: &Path,
    routing: DeepgramSourceRouting,
    events: impl IntoIterator<Item = DeepgramEvent>,
    attribution: SourceAttribution,
    provider_diarization: bool,
) {
    receive_events_with_cap(
        app,
        dir,
        routing,
        events,
        attribution,
        provider_diarization,
        0,
    );
}

fn receive_events_with_cap(
    app: &AppState,
    dir: &Path,
    routing: DeepgramSourceRouting,
    events: impl IntoIterator<Item = DeepgramEvent>,
    attribution: SourceAttribution,
    provider_diarization: bool,
    max_speakers: u32,
) {
    let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
    shared.source_attribution = attribution;
    let config = moonshine_speech_config(dir.to_path_buf());
    let (tx, rx) = crossbeam_channel::unbounded();
    for event in events {
        tx.send(event).unwrap();
    }
    drop(tx);
    run_deepgram_event_receiver_routed(
        rx,
        shared,
        config,
        routing,
        max_speakers,
        provider_diarization,
    );
}

/// A one-word Deepgram result on the provider's clock.
fn result(
    text: &str,
    start: f64,
    duration: f64,
    is_final: bool,
    speech_final: bool,
    speaker: Option<u32>,
) -> DeepgramEvent {
    DeepgramEvent::Transcript {
        text: text.into(),
        confidence: 0.9,
        is_final,
        speech_final,
        start,
        duration,
        words: vec![DeepgramWord {
            word: text.into(),
            punctuated_word: None,
            start,
            end: start + duration,
            confidence: 0.9,
            speaker,
        }],
        channel_scope: None,
    }
}

/// `event` as the provider answers it for one channel of a multichannel
/// stream: the channel travels inside the transcript or turn.
fn on_channel(channel_index: u16, channel_count: u16, mut event: DeepgramEvent) -> DeepgramEvent {
    let (DeepgramEvent::Transcript { channel_scope, .. }
    | DeepgramEvent::Turn { channel_scope, .. }) = &mut event
    else {
        panic!("only a transcript or a turn names a channel: {event:?}");
    };
    *channel_scope = Some(ChannelScope {
        channel_index,
        channel_count,
    });
    event
}

fn assert_finals_reached_their_sources(
    replay: &MultichannelReplay,
    finals: &[&crate::projections::TranscriptEvent],
) {
    // The two answers that named no channel of the map reached no source.
    assert_eq!(finals.len(), replay.expected_finals.len());
    assert!(
        finals
            .iter()
            .all(|event| event.text != "stray" && event.text != "unscoped")
    );
    for expected in &replay.expected_finals {
        let source_id = text(expected, "source_id");
        let event = finals
            .iter()
            .find(|event| event.source_id == source_id)
            .unwrap_or_else(|| panic!("final transcript of {source_id}"));
        assert_eq!(event.text, text(expected, "text"));
        assert_eq!(
            event.channel.as_deref(),
            Some(text(expected, "channel").as_str())
        );
        assert!((event.start_time - number(expected, "start_time")).abs() < 1e-9);
        assert!((event.end_time - number(expected, "end_time")).abs() < 1e-9);
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_multichannel_answers_reach_the_source_on_their_channel() {
    let replay = multichannel_replay();
    with_session("deepgram-multichannel", |app, dir| {
        receive(app, dir, &replay, SourceAttribution::default(), true);

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        let finals: Vec<_> = events.iter().filter(|event| event.is_final).collect();
        assert_finals_reached_their_sources(&replay, &finals);
        // The interim that the microphone talked over stayed on its channel.
        let interim = events
            .iter()
            .find(|event| !event.is_final)
            .expect("zoom's interim");
        assert_eq!(interim.source_id, "zoom");
        assert_eq!(interim.text, "we should ship");
        assert_eq!(
            interim.channel.as_deref(),
            Some("ch1/2:app_process_derived")
        );

        // Both channels' provider speaker 0: two speakers, not one.
        let speaker = |source_id: &str| {
            finals
                .iter()
                .find(|event| event.source_id == source_id)
                .and_then(|event| event.speaker_id.clone())
                .unwrap_or_else(|| panic!("provider speaker of {source_id}"))
        };
        assert_ne!(speaker("mic"), speaker("zoom"));
        let label = |source_id: &str| {
            finals
                .iter()
                .find(|event| event.source_id == source_id)
                .and_then(|event| event.speaker_label.clone())
        };
        assert_ne!(label("mic"), label("zoom"));

        // The session's speaker revisions carry the channel map: it reads
        // back from them exactly, with no other record of it.
        let timeline = app.speaker_timeline.lock().unwrap();
        assert_eq!(timeline.latest_spans.len(), 2);
        for span in &timeline.latest_spans {
            assert_eq!(span.provider, "deepgram");
            assert_eq!(Some(&span.timeline_id), span.source_id.as_ref());
        }
        let persisted = ChannelMap::from_persisted(timeline.latest_spans.iter().map(|span| {
            (
                span.source_id.as_deref().expect("source"),
                span.channel.as_deref().expect("channel label"),
            )
        }));
        assert_eq!(persisted.as_ref(), Some(&replay.map));
        let clusters: Vec<_> = timeline
            .latest_spans
            .iter()
            .map(|span| ClusterRef::origin(span).expect("cluster"))
            .collect();
        assert_ne!(clusters[0], clusters[1]);
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn source_only_over_multichannel_attributes_each_channel_to_its_source() {
    let replay = multichannel_replay();
    with_session("deepgram-multichannel-source-only", |app, dir| {
        let attribution = SourceAttribution::with_sources(
            replay
                .map
                .entries()
                .iter()
                .map(|entry| (entry.source_id.clone(), entry.provenance)),
        );
        receive(app, dir, &replay, attribution, false);

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        let finals: Vec<_> = events.iter().filter(|event| event.is_final).collect();
        assert_finals_reached_their_sources(&replay, &finals);
        // Zoom's interim came with a provider speaker on its words. It left
        // with its lane's attribution, and kept its channel label.
        let interim = events
            .iter()
            .find(|event| !event.is_final)
            .expect("zoom's interim");
        assert_eq!(
            interim.speaker_id.as_deref(),
            Some("source-topology:7a6f6f6d")
        );
        assert_eq!(
            interim.speaker_label.as_deref(),
            Some("Remote app audio [7a6f6f6d]")
        );
        assert_eq!(
            interim.channel.as_deref(),
            Some("ch1/2:app_process_derived")
        );

        let timeline = app.speaker_timeline.lock().unwrap();
        assert_eq!(timeline.latest_spans.len(), 2);
        let span = |source_id: &str| {
            timeline
                .latest_spans
                .iter()
                .find(|span| span.source_id.as_deref() == Some(source_id))
                .unwrap_or_else(|| panic!("span of {source_id}"))
        };
        let (mic, zoom) = (span("mic"), span("zoom"));
        // The words carried a provider speaker; the lane is the speaker.
        assert_eq!(mic.provider, SOURCE_TOPOLOGY_PROVIDER);
        assert_eq!(zoom.provider, SOURCE_TOPOLOGY_PROVIDER);
        assert_eq!(mic.speaker_id.as_deref(), Some("source-topology:6d6963"));
        assert_eq!(zoom.speaker_id.as_deref(), Some("source-topology:7a6f6f6d"));
        assert_eq!(mic.speaker_label.as_deref(), Some("Local input [6d6963]"));
        assert_eq!(
            zoom.speaker_label.as_deref(),
            Some("Remote app audio [7a6f6f6d]")
        );
        // The channel label, which names the provenance too, is kept.
        assert_eq!(mic.channel.as_deref(), Some("ch0/2:physical"));
        assert_eq!(zoom.channel.as_deref(), Some("ch1/2:app_process_derived"));
        // The lane's stretch, then the one transcript the span attributes.
        for (span, stretch) in [
            (mic, "source_topology:mic:400-1800"),
            (zoom, "source_topology:zoom:0-2000"),
        ] {
            let [asr_span_id] = span.basis_asr_span_ids.as_slice() else {
                panic!("one transcript behind each span");
            };
            assert_eq!(span.span_id, format!("{stretch}:{asr_span_id}"));
        }
        assert!(mic.start_time < zoom.end_time && zoom.start_time < mic.end_time);
    });
}

// ── Review regressions ──────────────────────────────────────────────────

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_review_speaker_cap_is_per_channel() {
    for multichannel in [false, true] {
        with_session("deepgram-channel-speaker-cap", |app, dir| {
            let routing = if multichannel {
                DeepgramSourceRouting::Multichannel(two_channel_map())
            } else {
                DeepgramSourceRouting::Mono(Arc::new(RwLock::new(Some("mic".into()))))
            };
            let events = [(0, 7), (1, 7), (0, 8), (1, 8)]
                .into_iter()
                .enumerate()
                .map(|(i, (channel, speaker))| {
                    let event = result("hello", i as f64, 0.5, true, false, Some(speaker));
                    if multichannel {
                        on_channel(channel, 2, event)
                    } else {
                        event
                    }
                });
            receive_events_with_cap(
                app,
                dir,
                routing,
                events,
                SourceAttribution::default(),
                true,
                1,
            );
            let events = load_transcript_events(&app.current_session_id()).unwrap();
            let finals: Vec<_> = events.iter().filter(|event| event.is_final).collect();
            assert_eq!(finals.len(), 4);
            for event in &finals {
                assert!(event.speaker_label.is_some());
                assert!(event.speaker_id.is_some());
            }
            assert_eq!(finals[0].speaker_label, finals[2].speaker_label);
            assert_eq!(finals[0].speaker_id, finals[2].speaker_id);
            assert_eq!(finals[1].speaker_label, finals[3].speaker_label);
            assert_eq!(finals[1].speaker_id, finals[3].speaker_id);
            if multichannel {
                assert_ne!(finals[0].speaker_label, finals[1].speaker_label);
                assert_ne!(finals[0].speaker_id, finals[1].speaker_id);
            } else {
                assert!(
                    finals
                        .iter()
                        .all(|event| event.speaker_label.as_deref() == Some("Speaker 0")
                            && event.speaker_id.as_deref() == Some("Speaker 0"))
                );
            }
        });
    }
}

/// CodeRabbit speech/mod.rs:9354. A Deepgram interim whose words carry a
/// provider speaker is published two ways: grouped with the receipts, and at
/// once when it carries its own SpeechFinal. In `SourceOnly` both leave with
/// the lane's attribution, as the final does, and neither counts as a
/// finalized stretch of speech.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn source_only_deepgram_interims_are_attributed_to_their_source_on_both_publish_paths() {
    let events = || {
        [
            // Grouped: an ordinary interim.
            result("hello", 0.0, 0.5, false, false, Some(0)),
            // Immediate: an interim that is its own SpeechFinal.
            result("hello there", 0.0, 1.0, false, true, Some(1)),
            result("hello there friend", 0.0, 1.5, true, false, Some(0)),
        ]
    };
    let mono = || DeepgramSourceRouting::Mono(Arc::new(RwLock::new(Some("mic".into()))));
    let revisions = |app: &AppState| {
        let events = load_transcript_events(&app.current_session_id()).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| (event.revision_number, event.is_final))
                .collect::<Vec<_>>(),
            [(1, false), (2, false), (3, true)]
        );
        assert!(
            events
                .iter()
                .all(|event| event.span_id == events[0].span_id)
        );
        events
    };

    // Any other mode, as a control: the interims carry the provider's speaker.
    with_session("deepgram-interim-provider", |app, dir| {
        receive_events(
            app,
            dir,
            mono(),
            events(),
            SourceAttribution::default(),
            true,
        );
        let events = revisions(app);
        assert_eq!(events[0].speaker_id.as_deref(), Some("deepgram-0"));
        assert_eq!(events[1].speaker_id.as_deref(), Some("deepgram-1"));
    });

    with_session("deepgram-interim-source-only", |app, dir| {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        receive_events(app, dir, mono(), events(), attribution.clone(), false);

        // Both interims and the final: the lane, and nothing of the provider.
        for event in revisions(app) {
            let path = event.raw_event_ref.as_deref().unwrap_or_default();
            assert_eq!(
                event.speaker_id.as_deref(),
                Some("source-topology:6d6963"),
                "{path}"
            );
            assert_eq!(
                event.speaker_label.as_deref(),
                Some("Local input [6d6963]"),
                "{path}"
            );
            // A mono session has no channel label: the provenance stands there.
            assert_eq!(event.channel.as_deref(), Some("physical"), "{path}");
        }

        // The interims finalized nothing. One speaker span, the final's.
        let timeline = app.speaker_timeline.lock().unwrap();
        assert_eq!(timeline.latest_spans.len(), 1);
        assert_eq!(timeline.latest_spans[0].provider, SOURCE_TOPOLOGY_PROVIDER);
        assert_eq!(
            (
                timeline.latest_spans[0].start_time,
                timeline.latest_spans[0].end_time
            ),
            (0.0, 1.5)
        );
        drop(timeline);
        // And one segment of speaking time, the final's 1.5 s: the next one
        // recorded on the lane is its second.
        let mut probe = TranscriptSegment {
            id: "probe".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "probe".into(),
            start_time: 2.0,
            end_time: 2.5,
            confidence: 0.9,
        };
        let speaker = attribution.attribute(&mut probe).unwrap();
        let lane = attribution.record(&speaker, &probe, "probe", 1).unwrap();
        assert_eq!((lane.segment_count, lane.total_speaking_time), (2, 2.0));
    });
}

/// CodeRabbit speech/mod.rs:2974. Deepgram's interim of a span is promoted to
/// a final when a later final shows its own has not come, and its own final
/// can still come afterwards on the same socket. Both are finals of one ASR
/// span, the second superseding the first: the transcript keeps one row for
/// the span, and the lane counts it once, at the length of the final that
/// stands.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn a_final_superseding_a_promoted_deepgram_interim_is_counted_once_on_its_lane() {
    with_session("deepgram-promoted-superseded", |app, dir| {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        let events = [
            // An interim covering one second, and no final for it yet.
            result("hello", 0.0, 1.0, false, false, Some(0)),
            // A final well past it: the interim is promoted in its place.
            result("later", 5.0, 0.5, true, false, Some(0)),
            // The first span's own final after all, half a second longer.
            result("hello there", 0.0, 1.5, true, false, Some(0)),
        ];
        let mono = DeepgramSourceRouting::Mono(Arc::new(RwLock::new(Some("mic".into()))));
        receive_events(app, dir, mono, events, attribution.clone(), false);

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        let first_span = events[0].span_id.clone();
        let revisions: Vec<_> = events
            .iter()
            .map(|event| {
                (
                    event.span_id == first_span,
                    event.revision_number,
                    event.is_final,
                    event.raw_event_ref.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            revisions,
            [
                (true, 1, false, "deepgram.results.interim"),
                (true, 2, true, "deepgram.results.interim-promoted"),
                (false, 1, true, "deepgram.results.final"),
                (true, 3, true, "deepgram.results.final"),
            ]
        );
        // One winning final per span in the transcript.
        let ledger = app.transcript_ledger.lock().unwrap();
        assert_eq!(ledger.latest_spans.len(), 2);
        drop(ledger);

        // And so two segments on the lane, 1.5 s + 0.5 s: not three segments
        // and 3 s, with the promoted second counted beside its own final. The
        // next one recorded is the lane's third.
        let mut probe = TranscriptSegment {
            id: "probe".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "probe".into(),
            start_time: 6.0,
            end_time: 6.5,
            confidence: 0.9,
        };
        let speaker = attribution.attribute(&mut probe).unwrap();
        let lane = attribution.record(&speaker, &probe, "probe", 1).unwrap();
        assert_eq!((lane.segment_count, lane.total_speaking_time), (3, 2.5));
    });
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn deepgram_review_past_range_promotion_stays_on_the_finals_channel() {
    for multichannel in [false, true] {
        with_session("deepgram-channel-promotion", |app, dir| {
            let routing = if multichannel {
                DeepgramSourceRouting::Multichannel(two_channel_map())
            } else {
                DeepgramSourceRouting::Mono(Arc::new(RwLock::new(Some("mic".into()))))
            };
            let route = |channel, event| {
                if multichannel {
                    on_channel(channel, 2, event)
                } else {
                    event
                }
            };
            let events = [
                route(0, result("draft", 0.0, 0.5, false, false, None)),
                route(1, result("remote draft", 1.0, 0.5, false, false, None)),
                route(1, result("later", 5.0, 0.5, true, false, None)),
                route(0, result("corrected", 0.0, 1.0, true, false, None)),
            ];
            receive_events(
                app,
                dir,
                routing,
                events,
                SourceAttribution::default(),
                false,
            );
            let events = load_transcript_events(&app.current_session_id()).unwrap();
            let promoted: Vec<_> = events
                .iter()
                .filter(|event| {
                    event.raw_event_ref.as_deref() == Some("deepgram.results.interim-promoted")
                })
                .map(|event| event.text.as_str())
                .collect();
            if multichannel {
                assert_eq!(promoted, ["remote draft"]);
            } else {
                assert_eq!(promoted, ["draft", "remote draft"]);
            }
            let corrected = events
                .iter()
                .find(|event| event.is_final && event.text == "corrected")
                .expect("mic final");
            assert_eq!(corrected.revision_number, if multichannel { 2 } else { 3 });
        });
    }
}

/// CodeRabbit speech/mod.rs:9273. `disconnect()` sends its fallback
/// `Disconnected` from the caller's thread when the session task has not
/// finished in time, so it can land anywhere among the session's own events.
/// The channel is part of each answer, so wherever it lands every answer still
/// reaches the source on its channel.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn a_disconnected_event_among_multichannel_answers_strips_none_of_its_channel() {
    let message = |channel: u16, text: &str, start: f64| {
        serde_json::json!({
            "type": "Results",
            "channel_index": [channel, 2],
            "is_final": true,
            "speech_final": true,
            "start": start,
            "duration": 1.0,
            "channel": {"alternatives": [{
                "transcript": text,
                "confidence": 0.9,
                "words": [{"word": text, "start": start, "end": start + 1.0, "confidence": 0.9}]
            }]}
        })
        .to_string()
    };
    // The adapter's own events, with the fallback sender cutting in ahead of
    // each answer and between an answer's transcript and its turn.
    let (tx, rx) = crossbeam_channel::unbounded();
    let fallback = tx.clone();
    fallback.send(DeepgramEvent::Disconnected).unwrap();
    crate::asr::deepgram::handle_server_message(&message(1, "remote", 0.0), &tx);
    fallback.send(DeepgramEvent::Disconnected).unwrap();
    crate::asr::deepgram::handle_server_message(&message(0, "local", 2.0), &tx);
    drop((tx, fallback));
    let mut events: Vec<DeepgramEvent> = rx.iter().collect();
    // [Disconnected, transcript, turn, Disconnected, transcript, turn]: once
    // more between the first answer's transcript and its turn.
    assert_eq!(events.len(), 6, "{events:?}");
    events.insert(2, DeepgramEvent::Disconnected);

    with_session("deepgram-multichannel-disconnected", |app, dir| {
        receive_events(
            app,
            dir,
            DeepgramSourceRouting::Multichannel(two_channel_map()),
            events,
            SourceAttribution::default(),
            false,
        );
        let events = load_transcript_events(&app.current_session_id()).unwrap();
        let finals: Vec<_> = events
            .iter()
            .filter(|event| event.is_final)
            .map(|event| {
                (
                    event.source_id.as_str(),
                    event.text.as_str(),
                    event.channel.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            finals,
            [
                ("zoom", "remote", Some("ch1/2:app_process_derived")),
                ("mic", "local", Some("ch0/2:physical")),
            ]
        );
    });
}

// ── SourceOnly on the grouped receipt path (Soniox, #786) ───────────────

/// A Soniox token group as its adapter hands it over: a revision of `span`
/// that the provider's own diarization gave to `speaker`.
fn soniox_revision(
    span: &str,
    revision_number: u64,
    text: &str,
    (start_time, end_time): (f64, f64),
    is_final: bool,
    speaker: &str,
) -> crate::asr::soniox::SonioxEvent {
    crate::asr::soniox::SonioxEvent::Revision(crate::asr::soniox::SonioxParsedRevision {
        payload: events::AsrSpanRevisionPayload {
            span_id: span.to_string(),
            provider: "soniox".to_string(),
            source_id: "mic".to_string(),
            provider_item_id: Some(span.to_string()),
            transcript_segment_id: None,
            speaker_id: Some(speaker.to_string()),
            speaker_label: None,
            channel: None,
            text: text.to_string(),
            start_time,
            end_time,
            confidence: 0.9,
            is_final,
            stability: if is_final {
                events::AsrSpanStability::Final
            } else {
                events::AsrSpanStability::Partial
            },
            revision_number,
            supersedes: (revision_number > 1).then(|| format!("{span}@rev{}", revision_number - 1)),
            turn_id: None,
            end_of_turn: is_final,
            raw_event_ref: Some(format!("soniox.tokens[{revision_number}]")),
            capture_latency_ms: None,
            asr_latency_ms: None,
            received_at_ms: 1_000 + revision_number,
        },
        language: None,
        source_language: None,
        final_audio_proc_ms: None,
        total_audio_proc_ms: None,
    })
}

/// Feeds a Soniox session's revisions to its event receiver, then closes its
/// channel: an interim and the final of one span, and the final of another
/// that the provider gave to a second speaker.
fn receive_soniox_revisions(app: &AppState, dir: &Path, attribution: SourceAttribution) {
    let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
    shared.source_attribution = attribution;
    let config = moonshine_speech_config(dir.to_path_buf());
    let (tx, rx) = crossbeam_channel::unbounded();
    for event in [
        soniox_revision("soniox:mic:1", 1, "hello", (0.0, 0.5), false, "1"),
        soniox_revision("soniox:mic:1", 2, "hello there", (0.0, 1.0), true, "1"),
        soniox_revision("soniox:mic:2", 1, "general kenobi", (1.5, 3.0), true, "2"),
    ] {
        tx.send(event).unwrap();
    }
    drop(tx);
    run_soniox_event_receiver(rx, Arc::new(AtomicBool::new(true)), shared, config, 4);
}

/// CodeRabbit speech/mod.rs:5021, #786. Soniox's revisions are committed and
/// published by `ProviderReceipts::submit`, which never reaches the shared
/// transcript tail where every other final is attributed. In `SourceOnly` the
/// interim and the finals leave with their capture source's lane and nothing
/// of Soniox's speaker, and the speaker spans are the capture topology's.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn source_only_soniox_interims_and_finals_are_attributed_to_their_source() {
    with_session("soniox-source-only", |app, dir| {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        receive_soniox_revisions(app, dir, attribution.clone());

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| (
                    event.span_id.as_str(),
                    event.revision_number,
                    event.is_final
                ))
                .collect::<Vec<_>>(),
            [
                ("soniox:mic:1", 1, false),
                ("soniox:mic:1", 2, true),
                ("soniox:mic:2", 1, true),
            ]
        );
        // The interim and both finals: the lane, and nothing of the provider.
        for event in &events {
            let revision = event.raw_event_ref.as_deref().unwrap_or_default();
            assert_eq!(event.provider, "soniox", "{revision}");
            assert_eq!(
                event.speaker_id.as_deref(),
                Some("source-topology:6d6963"),
                "{revision}"
            );
            assert_eq!(
                event.speaker_label.as_deref(),
                Some("Local input [6d6963]"),
                "{revision}"
            );
            // The provenance the attribution rests on travels with it.
            assert_eq!(event.channel.as_deref(), Some("physical"), "{revision}");
        }

        // The transcript rows read the same as the saved revisions.
        let rows = crate::commands::live_transcript_segments(app, |_| true).unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.speaker_id.as_deref(), Some("source-topology:6d6963"));
            assert_eq!(row.speaker_label.as_deref(), Some("Local input [6d6963]"));
        }

        // One speaker span per final, on the lane's timeline, from the capture
        // topology: Soniox's two speakers attributed nothing.
        let timeline = app.speaker_timeline.lock().unwrap();
        assert_eq!(timeline.latest_spans.len(), 2);
        for (span, asr_span_id) in timeline
            .latest_spans
            .iter()
            .zip(["soniox:mic:1", "soniox:mic:2"])
        {
            assert_eq!(span.provider, SOURCE_TOPOLOGY_PROVIDER);
            assert_eq!(span.timeline_id, "mic");
            assert_eq!(span.speaker_id.as_deref(), Some("source-topology:6d6963"));
            assert_eq!(span.speaker_label.as_deref(), Some("Local input [6d6963]"));
            assert_eq!(span.channel.as_deref(), Some("physical"));
            assert_eq!(span.basis_asr_span_ids, [asr_span_id]);
        }
        drop(timeline);

        // The interim finalized nothing: the lane counts the two finals,
        // 1 s + 1.5 s, and the next one recorded is its third.
        let mut probe = TranscriptSegment {
            id: "probe".into(),
            source_id: "mic".into(),
            speaker_id: None,
            speaker_label: None,
            text: "probe".into(),
            start_time: 4.0,
            end_time: 4.5,
            confidence: 0.9,
        };
        let speaker = attribution.attribute(&mut probe).unwrap();
        let lane = attribution.record(&speaker, &probe, "probe", 1).unwrap();
        assert_eq!((lane.segment_count, lane.total_speaking_time), (3, 3.0));
    });
}

/// The control for the test above: in every other mode the grouped path is
/// what it was. Soniox's own speakers stand, on Soniox's speaker spans, and
/// no channel label is invented.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn outside_source_only_soniox_revisions_keep_the_providers_speakers() {
    with_session("soniox-provider-speakers", |app, dir| {
        receive_soniox_revisions(app, dir, SourceAttribution::default());

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| {
                    (
                        event.is_final,
                        event.speaker_id.as_deref(),
                        event.speaker_label.as_deref(),
                        event.channel.as_deref(),
                    )
                })
                .collect::<Vec<_>>(),
            [
                (false, Some("1"), Some("Speaker 1"), None),
                (true, Some("1"), Some("Speaker 1"), None),
                (true, Some("2"), Some("Speaker 2"), None),
            ]
        );

        let timeline = app.speaker_timeline.lock().unwrap();
        assert_eq!(
            timeline
                .latest_spans
                .iter()
                .map(|span| (span.provider.as_str(), span.speaker_id.as_deref()))
                .collect::<Vec<_>>(),
            [("soniox", Some("1")), ("soniox", Some("2"))]
        );
    });
}

// ── SourceOnly: a lane counts only what the writer accepted ─────────────

/// Runs `run` with the session's transcript writer out of its slot, so every
/// final committed meanwhile is refused (`WriterAbsent`), then puts it back.
fn without_transcript_writer(app: &AppState, run: impl FnOnce()) {
    let writer = app.transcript_event_writer.lock().unwrap().take();
    assert!(writer.is_some(), "the session has a transcript writer");
    run();
    *app.transcript_event_writer.lock().unwrap() = writer;
}

/// What `mic`'s lane counts once a half-second probe span is added to it:
/// the probe's segment and half second, on top of whatever the lane counted
/// before.
fn lane_totals_with_probe(attribution: &SourceAttribution, source_id: &str) -> (u32, f64) {
    let mut probe = TranscriptSegment {
        id: "probe".into(),
        source_id: source_id.into(),
        speaker_id: None,
        speaker_label: None,
        text: "probe".into(),
        start_time: 60.0,
        end_time: 60.5,
        confidence: 0.9,
    };
    let speaker = attribution.attribute(&mut probe).unwrap();
    let lane = attribution.record(&speaker, &probe, "probe", 1).unwrap();
    (lane.segment_count, lane.total_speaking_time)
}

/// CodeRabbit speech/mod.rs:3004. On the shared transcript tail a lane counts
/// a final when the writer accepts it, not when it is attributed. A
/// one-second final is accepted; a three-second replacement of the same span
/// is refused; a later one-second final is accepted. The lane holds two
/// seconds over two segments: nothing of the refused three.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn a_final_the_writer_refuses_counts_for_nothing_on_its_lane_on_the_shared_tail() {
    with_session("source-only-refused-tail", |app, _| {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
        shared.source_attribution = attribution.clone();
        let ctx = shared_to_transcript_context(shared, LlmProvider::default(), false, "deepgram");
        let extractions = Arc::new(AtomicU64::new(0));
        let updates = Arc::new(AtomicU64::new(0));
        let emit = |span: &str, revision_number: u64, (start_time, end_time): (f64, f64)| {
            let segment = TranscriptSegment {
                id: format!("{span}@rev{revision_number}"),
                source_id: "mic".into(),
                speaker_id: None,
                speaker_label: None,
                text: format!("{span} revision {revision_number}"),
                start_time,
                end_time,
                confidence: 0.9,
            };
            let meta = AsrRevisionMeta {
                span_id: Some(span.to_string()),
                revision_number: Some(revision_number),
                supersedes: (revision_number > 1)
                    .then(|| format!("{span}@rev{}", revision_number - 1)),
                ..final_only_revision_meta("deepgram", "mic", start_time, end_time)
            };
            emit_transcript_and_extract_with_meta(
                segment,
                None,
                &ctx,
                revision_number,
                0,
                &extractions,
                &updates,
                meta,
            )
        };

        assert!(emit("deepgram:mic:1", 1, (0.0, 1.0)), "the first final");
        without_transcript_writer(app, || {
            assert!(
                !emit("deepgram:mic:1", 2, (0.0, 3.0)),
                "the replacement is refused"
            );
        });
        assert!(emit("deepgram:mic:2", 1, (4.0, 5.0)), "the later final");

        // Only the two accepted finals were saved.
        let events = load_transcript_events(&app.current_session_id()).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|event| (event.span_id.as_str(), event.revision_number))
                .collect::<Vec<_>>(),
            [("deepgram:mic:1", 1), ("deepgram:mic:2", 1)]
        );
        // 1 s + 1 s, and the probe: not 3 s + 1 s.
        assert_eq!(lane_totals_with_probe(&attribution, "mic"), (3, 2.5));
        drop(ctx);
    });
}

/// CodeRabbit speech/mod.rs:3004, on the grouped receipt path
/// (`ProviderReceipts::submit`, Soniox). With no writer every final of the
/// session is refused, and the lane counts none of them: the probe is its
/// first segment.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn a_final_the_writer_refuses_counts_for_nothing_on_its_lane_on_the_grouped_path() {
    with_session("source-only-refused-grouped", |app, dir| {
        let attribution = SourceAttribution::with_sources([("mic", Physical)]);
        without_transcript_writer(app, || {
            receive_soniox_revisions(app, dir, attribution.clone());
        });

        assert!(
            load_transcript_events(&app.current_session_id())
                .unwrap()
                .is_empty()
        );
        assert!(app.speaker_timeline.lock().unwrap().latest_spans.is_empty());
        assert_eq!(lane_totals_with_probe(&attribution, "mic"), (1, 0.5));
    });
}

/// CodeRabbit speech/mod.rs:3004, on the diarization-only path, whose
/// placeholder transcript is committed apart from the shared tail. Refused,
/// it counts for nothing on its lane either.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn a_placeholder_the_writer_refuses_counts_for_nothing_on_its_lane() {
    with_session("source-only-refused-placeholder", |app, dir| {
        let attribution = SourceAttribution::with_sources([("reed", Physical)]);
        let run = |attribution: &SourceAttribution| {
            let (tx, processed_rx) = crossbeam_channel::unbounded();
            tx.send(ProcessedAudioChunk {
                data: vec![0.25; super::super::TARGET_FRAMES],
                num_frames: super::super::TARGET_FRAMES,
                ..processed_audio_chunk("reed", 0.25)
            })
            .unwrap();
            drop(tx);
            let mut shared = moonshine_shared_for_app(app, super::super::shared_test_app_handle());
            shared.source_attribution = attribution.clone();
            super::super::run_speech_processor_diarization_only(
                SpeechChannels {
                    processed_rx,
                    is_transcribing: Arc::new(AtomicBool::new(true)),
                },
                shared,
                SpeechConfig {
                    diarization_mode: DiarizationMode::SourceOnly,
                    ..moonshine_speech_config(dir.to_path_buf())
                },
            );
        };

        without_transcript_writer(app, || run(&attribution));
        assert_eq!(
            app.transcript_ledger.lock().unwrap().accepted_event_count,
            0
        );
        assert_eq!(lane_totals_with_probe(&attribution, "reed"), (1, 0.5));

        // The control: the same placeholder, accepted, is on its lane.
        let accepted = SourceAttribution::with_sources([("reed", Physical)]);
        run(&accepted);
        assert_eq!(
            app.transcript_ledger.lock().unwrap().accepted_event_count,
            1
        );
        let (segments, _) = lane_totals_with_probe(&accepted, "reed");
        assert_eq!(segments, 2);
    });
}

/// CodeRabbit speech/mod.rs:9271 and :9657. An answer that names no channel
/// of the session's map is dropped. Its times are not the session's either:
/// had they moved the receiver's clock, the offset of the next connection
/// would start after them, and everything transcribed from then on would be
/// late by as much.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "Tauri/Tao AppHandle construction must run on the macOS main thread"
)]
fn an_unmapped_deepgram_event_does_not_move_the_reconnect_offset() {
    use crate::asr::deepgram::DeepgramTurnKind;

    with_session("deepgram-unmapped-reconnect", |app, dir| {
        let turn_ending_at = |end: f64| DeepgramEvent::Turn {
            kind: DeepgramTurnKind::UtteranceEnd,
            text: None,
            start: None,
            end: Some(end),
            confidence: None,
            turn_index: None,
            channel_scope: None,
        };
        let events = [
            on_channel(0, 2, result("before", 0.0, 1.0, true, false, None)),
            // No channel at all, a result and then a turn event.
            result("stray", 50.0, 10.0, true, false, None),
            turn_ending_at(90.0),
            // A channel of a stream of another width.
            on_channel(0, 3, result("wide", 70.0, 5.0, true, false, None)),
            on_channel(0, 3, turn_ending_at(95.0)),
            // The replacement connection begins two seconds into the capture.
            DeepgramEvent::Reconnected {
                audio_frames: 32_000,
            },
            on_channel(0, 2, result("after", 0.5, 1.0, true, false, None)),
        ];
        receive_events(
            app,
            dir,
            DeepgramSourceRouting::Multichannel(two_channel_map()),
            events,
            SourceAttribution::default(),
            false,
        );

        let events = load_transcript_events(&app.current_session_id()).unwrap();
        let finals: Vec<_> = events
            .iter()
            .filter(|event| event.is_final)
            .map(|event| (event.text.as_str(), event.start_time, event.end_time))
            .collect();
        // Half a second into a connection that began at 2 s: not at 60.5 s or
        // 95.5 s, after the dropped events.
        assert_eq!(finals, [("before", 0.0, 1.0), ("after", 2.5, 3.5)]);
        assert!(events.iter().all(|event| event.source_id == "mic"));
    });
}
