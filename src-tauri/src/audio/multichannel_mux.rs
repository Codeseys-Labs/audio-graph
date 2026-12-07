//! Source-mapped multichannel mux (#703): packs the per-source 16 kHz mono
//! lanes of the processed-audio bus into ONE interleaved N-channel stream, a
//! channel per capture source, for a streaming STT provider that is proven to
//! transcribe channels apart (Deepgram `multichannel=true&channels=N`).
//!
//! It is the alternative to [`super::mixer`] for such a provider. The mixer
//! sums the sources into one mono stream, which throws away the separation
//! the OS already made between a microphone and a call application. The mux
//! keeps it: simultaneous speech on two sources stays on two channels.
//!
//! # Channel map
//!
//! Which source is on which channel is the session's [`ChannelMap`]. It is
//! built once, before the socket opens, from the session's capture sources and
//! their [`AudioChannelProvenanceKind`], and is the only way a provider's
//! channel index is read back into a source. Building it is strict:
//!
//! - A channel is a whole capture source of the bus, never a channel *of* a
//!   source: the left and right of a stereo device are not two speakers.
//! - A lane the capture topology does not vouch for is refused: `Unknown`
//!   provenance, a generated (source-separated) lane, and the mixer's own
//!   synthetic `mixed` stream.
//! - A source is on one channel only.
//!
//! The order is deterministic (physical inputs first, then by source id), so
//! the same sources give the same map whatever order they were listed in.
//! Audio of a source that is not in the map is refused, not guessed onto a
//! channel.
//!
//! # Alignment
//!
//! All lanes share the mux timeline, counted in frames from the first frame
//! emitted. A frame is due as soon as every lane has one. A lane that has none
//! is waited for once (the pump's `FLUSH_AFTER`); then the frame leaves with
//! that lane silent, and the lane is not waited for again until it has audio.
//! Silence is what keeps the lanes aligned: a lane that stops for a second is
//! a second of silence on its channel, not a second of the other lanes moved
//! up against it. A lane that joins late starts with the silence of the time
//! the others had already buffered, so its first audio sits beside the audio
//! that arrived with it.
//!
//! Audio that is already queued is read before any lane is given silence. A
//! source's chunks can sit together in the queue, so while the queue is being
//! read no lane is padded, waited for or not: its audio may be the next chunk.
//! The exception is a lane with no room left for the chunk about to be read.
//! Frames then leave, the other lanes silent, until the chunk fits, because
//! the alternative is to discard that lane's oldest audio.
//!
//! Lanes are aligned by when their audio arrives, as in the mixer. Capture
//! timestamps are per source and are not compared across sources: two devices
//! do not share a clock.
//!
//! - **Capture timestamps.** A frame carries, per channel, the capture
//!   position of that channel's first sample in it, on the source's own clock,
//!   and as its own timestamp that of the lowest channel that has one.
//! - **Discontinuities.** A source's boundaries are delivered once, on the
//!   frame that holds the first sample after them, with the channel and the
//!   offset in the frame. A hole in a source (a `Gap` boundary, or timestamps
//!   that skip ahead on the same clock) becomes silence of that length on its
//!   channel, less the silence the lane was already given while it was late.
//! - **Clock drift.** Capture devices do not share a clock. A lane that runs
//!   slow is silence-padded when the others have waited for it, and the
//!   padding its timestamps do not account for is counted as that lane's skew
//!   ([`LaneStats::skew_frames`]). A lane that runs fast builds a backlog; past
//!   [`MAX_BUFFERED_FRAMES`] its oldest audio is discarded and reported as a
//!   `Gap`. Neither is hidden, and neither stretches or resamples audio.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError};
use serde::{Deserialize, Serialize};

use super::mix_math::FRAME;
use super::mixer::MIXED_SOURCE_ID;
use super::pipeline::{
    AudioDiscontinuity, AudioSegmentBoundary, PROCESSED_AUDIO_SAMPLE_RATE_HZ, ProcessedAudioChunk,
    processed_audio_duration,
};
use crate::diarization::source_topology::{provenance_from_tag, provenance_tag};
use crate::state::AudioChannelProvenanceKind;

/// Cap on a lane's backlog (~2 s), as in the mixer.
pub const MAX_BUFFERED_FRAMES: usize = PROCESSED_AUDIO_SAMPLE_RATE_HZ as usize * 2;
/// Longest hole filled with silence in one step. A longer hole is filled to
/// here, or to what fits beside the audio the lane still holds if that is
/// less, and the rest counted ([`LaneStats::unfilled_gap_frames`]).
const MAX_GAP_FILL_FRAMES: u64 = MAX_BUFFERED_FRAMES as u64;
/// Timestamp slack within which a chunk still directly follows the previous
/// one. Matches the mixer's and the pipeline's jitter allowance.
const TIMESTAMP_JITTER: Duration = Duration::from_millis(2);
/// How long a ready frame waits for a lane that has none, and how long a
/// short remainder waits before it is flushed.
const FLUSH_AFTER: Duration = Duration::from_millis(80);
/// Capacity of the muxed output channel, in chunks.
const OUTPUT_CAPACITY: usize = 1024;

// ---------------------------------------------------------------------------
// Channel map
// ---------------------------------------------------------------------------

/// One channel of a multichannel stream: the capture source on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMapEntry {
    /// Index of the channel in every interleaved frame, from 0.
    pub channel_index: u16,
    pub source_id: String,
    /// What the capture topology says the source is. Carried as it is, so a
    /// mixed source stays a mixed source on its channel.
    pub provenance: AudioChannelProvenanceKind,
}

