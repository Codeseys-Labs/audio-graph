//! Tests for the playback subsystem.
//!
//! Most CI environments don't have a real output device available, so these
//! tests focus on the parts of the module that don't require cpal::Stream
//! to actually play audio:
//! - Output device enumeration (returns empty Vec on headless CI; that's OK)
//! - Producer-side push/cancel/resume semantics on the ringbuf
//! - Per-stream HeapRb split-on-open lifecycle
//! - Channel duplication helpers (mono → N-channel interleaved)
//! - Producer-side source-rate → device-rate resampling

use super::*;

#[test]
fn list_output_devices_returns_some_or_empty() {
    // On a real machine this returns ≥1 device; on a headless CI runner it
    // may return 0. Either is acceptable — we just need the call not to
    // panic and the default-flag invariant to hold.
    let devices = list_output_devices();
    let default_count = devices.iter().filter(|d| d.is_default).count();
    assert!(
        default_count <= 1,
        "at most one device should be marked default, got {default_count}"
    );
}

#[test]
fn write_interleaved_i16_duplicates_mono_to_stereo() {
    let mono = vec![100i16, 200, 300];
    let mut out = vec![0i16; 6]; // 3 frames × 2 channels
    write_interleaved_i16(&mut out, &mono, 1, 2);
    assert_eq!(out, vec![100, 100, 200, 200, 300, 300]);
}

#[test]
fn write_interleaved_f32_maps_full_scale_to_exactly_unit_range() {
    let mono = vec![i16::MIN, 0, i16::MAX];
    let mut out = vec![9.0_f32; 6];
    write_interleaved_f32(&mut out, &mono, 1, 2);
    // Dividing by `i16::MAX` alone sent `i16::MIN` to -1.0000305.
    assert_eq!(out, vec![-1.0, -1.0, 0.0, 0.0, 1.0, 1.0]);
}

#[test]
fn write_interleaved_f32_matches_the_shared_pcm_conversion_for_every_sample() {
    let mono: Vec<i16> = (i16::MIN..=i16::MAX).collect();
    let mut out = vec![9.0_f32; mono.len()];
    write_interleaved_f32(&mut out, &mono, 1, 1);
    for (&sample, &converted) in mono.iter().zip(&out) {
        assert!((-1.0..=1.0).contains(&converted), "{sample} -> {converted}");
        assert_eq!(converted, crate::audio::pcm::pcm_s16_to_f32_sample(sample));
    }
}

fn callback_state(capacity: usize, device_channels: u16) -> (HeapProd<i16>, CallbackState) {
    let (prod, cons) = HeapRb::<i16>::new(capacity).split();
    let state = CallbackState::new(cons, Arc::new(AtomicBool::new(false)), 1, device_channels);
    (prod, state)
}

/// A ramp that never repeats within the test sizes used here, so a dropped,
/// duplicated or reordered sample changes the comparison.
fn ramp(len: usize) -> Vec<i16> {
    (0..len).map(|index| (index % 30_011) as i16 + 1).collect()
}

#[test]
fn callback_silences_an_underrun_instead_of_replaying_the_reused_scratch() {
    let (mut prod, mut state) = callback_state(64, 1);
    assert_eq!(prod.push_slice(&[11, 22, 33, 44]), 4);

    let mut out = [0i16; 4];
    state.fill_i16(&mut out);
    assert_eq!(out, [11, 22, 33, 44]);

    // Partial underrun: one fresh sample, then silence.
    assert_eq!(prod.push_slice(&[55]), 1);
    let mut out = [7i16; 4];
    state.fill_i16(&mut out);
    assert_eq!(out, [55, 0, 0, 0]);

    // Full underrun.
    let mut out = [7i16; 4];
    state.fill_i16(&mut out);
    assert_eq!(out, [0; 4]);
}

#[test]
fn callback_serves_a_buffer_larger_than_the_scratch_in_order_without_growing_it() {
    let frames = CALLBACK_SCRATCH_FRAMES * 2 + 37;
    let source = ramp(frames);
    let scratch_before = |state: &CallbackState| (state.scratch.as_ptr(), state.scratch.len());

    // i16, stereo device: every frame is duplicated across both channels.
    let (mut prod, mut state) = callback_state(frames, 2);
    let scratch = scratch_before(&state);
    assert_eq!(prod.push_slice(&source), frames);
    let mut out = vec![0i16; frames * 2];
    state.fill_i16(&mut out);
    let expected: Vec<i16> = source.iter().flat_map(|&sample| [sample, sample]).collect();
    assert_eq!(out, expected);
    assert_eq!(scratch_before(&state), scratch);
    assert_eq!(scratch.1, CALLBACK_SCRATCH_FRAMES);
    assert_eq!(prod.occupied_len(), 0);

    // f32 and u16 take the same chunked path.
    let (mut prod, mut state) = callback_state(frames, 1);
    assert_eq!(prod.push_slice(&source), frames);
    let mut out = vec![9.0_f32; frames];
    state.fill_f32(&mut out);
    let expected: Vec<f32> = source
        .iter()
        .map(|&sample| crate::audio::pcm::pcm_s16_to_f32_sample(sample))
        .collect();
    assert_eq!(out, expected);

    let (mut prod, mut state) = callback_state(frames, 1);
    assert_eq!(prod.push_slice(&source), frames);
    let mut out = vec![0u16; frames];
    state.fill_u16(&mut out);
    let expected: Vec<u16> = source
        .iter()
        .map(|&sample| (i32::from(sample) + 32_768) as u16)
        .collect();
    assert_eq!(out, expected);
}

