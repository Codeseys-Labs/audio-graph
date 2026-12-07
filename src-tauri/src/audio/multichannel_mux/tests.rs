use super::*;
use crate::audio::pipeline::ProcessedAudioMetadata;
use AudioChannelProvenanceKind::*;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn chunk_of(source: &str, len: usize, sample: f32, at: Option<Duration>) -> ProcessedAudioChunk {
    ProcessedAudioChunk {
        source_id: source.into(),
        data: vec![sample; len],
        sample_rate: PROCESSED_AUDIO_SAMPLE_RATE_HZ,
        num_frames: len,
        timestamp: at,
        metadata: ProcessedAudioMetadata::default(),
    }
}

fn chunk(source: &str, sample: f32, at_ms: u64) -> ProcessedAudioChunk {
    chunk_of(source, FRAME, sample, Some(ms(at_ms)))
}

fn mic_and_zoom() -> ChannelMap {
    ChannelMap::from_lanes(
        [
            SourceLane::per_source("zoom", AppProcessDerived),
            SourceLane::per_source("mic", Physical),
        ],
        2,
    )
    .expect("two verified lanes")
}

fn mux() -> SourceMappedMultichannelMux {
    SourceMappedMultichannelMux::new(mic_and_zoom())
}

/// Everything a mux thread sends until it closes its output. A mux that
/// keeps the output open after its input has closed fails the test here
/// instead of hanging it.
fn collect_until_closed(out: &Receiver<MultichannelAudioChunk>) -> Vec<MultichannelAudioChunk> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut chunks = Vec::new();
    loop {
        match out.recv_deadline(deadline) {
            Ok(chunk) => chunks.push(chunk),
            Err(RecvTimeoutError::Disconnected) => return chunks,
            Err(RecvTimeoutError::Timeout) => panic!("the mux did not close its output"),
        }
    }
}

fn gap(missing_ms: u64, at_ms: u64) -> AudioSegmentBoundary {
    AudioSegmentBoundary {
        clock_generation: 0,
        timestamp: Some(ms(at_ms)),
        discontinuities: vec![AudioDiscontinuity::Gap {
            missing_duration: ms(missing_ms),
        }],
        previous_input_rate_hz: Some(48_000),
        discarded_input_frames: 0,
        contributor_only: false,
    }
}

// ── Channel map ─────────────────────────────────────────────────────────

#[test]
fn the_channel_map_is_the_same_whatever_order_the_sources_are_listed_in() {
    let lanes = [
        SourceLane::per_source("zoom", AppProcessDerived),
        SourceLane::per_source("system", Mixed),
        SourceLane::per_source("mic", Physical),
        SourceLane::per_source("teams-lane", VirtualMeetingLane),
    ];
    let forward = ChannelMap::from_lanes(lanes.clone(), 20).unwrap();
    let mut reversed = lanes.to_vec();
    reversed.reverse();
    let backward = ChannelMap::from_lanes(reversed, 20).unwrap();

    assert_eq!(forward, backward);
    assert_eq!(
        forward
            .entries()
            .iter()
            .map(|entry| (
                entry.channel_index,
                entry.source_id.as_str(),
                entry.provenance
            ))
            .collect::<Vec<_>>(),
        vec![
            (0, "mic", Physical),
            (1, "teams-lane", VirtualMeetingLane),
            (2, "zoom", AppProcessDerived),
            (3, "system", Mixed),
        ]
    );
    assert_eq!(forward.channel_count(), 4);
    assert_eq!(forward.channel_of("zoom"), Some(2));
    assert_eq!(forward.channel_of("someone-else"), None);
    assert_eq!(forward.entry(4), None);
}

#[test]
fn a_mixed_source_keeps_its_mixed_provenance_on_its_channel() {
    let map = ChannelMap::from_lanes(
        [
            SourceLane::per_source("mic", Physical),
            SourceLane::per_source("system", Mixed),
        ],
        2,
    )
    .unwrap();
    let loopback = map.entry(1).unwrap();
    assert_eq!(loopback.source_id, "system");
    assert_eq!(loopback.provenance, Mixed);
    assert_eq!(map.channel_label(1).as_deref(), Some("ch1/2:mixed"));
}

#[test]
fn the_left_and_right_of_a_stereo_device_are_not_two_lanes() {
    let stereo = |channel| SourceLane {
        source_id: "usb-interface".into(),
        provenance: Physical,
        origin: SourceLaneOrigin::DeviceChannel { channel },
    };
    assert_eq!(
        ChannelMap::from_lanes([stereo(0), stereo(1)], 2),
        Err(ChannelMapError::RawDeviceChannel {
            source_id: "usb-interface".into(),
            channel: 0,
        })
    );
    // Not even beside a real source.
    assert!(matches!(
        ChannelMap::from_lanes([SourceLane::per_source("mic", Physical), stereo(1)], 2),
        Err(ChannelMapError::RawDeviceChannel { channel: 1, .. })
    ));
}

#[test]
fn unverified_lanes_are_refused() {
    for provenance in [Unknown, GeneratedSourceSeparation] {
        assert_eq!(
            ChannelMap::from_lanes(
                [
                    SourceLane::per_source("mic", Physical),
                    SourceLane::per_source("lane", provenance),
                ],
                2,
            ),
            Err(ChannelMapError::UnverifiedProvenance {
                source_id: "lane".into(),
                provenance,
            })
        );
    }
    assert_eq!(
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source(MIXED_SOURCE_ID, Mixed),
            ],
            2,
        ),
        Err(ChannelMapError::SyntheticMixedSource)
    );
    assert_eq!(
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source("", Physical),
            ],
            2,
        ),
        Err(ChannelMapError::EmptySourceId)
    );
}

#[test]
fn a_source_is_on_one_channel_only() {
    assert_eq!(
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source("mic", Physical),
            ],
            2,
        ),
        Err(ChannelMapError::DuplicateSource {
            source_id: "mic".into()
        })
    );
    // The same source under two provenances is still the same source.
    assert_eq!(
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source("zoom", AppProcessDerived),
                SourceLane::per_source("mic", Mixed),
            ],
            3,
        ),
        Err(ChannelMapError::DuplicateSource {
            source_id: "mic".into()
        })
    );
}

#[test]
fn the_lane_count_must_fit_the_provider() {
    assert_eq!(
        ChannelMap::from_lanes([SourceLane::per_source("mic", Physical)], 2),
        Err(ChannelMapError::TooFewLanes { lanes: 1 })
    );
    assert_eq!(
        ChannelMap::from_lanes(std::iter::empty(), 2),
        Err(ChannelMapError::TooFewLanes { lanes: 0 })
    );
    assert_eq!(
        ChannelMap::from_lanes(
            [
                SourceLane::per_source("mic", Physical),
                SourceLane::per_source("zoom", AppProcessDerived),
                SourceLane::per_source("system", Mixed),
            ],
            2,
        ),
        Err(ChannelMapError::TooManyLanes {
            lanes: 3,
            max_channels: 2
        })
    );
}

#[test]
fn a_channel_map_error_names_no_source() {
    let error = ChannelMap::from_lanes(
        [
            SourceLane::per_source("mic", Physical),
            SourceLane::per_source("private-device-name", Unknown),
        ],
        2,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "unverified lane (unknown)");
}