impl ChannelMapEntry {
    /// The `channel` of a speaker or transcript revision of this channel:
    /// `ch<index>/<count>:<provenance>`. It names the channel a provider
    /// answered on and what that channel is; [`ChannelMap::from_persisted`]
    /// reads a session's map back from these when every channel has one.
    pub fn channel_label(&self, channel_count: u16) -> String {
        format!(
            "ch{}/{}:{}",
            self.channel_index,
            channel_count,
            provenance_tag(self.provenance)
        )
    }
}

/// [`ChannelMapEntry::channel_label`] read back: the channel index, the
/// channel count and the provenance.
pub fn parse_channel_label(label: &str) -> Option<(u16, u16, AudioChannelProvenanceKind)> {
    let (position, provenance) = label.strip_prefix("ch")?.split_once(':')?;
    let (index, count) = position.split_once('/')?;
    let index: u16 = index.parse().ok()?;
    let count: u16 = count.parse().ok()?;
    (index < count).then_some((index, count, provenance_from_tag(provenance)?))
}

/// Where a lane offered to the mux comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLaneOrigin {
    /// A whole capture source of the processed-audio bus.
    PerSource,
    /// One channel of a multi-channel device (the left or right of a stereo
    /// input). Never a lane: the channels of a device are not speakers.
    DeviceChannel { channel: u16 },
}

/// A lane offered to the mux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLane {
    pub source_id: String,
    pub provenance: AudioChannelProvenanceKind,
    pub origin: SourceLaneOrigin,
}

impl SourceLane {
    /// A whole capture source of the bus.
    pub fn per_source(
        source_id: impl Into<String>,
        provenance: AudioChannelProvenanceKind,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            provenance,
            origin: SourceLaneOrigin::PerSource,
        }
    }
}

/// Why a set of lanes cannot be a channel map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelMapError {
    /// One lane needs no channels: it is transcribed as the mono stream it is.
    TooFewLanes {
        lanes: usize,
    },
    /// More lanes than the provider takes channels.
    TooManyLanes {
        lanes: usize,
        max_channels: u16,
    },
    EmptySourceId,
    /// The same source offered twice.
    DuplicateSource {
        source_id: String,
    },
    /// The mixer's synthetic `mixed` stream: already a sum of sources.
    SyntheticMixedSource,
    /// A channel of a device, not a capture source.
    RawDeviceChannel {
        source_id: String,
        channel: u16,
    },
    /// The capture topology does not vouch for the lane.
    UnverifiedProvenance {
        source_id: String,
        provenance: AudioChannelProvenanceKind,
    },
}

impl std::fmt::Display for ChannelMapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Counts and kinds only: no source ids in what may reach a log.
        match self {
            Self::TooFewLanes { lanes } => write!(f, "{lanes} lane(s): fewer than two"),
            Self::TooManyLanes {
                lanes,
                max_channels,
            } => {
                write!(f, "{lanes} lanes: more than {max_channels} channels")
            }
            Self::EmptySourceId => f.write_str("a lane with no source id"),
            Self::DuplicateSource { .. } => f.write_str("a source offered twice"),
            Self::SyntheticMixedSource => f.write_str("the mixed stream is not a source"),
            Self::RawDeviceChannel { channel, .. } => {
                write!(f, "device channel {channel} is not a source")
            }
            Self::UnverifiedProvenance { provenance, .. } => {
                write!(f, "unverified lane ({})", provenance_tag(*provenance))
            }
        }
    }
}

/// Which capture source is on which channel of a multichannel stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelMap {
    entries: Vec<ChannelMapEntry>,
}