#[test]
fn callback_pads_an_oversized_buffer_with_silence_once_the_ring_runs_dry() {
    let frames = CALLBACK_SCRATCH_FRAMES * 2 + 37;
    let queued = CALLBACK_SCRATCH_FRAMES + 5;
    let source = ramp(queued);
    let (mut prod, mut state) = callback_state(frames, 1);
    assert_eq!(prod.push_slice(&source), queued);

    let mut out = vec![7i16; frames];
    state.fill_i16(&mut out);

    assert_eq!(&out[..queued], &source[..]);
    assert!(out[queued..].iter().all(|&sample| sample == 0));
}

#[test]
fn callback_cancel_drops_the_whole_ring_and_plays_silence() {
    // More queued audio than one scratch pass: cancel must still drop it all.
    let queued = CALLBACK_SCRATCH_FRAMES * 3;
    let (mut prod, mut state) = callback_state(queued, 2);
    assert_eq!(prod.push_slice(&ramp(queued)), queued);

    state.cancel.store(true, Ordering::SeqCst);
    let mut out = [7.0_f32; 8];
    state.fill_f32(&mut out);
    assert_eq!(out, [0.0; 8]);
    assert_eq!(prod.occupied_len(), 0);

    // After resume only newly pushed audio plays.
    state.cancel.store(false, Ordering::SeqCst);
    assert_eq!(prod.push_slice(&[i16::MAX, i16::MIN]), 2);
    let mut out = [7.0_f32; 8];
    state.fill_f32(&mut out);
    assert_eq!(out, [1.0, 1.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0]);
}

#[test]
fn write_interleaved_u16_centers_at_half() {
    let mono = vec![0i16, i16::MAX, i16::MIN];
    let mut out = vec![0u16; 3];
    write_interleaved_u16(&mut out, &mono, 1, 1);
    assert_eq!(out[0], 32_768); // 0 → midpoint
    assert_eq!(out[1], 65_535); // MAX → max
    assert_eq!(out[2], 0); // MIN → 0
}

#[test]
fn audio_player_new_does_not_open_stream() {
    let player = AudioPlayer::new();
    // No stream open yet, push_samples returns 0 (no producer registered).
    assert_eq!(player.push_samples(&[0, 0, 0]), 0);
    assert_eq!(player.free_samples(), 0);
    drop(player); // graceful shutdown
}

#[test]
fn audio_player_cancel_stops_pushes() {
    let player = AudioPlayer::new();
    player.cancel();
    // Even with cancel set, no producer registered → 0
    assert_eq!(player.push_samples(&[0, 0, 0]), 0);
    player.resume();
    // Still no producer; 0 again.
    assert_eq!(player.push_samples(&[0, 0, 0]), 0);
}

#[test]
fn output_resampler_rejects_zero_rates() {
    assert!(MonoI16OutputResampler::new(0, 48_000).is_err());
    assert!(MonoI16OutputResampler::new(24_000, 0).is_err());
}

#[test]
fn expected_resampled_frame_count_handles_common_playback_rates() {
    assert_eq!(
        expected_resampled_frame_count(24_000, 24_000, 48_000),
        48_000
    );
    assert_eq!(
        expected_resampled_frame_count(16_000, 16_000, 48_000),
        48_000
    );
    assert_eq!(
        expected_resampled_frame_count(44_100, 44_100, 48_000),
        48_000
    );
}

#[test]
fn output_resampler_flushes_24k_to_48k_exact_frame_count() {
    let mut resampler = MonoI16OutputResampler::new(24_000, 48_000).unwrap();
    let mut out = Vec::new();
    let input = vec![0i16; 24_000];

    resampler.process(&input, &mut out).unwrap();
    resampler.finish(&mut out).unwrap();

    assert_eq!(out.len(), 48_000);
}