#[test]
fn the_channel_map_serializes_as_a_list_of_entries() {
    let map = mic_and_zoom();
    let json = serde_json::to_value(&map).unwrap();
    assert_eq!(
        json,
        serde_json::json!([
            {"channel_index": 0, "source_id": "mic", "provenance": "Physical"},
            {"channel_index": 1, "source_id": "zoom", "provenance": "AppProcessDerived"},
        ])
    );
    assert_eq!(serde_json::from_value::<ChannelMap>(json).unwrap(), map);
}

#[test]
fn channel_labels_persist_the_map() {
    let map = mic_and_zoom();
    assert_eq!(map.channel_label(0).as_deref(), Some("ch0/2:physical"));
    assert_eq!(
        map.channel_label(1).as_deref(),
        Some("ch1/2:app_process_derived")
    );
    assert_eq!(map.channel_label(2), None);
    assert_eq!(
        parse_channel_label("ch1/2:app_process_derived"),
        Some((1, 2, AppProcessDerived))
    );
    for malformed in [
        "",
        "physical",
        "ch2/2:physical",
        "ch0/2:left",
        "chx/2:mixed",
    ] {
        assert_eq!(parse_channel_label(malformed), None, "{malformed}");
    }

    // What a session's revisions carry is enough to read its map back,
    // however many revisions each channel has and in whatever order.
    let persisted = [
        ("zoom", "ch1/2:app_process_derived"),
        ("mic", "ch0/2:physical"),
        ("zoom", "ch1/2:app_process_derived"),
    ];
    assert_eq!(ChannelMap::from_persisted(persisted), Some(map));

    // An incomplete or contradictory record is not a map. A channel has a
    // label only if it was answered on, so a session in which zoom stayed
    // silent reads back as no map (#787).
    assert_eq!(
        ChannelMap::from_persisted([("mic", "ch0/2:physical")]),
        None
    );
    assert_eq!(
        ChannelMap::from_persisted([("mic", "ch0/2:physical"), ("zoom", "ch0/2:physical")]),
        None
    );
    assert_eq!(
        ChannelMap::from_persisted([("mic", "ch0/2:physical"), ("mic", "ch1/2:physical")]),
        None
    );
    assert_eq!(
        ChannelMap::from_persisted([("mic", "ch0/2:physical"), ("zoom", "ch1/3:mixed")]),
        None
    );
    assert_eq!(ChannelMap::from_persisted(std::iter::empty()), None);
}

// ── Interleaving and alignment ──────────────────────────────────────────

#[test]
fn simultaneous_lanes_are_interleaved_sample_for_sample() {
    let mut mux = mux();
    let mut mic = chunk("mic", 0.0, 5_000);
    let mut zoom = chunk("zoom", 0.0, 1_000);
    for index in 0..FRAME {
        mic.data[index] = index as f32 / FRAME as f32;
        zoom.data[index] = -(index as f32) / FRAME as f32;
    }
    assert_eq!(mux.ingest(&zoom), IngestOutcome::Accepted);
    assert_eq!(mux.pop_frame(Pop::Aligned), None, "the mic is waited for");
    assert_eq!(mux.ingest(&mic), IngestOutcome::Accepted);

    let out = mux
        .pop_frame(Pop::Aligned)
        .expect("both lanes have a frame");
    assert_eq!(out.channels, 2);
    assert_eq!(out.sample_rate, 16_000);
    assert_eq!(out.num_frames, FRAME);
    assert_eq!(out.data.len(), FRAME * 2);
    assert_eq!(out.frame_index, 0);
    for index in 0..FRAME {
        assert_eq!(out.data[index * 2], mic.data[index], "mic is channel 0");
        assert_eq!(
            out.data[index * 2 + 1],
            zoom.data[index],
            "zoom is channel 1"
        );
    }
    assert_eq!(out.channel(0), mic.data);
    assert_eq!(out.channel(1), zoom.data);
    assert!(out.channel(2).is_empty());
    assert!(out.discontinuities.is_empty());
    assert_eq!(mux.pop_frame(Pop::Aligned), None);
    assert!(!mux.has_buffered());
}

#[test]
fn each_channel_keeps_its_own_capture_timestamp() {
    let mut mux = mux();
    // Two capture clocks that have nothing to do with each other.
    mux.ingest(&chunk("zoom", 0.25, 1_000));
    mux.ingest(&chunk("mic", -0.5, 5_000));
    mux.ingest(&chunk("zoom", 0.25, 1_032));
    mux.ingest(&chunk("mic", -0.5, 5_032));

    let first = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(
        first.channel_timestamps,
        vec![Some(ms(5_000)), Some(ms(1_000))]
    );
    assert_eq!(first.timestamp, Some(ms(5_000)), "the lowest channel's");
    let second = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(
        second.channel_timestamps,
        vec![Some(ms(5_032)), Some(ms(1_032))]
    );
    assert_eq!(second.frame_index, FRAME as u64);
}

#[test]
fn timestamps_follow_the_samples_when_chunks_do_not_fall_on_frames() {
    let mut mux = mux();
    // 300 + 724 samples of the mic are two frames; the second frame starts
    // 212 samples into the second chunk.
    mux.ingest(&chunk_of("mic", 300, 0.1, Some(ms(2_000))));
    mux.ingest(&chunk_of(
        "mic",
        724,
        0.2,
        Some(ms(2_000) + frames_duration(300)),
    ));
    mux.ingest(&chunk("zoom", 0.3, 0));
    mux.ingest(&chunk("zoom", 0.3, 32));

    let first = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(first.channel_timestamps[0], Some(ms(2_000)));
    assert_eq!(first.channel(0)[299], 0.1);
    assert_eq!(first.channel(0)[300], 0.2);
    let second = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(second.channel_timestamps[0], Some(ms(2_032)));
}

#[test]
fn a_lane_with_no_timestamps_has_none_and_does_not_borrow_another() {
    let mut mux = mux();
    mux.ingest(&chunk_of("mic", FRAME, 0.1, None));
    mux.ingest(&chunk("zoom", 0.2, 700));
    let out = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(out.channel_timestamps, vec![None, Some(ms(700))]);
    assert_eq!(out.timestamp, Some(ms(700)));
}

#[test]
fn a_lane_that_stops_is_silence_on_its_channel_and_is_not_waited_for_again() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    mux.ingest(&chunk("zoom", 0.25, 0));
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // Zoom goes quiet. The mic's next frame waits for it once...
    mux.ingest(&chunk("mic", 0.5, 32));
    assert_eq!(mux.pop_frame(Pop::Aligned), None);
    let flushed = mux.pop_frame(Pop::Flush).expect("the flush releases it");
    assert_eq!(flushed.channel(0), vec![0.5; FRAME]);
    assert_eq!(flushed.channel(1), vec![0.0; FRAME]);
    assert_eq!(flushed.channel_timestamps, vec![Some(ms(32)), None]);

    // ...and after that leaves as it arrives.
    mux.ingest(&chunk("mic", 0.5, 64));
    let next = mux.pop_frame(Pop::Aligned).expect("zoom is not waited for");
    assert_eq!(next.channel(1), vec![0.0; FRAME]);

    // Zoom is back: it is waited for again, and its audio follows its silence.
    mux.ingest(&chunk("zoom", 0.25, 96));
    mux.ingest(&chunk("mic", 0.5, 96));
    let back = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(back.channel(1), vec![0.25; FRAME]);
    assert_eq!(back.frame_index, 3 * FRAME as u64);
    mux.ingest(&chunk("mic", 0.5, 128));
    assert_eq!(
        mux.pop_frame(Pop::Aligned),
        None,
        "zoom is waited for again"
    );

    let stats = mux.stats();
    assert_eq!(stats.lanes[1].padded_frames, 2 * FRAME as u64);
    assert_eq!(stats.lanes[0].padded_frames, 0);
    assert_eq!(stats.emitted_frames, 4 * FRAME as u64);
}