impl ChannelMap {
    /// The channel map of `lanes`, for a provider that takes at most
    /// `max_channels` channels. See the module docs for what is refused.
    pub fn from_lanes(
        lanes: impl IntoIterator<Item = SourceLane>,
        max_channels: u16,
    ) -> Result<Self, ChannelMapError> {
        let mut lanes: Vec<SourceLane> = lanes.into_iter().collect();
        for lane in &lanes {
            if lane.source_id.is_empty() {
                return Err(ChannelMapError::EmptySourceId);
            }
            if lane.source_id == MIXED_SOURCE_ID {
                return Err(ChannelMapError::SyntheticMixedSource);
            }
            if let SourceLaneOrigin::DeviceChannel { channel } = lane.origin {
                return Err(ChannelMapError::RawDeviceChannel {
                    source_id: lane.source_id.clone(),
                    channel,
                });
            }
            if lane_rank(lane.provenance).is_none() {
                return Err(ChannelMapError::UnverifiedProvenance {
                    source_id: lane.source_id.clone(),
                    provenance: lane.provenance,
                });
            }
        }
        lanes.sort_by(|a, b| {
            lane_rank(a.provenance)
                .cmp(&lane_rank(b.provenance))
                .then_with(|| a.source_id.cmp(&b.source_id))
        });
        if let Some(pair) = lanes
            .windows(2)
            .find(|pair| pair[0].source_id == pair[1].source_id)
        {
            return Err(ChannelMapError::DuplicateSource {
                source_id: pair[0].source_id.clone(),
            });
        }
        // A source offered twice with two provenances sorts apart.
        let mut ids: Vec<&str> = lanes.iter().map(|lane| lane.source_id.as_str()).collect();
        ids.sort_unstable();
        if let Some(pair) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(ChannelMapError::DuplicateSource {
                source_id: pair[0].to_owned(),
            });
        }
        if lanes.len() < 2 {
            return Err(ChannelMapError::TooFewLanes { lanes: lanes.len() });
        }
        if lanes.len() > usize::from(max_channels) {
            return Err(ChannelMapError::TooManyLanes {
                lanes: lanes.len(),
                max_channels,
            });
        }
        Ok(Self {
            entries: lanes
                .into_iter()
                .enumerate()
                .map(|(index, lane)| ChannelMapEntry {
                    channel_index: index as u16,
                    source_id: lane.source_id,
                    provenance: lane.provenance,
                })
                .collect(),
        })
    }

    /// A session's channel map read back from what its revisions persisted:
    /// `(source_id, channel label)` of each. `None` when they do not describe
    /// one complete map (a channel missing, two sources on one channel, a
    /// source on two, or labels of different channel counts).
    ///
    /// Only a channel the provider answered on has a revision. A source that
    /// stayed silent for the whole session leaves no label, so such a session
    /// reads back as `None`: each revision still names its own source and
    /// channel, but which source was on the silent channel is not on record
    /// (#787).
    pub fn from_persisted<'a>(
        revisions: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Option<Self> {
        let mut count = None;
        let mut entries: Vec<ChannelMapEntry> = Vec::new();
        for (source_id, label) in revisions {
            let (channel_index, channel_count, provenance) = parse_channel_label(label)?;
            if *count.get_or_insert(channel_count) != channel_count {
                return None;
            }
            let entry = ChannelMapEntry {
                channel_index,
                source_id: source_id.to_owned(),
                provenance,
            };
            match entries
                .iter()
                .find(|known| known.channel_index == channel_index || known.source_id == source_id)
            {
                Some(known) if *known == entry => {}
                Some(_) => return None,
                None => entries.push(entry),
            }
        }
        entries.sort_by_key(|entry| entry.channel_index);
        let complete = entries.len() == usize::from(count?)
            && entries
                .iter()
                .enumerate()
                .all(|(index, entry)| usize::from(entry.channel_index) == index);
        complete.then_some(Self { entries })
    }

    pub fn entries(&self) -> &[ChannelMapEntry] {
        &self.entries
    }

    pub fn channel_count(&self) -> u16 {
        self.entries.len() as u16
    }

    /// The source on channel `channel_index`. `None` for a channel the map
    /// does not have: such audio or such an answer belongs to no source.
    pub fn entry(&self, channel_index: u16) -> Option<&ChannelMapEntry> {
        self.entries.get(usize::from(channel_index))
    }

    pub fn channel_of(&self, source_id: &str) -> Option<u16> {
        self.entries
            .iter()
            .find(|entry| entry.source_id == source_id)
            .map(|entry| entry.channel_index)
    }

    /// [`ChannelMapEntry::channel_label`] of channel `channel_index`.
    pub fn channel_label(&self, channel_index: u16) -> Option<String> {
        self.entry(channel_index)
            .map(|entry| entry.channel_label(self.channel_count()))
    }
}

/// Channel order of a provenance kind; `None` for a kind that is no lane.
fn lane_rank(provenance: AudioChannelProvenanceKind) -> Option<u8> {
    match provenance {
        AudioChannelProvenanceKind::Physical => Some(0),
        AudioChannelProvenanceKind::VirtualMeetingLane => Some(1),
        AudioChannelProvenanceKind::AppProcessDerived => Some(2),
        // A real capture source (system loopback, an output device). What is
        // in it is unknown, and its provenance says so on its channel.
        AudioChannelProvenanceKind::Mixed => Some(3),
        AudioChannelProvenanceKind::Unknown
        | AudioChannelProvenanceKind::GeneratedSourceSeparation => None,
    }
}

// ---------------------------------------------------------------------------
// Muxed audio
// ---------------------------------------------------------------------------

/// A discontinuity of one channel's source, placed in a muxed chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelDiscontinuity {
    pub channel_index: u16,
    /// Frame of the chunk that holds the first sample after the boundary.
    pub frame_offset: usize,
    pub boundary: AudioSegmentBoundary,
}

/// Interleaved multichannel PCM: `num_frames` frames of `channels` samples.
#[derive(Debug, Clone, PartialEq)]
pub struct MultichannelAudioChunk {
    /// `data[frame * channels + channel]`.
    pub data: Vec<f32>,
    pub channels: u16,
    pub sample_rate: u32,
    pub num_frames: usize,
    /// Position of the first frame on the mux timeline, in frames.
    pub frame_index: u64,
    /// Capture position of the first frame: that of the lowest channel that
    /// has one. `None` when no channel in the chunk has a timestamp.
    pub timestamp: Option<Duration>,
    /// Per channel, the capture position of its first sample in the chunk, on
    /// its source's own clock. `None` for a channel that is silence here or
    /// whose source has no timestamps.
    pub channel_timestamps: Vec<Option<Duration>>,
    /// Source boundaries that precede audio of this chunk, in channel order.
    pub discontinuities: Vec<ChannelDiscontinuity>,
}

impl MultichannelAudioChunk {
    /// The samples of one channel, de-interleaved.
    pub fn channel(&self, channel_index: u16) -> Vec<f32> {
        let channels = usize::from(self.channels);
        let channel = usize::from(channel_index);
        if channel >= channels {
            return Vec::new();
        }
        self.data
            .iter()
            .skip(channel)
            .step_by(channels)
            .copied()
            .collect()
    }
}