#[test]
fn output_resampler_flushes_16k_to_48k_exact_frame_count_across_small_chunks() {
    let mut chunked = MonoI16OutputResampler::new(16_000, 48_000).unwrap();
    let mut chunked_out = Vec::new();
    for _ in 0..40 {
        chunked.process(&vec![0i16; 400], &mut chunked_out).unwrap();
    }
    chunked.finish(&mut chunked_out).unwrap();

    let mut one_shot = MonoI16OutputResampler::new(16_000, 48_000).unwrap();
    let mut one_shot_out = Vec::new();
    one_shot
        .process(&vec![0i16; 16_000], &mut one_shot_out)
        .unwrap();
    one_shot.finish(&mut one_shot_out).unwrap();

    assert_eq!(chunked_out.len(), 48_000);
    assert_eq!(one_shot_out.len(), 48_000);
}

#[test]
fn output_resampler_reset_discards_partial_input() {
    for source_rate in [24_000, 16_000] {
        let mut resampler = MonoI16OutputResampler::new(source_rate, 48_000).unwrap();
        let mut out = Vec::new();

        resampler.process(&[1, 2, 3, 4], &mut out).unwrap();
        assert!(
            out.is_empty(),
            "partial {source_rate} Hz input should not emit before reset"
        );
        resampler.reset();
        assert_eq!(
            resampler.finish(&mut out).unwrap(),
            0,
            "reset {source_rate} Hz input should leave nothing to flush"
        );

        assert!(out.is_empty());
    }
}

#[test]
fn audio_player_cancel_resets_16k_resampler_state_before_resume() {
    let player = AudioPlayer::new();
    let rb = HeapRb::<i16>::new(50_000);
    let (prod, mut cons) = rb.split();
    *player.producer.lock().unwrap_or_else(|p| p.into_inner()) = Some(
        PlaybackProducer::new(prod, 16_000, 48_000, RuntimeOperation::SpeechSynthesis).unwrap(),
    );

    assert_eq!(player.push_samples(&[i16::MAX; 400]), 0);
    assert_eq!(cons.occupied_len(), 0);

    player.cancel();
    assert!(player.is_cancelled());
    assert_eq!(cons.occupied_len(), 0);

    player.resume();
    assert_eq!(player.flush_samples(), 0);
    assert_eq!(cons.occupied_len(), 0);

    let input = vec![0i16; 16_000];
    let pushed = player.push_samples(&input);
    let flushed = player.flush_samples();

    assert_eq!(pushed + flushed, 48_000);
    assert_eq!(cons.occupied_len(), 48_000);
    let mut drained = vec![1i16; 48_000];
    assert_eq!(cons.pop_slice(&mut drained), 48_000);
    assert!(drained.iter().all(|sample| *sample == 0));
}

#[test]
fn playback_producer_resamples_before_ring_buffer() {
    let rb = HeapRb::<i16>::new(50_000);
    let (prod, mut cons) = rb.split();
    let mut producer =
        PlaybackProducer::new(prod, 24_000, 48_000, RuntimeOperation::SpeechSynthesis).unwrap();
    let input = vec![0i16; 24_000];

    let pushed = producer.push_source_samples(&input);
    let flushed = producer.flush();

    assert_eq!(pushed + flushed, 48_000);
    assert_eq!(cons.occupied_len(), 48_000);
    let mut drained = vec![1i16; 48_000];
    assert_eq!(cons.pop_slice(&mut drained), 48_000);
    assert!(drained.iter().all(|sample| *sample == 0));
}

/// Smoke test for the real default-device path, including headless hosts.
/// Windows CI lacks a working audio service and can crash inside the WASAPI
/// default device probe before CPAL returns an error.
#[cfg(not(target_os = "windows"))]
#[test]
fn open_default_handles_missing_device_gracefully() {
    let player = AudioPlayer::new();
    match player.open_default(PlaybackConfig::default()) {
        Ok(()) => assert!(player.free_samples() > 0),
        Err(
            PlaybackError::NoDefaultDevice
            | PlaybackError::DeviceUnavailable
            | PlaybackError::NoSupportedFormat
            | PlaybackError::BuildStream
            | PlaybackError::PlayStream,
        ) => {}
        Err(other) => panic!("unexpected error: {other:?}"),
    }
}

pub(crate) const DEVICE_CANARY: &str = "private violet conference speaker";
pub(crate) const DRIVER_CANARY: &str = "driver says device no longer available in violet room";

fn backend_error() -> cpal::BackendSpecificError {
    cpal::BackendSpecificError {
        description: DRIVER_CANARY.into(),
    }
}