#[test]
fn a_lane_that_joins_late_starts_beside_the_audio_that_arrived_with_it() {
    let mut mux = mux();
    // Zoom has been heard for three chunks when the mic's first one arrives.
    mux.ingest(&chunk("zoom", 0.25, 1_000));
    mux.ingest(&chunk("zoom", 0.25, 1_032));
    mux.ingest(&chunk("zoom", 0.25, 1_064));
    mux.ingest(&chunk("mic", -0.5, 5_064));

    let frames: Vec<_> = std::iter::from_fn(|| mux.pop_frame(Pop::Aligned)).collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].channel(0), vec![0.0; FRAME]);
    assert_eq!(frames[1].channel(0), vec![0.0; FRAME]);
    assert_eq!(frames[2].channel(0), vec![-0.5; FRAME]);
    assert_eq!(frames[2].channel(1), vec![0.25; FRAME]);
    // The lead-in is silence, not audio: it has no capture position.
    assert_eq!(frames[0].channel_timestamps, vec![None, Some(ms(1_000))]);
    assert_eq!(
        frames[2].channel_timestamps,
        vec![Some(ms(5_064)), Some(ms(1_064))]
    );
    assert_eq!(mux.stats().lanes[0].lead_in_frames, 2 * FRAME as u64);
    assert_eq!(mux.stats().lanes[0].padded_frames, 0);
}

// ── Discontinuities ─────────────────────────────────────────────────────

#[test]
fn a_reported_gap_is_silence_on_its_channel_and_is_delivered_once() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    mux.ingest(&chunk("zoom", 0.25, 0));
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // The mic lost 64 ms; zoom kept going and both are read together.
    let mut after_gap = chunk("mic", 0.7, 96);
    let boundary = gap(64, 96);
    after_gap.metadata.boundaries = vec![boundary.clone()];
    mux.ingest(&after_gap);
    for at in [32, 64, 96] {
        mux.ingest(&chunk("zoom", 0.25, at));
    }

    let frames: Vec<_> = std::iter::from_fn(|| mux.pop_frame(Pop::Aligned)).collect();
    assert_eq!(frames.len(), 3);
    // Two frames of silence stand where the mic's audio is missing, on the
    // mic's clock where the hole began...
    assert_eq!(frames[0].channel(0), vec![0.0; FRAME]);
    assert_eq!(frames[0].channel_timestamps[0], Some(ms(32)));
    assert_eq!(frames[1].channel(0), vec![0.0; FRAME]);
    assert!(frames[0].discontinuities.is_empty());
    assert!(frames[1].discontinuities.is_empty());
    // ...and its audio after the hole is beside the zoom audio of that time.
    assert_eq!(frames[2].channel(0), vec![0.7; FRAME]);
    assert_eq!(
        frames[2].channel_timestamps,
        vec![Some(ms(96)), Some(ms(96))]
    );
    assert_eq!(
        frames[2].discontinuities,
        vec![ChannelDiscontinuity {
            channel_index: 0,
            frame_offset: 0,
            boundary,
        }]
    );
    assert_eq!(mux.stats().lanes[0].gap_filled_frames, 2 * FRAME as u64);

    // Delivered once.
    mux.ingest(&chunk("mic", 0.7, 128));
    mux.ingest(&chunk("zoom", 0.25, 128));
    assert!(
        mux.pop_frame(Pop::Aligned)
            .unwrap()
            .discontinuities
            .is_empty()
    );
}

/// CodeRabbit multichannel_mux.rs:755. The mic's first chunk is still
/// buffered (zoom has delivered nothing, so no frame is due) when its next
/// one arrives after a three-second hole. The silence for the hole is what
/// fits beside the two chunks: none of the audio is discarded for zeros.
#[test]
fn silence_for_a_long_hole_does_not_push_out_audio_the_lane_still_holds() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    let mut after_gap = chunk("mic", 0.7, 3_032);
    after_gap.metadata.boundaries = vec![gap(3_000, 3_032)];
    mux.ingest(&after_gap);

    let hole = 3 * PROCESSED_AUDIO_SAMPLE_RATE_HZ as u64;
    let room = (MAX_BUFFERED_FRAMES - 2 * FRAME) as u64;
    let mic = mux.stats().lanes[0];
    assert_eq!(mic.discarded_frames, 0);
    assert_eq!(mic.gap_filled_frames, room);
    assert_eq!(mic.unfilled_gap_frames, hole - room);

    let drained: Vec<f32> = mux
        .drain()
        .iter()
        .flat_map(|chunk| chunk.channel(0))
        .collect();
    assert_eq!(drained.len(), MAX_BUFFERED_FRAMES);
    let (before, rest) = drained.split_at(FRAME);
    let (silence, after) = rest.split_at(room as usize);
    assert!(before.iter().all(|sample| *sample == 0.5));
    assert!(silence.iter().all(|sample| *sample == 0.0));
    assert!(after.iter().all(|sample| *sample == 0.7));
}

#[test]
fn a_hole_the_timestamps_show_is_reported_as_a_gap() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 1_000));
    mux.ingest(&chunk("zoom", 0.25, 0));
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // Three chunks of the mic never reached the mux and no boundary says so.
    mux.ingest(&chunk("mic", 0.7, 1_128));
    for at in [32, 64, 96, 128] {
        mux.ingest(&chunk("zoom", 0.25, at));
    }
    let frames: Vec<_> = std::iter::from_fn(|| mux.pop_frame(Pop::Aligned)).collect();
    assert_eq!(frames.len(), 4);
    for frame in &frames[..3] {
        assert_eq!(frame.channel(0), vec![0.0; FRAME]);
    }
    assert_eq!(frames[3].channel(0), vec![0.7; FRAME]);
    assert_eq!(
        frames[3].discontinuities,
        vec![ChannelDiscontinuity {
            channel_index: 0,
            frame_offset: 0,
            boundary: AudioSegmentBoundary {
                clock_generation: 0,
                timestamp: Some(ms(1_128)),
                discontinuities: vec![AudioDiscontinuity::Gap {
                    missing_duration: ms(96),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            },
        }]
    );

    // Jitter inside the pipeline's own allowance is not a gap.
    mux.ingest(&chunk_of(
        "mic",
        FRAME,
        0.7,
        Some(Duration::from_micros(1_161_500)),
    ));
    mux.ingest(&chunk("zoom", 0.25, 160));
    assert!(
        mux.pop_frame(Pop::Aligned)
            .unwrap()
            .discontinuities
            .is_empty()
    );
    assert_eq!(mux.stats().lanes[0].gap_filled_frames, 3 * FRAME as u64);
}

#[test]
fn silence_already_given_to_a_late_lane_counts_towards_its_hole() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    mux.ingest(&chunk("zoom", 0.25, 0));
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // The mic stalls. Zoom's next two frames leave without it.
    mux.ingest(&chunk("zoom", 0.25, 32));
    mux.ingest(&chunk("zoom", 0.25, 64));
    assert!(mux.pop_frame(Pop::Flush).is_some());
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // It resumes, and its timestamps say it lost exactly those 64 ms: the
    // padding was the hole, so nothing more is inserted and nothing is skew.
    let mut resumed = chunk("mic", 0.7, 96);
    resumed.metadata.boundaries = vec![gap(64, 96)];
    mux.ingest(&resumed);
    mux.ingest(&chunk("zoom", 0.25, 96));
    let frame = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(frame.channel(0), vec![0.7; FRAME]);
    assert_eq!(frame.frame_index, 3 * FRAME as u64);
    assert_eq!(frame.discontinuities.len(), 1);

    let mic = mux.stats().lanes[0];
    assert_eq!(mic.padded_frames, 2 * FRAME as u64);
    assert_eq!(mic.gap_filled_frames, 0);
    assert_eq!(mic.skew_frames, 0);
}