/// What the mux did with one chunk of the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    Accepted,
    /// The chunk's source is on no channel of the map.
    RejectedUnmapped,
    /// Not 16 kHz mono PCM of the processed-audio bus.
    RejectedFormat,
}

/// Counters of one lane. Frames, not audio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneStats {
    pub ingested_frames: u64,
    /// Silence put before the lane's first audio, for the time the other
    /// lanes had already buffered when it arrived.
    pub lead_in_frames: u64,
    /// Silence emitted on the channel while the lane had no audio.
    pub padded_frames: u64,
    /// Silence inserted for a hole the source reported or its timestamps show.
    pub gap_filled_frames: u64,
    /// The part of holes longer than the fill cap that was not filled.
    pub unfilled_gap_frames: u64,
    /// Oldest audio discarded from an overfull backlog.
    pub discarded_frames: u64,
    /// Padding the lane's timestamps do not account for: how far the lane's
    /// audio now sits behind where it was captured, relative to the others.
    pub skew_frames: u64,
}

/// Counters of a mux.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MuxStats {
    pub lanes: Vec<LaneStats>,
    pub emitted_frames: u64,
    pub rejected_unmapped_chunks: u64,
    pub rejected_format_chunks: u64,
}

/// How [`SourceMappedMultichannelMux::pop_frame`] treats a lane with no frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pop {
    /// Emit only when every lane has a full frame of its own audio. No lane
    /// is padded: one that is not being waited for holds the frame back too.
    Complete,
    /// Emit only when every lane that is being waited for has a full frame.
    Aligned,
    /// Emit what there is: lanes short of the frame are padded with silence
    /// and are not waited for again until they have audio.
    Flush,
}

/// Where a run of buffered samples sits on its source's clock.
struct Mark {
    /// Lane-local index of the run's first sample.
    at: u64,
    timestamp: Option<Duration>,
    /// Boundaries that precede the run, not yet delivered.
    boundaries: Vec<AudioSegmentBoundary>,
}

/// What the last ingested chunk says the next one looks like when nothing
/// happened in between.
#[derive(Clone, Copy)]
struct Tail {
    clock_generation: u64,
    clock_restart: u64,
    stream_generation: u64,
    timestamp_origin: super::capture::CaptureTimestampOrigin,
    /// Capture position right after the chunk's last sample.
    end: Option<Duration>,
}

#[derive(Default)]
struct Lane {
    samples: VecDeque<f32>,
    marks: VecDeque<Mark>,
    /// Lane-local index of the next sample to buffer.
    appended: u64,
    /// Lane-local index of the next sample to emit.
    taken: u64,
    tail: Option<Tail>,
    /// Boundaries of chunks that carried no audio, for the next that does.
    pending_boundaries: Vec<AudioSegmentBoundary>,
    /// Silence emitted on the channel since the lane's last audio.
    pad_since_audio: u64,
    /// The lane had no frame when one was flushed: not waited for.
    starved: bool,
    stats: LaneStats,
}

impl Lane {
    /// Capture position of the sample at lane-local index `at`.
    fn timestamp_at(&self, at: u64) -> Option<Duration> {
        let mark = self.marks.iter().rev().find(|mark| mark.at <= at)?;
        Some(mark.timestamp? + frames_duration(at - mark.at))
    }

    fn push_silence(&mut self, frames: u64, timestamp: Option<Duration>) {
        if frames == 0 {
            return;
        }
        self.marks.push_back(Mark {
            at: self.appended,
            timestamp,
            boundaries: Vec::new(),
        });
        self.samples
            .extend(std::iter::repeat_n(0.0, frames as usize));
        self.appended += frames;
    }

    /// Discard the oldest audio past the backlog cap and report it as a gap
    /// before what is left.
    fn enforce_backlog_cap(&mut self, clock_generation: u64) {
        let excess = self.samples.len().saturating_sub(MAX_BUFFERED_FRAMES);
        if excess == 0 {
            return;
        }
        self.samples.drain(..excess);
        let resume = self.taken + excess as u64;
        let timestamp = self.timestamp_at(resume);
        // Boundaries of the discarded audio still precede what is left.
        let mut boundaries: Vec<AudioSegmentBoundary> = Vec::new();
        self.marks.retain_mut(|mark| {
            if mark.at < resume {
                boundaries.append(&mut mark.boundaries);
                false
            } else {
                true
            }
        });
        // A discard that follows another with nothing emitted in between is
        // one hole, not two: the earlier gap is now directly before this one.
        let mut missing = frames_duration(excess as u64);
        if let Some(previous) = boundaries.last()
            && previous.clock_generation == clock_generation
            && previous.previous_input_rate_hz.is_none()
            && previous.discarded_input_frames == 0
            && !previous.contributor_only
            && let [AudioDiscontinuity::Gap { missing_duration }] =
                previous.discontinuities.as_slice()
        {
            missing += *missing_duration;
            boundaries.pop();
        }
        boundaries.push(AudioSegmentBoundary {
            clock_generation,
            timestamp,
            discontinuities: vec![AudioDiscontinuity::Gap {
                missing_duration: missing,
            }],
            previous_input_rate_hz: None,
            discarded_input_frames: 0,
            contributor_only: false,
        });
        match self.marks.front_mut() {
            Some(first) if first.at == resume => {
                boundaries.append(&mut first.boundaries);
                first.boundaries = boundaries;
            }
            _ => self.marks.push_front(Mark {
                at: resume,
                timestamp,
                boundaries,
            }),
        }
        self.taken = resume;
        self.stats.discarded_frames += excess as u64;
    }
}