/// Exercise the same typed reply channel as the CPAL worker without opening a device.
pub(crate) fn command_canary_player() -> (AudioPlayer, std::thread::JoinHandle<()>) {
    let (player, cmd_rx) = AudioPlayer::channel(DEFAULT_CAPACITY);
    let worker = std::thread::spawn(move || {
        let Ok(AudioCommand::OpenStream {
            device_name,
            operation,
            attempt,
            ..
        }) = cmd_rx.recv()
        else {
            panic!("expected named device request");
        };
        assert_eq!(device_name.as_deref(), Some(DEVICE_CANARY));
        assert_eq!(operation, RuntimeOperation::ProviderRequest);
        let missing =
            find_named_output(["different output"].into_iter(), DEVICE_CANARY, |device| {
                Ok((*device).to_owned())
            })
            .unwrap_err();
        attempt.finish(Instant::now, || Err(missing));

        let Ok(AudioCommand::OpenStream {
            device_name,
            operation,
            attempt,
            ..
        }) = cmd_rx.recv()
        else {
            panic!("expected default device request");
        };
        assert!(device_name.is_none());
        assert_eq!(operation, RuntimeOperation::ProviderRequest);
        attempt.finish(Instant::now, || {
            Err(BuildStreamError::from(backend_error()).into())
        });
    });
    (player, worker)
}

#[test]
fn playback_diagnostic_mapping_uses_closed_native_codes() {
    use audio_graph_ipc_contract::runtime_diagnostic::{
        RuntimeErrorCode as Code, RuntimeSafeRecoveryAction as Action,
    };

    for (error, code, retryable, recovery_action) in [
        (
            PlaybackError::NoDefaultDevice,
            Code::ProviderUnavailable,
            true,
            Action::Retry,
        ),
        (
            PlaybackError::DeviceNotFound,
            Code::InvalidConfiguration,
            false,
            Action::ReviewConfiguration,
        ),
        (
            PlaybackError::DeviceUnavailable,
            Code::ProviderUnavailable,
            true,
            Action::Retry,
        ),
        (
            PlaybackError::NoSupportedFormat,
            Code::InvalidConfiguration,
            false,
            Action::ReviewConfiguration,
        ),
        (
            PlaybackError::InvalidConfiguration,
            Code::InvalidConfiguration,
            false,
            Action::ReviewConfiguration,
        ),
        (
            PlaybackError::BuildStream,
            Code::Internal,
            false,
            Action::None,
        ),
        (
            PlaybackError::PlayStream,
            Code::Internal,
            false,
            Action::None,
        ),
        (
            PlaybackError::Timeout,
            Code::Timeout,
            true,
            Action::RetryAfterDelay,
        ),
        (
            PlaybackError::Busy,
            Code::CapacityExhausted,
            true,
            Action::RetryAfterDelay,
        ),
        (
            PlaybackError::DriverUnresponsive,
            Code::ProviderUnavailable,
            false,
            Action::RestartApplication,
        ),
        (
            PlaybackError::Cancelled,
            Code::Cancelled,
            false,
            Action::None,
        ),
        (
            PlaybackError::OpenPanicked,
            Code::Internal,
            false,
            Action::None,
        ),
        (PlaybackError::Stream, Code::Internal, false, Action::None),
        (
            PlaybackError::Resampler,
            Code::Internal,
            false,
            Action::None,
        ),
        (
            PlaybackError::ThreadDead,
            Code::Internal,
            false,
            Action::None,
        ),
    ] {
        for operation in [
            RuntimeOperation::SpeechSynthesis,
            RuntimeOperation::RealtimeConversation,
            RuntimeOperation::ProviderRequest,
        ] {
            let RuntimeDiagnostic::Runtime(diagnostic) = error.to_runtime_diagnostic(operation)
            else {
                panic!("expected runtime diagnostic");
            };
            assert_eq!(diagnostic.code, code, "{error:?}");
            assert_eq!(diagnostic.retryable, retryable, "{error:?}");
            assert_eq!(diagnostic.recovery_action, recovery_action, "{error:?}");
            assert_eq!(diagnostic.context.operation, operation);
            assert_eq!(diagnostic.context.transport, Some(RuntimeTransport::Native));
            assert_eq!(diagnostic.context.status_class, None);
            assert_eq!(diagnostic.context.retry_delay, None);
        }
    }
}