#[test]
fn padding_the_timestamps_do_not_account_for_is_counted_as_skew() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    mux.ingest(&chunk("zoom", 0.25, 0));
    assert!(mux.pop_frame(Pop::Aligned).is_some());

    // The mic's chunk is only late: its clock shows no hole.
    mux.ingest(&chunk("zoom", 0.25, 32));
    assert!(mux.pop_frame(Pop::Flush).is_some());
    mux.ingest(&chunk("mic", 0.5, 32));

    let mic = mux.stats().lanes[0];
    assert_eq!(mic.padded_frames, FRAME as u64);
    assert_eq!(mic.skew_frames, FRAME as u64);
    assert_eq!(mic.gap_filled_frames, 0);
}

#[test]
fn a_clock_change_is_delivered_at_the_sample_it_precedes() {
    let mut mux = mux();
    // The mic's chunks are 300 samples, so the change falls inside a frame.
    mux.ingest(&chunk_of("mic", 300, 0.1, Some(ms(9_000))));
    let reset = AudioSegmentBoundary {
        clock_generation: 1,
        timestamp: Some(ms(50)),
        discontinuities: vec![AudioDiscontinuity::ClockReset {
            previous_expected: ms(9_018),
            observed: ms(50),
        }],
        previous_input_rate_hz: None,
        discarded_input_frames: 0,
        contributor_only: false,
    };
    let mut restarted = chunk_of("mic", 300, 0.2, Some(ms(50)));
    restarted.metadata.clock_generation = 1;
    restarted.metadata.boundaries = vec![reset.clone()];
    mux.ingest(&restarted);
    mux.ingest(&chunk("zoom", 0.3, 0));

    let frame = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(
        frame.discontinuities,
        vec![ChannelDiscontinuity {
            channel_index: 0,
            frame_offset: 300,
            boundary: reset,
        }]
    );
    // No silence is invented across a clock change: its length is not known.
    assert_eq!(frame.channel(0)[299], 0.1);
    assert_eq!(frame.channel(0)[300], 0.2);
    assert_eq!(mux.stats().lanes[0].gap_filled_frames, 0);
}

#[test]
fn a_clock_change_whose_boundary_never_arrived_is_still_reported() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.1, 9_000));
    let mut restarted = chunk("mic", 0.2, 50);
    restarted.metadata.clock_generation = 4;
    mux.ingest(&restarted);
    for at in [0, 32] {
        mux.ingest(&chunk("zoom", 0.3, at));
    }
    assert!(
        mux.pop_frame(Pop::Aligned)
            .unwrap()
            .discontinuities
            .is_empty()
    );
    let second = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(second.channel_timestamps[0], Some(ms(50)));
    assert_eq!(
        second.discontinuities,
        vec![ChannelDiscontinuity {
            channel_index: 0,
            frame_offset: 0,
            boundary: AudioSegmentBoundary {
                clock_generation: 4,
                timestamp: Some(ms(50)),
                discontinuities: vec![AudioDiscontinuity::ClockReset {
                    previous_expected: ms(9_032),
                    observed: ms(50),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            },
        }]
    );
}

#[test]
fn boundaries_of_a_chunk_with_no_audio_wait_for_the_next_audio() {
    let mut mux = mux();
    let boundary = gap(0, 10);
    let mut empty = chunk_of("mic", 0, 0.0, Some(ms(10)));
    empty.metadata.boundaries = vec![boundary.clone()];
    assert_eq!(mux.ingest(&empty), IngestOutcome::Accepted);
    assert!(!mux.has_buffered());

    mux.ingest(&chunk("mic", 0.1, 10));
    mux.ingest(&chunk("zoom", 0.3, 0));
    let frame = mux.pop_frame(Pop::Aligned).unwrap();
    assert_eq!(frame.discontinuities.len(), 1);
    assert_eq!(frame.discontinuities[0].boundary, boundary);
}

#[test]
fn an_overfull_lane_discards_its_oldest_audio_and_reports_the_gap() {
    let mut mux = mux();
    // Zoom never arrives and nothing flushes: the mic backs up past the cap.
    let chunks = MAX_BUFFERED_FRAMES / FRAME + 2;
    for index in 0..chunks {
        mux.ingest(&chunk("mic", index as f32 / 100.0, index as u64 * 32));
    }
    // What is over the cap is discarded, oldest first.
    let discarded = chunks * FRAME - MAX_BUFFERED_FRAMES;
    assert!(discarded > 0 && discarded <= 2 * FRAME);
    let stats = mux.stats();
    assert_eq!(stats.lanes[0].discarded_frames, discarded as u64);

    let frame = mux.pop_frame(Pop::Flush).unwrap();
    // The frame starts at the first sample that was kept, at that sample's
    // place on the mic's clock, and says how much went missing before it.
    let kept_from = |sample: usize| (sample / FRAME) as f32 / 100.0;
    assert_eq!(frame.channel(0)[0], kept_from(discarded));
    assert_eq!(
        frame.channel(0)[FRAME - 1],
        kept_from(discarded + FRAME - 1)
    );
    assert_eq!(
        frame.channel_timestamps[0],
        Some(frames_duration(discarded as u64))
    );
    assert_eq!(frame.discontinuities.len(), 1);
    assert_eq!(frame.discontinuities[0].frame_offset, 0);
    assert_eq!(
        frame.discontinuities[0].boundary.discontinuities,
        vec![AudioDiscontinuity::Gap {
            missing_duration: frames_duration(discarded as u64),
        }]
    );
}

// ── Refusals ────────────────────────────────────────────────────────────

#[test]
fn audio_of_a_source_that_is_on_no_channel_is_refused() {
    let mut mux = mux();
    assert_eq!(
        mux.ingest(&chunk("another-app", 0.9, 0)),
        IngestOutcome::RejectedUnmapped
    );
    // The mixer's stream is not a source either.
    assert_eq!(
        mux.ingest(&chunk(MIXED_SOURCE_ID, 0.9, 0)),
        IngestOutcome::RejectedUnmapped
    );
    assert!(!mux.has_buffered());
    assert_eq!(mux.stats().rejected_unmapped_chunks, 2);

    mux.ingest(&chunk("mic", 0.1, 0));
    mux.ingest(&chunk("zoom", 0.2, 0));
    let frame = mux.pop_frame(Pop::Aligned).unwrap();
    assert!(frame.data.iter().all(|sample| *sample != 0.9));
}

#[test]
fn audio_that_is_not_bus_pcm_is_refused() {
    let mut mux = mux();
    let mut wrong_rate = chunk("mic", 0.1, 0);
    wrong_rate.sample_rate = 48_000;
    assert_eq!(mux.ingest(&wrong_rate), IngestOutcome::RejectedFormat);

    // Interleaved stereo passed off as a mono chunk: twice the samples.
    let mut stereo = chunk("mic", 0.1, 0);
    stereo.data = vec![0.1; FRAME * 2];
    assert_eq!(mux.ingest(&stereo), IngestOutcome::RejectedFormat);

    let mut not_finite = chunk("mic", 0.1, 0);
    not_finite.data[3] = f32::NAN;
    assert_eq!(mux.ingest(&not_finite), IngestOutcome::RejectedFormat);

    assert!(!mux.has_buffered());
    assert_eq!(mux.stats().rejected_format_chunks, 3);
}

#[test]
fn draining_flushes_every_lane_padded_to_the_longest() {
    let mut mux = mux();
    mux.ingest(&chunk("mic", 0.5, 0));
    mux.ingest(&chunk_of("mic", 100, 0.5, Some(ms(32))));
    mux.ingest(&chunk_of("zoom", 40, 0.25, Some(ms(0))));

    // Zoom's first 40 samples arrived with the mic's latest, so that is where
    // they are: at the end, behind silence, not under the mic's oldest audio.
    let drained = mux.drain();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].num_frames, FRAME);
    assert_eq!(drained[0].channel(0), vec![0.5; FRAME]);
    assert_eq!(drained[0].channel(1), vec![0.0; FRAME]);
    assert_eq!(drained[1].num_frames, 100);
    assert_eq!(drained[1].data.len(), 200);
    assert_eq!(drained[1].channel(0), vec![0.5; 100]);
    assert_eq!(drained[1].channel(1)[..60], [0.0; 60]);
    assert_eq!(drained[1].channel(1)[60..], [0.25; 40]);
    assert!(!mux.has_buffered());
    assert!(mux.drain().is_empty());
}