/// The mux itself: no thread and no clock, so it is driven the same in tests
/// and by [`spawn_source_mapped_multichannel_mux`].
pub struct SourceMappedMultichannelMux {
    map: ChannelMap,
    lanes: Vec<Lane>,
    emitted_frames: u64,
    rejected_unmapped_chunks: u64,
    rejected_format_chunks: u64,
}

impl SourceMappedMultichannelMux {
    pub fn new(map: ChannelMap) -> Self {
        let lanes = map.entries().iter().map(|_| Lane::default()).collect();
        Self {
            map,
            lanes,
            emitted_frames: 0,
            rejected_unmapped_chunks: 0,
            rejected_format_chunks: 0,
        }
    }

    pub fn channel_map(&self) -> &ChannelMap {
        &self.map
    }

    pub fn stats(&self) -> MuxStats {
        MuxStats {
            lanes: self.lanes.iter().map(|lane| lane.stats).collect(),
            emitted_frames: self.emitted_frames,
            rejected_unmapped_chunks: self.rejected_unmapped_chunks,
            rejected_format_chunks: self.rejected_format_chunks,
        }
    }

    /// `true` while any lane holds audio that has not been emitted.
    pub fn has_buffered(&self) -> bool {
        self.lanes.iter().any(|lane| !lane.samples.is_empty())
    }

    /// `true` while any lane holds a full frame.
    pub fn has_full_frame(&self) -> bool {
        self.lanes.iter().any(|lane| lane.samples.len() >= FRAME)
    }

    /// Buffer one chunk of the bus on its source's channel.
    pub fn ingest(&mut self, chunk: &ProcessedAudioChunk) -> IngestOutcome {
        let Some(channel) = self.map.channel_of(&chunk.source_id) else {
            self.rejected_unmapped_chunks += 1;
            return IngestOutcome::RejectedUnmapped;
        };
        if !chunk.matches_processed_audio_contract() {
            self.rejected_format_chunks += 1;
            return IngestOutcome::RejectedFormat;
        }
        // How far the other lanes have got: where audio arriving now belongs.
        let live_edge = self
            .lanes
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != usize::from(channel))
            .map(|(_, lane)| lane.samples.len())
            .max()
            .unwrap_or(0);
        let lane = &mut self.lanes[usize::from(channel)];
        let meta = &chunk.metadata;
        let mut boundaries = std::mem::take(&mut lane.pending_boundaries);
        boundaries.extend(meta.boundaries.iter().cloned());
        if chunk.data.is_empty() {
            lane.pending_boundaries = boundaries;
            return IngestOutcome::Accepted;
        }

        let reported_clock_change = boundaries
            .iter()
            .flat_map(|boundary| &boundary.discontinuities)
            .any(AudioDiscontinuity::changes_clock);
        let same_clock = lane.tail.is_some_and(|tail| {
            tail.clock_generation == meta.clock_generation
                && tail.clock_restart == meta.clock_restart
                && tail.stream_generation == meta.stream_generation
                && tail.timestamp_origin == meta.timestamp_origin
        }) && !reported_clock_change;