#[test]
fn classifies_cpal_kinds_without_reading_backend_prose() {
    for (actual, expected) in [
        (
            DefaultStreamConfigError::DeviceNotAvailable.into(),
            PlaybackError::DeviceUnavailable,
        ),
        (
            DefaultStreamConfigError::StreamTypeNotSupported.into(),
            PlaybackError::NoSupportedFormat,
        ),
        (
            DefaultStreamConfigError::from(backend_error()).into(),
            PlaybackError::BuildStream,
        ),
        (
            BuildStreamError::DeviceNotAvailable.into(),
            PlaybackError::DeviceUnavailable,
        ),
        (
            BuildStreamError::StreamConfigNotSupported.into(),
            PlaybackError::NoSupportedFormat,
        ),
        (
            BuildStreamError::InvalidArgument.into(),
            PlaybackError::BuildStream,
        ),
        (
            BuildStreamError::StreamIdOverflow.into(),
            PlaybackError::BuildStream,
        ),
        (
            BuildStreamError::from(backend_error()).into(),
            PlaybackError::BuildStream,
        ),
        (
            PlayStreamError::DeviceNotAvailable.into(),
            PlaybackError::DeviceUnavailable,
        ),
        (
            PlayStreamError::from(backend_error()).into(),
            PlaybackError::PlayStream,
        ),
    ] {
        let actual: PlaybackError = actual;
        assert_eq!(actual, expected);
    }
}

#[test]
fn named_output_ignores_unreadable_device_names() {
    assert_eq!(
        find_named_output([()].into_iter(), DEVICE_CANARY, |_| Err(
            backend_error().into()
        )),
        Err(PlaybackError::DeviceNotFound),
    );
    let named = find_named_output([0, 1].into_iter(), DEVICE_CANARY, |device| match device {
        0 => Err(backend_error().into()),
        _ => Ok(DEVICE_CANARY.to_owned()),
    });
    assert_eq!(named, Ok(1));
}

#[test]
fn stream_callback_and_resampler_logs_export_only_codes() {
    use crate::test_log_capture::ThreadLogCapture;
    use rubato::PolynomialDegree;

    let capture = ThreadLogCapture::start();
    // Drive the same handler as the CPAL callback without opening a device.
    for error in [
        backend_error().into(),
        StreamError::DeviceNotAvailable,
        StreamError::StreamInvalidated,
        StreamError::BufferUnderrun,
    ] {
        log_stream_error(error, RuntimeOperation::SpeechSynthesis);
    }

    let (prod, mut cons) = HeapRb::<i16>::new(8_192).split();
    let mut producer =
        PlaybackProducer::new(prod, 24_000, 48_000, RuntimeOperation::SpeechSynthesis).unwrap();
    let resampler = producer.resampler.as_mut().unwrap();
    // The playback adapter is mono, so a two-channel resampler yields a real
    // rubato WrongNumberOfInputChannels error before writing any samples.
    resampler.resampler = Async::new_poly(
        2.0,
        2.0,
        PolynomialDegree::Linear,
        PLAYBACK_RESAMPLER_CHUNK_SIZE,
        2,
        FixedAsync::Input,
    )
    .unwrap();
    assert_eq!(
        producer.push_source_samples(&[0; PLAYBACK_RESAMPLER_CHUNK_SIZE]),
        0
    );
    assert_eq!(producer.push_source_samples(&[1]), 0);
    assert_eq!(producer.flush(), 0);
    assert_eq!(cons.pop_slice(&mut [0; 16]), 0);

    let records = capture.finish();
    let playback: Vec<_> = records
        .iter()
        .filter(|record| record.target == module_path!().trim_end_matches("::tests"))
        .map(|record| record.message.as_str())
        .collect();
    assert_eq!(
        playback,
        [
            "cpal stream error: runtime/internal",
            "cpal stream error: runtime/provider_unavailable",
            "cpal stream error: runtime/internal",
            "playback resampling failed: runtime/internal",
            "playback resampler flush failed: runtime/internal",
        ],
    );
    let captured = crate::test_log_capture::render(&records);
    for canary in [DEVICE_CANARY, DRIVER_CANARY, "Wrong number of channels"] {
        assert!(!captured.contains(canary));
    }
}

mod open_lifecycle {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread::{self, JoinHandle};

    const HANG: Duration = Duration::from_secs(30);

    #[derive(Default)]
    struct Counts {
        built: AtomicUsize,
        live: AtomicUsize,
        played: AtomicUsize,
        samples: AtomicUsize,
    }

    struct Stream {
        counts: Arc<Counts>,
        ring: HeapCons<i16>,
        mode: String,
        drop_gate: Option<(Sender<()>, Receiver<()>)>,
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            if let Some((entered, release)) = &self.drop_gate {
                let _ = entered.send(());
                let _ = release.recv();
            }
            self.counts
                .samples
                .fetch_add(self.ring.occupied_len(), Ordering::SeqCst);
            self.counts.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Device {
        counts: Arc<Counts>,
        entered: Receiver<()>,
        release: Sender<()>,
        worker: JoinHandle<()>,
    }