// ── Pump ────────────────────────────────────────────────────────────────

#[test]
fn the_pump_waits_once_for_a_missing_lane_and_flushes_a_quiet_remainder() {
    let mut pump = MuxPump::new(mic_and_zoom(), ms(80));
    let start = Instant::now();
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let emitted = || {
        out.borrow()
            .iter()
            .map(|chunk| chunk.num_frames)
            .collect::<Vec<_>>()
    };

    pump.mux.ingest(&chunk("mic", 0.5, 0));
    assert!(pump.pump(start, &mut emit));
    pump.mux.ingest(&chunk("mic", 0.5, 32));
    assert!(pump.pump(start + ms(79), &mut emit));
    // One millisecond short of the wait: zoom is still waited for, and
    // nothing has left.
    assert_eq!(emitted(), Vec::<usize>::new());
    pump.mux.ingest(&chunk_of("mic", 100, 0.5, Some(ms(64))));
    assert!(pump.pump(start + ms(80), &mut emit));
    // The wait is over at 80 ms, not before: both full frames left, and the
    // 100-sample remainder stays for more audio.
    assert_eq!(emitted(), vec![FRAME, FRAME]);
    assert!(pump.pump(start + ms(81), &mut emit));
    assert_eq!(emitted(), vec![FRAME, FRAME]);
    assert!(pump.pump(start + ms(161), &mut emit));

    assert_eq!(emitted(), vec![FRAME, FRAME, 100]);
    assert!(
        out.borrow()
            .iter()
            .all(|chunk| chunk.channel(1).iter().all(|sample| *sample == 0.0))
    );
}

/// A pump whose zoom lane has been flushed without a frame: zoom is not
/// waited for. `with_zoom_audio` gives zoom a frame first, so its next audio
/// is not a lane's first (which is given a lead-in of its own).
fn pump_with_starved_zoom(
    with_zoom_audio: bool,
    emit: &mut impl FnMut(MultichannelAudioChunk) -> bool,
) -> (MuxPump, Instant) {
    let mut pump = MuxPump::new(mic_and_zoom(), ms(80));
    let start = Instant::now();
    pump.mux.ingest(&chunk("mic", 0.5, 0));
    if with_zoom_audio {
        pump.mux.ingest(&chunk("zoom", 0.25, 0));
        pump.mux.ingest(&chunk("mic", 0.5, 32));
    }
    assert!(pump.pump(start, emit));
    assert!(pump.pump(start + ms(80), emit));
    assert!(!pump.mux.has_buffered());
    (pump, start + ms(80))
}

/// CodeRabbit multichannel_mux.rs:1102. A source's chunks can sit together in
/// the queue (`mic, mic, zoom, zoom`). Zoom is not being waited for, and the
/// frames its audio belongs to must still not leave with silence on its
/// channel while that audio is two chunks further down the queue: its audio
/// would then sit 64 ms behind the mic's, and a provider that is sent the PCM
/// alone cannot put it back.
#[test]
fn a_lane_not_waited_for_is_not_padded_while_its_audio_is_still_queued() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let (mut pump, now) = pump_with_starved_zoom(true, &mut emit);
    assert_eq!(out.borrow().len(), 2, "a frame of both, then the mic alone");

    // Read as the mux thread reads a burst: each chunk with more behind it.
    for queued in [
        chunk("mic", 0.5, 64),
        chunk("mic", 0.5, 96),
        chunk("zoom", 0.25, 64),
        chunk("zoom", 0.25, 96),
    ] {
        assert!(pump.take_queued(&queued, true, &mut emit).is_some());
    }
    assert!(pump.pump(now + ms(1), &mut emit));

    let channel = |index: u16| -> Vec<f32> {
        out.borrow()
            .iter()
            .flat_map(|chunk| chunk.channel(index))
            .collect()
    };
    assert_eq!(channel(0), vec![0.5; 4 * FRAME]);
    // The one frame zoom missed is silence. Its queued audio then sits beside
    // the mic audio of the same 32 ms, with no silence put before it.
    assert_eq!(
        channel(1),
        [vec![0.25; FRAME], vec![0.0; FRAME], vec![0.25; 2 * FRAME]].concat()
    );
    assert!(!pump.mux.has_buffered());
    let stats = pump.mux.stats();
    assert_eq!(stats.lanes[1].padded_frames, FRAME as u64);
    assert_eq!(stats.lanes[1].skew_frames, 0);
}

/// What emitting during a burst is for (CodeRabbit multichannel_mux.rs:1074)
/// still holds beside a lane that is not waited for: three seconds of the mic
/// with nothing of zoom behind them leave before the 2 s lane cap discards
/// any, and a full output does not hold them once the lane has no room left.
#[test]
fn a_long_burst_beside_a_lane_not_waited_for_leaves_before_the_cap_discards_it() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let (mut pump, now) = pump_with_starved_zoom(false, &mut emit);
    assert_eq!(out.borrow().len(), 1);

    let burst = 94u64;
    assert!(burst as usize * FRAME > MAX_BUFFERED_FRAMES);
    for index in 1..=burst {
        let queued = chunk("mic", 0.5, index * 32);
        assert!(pump.take_queued(&queued, false, &mut emit).is_some());
        // Not held past the cap, whether the output has room or not.
        assert!(pump.mux.max_buffered_frames() <= MAX_BUFFERED_FRAMES);
    }
    assert!(pump.pump(now + ms(1), &mut emit));

    let stats = pump.mux.stats();
    assert_eq!(stats.lanes[0].discarded_frames, 0);
    assert_eq!(stats.emitted_frames, (burst + 1) * FRAME as u64);
    let mic: Vec<f32> = out
        .borrow()
        .iter()
        .flat_map(|chunk| chunk.channel(0))
        .collect();
    assert!(mic.len() == (burst as usize + 1) * FRAME && mic.iter().all(|s| *s == 0.5));
    assert!(
        out.borrow()
            .iter()
            .all(|chunk| chunk.discontinuities.is_empty())
    );
}