        // A clock change whose boundary never arrived (the bus queue drops
        // its oldest chunk when full) is still a clock change.
        if let Some(tail) = lane.tail
            && !same_clock
            && !reported_clock_change
        {
            boundaries.push(AudioSegmentBoundary {
                clock_generation: meta.clock_generation,
                timestamp: chunk.timestamp,
                discontinuities: vec![AudioDiscontinuity::ClockReset {
                    previous_expected: tail.end.unwrap_or_default(),
                    observed: chunk.timestamp.unwrap_or_default(),
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            });
        }

        // The hole before this chunk, on the source's clock: what its
        // boundaries report, or more when its timestamps skip further.
        let reported_gap: Duration = boundaries
            .iter()
            .flat_map(|boundary| &boundary.discontinuities)
            .filter_map(|discontinuity| match discontinuity {
                AudioDiscontinuity::Gap { missing_duration } => Some(*missing_duration),
                _ => None,
            })
            .sum();
        let hole_start = lane.tail.and_then(|tail| tail.end);
        let timestamp_gap = match (same_clock, hole_start, chunk.timestamp) {
            (true, Some(expected), Some(observed)) => observed
                .checked_sub(expected)
                .filter(|gap| *gap > TIMESTAMP_JITTER),
            _ => None,
        };
        if let Some(gap) = timestamp_gap
            && reported_gap < gap
        {
            boundaries.push(AudioSegmentBoundary {
                clock_generation: meta.clock_generation,
                timestamp: chunk.timestamp,
                discontinuities: vec![AudioDiscontinuity::Gap {
                    missing_duration: gap - reported_gap,
                }],
                previous_input_rate_hz: None,
                discarded_input_frames: 0,
                contributor_only: false,
            });
        }
        let hole_frames = duration_frames(timestamp_gap.unwrap_or_default().max(reported_gap));

        // Silence the lane was given while it was late already stands for
        // part of the hole. More of it than the hole is the lane running
        // behind the others.
        let padded = std::mem::take(&mut lane.pad_since_audio);
        lane.stats.skew_frames += padded.saturating_sub(hole_frames);
        let owed = hole_frames.saturating_sub(padded);
        // Silence never takes the place of audio: the fill is what fits
        // beside what the lane still holds and this chunk. Past that the cap
        // would discard the lane's oldest audio to make room for zeros.
        let room = MAX_BUFFERED_FRAMES.saturating_sub(lane.samples.len() + chunk.data.len()) as u64;
        let fill = owed.min(MAX_GAP_FILL_FRAMES).min(room);
        lane.stats.unfilled_gap_frames += owed - fill;
        lane.stats.gap_filled_frames += fill;
        lane.push_silence(fill, hole_start);

        // A lane's first audio is heard now, not when the session began: the
        // others have been buffering while they waited for it, and it goes
        // beside the audio that arrived with it, not beside their oldest.
        if lane.tail.is_none() {
            let lead = live_edge.saturating_sub(lane.samples.len() + chunk.data.len()) as u64;
            lane.stats.lead_in_frames += lead;
            lane.push_silence(lead, None);
        }

        lane.marks.push_back(Mark {
            at: lane.appended,
            timestamp: chunk.timestamp,
            boundaries,
        });
        lane.samples.extend(chunk.data.iter().copied());
        lane.appended += chunk.data.len() as u64;
        lane.stats.ingested_frames += chunk.data.len() as u64;
        lane.tail = Some(Tail {
            clock_generation: meta.clock_generation,
            clock_restart: meta.clock_restart,
            stream_generation: meta.stream_generation,
            timestamp_origin: meta.timestamp_origin,
            end: chunk
                .timestamp
                .map(|timestamp| timestamp + frames_duration(chunk.data.len() as u64)),
        });
        lane.starved = false;
        lane.enforce_backlog_cap(meta.clock_generation);
        IngestOutcome::Accepted
    }

    /// The next interleaved chunk, if one is due under `pop`.
    pub fn pop_frame(&mut self, pop: Pop) -> Option<MultichannelAudioChunk> {
        let longest = self
            .lanes
            .iter()
            .map(|lane| lane.samples.len())
            .max()
            .unwrap_or(0);
        let len = match pop {
            Pop::Complete | Pop::Aligned => {
                let due = longest >= FRAME
                    && self.lanes.iter().all(|lane| {
                        lane.samples.len() >= FRAME || (pop == Pop::Aligned && lane.starved)
                    });
                if !due {
                    return None;
                }
                FRAME
            }
            Pop::Flush => longest.min(FRAME),
        };
        if len == 0 {
            return None;
        }

        let channels = self.lanes.len();
        let mut data = vec![0.0f32; len * channels];
        let mut channel_timestamps = Vec::with_capacity(channels);
        let mut discontinuities = Vec::new();
        for (channel, lane) in self.lanes.iter_mut().enumerate() {
            // A lane not waited for keeps a short remainder until it is a
            // frame or a flush takes it: padding inside a run of audio would
            // move the rest of the run.
            let take = if pop == Pop::Aligned && lane.samples.len() < len {
                0
            } else {
                lane.samples.len().min(len)
            };
            let start = lane.taken;
            channel_timestamps.push(if take > 0 {
                lane.timestamp_at(start)
            } else {
                None
            });
            for (frame, sample) in lane.samples.drain(..take).enumerate() {
                data[frame * channels + channel] = sample;
            }
            lane.taken += take as u64;
            for mark in lane
                .marks
                .iter_mut()
                .filter(|mark| mark.at >= start && mark.at < lane.taken)
            {
                for boundary in mark.boundaries.drain(..) {
                    discontinuities.push(ChannelDiscontinuity {
                        channel_index: channel as u16,
                        frame_offset: (mark.at - start) as usize,
                        boundary,
                    });
                }
            }
            // Keep the mark the next sample is timed from.
            while lane.marks.len() > 1 && lane.marks[1].at <= lane.taken {
                lane.marks.pop_front();
            }
            let padded = (len - take) as u64;
            if padded > 0 {
                lane.starved = true;
                lane.pad_since_audio += padded;
                lane.stats.padded_frames += padded;
            }
        }

        let frame_index = self.emitted_frames;
        self.emitted_frames += len as u64;
        Some(MultichannelAudioChunk {
            data,
            channels: channels as u16,
            sample_rate: PROCESSED_AUDIO_SAMPLE_RATE_HZ,
            num_frames: len,
            frame_index,
            timestamp: channel_timestamps.iter().copied().flatten().next(),
            channel_timestamps,
            discontinuities,
        })
    }

    /// Everything still buffered, lanes padded to the longest.
    pub fn drain(&mut self) -> Vec<MultichannelAudioChunk> {
        std::iter::from_fn(|| self.pop_frame(Pop::Flush)).collect()
    }

    /// `true` when buffering `chunk` now would take its lane past the cap,
    /// so that [`Self::ingest`] would discard the lane's oldest audio.
    fn would_overflow(&self, chunk: &ProcessedAudioChunk) -> bool {
        let past_the_cap = self
            .map
            .channel_of(&chunk.source_id)
            .is_some_and(|channel| {
                self.lanes[usize::from(channel)].samples.len() + chunk.data.len()
                    > MAX_BUFFERED_FRAMES
            });
        // A chunk the mux refuses is never buffered.
        past_the_cap && chunk.matches_processed_audio_contract()
    }

    #[cfg(test)]
    fn max_buffered_frames(&self) -> usize {
        self.lanes
            .iter()
            .map(|lane| lane.samples.len())
            .max()
            .unwrap_or(0)
    }
}

fn frames_duration(frames: u64) -> Duration {
    processed_audio_duration(frames as usize)
}

fn duration_frames(duration: Duration) -> u64 {
    (duration.as_secs_f64() * f64::from(PROCESSED_AUDIO_SAMPLE_RATE_HZ)).round() as u64
}

// ---------------------------------------------------------------------------
// Pump
// ---------------------------------------------------------------------------

/// Emits what a mux has due, on the pump's clock.
struct MuxPump {
    mux: SourceMappedMultichannelMux,
    flush_after: Duration,
    /// Since when audio has been buffered with no frame due.
    waiting_since: Option<Instant>,
}

impl MuxPump {
    fn new(map: ChannelMap, flush_after: Duration) -> Self {
        Self {
            mux: SourceMappedMultichannelMux::new(map),
            flush_after,
            waiting_since: None,
        }
    }