    fn fixture() -> (AudioPlayer, Device) {
        let counts = Arc::new(Counts::default());
        let observed = counts.clone();
        let (entered, waiting) = bounded(1);
        let (release, gate) = bounded(1);
        let play_entered = entered.clone();
        let play_gate = gate.clone();
        let (player, worker) = AudioPlayer::with_capacity(
            128,
            move |name, config, _, ring, _| {
                let mode = name.unwrap_or_default();
                observed.built.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    observed.live.fetch_add(1, Ordering::SeqCst),
                    0,
                    "overlapping streams"
                );
                let stream = Stream {
                    counts: observed.clone(),
                    drop_gate: matches!(mode.as_str(), "hold play" | "hold drop")
                        .then(|| (entered.clone(), gate.clone())),
                    ring,
                    mode,
                };
                match stream.mode.as_str() {
                    "build error" => return Err(PlaybackError::BuildStream),
                    "build panic" => panic!("private willow device"),
                    "hold build" => {
                        entered.send(()).unwrap();
                        gate.recv().unwrap();
                    }
                    _ => {}
                }
                let rate = if stream.mode == "producer error" {
                    0
                } else {
                    config.source_sample_rate
                };
                Ok(BuiltPlaybackStream {
                    stream,
                    device_sample_rate: rate,
                })
            },
            move |stream| {
                stream.counts.played.fetch_add(1, Ordering::SeqCst);
                match stream.mode.as_str() {
                    "play panic" => panic!("private willow driver"),
                    "play error" => Err(PlaybackError::PlayStream),
                    "hold play" => {
                        play_entered.send(()).unwrap();
                        play_gate.recv().unwrap();
                        Ok(())
                    }
                    _ => Ok(()),
                }
            },
        );
        (
            player,
            Device {
                counts,
                entered: waiting,
                release,
                worker,
            },
        )
    }

    fn idle(player: &AudioPlayer) {
        let (ack, rx) = bounded(1);
        player.cmd_tx.send(AudioCommand::Idle(ack)).unwrap();
        rx.recv_timeout(HANG)
            .expect("worker returned to command loop");
    }