/// CodeRabbit multichannel_mux.rs:957 and #791. A lane that is not waited for
/// is padded during a burst only to make room: nothing leaves while the mic's
/// chunks still fit its lane, and the chunk that does not fit sends one frame
/// ahead, not the whole backlog. The rest waits for the queue to be read,
/// because zoom's audio may be in it.
#[test]
fn padding_under_pressure_makes_room_for_the_next_chunk_and_no_more() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let (mut pump, _) = pump_with_starved_zoom(false, &mut emit);
    assert_eq!(out.borrow().len(), 1);

    let fits = (MAX_BUFFERED_FRAMES / FRAME) as u64;
    for index in 1..=fits {
        let queued = chunk("mic", 0.5, index * 32);
        assert!(pump.take_queued(&queued, true, &mut emit).is_some());
        assert_eq!(
            out.borrow().len(),
            1,
            "nothing leaves while the lane has room"
        );
    }
    let one_more = chunk("mic", 0.5, (fits + 1) * 32);
    assert!(pump.take_queued(&one_more, true, &mut emit).is_some());

    assert_eq!(out.borrow().len(), 2);
    assert_eq!(pump.mux.max_buffered_frames(), fits as usize * FRAME);
    let stats = pump.mux.stats();
    assert_eq!(stats.lanes[0].discarded_frames, 0);
    // The frame of the timed flush and the one frame that made room.
    assert_eq!(stats.lanes[1].padded_frames, 2 * FRAME as u64);
}

/// #791 (CodeRabbit multichannel_mux.rs:957 and :973). A second of the mic
/// queued ahead of the second of zoom that belongs beside it is a queue grouped
/// by source, not a late zoom: a backlog is not evidence. Nothing is padded,
/// whether zoom was being waited for or not, and every frame carries both.
#[test]
fn a_grouped_burst_that_fits_the_cap_is_read_before_any_lane_is_padded() {
    for zoom_starved in [true, false] {
        let out = std::cell::RefCell::new(Vec::new());
        let mut emit = |chunk: MultichannelAudioChunk| {
            out.borrow_mut().push(chunk);
            true
        };
        // Both lanes have delivered before, so zoom's next audio is not a
        // lane's first (which is given a lead-in of its own).
        let (mut pump, now, first) = if zoom_starved {
            let (pump, now) = pump_with_starved_zoom(true, &mut emit);
            (pump, now, 2u64)
        } else {
            let mut pump = MuxPump::new(mic_and_zoom(), ms(80));
            let start = Instant::now();
            pump.mux.ingest(&chunk("mic", 0.5, 0));
            pump.mux.ingest(&chunk("zoom", 0.25, 0));
            assert!(pump.pump(start, &mut emit));
            assert!(!pump.mux.has_buffered());
            (pump, start, 1u64)
        };
        let before = out.borrow().len();
        let padded_before = pump.mux.stats().lanes[1].padded_frames;

        let burst = 32u64;
        assert!(burst as usize * FRAME >= MAX_BUFFERED_FRAMES / 2);
        for source in ["mic", "zoom"] {
            let sample = if source == "mic" { 0.5 } else { 0.25 };
            for index in first..first + burst {
                let queued = chunk(source, sample, index * 32);
                assert!(pump.take_queued(&queued, true, &mut emit).is_some());
            }
        }
        assert!(pump.pump(now + ms(1), &mut emit));

        let out = out.borrow();
        assert_eq!(
            out.len(),
            before + burst as usize,
            "starved: {zoom_starved}"
        );
        assert!(out[before..].iter().all(|chunk| {
            chunk.channel(0).iter().all(|s| *s == 0.5)
                && chunk.channel(1).iter().all(|s| *s == 0.25)
        }));
        assert!(!pump.mux.has_buffered());
        let stats = pump.mux.stats();
        assert_eq!(stats.lanes[1].padded_frames, padded_before);
        assert_eq!(stats.lanes[0].padded_frames, 0);
        assert_eq!(stats.lanes[1].skew_frames, 0);
    }
}

/// #791. A grouped burst longer than the cap cannot be held whole. Each mic
/// chunk past the cap sends one frame ahead with zoom silent, and that is all
/// the padding there is: nothing of either lane is discarded.
#[test]
fn a_grouped_burst_longer_than_the_cap_pads_only_what_it_must() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let (mut pump, now) = pump_with_starved_zoom(true, &mut emit);
    assert_eq!(out.borrow().len(), 2);

    let burst = 70u64;
    let fits = (MAX_BUFFERED_FRAMES / FRAME) as u64;
    assert!(burst > fits);
    for source in ["mic", "zoom"] {
        let sample = if source == "mic" { 0.5 } else { 0.25 };
        for index in 2..2 + burst {
            let queued = chunk(source, sample, index * 32);
            assert!(pump.take_queued(&queued, true, &mut emit).is_some());
        }
    }
    // The zoom audio left over waits for the mic, then leaves without it.
    assert!(pump.pump(now + ms(1), &mut emit));
    assert!(pump.pump(now + ms(100), &mut emit));
    assert!(!pump.mux.has_buffered());

    let stats = pump.mux.stats();
    assert_eq!(stats.lanes[0].discarded_frames, 0);
    assert_eq!(stats.lanes[1].discarded_frames, 0);
    // The frame of the timed flush in the setup, then one per chunk past the cap.
    assert_eq!(
        stats.lanes[1].padded_frames,
        (1 + burst - fits) * FRAME as u64
    );
    let count = |index: u16, sample: f32| -> usize {
        out.borrow()
            .iter()
            .flat_map(|chunk| chunk.channel(index))
            .filter(|s| *s == sample)
            .count()
    };
    assert_eq!(count(0, 0.5), (2 + burst as usize) * FRAME);
    assert_eq!(count(1, 0.25), (1 + burst as usize) * FRAME);
}

/// #791. The room is measured against the chunk, not against a fixed margin: a
/// second arriving on a lane that holds a second fits and changes nothing, and
/// a third second sends ahead just what it needs. None of it is discarded.
#[test]
fn a_large_chunk_is_given_exactly_the_room_it_needs() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let (mut pump, _) = pump_with_starved_zoom(true, &mut emit);
    assert_eq!(out.borrow().len(), 2);

    let second = MAX_BUFFERED_FRAMES / 2;
    for _ in 0..2 {
        let queued = chunk_of("mic", second, 0.5, None);
        assert!(pump.take_queued(&queued, true, &mut emit).is_some());
    }
    assert_eq!(out.borrow().len(), 2, "two seconds fit the cap");
    assert_eq!(pump.mux.max_buffered_frames(), MAX_BUFFERED_FRAMES);

    let queued = chunk_of("mic", second, 0.5, None);
    assert!(pump.take_queued(&queued, true, &mut emit).is_some());
    let sent_ahead = second.div_ceil(FRAME);
    assert_eq!(out.borrow().len(), 2 + sent_ahead);
    assert_eq!(
        pump.mux.max_buffered_frames(),
        MAX_BUFFERED_FRAMES + second - sent_ahead * FRAME
    );
    assert_eq!(pump.mux.stats().lanes[0].discarded_frames, 0);
}