    /// Emit every frame due under `pop` without waiting for a flush timeout.
    /// `false` when the output closed or the session stopped.
    fn emit_due(
        &mut self,
        pop: Pop,
        emit: &mut impl FnMut(MultichannelAudioChunk) -> bool,
    ) -> bool {
        while let Some(chunk) = self.mux.pop_frame(pop) {
            self.waiting_since = None;
            if !emit(chunk) {
                return false;
            }
        }
        true
    }

    /// Buffer one chunk read off the queue and emit what can leave while more
    /// input may still be queued behind it. `None` when the output closed or
    /// the session stopped.
    ///
    /// Frames every lane has audio for leave at once, so a burst of all lanes
    /// longer than the lane cap loses nothing. No lane is padded here, waited
    /// for or not: its audio may be the next chunk in the queue, and silence
    /// put before audio that has already arrived moves that lane behind the
    /// others for good. Lanes are padded once the queue is empty
    /// ([`Self::pump`]).
    ///
    /// The exception is a chunk its lane has no room for. A backlog alone does
    /// not show that the other lanes are late, but past the cap the lane's
    /// oldest audio would be discarded, so frames leave first until the chunk
    /// fits: with the lanes that are not waited for silent, or flushed without
    /// the others, as [`Self::pump`] does when its wait runs out.
    ///
    /// With no room in the output nothing is offered until a lane is full;
    /// from there the mux waits for room instead of discarding.
    fn take_queued(
        &mut self,
        chunk: &ProcessedAudioChunk,
        output_has_room: bool,
        emit: &mut impl FnMut(MultichannelAudioChunk) -> bool,
    ) -> Option<IngestOutcome> {
        while self.mux.would_overflow(chunk) {
            let Some(frame) = self
                .mux
                .pop_frame(Pop::Aligned)
                .or_else(|| self.mux.pop_frame(Pop::Flush))
            else {
                break;
            };
            self.waiting_since = None;
            if !emit(frame) {
                return None;
            }
        }
        let outcome = self.mux.ingest(chunk);
        if output_has_room && !self.emit_due(Pop::Complete, emit) {
            return None;
        }
        Some(outcome)
    }

    /// Emit every frame due at `now`. `false` when the output closed.
    fn pump(
        &mut self,
        now: Instant,
        emit: &mut impl FnMut(MultichannelAudioChunk) -> bool,
    ) -> bool {
        if !self.emit_due(Pop::Aligned, emit) {
            return false;
        }
        if !self.mux.has_buffered() {
            self.waiting_since = None;
            return true;
        }
        let since = *self.waiting_since.get_or_insert(now);
        if now.duration_since(since) < self.flush_after {
            return true;
        }
        // A lane kept the others waiting: they leave without it. With no
        // full frame anywhere every lane went quiet, and the remainder leaves.
        self.waiting_since = None;
        let had_full_frame = self.mux.has_full_frame();
        while let Some(chunk) = self.mux.pop_frame(Pop::Flush) {
            if !emit(chunk) {
                return false;
            }
            if had_full_frame && !self.mux.has_full_frame() {
                break;
            }
        }
        true
    }

    fn drain(&mut self, emit: &mut impl FnMut(MultichannelAudioChunk) -> bool) -> bool {
        self.mux.drain().into_iter().all(emit)
    }
}

/// How often the mux thread looks at its stop flags while it waits, for input
/// or for room in its output.
const MUX_POLL: Duration = Duration::from_millis(20);

/// The thread behind one session's multichannel mux.
///
/// The mux reads the speech queue, which outlives the session: the next
/// session reads the same one. `is_transcribing` is shared across sessions
/// too, so a mux that only watched it could miss a stop that is followed at
/// once by a start, and go on taking the new session's audio. Its closed
/// output would not end it either: audio of a source that is not in its map
/// is refused without a send, so a mux whose sources have all changed never
/// finds out that nobody is reading. The session that started the mux holds
/// this handle and drops it when it ends. Dropping stops the thread and waits
/// for it, so the mux has let go of the queue before the session is over.
#[must_use = "dropping the handle stops the mux"]
pub struct MultichannelMuxHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MultichannelMuxHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::error!("Multichannel mux: the mux thread panicked");
        }
    }
}

/// Spawn the mux thread: reads the per-source bus and returns the interleaved
/// stream of `map`'s channels. The thread exits when transcription stops, when
/// the input closes, or when the returned handle is dropped, which also waits
/// for it. Returns the original `input_rx` in `Err` if the OS refuses to spawn
/// the worker thread so the caller can fall back cleanly.
pub fn spawn_source_mapped_multichannel_mux(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
    map: ChannelMap,
) -> Result<(Receiver<MultichannelAudioChunk>, MultichannelMuxHandle), Receiver<ProcessedAudioChunk>>
{
    spawn_mux_with_output_capacity(input_rx, is_transcribing, map, OUTPUT_CAPACITY)
}