    fn reopen_and_join(player: AudioPlayer, device: Device) {
        assert_eq!(player.sample_rates(), None);
        assert_eq!(device.counts.live.load(Ordering::SeqCst), 0);
        assert_eq!(device.counts.samples.load(Ordering::SeqCst), 0);
        drop(player.clone());
        player.open_default(PlaybackConfig::default()).unwrap();
        assert_eq!(device.counts.live.load(Ordering::SeqCst), 1);
        assert_eq!(player.push_samples(&[42]), 1);
        drop(player);
        device.worker.join().unwrap();
        assert_eq!(device.counts.live.load(Ordering::SeqCst), 0);
        assert_eq!(device.counts.samples.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_device_producer_and_start_release_the_stream_and_allow_reopen() {
        for (mode, expected, plays) in [
            ("build error", PlaybackError::BuildStream, 0),
            ("build panic", PlaybackError::OpenPanicked, 0),
            ("producer error", PlaybackError::Resampler, 0),
            ("play error", PlaybackError::PlayStream, 1),
            ("play panic", PlaybackError::OpenPanicked, 1),
        ] {
            let (player, device) = fixture();
            assert_eq!(
                player.open_named(mode.into(), PlaybackConfig::default()),
                Err(expected)
            );
            assert_eq!(device.counts.played.load(Ordering::SeqCst), plays);
            reopen_and_join(player, device);
        }
    }

    #[test]
    fn healthy_opens_queue_and_replace_in_order_while_expired_opens_are_skipped() {
        let (player, device) = fixture();
        let open = |name: &str, rate, timeout| {
            player.enqueue_open(
                Some(name.into()),
                PlaybackConfig {
                    source_sample_rate: rate,
                    source_channels: 1,
                },
                RuntimeOperation::ProviderRequest,
                Instant::now(),
                timeout,
            )
        };
        let first = open("hold build", 24_000, HANG).unwrap();
        device.entered.recv_timeout(HANG).unwrap();
        let expired = open("expired", 16_000, Duration::ZERO).unwrap();
        assert_eq!(expired.wait(), Err(PlaybackError::Timeout));
        let second = open("replacement", 48_000, OPEN_TIMEOUT).unwrap();
        assert_eq!(device.counts.built.load(Ordering::SeqCst), 1);
        device.release.send(()).unwrap();
        first.wait().unwrap();
        second.wait().unwrap();
        assert_eq!(device.counts.built.load(Ordering::SeqCst), 2);
        assert_eq!(device.counts.played.load(Ordering::SeqCst), 2);
        assert_eq!(device.counts.live.load(Ordering::SeqCst), 1);
        assert_eq!(player.sample_rates(), Some((48_000, 48_000)));
        drop(player);
        device.worker.join().unwrap();
        assert_eq!(device.counts.live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn blocked_driver_cannot_hold_the_caller_or_overlap_a_later_open() {
        // Hold the driver indefinitely from its perspective. Only release it
        // after both caller outcomes are observed, so a blocking join fails.
        for mode in ["hold build", "hold play"] {
            let (player, device) = fixture();
            let handle = player.clone();
            let (done, result) = bounded(1);
            let caller = thread::spawn(move || {
                done.send(handle.open_named(mode.into(), PlaybackConfig::default()))
                    .unwrap();
            });
            device.entered.recv_timeout(HANG).unwrap();
            assert_eq!(
                result.recv_timeout(HANG).unwrap(),
                Err(PlaybackError::Timeout)
            );
            caller.join().unwrap();
            assert_eq!(player.push_samples(&[42]), 0);
            assert_eq!(
                player.open_default(PlaybackConfig::default()),
                Err(PlaybackError::Busy)
            );
            assert_eq!(device.counts.built.load(Ordering::SeqCst), 1);
            device.release.send(()).unwrap();
            if mode == "hold play" {
                device.entered.recv_timeout(HANG).unwrap();
                assert_eq!(
                    player.open_default(PlaybackConfig::default()),
                    Err(PlaybackError::Busy)
                );
                device.release.send(()).unwrap();
            }
            idle(&player);
            assert_eq!(
                device.counts.played.load(Ordering::SeqCst),
                usize::from(mode == "hold play")
            );
            reopen_and_join(player, device);
        }
    }

    #[test]
    fn stalled_worker_stops_offering_retries_at_the_grace_boundary() {
        let (player, device) = fixture();
        let open = player
            .enqueue_open(
                Some("hold build".into()),
                PlaybackConfig::default(),
                RuntimeOperation::ProviderRequest,
                Instant::now(),
                HANG,
            )
            .unwrap();
        device.entered.recv_timeout(HANG).unwrap();
        player.cancel();
        let since = {
            let attempt = open.attempt.upgrade().unwrap();
            let OpenPhase::Revoked(when) = *attempt.phase.lock().unwrap() else {
                panic!("cancel must revoke the blocked open");
            };
            when
        };
        assert_eq!(open.wait(), Err(PlaybackError::Cancelled));
        let boundary = since + REVOKED_WORKER_GRACE;
        for (submitted, expected) in [
            (boundary - Duration::from_nanos(1), PlaybackError::Busy),
            (boundary, PlaybackError::DriverUnresponsive),
            (boundary + HANG, PlaybackError::DriverUnresponsive),
        ] {
            let error = player
                .enqueue_open(
                    None,
                    PlaybackConfig::default(),
                    RuntimeOperation::ProviderRequest,
                    submitted,
                    OPEN_TIMEOUT,
                )
                .err();
            assert_eq!(error, Some(expected));
        }
        assert_eq!(device.counts.built.load(Ordering::SeqCst), 1);
        device.release.send(()).unwrap();
        idle(&player);
        reopen_and_join(player, device);
    }

    #[test]
    fn finish_decides_publication_at_the_exact_deadline_while_revocation_contends() {
        let deadline = Instant::now() + HANG;
        for (sample, expected) in [
            (deadline - Duration::from_nanos(1), Ok(())),
            (deadline, Err(PlaybackError::Timeout)),
        ] {
            let (reply, result) = bounded(1);
            let attempt = OpenAttempt {
                deadline,
                phase: Mutex::new(OpenPhase::Preparing(reply)),
                on_worker: AtomicBool::new(true),
            };
            let published = AtomicBool::new(false);
            let (locked, under_lock) = bounded(1);
            let (racing, revoking) = bounded(1);
            thread::scope(|scope| {
                scope.spawn(|| {
                    under_lock.recv_timeout(HANG).unwrap();
                    let contended = matches!(
                        attempt.phase.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    );
                    racing.send(()).unwrap();
                    attempt.revoke();
                    assert!(
                        contended,
                        "finish must sample the clock under the phase lock"
                    );
                });
                attempt.finish(
                    || {
                        locked.send(()).unwrap();
                        revoking.recv_timeout(HANG).unwrap();
                        sample
                    },
                    || {
                        published.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                );
            });
            assert_eq!(result.try_recv(), Ok(expected));
            assert_eq!(published.load(Ordering::SeqCst), expected.is_ok());
            assert!(result.try_recv().is_err());
        }
    }

    #[test]
    fn with_capacity_connects_the_player_ring_and_cancellation_to_the_device_callback() {
        let (connected, callback) = bounded(1);
        let (player, worker) = AudioPlayer::with_capacity(
            4,
            move |_, config, _, ring, cancel| {
                connected.send((ring, cancel)).unwrap();
                Ok(BuiltPlaybackStream {
                    stream: (),
                    device_sample_rate: config.source_sample_rate,
                })
            },
            |()| Ok(()),
        );
        player.open_default(PlaybackConfig::default()).unwrap();
        let (mut ring, cancel) = callback.recv_timeout(HANG).unwrap();
        assert_eq!(player.push_samples(&[2, 3, 5, 7, 11]), 4);
        let mut pcm = [0; 4];
        assert_eq!(ring.pop_slice(&mut pcm), 4);
        assert_eq!(pcm, [2, 3, 5, 7]);
        player.cancel();
        assert!(cancel.load(Ordering::SeqCst));
        player.resume();
        assert!(!cancel.load(Ordering::SeqCst));
        player.stop().unwrap();
        idle(&player);
        assert_eq!(player.sample_rates(), None);
        drop(player);
        worker.join().unwrap();
    }

    #[test]
    fn cancel_and_stop_revoke_pending_opens_and_the_next_open_plays() {
        for (stop, resume) in [(true, true), (false, true), (false, false)] {
            let (player, device) = fixture();
            let building = player
                .enqueue_open(
                    Some("hold build".into()),
                    PlaybackConfig::default(),
                    RuntimeOperation::ProviderRequest,
                    Instant::now(),
                    HANG,
                )
                .unwrap();
            device.entered.recv_timeout(HANG).unwrap();
            let queued = player
                .enqueue_open(
                    None,
                    PlaybackConfig::default(),
                    RuntimeOperation::ProviderRequest,
                    Instant::now(),
                    HANG,
                )
                .unwrap();
            if stop {
                player.stop().unwrap();
            } else {
                player.cancel();
            }
            assert_eq!(queued.wait(), Err(PlaybackError::Cancelled));
            if resume {
                player.resume();
            }
            assert_eq!(building.wait(), Err(PlaybackError::Cancelled));
            device.release.send(()).unwrap();
            idle(&player);
            assert_eq!(device.counts.played.load(Ordering::SeqCst), 0);
            assert_eq!(device.counts.built.load(Ordering::SeqCst), 1);
            // A fresh open also works when barge-in is still latched.
            assert_eq!(player.is_cancelled(), !stop && !resume);
            reopen_and_join(player, device);
        }
    }

    #[test]
    fn stop_and_cancel_after_the_deadline_report_timeout_before_the_waiter_runs() {
        for stop in [true, false] {
            let (player, _commands) = AudioPlayer::channel(128);
            let expired = player
                .enqueue_open(
                    None,
                    PlaybackConfig::default(),
                    RuntimeOperation::ProviderRequest,
                    Instant::now(),
                    Duration::ZERO,
                )
                .unwrap();
            if stop {
                player.stop().unwrap();
            } else {
                player.cancel();
            }
            assert_eq!(expired.wait(), Err(PlaybackError::Timeout));
        }
    }

    #[test]
    fn replacement_detaches_the_old_producer_and_skips_build_if_revoked_during_drop() {
        let (player, device) = fixture();
        player
            .open_named("hold drop".into(), PlaybackConfig::default())
            .unwrap();
        let replacement = player
            .enqueue_open(
                None,
                PlaybackConfig::default(),
                RuntimeOperation::ProviderRequest,
                Instant::now(),
                HANG,
            )
            .unwrap();
        device.entered.recv_timeout(HANG).unwrap();
        assert_eq!(player.sample_rates(), None);
        assert_eq!(player.push_samples(&[42]), 0);
        player.cancel();
        assert_eq!(replacement.wait(), Err(PlaybackError::Cancelled));
        device.release.send(()).unwrap();
        idle(&player);
        assert_eq!(device.counts.built.load(Ordering::SeqCst), 1);
        reopen_and_join(player, device);
    }

    #[test]
    fn dropped_open_command_reports_worker_loss_without_waiting_for_the_deadline() {
        let (player, rx) = AudioPlayer::channel(128);
        let waiter = player
            .enqueue_open(
                None,
                PlaybackConfig::default(),
                RuntimeOperation::ProviderRequest,
                Instant::now(),
                HANG * 4,
            )
            .unwrap();
        let (done, result) = bounded(1);
        let caller = thread::spawn(move || done.send(waiter.wait()).unwrap());
        drop(rx.recv().unwrap());
        assert_eq!(
            result.recv_timeout(HANG).expect("worker loss wakes caller"),
            Err(PlaybackError::ThreadDead)
        );
        caller.join().unwrap();
    }

    #[test]
    fn disconnected_worker_refuses_open_before_acquiring_a_device() {
        let (player, rx) = AudioPlayer::channel(128);
        drop(rx);
        assert_eq!(
            player.open_default(PlaybackConfig::default()),
            Err(PlaybackError::ThreadDead)
        );
    }
}