/// CodeRabbit multichannel_mux.rs:957 (the burst case). Zoom has delivered
/// nothing and no wait for it has run out, so it is still being waited for
/// when three seconds of the mic are read in one go. With no room left in its
/// lane the mic stops waiting, as it would when the timed wait ran out:
/// nothing of the burst is discarded, with or without room in the output.
#[test]
fn a_long_burst_beside_a_lane_still_waited_for_is_flushed_before_the_cap_discards_it() {
    let out = std::cell::RefCell::new(Vec::new());
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.borrow_mut().push(chunk);
        true
    };
    let mut pump = MuxPump::new(mic_and_zoom(), ms(80));
    let start = Instant::now();

    let burst = 94u64;
    assert!(burst as usize * FRAME > MAX_BUFFERED_FRAMES);
    for index in 0..burst {
        let queued = chunk("mic", 0.5, index * 32);
        assert!(pump.take_queued(&queued, false, &mut emit).is_some());
        assert!(pump.mux.max_buffered_frames() <= MAX_BUFFERED_FRAMES);
    }
    // Zoom was flushed without, so what is left leaves with the queue empty.
    assert!(pump.pump(start, &mut emit));

    let stats = pump.mux.stats();
    assert_eq!(stats.lanes[0].discarded_frames, 0);
    assert_eq!(stats.emitted_frames, burst * FRAME as u64);
    assert_eq!(stats.lanes[1].padded_frames, burst * FRAME as u64);
    assert!(
        out.borrow()
            .iter()
            .all(|chunk| chunk.discontinuities.is_empty())
    );
}

#[test]
fn the_mux_thread_interleaves_the_bus_and_drains_when_it_closes() {
    let (tx, rx) = crossbeam_channel::unbounded();
    let is_transcribing = Arc::new(AtomicBool::new(true));

    // Everything is queued, and the input closed, before the mux starts. It
    // then reads the whole bus in one pass and drains on the closed input: no
    // pause of the test thread between two sends can outlast `FLUSH_AFTER`
    // and put a timed flush's silence into the middle of the audio.
    for index in 0..4u64 {
        tx.send(chunk("zoom", 0.25, index * 32)).unwrap();
        tx.send(chunk("mic", -0.5, 9_000 + index * 32)).unwrap();
    }
    tx.send(chunk("someone-else", 0.9, 0)).unwrap();
    tx.send(chunk_of("mic", 100, -0.5, Some(ms(9_128))))
        .unwrap();
    drop(tx);

    let (out, _mux) =
        spawn_source_mapped_multichannel_mux(rx, is_transcribing.clone(), mic_and_zoom())
            .expect("spawn mux");
    let chunks = collect_until_closed(&out);
    let mic: Vec<f32> = chunks.iter().flat_map(|chunk| chunk.channel(0)).collect();
    let zoom: Vec<f32> = chunks.iter().flat_map(|chunk| chunk.channel(1)).collect();
    assert_eq!(mic, vec![-0.5; 4 * FRAME + 100]);
    assert_eq!(zoom[..4 * FRAME], vec![0.25; 4 * FRAME]);
    assert_eq!(zoom[4 * FRAME..], vec![0.0; 100]);
    assert!(chunks.iter().all(|chunk| chunk.channels == 2));
    is_transcribing.store(false, Ordering::Relaxed);
}

/// CodeRabbit multichannel_mux.rs:948. A session's mux reads the speech queue
/// the next session reads too, and `is_transcribing` is shared between them:
/// it is still set here, as it is when a stop is followed at once by a start.
/// The next session's sources are not in the old map, so the old mux would
/// refuse their audio without a send and never learn that its output is gone.
/// Dropping the handle, which the session does when it ends, is what stops it.
#[test]
fn a_dropped_mux_handle_joins_the_mux_before_the_queue_is_read_again() {
    let (tx, rx) = crossbeam_channel::unbounded();
    let is_transcribing = Arc::new(AtomicBool::new(true));
    tx.send(chunk("mic", 0.5, 1_000)).unwrap();
    tx.send(chunk("zoom", 0.25, 2_000)).unwrap();
    let (out, handle) =
        spawn_source_mapped_multichannel_mux(rx.clone(), is_transcribing.clone(), mic_and_zoom())
            .expect("spawn mux");
    let first = out.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first.channel(0), vec![0.5; FRAME]);
    assert_eq!(first.channel(1), vec![0.25; FRAME]);

    // The session ends: its provider stops reading, then the mux goes.
    drop(out);
    drop(handle);

    // The join is over, so the old mux is not reading the queue: the next
    // session's first audio stays where that session will find it.
    tx.send(chunk("headset", 0.75, 0)).unwrap();
    tx.send(chunk("teams", -0.25, 0)).unwrap();
    assert_eq!(rx.len(), 2);
    let next_map = ChannelMap::from_lanes(
        [
            SourceLane::per_source("teams", AppProcessDerived),
            SourceLane::per_source("headset", Physical),
        ],
        2,
    )
    .unwrap();
    let (next_out, _next) =
        spawn_source_mapped_multichannel_mux(rx, is_transcribing, next_map).expect("spawn mux");
    let first = next_out.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first.channel(0), vec![0.75; FRAME]);
    assert_eq!(first.channel(1), vec![-0.25; FRAME]);
}

/// A mux whose one-chunk output is full, with a second frame it has no room
/// for: the provider stopped reading and still holds its receiver. Three
/// frames of both lanes are queued before the mux starts, so it reads them in
/// one pass, emits the first and waits for room with the second.
struct BlockedMux {
    tx: crossbeam_channel::Sender<ProcessedAudioChunk>,
    rx: Receiver<ProcessedAudioChunk>,
    out: Receiver<MultichannelAudioChunk>,
    handle: MultichannelMuxHandle,
    is_transcribing: Arc<AtomicBool>,
}

impl BlockedMux {
    fn start() -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let is_transcribing = Arc::new(AtomicBool::new(true));
        for index in 0..3u64 {
            tx.send(chunk("mic", 0.5, index * 32)).unwrap();
            tx.send(chunk("zoom", 0.25, index * 32)).unwrap();
        }
        let (out, handle) =
            spawn_mux_with_output_capacity(rx.clone(), is_transcribing.clone(), mic_and_zoom(), 1)
                .expect("spawn mux");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(rx.is_empty() && out.is_full()) {
            assert!(Instant::now() < deadline, "the mux never filled its output");
            std::thread::sleep(Duration::from_millis(1));
        }
        // Several polls later the session is still running, so the mux is
        // still there with the frame that did not fit: it is kept, not
        // dropped for want of room.
        std::thread::sleep(MUX_POLL * 3);
        let blocked = Self {
            tx,
            rx,
            out,
            handle,
            is_transcribing,
        };
        assert!(!blocked.finished());
        assert_eq!(blocked.out.len(), 1);
        // Audio that arrives while the mux waits for room stays on the queue.
        blocked.tx.send(chunk("mic", 0.5, 96)).unwrap();
        blocked
    }

    fn finished(&self) -> bool {
        self.handle
            .thread
            .as_ref()
            .expect("the mux thread started")
            .is_finished()
    }

    /// The mux thread ends by itself, promptly, having taken nothing more off
    /// the queue and with its queued output where it was.
    fn assert_exits(&self, why: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.finished() {
            assert!(Instant::now() < deadline, "{why}");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            self.rx.len(),
            1,
            "nothing was taken off the queue after the stop"
        );
        assert_eq!(self.out.len(), 1);
    }
}