fn spawn_mux_with_output_capacity(
    input_rx: Receiver<ProcessedAudioChunk>,
    is_transcribing: Arc<AtomicBool>,
    map: ChannelMap,
    output_capacity: usize,
) -> Result<(Receiver<MultichannelAudioChunk>, MultichannelMuxHandle), Receiver<ProcessedAudioChunk>>
{
    let (out_tx, out_rx) = crossbeam_channel::bounded::<MultichannelAudioChunk>(output_capacity);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_input = input_rx.clone();
    let spawned = std::thread::Builder::new()
        .name("audio-multichannel-mux".to_string())
        .spawn({
            let stop = stop.clone();
            move || run_multichannel_mux(&worker_input, &out_tx, &is_transcribing, &stop, map)
        });
    match spawned {
        Ok(thread) => Ok((
            out_rx,
            MultichannelMuxHandle {
                stop,
                thread: Some(thread),
            },
        )),
        Err(error) => {
            log::error!("Multichannel mux: failed to start the mux thread: {error}");
            Err(input_rx)
        }
    }
}

fn run_multichannel_mux(
    input_rx: &Receiver<ProcessedAudioChunk>,
    out_tx: &crossbeam_channel::Sender<MultichannelAudioChunk>,
    is_transcribing: &AtomicBool,
    stop: &AtomicBool,
    map: ChannelMap,
) {
    let mut pump = MuxPump::new(map, FLUSH_AFTER);
    // Either ends the mux: the session dropped its handle, or transcription
    // was turned off. Both are looked at wherever the mux could otherwise keep
    // going: with input ready, and with a chunk its output has no room for.
    let stopped = || stop.load(Ordering::Acquire) || !is_transcribing.load(Ordering::Relaxed);
    // A full output is waited on in steps, so a stop is noticed even when the
    // provider has stopped reading and its receiver is still held. While the
    // session runs the chunk is kept and offered again: nothing is dropped
    // for want of room.
    let mut emit = |mut chunk: MultichannelAudioChunk| {
        loop {
            match out_tx.send_timeout(chunk, MUX_POLL) {
                Ok(()) => return true,
                Err(SendTimeoutError::Timeout(refused)) => {
                    if stopped() {
                        return false;
                    }
                    chunk = refused;
                }
                Err(SendTimeoutError::Disconnected(_)) => return false,
            }
        }
    };
    // The map is fixed when the session starts. A source that begins
    // capturing later is on no channel and its audio is not sent: say so
    // once, without naming it.
    let mut warned_unmapped = false;
    let mut note = |outcome: IngestOutcome| {
        if outcome == IngestOutcome::RejectedUnmapped && !warned_unmapped {
            warned_unmapped = true;
            log::warn!(
                "Multichannel mux: audio from a source that is on no channel is not \
                 transcribed (the channel map is fixed when transcription starts)"
            );
        }
    };
    log::info!(
        "Multichannel mux: started ({} channels)",
        pump.mux.channel_map().channel_count()
    );
    // Nothing is taken off the queue once the mux has been stopped.
    while !stopped() {
        let mut queued = match input_rx.recv_timeout(MUX_POLL) {
            Ok(chunk) => Some(chunk),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                // Nothing more is coming: what is buffered leaves now
                // instead of being dropped with the worker. A stopped
                // session discards it, as the mixer does.
                if !stopped() {
                    pump.drain(&mut emit);
                }
                break;
            }
        };
        // Take everything already queued, so the lanes are aligned on what
        // has arrived and not on the order it is read in. Frames every lane
        // has audio for leave while a large burst is read, and a lane is
        // given room before a chunk would take it past its cap.
        let mut closed = false;
        while let Some(chunk) = queued.take() {
            match pump.take_queued(&chunk, !out_tx.is_full(), &mut emit) {
                Some(outcome) => note(outcome),
                None => {
                    closed = true;
                    break;
                }
            }
            if !stopped() {
                queued = input_rx.try_recv().ok();
            }
        }
        if closed || !pump.pump(Instant::now(), &mut emit) {
            log::info!("Multichannel mux: stopped or output closed while emitting");
            break;
        }
    }
    let stats = pump.mux.stats();
    // Counts only: no source ids, no audio.
    log::info!(
        "Multichannel mux: stopped (emitted_frames={}, rejected_unmapped_chunks={}, \
         rejected_format_chunks={}, padded_frames={:?}, gap_filled_frames={:?}, \
         discarded_frames={:?}, skew_frames={:?})",
        stats.emitted_frames,
        stats.rejected_unmapped_chunks,
        stats.rejected_format_chunks,
        stats
            .lanes
            .iter()
            .map(|l| l.padded_frames)
            .collect::<Vec<_>>(),
        stats
            .lanes
            .iter()
            .map(|l| l.gap_filled_frames)
            .collect::<Vec<_>>(),
        stats
            .lanes
            .iter()
            .map(|l| l.discarded_frames)
            .collect::<Vec<_>>(),
        stats
            .lanes
            .iter()
            .map(|l| l.skew_frames)
            .collect::<Vec<_>>(),
    );
}

#[cfg(test)]
mod tests;