/// CodeRabbit multichannel_mux.rs:950. The mux is waiting for room in a full
/// output whose receiver is still held: a blocking send would never return.
/// The session's stop reaches it all the same.
#[test]
fn a_mux_blocked_on_a_full_output_exits_when_its_session_stops_it() {
    let blocked = BlockedMux::start();
    blocked.handle.stop.store(true, Ordering::Release);
    blocked.assert_exits("the mux kept waiting for room after its session stopped it");
    // The handle's drop finds the thread already gone.
    drop(blocked.handle);
}

/// The same full output, but the session keeps its handle: transcription is
/// turned off instead.
#[test]
fn a_mux_blocked_on_a_full_output_exits_when_transcription_stops() {
    let blocked = BlockedMux::start();
    blocked.is_transcribing.store(false, Ordering::Relaxed);
    blocked.assert_exits("the mux kept waiting for room with transcription off");
}

/// With the session still running a full output loses nothing: once the
/// provider reads again every frame arrives, in order.
#[test]
fn a_mux_blocked_on_a_full_output_resumes_when_the_provider_reads_again() {
    let blocked = BlockedMux::start();
    blocked.tx.send(chunk("zoom", 0.25, 96)).unwrap();
    for frame in 0..4u64 {
        let chunk = blocked.out.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(chunk.frame_index, frame * FRAME as u64);
        assert_eq!(chunk.channel(0), vec![0.5; FRAME]);
        assert_eq!(chunk.channel(1), vec![0.25; FRAME]);
    }
    assert!(!blocked.finished());
}

// ── Replay fixture ──────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct OverlapFixture {
    schema_version: u32,
    sources: Vec<FixtureSource>,
    chunk_frames: usize,
    arrival: Vec<FixtureChunk>,
    expected_channel_map: ChannelMap,
}

#[derive(serde::Deserialize)]
struct FixtureSource {
    source_id: String,
    provenance: AudioChannelProvenanceKind,
}

#[derive(serde::Deserialize)]
struct FixtureChunk {
    arrival_ms: u64,
    source_id: String,
    timestamp_ms: u64,
    sample: f32,
}

fn overlap_fixture() -> OverlapFixture {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/source_topology/mic_remote_overlap.json");
    let body = std::fs::read_to_string(&path).expect("overlap fixture");
    let fixture: OverlapFixture = serde_json::from_str(&body).expect("overlap fixture parses");
    assert_eq!(fixture.schema_version, 1);
    assert_eq!(fixture.chunk_frames, FRAME);
    fixture
}

#[test]
fn replay_simultaneous_mic_and_remote_stay_on_their_own_channels() {
    let fixture = overlap_fixture();
    let map = ChannelMap::from_lanes(
        fixture
            .sources
            .iter()
            .map(|source| SourceLane::per_source(source.source_id.clone(), source.provenance)),
        20,
    )
    .expect("the fixture's sources are verified lanes");
    assert_eq!(map, fixture.expected_channel_map);
    let mic_channel = map.channel_of("mic").unwrap();
    let zoom_channel = map.channel_of("zoom").unwrap();

    let mut pump = MuxPump::new(map, FLUSH_AFTER);
    let start = Instant::now();
    let mut out = Vec::new();
    let mut emit = |chunk: MultichannelAudioChunk| {
        out.push(chunk);
        true
    };
    let mut index = 0;
    while index < fixture.arrival.len() {
        let now = fixture.arrival[index].arrival_ms;
        while let Some(arrived) = fixture.arrival.get(index).filter(|c| c.arrival_ms == now) {
            pump.mux.ingest(&chunk(
                &arrived.source_id,
                arrived.sample,
                arrived.timestamp_ms,
            ));
            index += 1;
        }
        assert!(pump.pump(start + ms(now), &mut emit));
    }
    assert!(pump.drain(&mut emit));

    // Ten 32 ms frames: the session's 320 ms, each lane where it was heard.
    assert_eq!(out.len(), 10);
    assert!(out.iter().all(|chunk| chunk.num_frames == FRAME));
    let mic: Vec<f32> = out.iter().flat_map(|c| c.channel(mic_channel)).collect();
    let zoom: Vec<f32> = out.iter().flat_map(|c| c.channel(zoom_channel)).collect();
    let frames = |from_ms: usize, to_ms: usize| from_ms * 16..to_ms * 16;
    assert!(mic[frames(0, 64)].iter().all(|s| *s == 0.0));
    assert!(mic[frames(64, 320)].iter().all(|s| *s == -0.5));
    assert!(zoom[frames(0, 192)].iter().all(|s| *s == 0.25));
    assert!(zoom[frames(192, 320)].iter().all(|s| *s == 0.0));

    // The overlap (64 ms to 192 ms) is both lanes at once, neither summed
    // into the other.
    for frame in &out[2..6] {
        assert_eq!(frame.channel(mic_channel), vec![-0.5; FRAME]);
        assert_eq!(frame.channel(zoom_channel), vec![0.25; FRAME]);
    }
    // Each lane's capture clock survives, per channel.
    assert_eq!(
        out[2].channel_timestamps,
        vec![Some(ms(5_064)), Some(ms(1_064))]
    );
    assert_eq!(out[0].channel_timestamps, vec![None, Some(ms(1_000))]);
    assert_eq!(out[9].channel_timestamps, vec![Some(ms(5_288)), None]);
    assert!(out.iter().all(|chunk| chunk.discontinuities.is_empty()));
    let stats = pump.mux.stats();
    assert_eq!(stats.rejected_unmapped_chunks, 0);
    assert_eq!(stats.lanes[usize::from(mic_channel)].skew_frames, 0);
}

#[test]
fn large_queued_burst_emits_ready_frames_without_hitting_lane_cap() {
    let (tx, rx) = crossbeam_channel::unbounded();
    let is_transcribing = Arc::new(AtomicBool::new(true));
    // 94 pairs * 512 frames = 48,128 frames > MAX_BUFFERED_FRAMES (32,000).
    // Emitting ready aligned frames while draining the burst preserves every
    // frame instead of discarding the first ~16,128 frames per lane.
    for index in 0..94u64 {
        tx.send(chunk("mic", 0.5, index * 32)).unwrap();
        tx.send(chunk("zoom", -0.25, index * 32)).unwrap();
    }
    drop(tx);

    let (out, _mux) =
        spawn_source_mapped_multichannel_mux(rx, is_transcribing.clone(), mic_and_zoom())
            .expect("spawn mux");
    let chunks = collect_until_closed(&out);
    let total_frames: usize = chunks.iter().map(|c| c.num_frames).sum();
    assert_eq!(total_frames, 94 * FRAME);
    assert!(chunks.iter().all(|c| c.discontinuities.is_empty()));
    is_transcribing.store(false, Ordering::Relaxed);
}
