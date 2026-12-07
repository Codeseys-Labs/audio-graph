//! PCM16 RIFF/WAVE I/O for provider audio and test fixtures.
//!
//! ## Header layout (44 bytes total)
//!
//! | Offset | Size | Field                                    |
//! |--------|------|-------------------------------------------|
//! | 0      | 4    | `"RIFF"`                                  |
//! | 4      | 4    | RIFF chunk size (`36 + data_len`, LE u32) |
//! | 8      | 4    | `"WAVE"`                                  |
//! | 12     | 4    | `"fmt "`                                  |
//! | 16     | 4    | fmt chunk size (`16`, LE u32)              |
//! | 20     | 2    | audio format (`1` = PCM, LE u16)          |
//! | 22     | 2    | channels (LE u16)                         |
//! | 24     | 4    | sample rate (LE u32)                      |
//! | 28     | 4    | byte rate = `rate * channels * 2` (LE u32)|
//! | 32     | 2    | block align = `channels * 2` (LE u16)     |
//! | 34     | 2    | bits per sample (`16`, LE u16)             |
//! | 36     | 4    | `"data"`                                  |
//! | 40     | 4    | data chunk size (LE u32)                  |
//! | 44     | ...  | interleaved signed 16-bit LE PCM samples  |

/// Length of the canonical header this module reads/writes (see module docs).
pub const CANONICAL_HEADER_LEN: usize = 44;

/// Decoded interleaved signed 16-bit PCM audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WavPcm16 {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved samples: for `channels > 1`, frame `f`'s channel `c` is
    /// `samples[f * channels + c]`.
    pub samples: Vec<i16>,
}

impl WavPcm16 {
    /// Number of complete frames (`samples.len() / channels`), or `0` if
    /// `channels` is `0`.
    pub fn frame_count(&self) -> usize {
        if self.channels == 0 {
            return 0;
        }
        self.samples.len() / usize::from(self.channels)
    }

    /// Duration in whole milliseconds, or `0` if `sample_rate` is `0`.
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        (self.frame_count() as u64 * 1000) / u64::from(self.sample_rate)
    }
}

/// Typed WAV parse failures. Every variant names exactly what was expected so
/// a bad fixture fails loudly instead of silently misreading garbage as
/// audio.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WavError {
    #[error("zero or unrepresentable WAV sample rate or channel count")]
    InvalidFormat,
    #[error("WAV exceeds RIFF size limits")]
    TooLarge,
    #[error("inconsistent WAV header")]
    InvalidHeader,
    #[error("WAV data too short for a header: {0} byte(s), need >= {CANONICAL_HEADER_LEN}")]
    TooShort(usize),
    #[error("missing 'RIFF' tag at offset 0")]
    MissingRiff,
    #[error("missing 'WAVE' tag at offset 8")]
    MissingWave,
    #[error("missing 'fmt ' chunk")]
    MissingFmtChunk,
    #[error("'fmt ' chunk is only {0} byte(s), need >= 16")]
    FmtChunkTooShort(usize),
    #[error("unsupported WAV format tag {0} (only PCM = 1 is supported)")]
    UnsupportedFormatTag(u16),
    #[error("unsupported bit depth {0} (only 16-bit PCM is supported)")]
    UnsupportedBitDepth(u16),
    #[error("missing 'data' chunk")]
    MissingDataChunk,
    #[error("chunk starting at offset {0} runs past the end of the buffer")]
    TruncatedChunk(usize),
    #[error("'data' chunk is {0} byte(s), not a whole number of {1}-channel frames")]
    UnalignedDataChunk(u32, u16),
}

/// Encode interleaved signed 16-bit PCM as a canonical 44-byte-header WAV
/// file. Pure and deterministic: identical `(samples, sample_rate,
/// channels)` always produces identical bytes.
pub fn encode(samples: &[i16], sample_rate: u32, channels: u16) -> Result<Vec<u8>, WavError> {
    encode_samples(samples.iter().copied(), sample_rate, channels)
}

/// Write interleaved samples without allocating a second PCM buffer. Callers
/// converting floating-point audio retain their existing quantization rules.
pub(crate) fn encode_samples(
    samples: impl ExactSizeIterator<Item = i16>,
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>, WavError> {
    let (block_align, byte_rate) = format_rates(sample_rate, channels)?;
    let data_len = u32::try_from(samples.len())
        .ok()
        .and_then(|n| n.checked_mul(2))
        .ok_or(WavError::TooLarge)?;
    if !data_len.is_multiple_of(u32::from(block_align)) {
        return Err(WavError::UnalignedDataChunk(data_len, channels));
    }
    let riff_len = data_len.checked_add(36).ok_or(WavError::TooLarge)?;
    let mut out = Vec::new();
    out.try_reserve_exact(
        CANONICAL_HEADER_LEN
            .checked_add(data_len as usize)
            .ok_or(WavError::TooLarge)?,
    )
    .map_err(|_| WavError::TooLarge)?;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

fn format_rates(sample_rate: u32, channels: u16) -> Result<(u16, u32), WavError> {
    let align = channels
        .checked_mul(2)
        .filter(|n| *n > 0)
        .ok_or(WavError::InvalidFormat)?;
    let rate = sample_rate
        .checked_mul(u32::from(align))
        .filter(|n| *n > 0)
        .ok_or(WavError::InvalidFormat)?;
    Ok((align, rate))
}

/// Decode a canonical WAV byte buffer into interleaved 16-bit PCM. Chunks
/// other than `fmt ` / `data` are skipped (not rejected), so a well-formed
/// WAV with e.g. a `LIST` metadata chunk still parses.
pub fn decode(bytes: &[u8]) -> Result<WavPcm16, WavError> {
    if bytes.len() < CANONICAL_HEADER_LEN {
        return Err(WavError::TooShort(bytes.len()));
    }
    if &bytes[0..4] != b"RIFF" {
        return Err(WavError::MissingRiff);
    }
    if &bytes[8..12] != b"WAVE" {
        return Err(WavError::MissingWave);
    }

    if u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize != bytes.len() - 8 {
        return Err(WavError::InvalidHeader);
    }

    let mut offset = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // (format_tag, channels, sample_rate, bits_per_sample)
    let mut data: Option<(usize, usize)> = None; // (start, len)

    while offset < bytes.len() {
        if bytes.len() - offset < 8 {
            return Err(WavError::TruncatedChunk(offset));
        }
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes(
            bytes[offset + 4..offset + 8]
                .try_into()
                .expect("4-byte slice"),
        ) as usize;
        let chunk_start = offset + 8;
        let chunk_end = chunk_start
            .checked_add(chunk_size)
            .ok_or(WavError::TruncatedChunk(offset))?;
        if chunk_end > bytes.len() {
            return Err(WavError::TruncatedChunk(offset));
        }

        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err(WavError::FmtChunkTooShort(chunk_size));
            }
            let format_tag = u16::from_le_bytes(
                bytes[chunk_start..chunk_start + 2]
                    .try_into()
                    .expect("2-byte slice"),
            );
            let channels = u16::from_le_bytes(
                bytes[chunk_start + 2..chunk_start + 4]
                    .try_into()
                    .expect("2-byte slice"),
            );
            let sample_rate = u32::from_le_bytes(
                bytes[chunk_start + 4..chunk_start + 8]
                    .try_into()
                    .expect("4-byte slice"),
            );
            let bits_per_sample = u16::from_le_bytes(
                bytes[chunk_start + 14..chunk_start + 16]
                    .try_into()
                    .expect("2-byte slice"),
            );
            if fmt.is_some() {
                return Err(WavError::InvalidHeader);
            }
            if format_tag == 1 && bits_per_sample == 16 {
                let (align, rate) = format_rates(sample_rate, channels)?;
                if bytes[chunk_start + 8..chunk_start + 12] != rate.to_le_bytes()
                    || bytes[chunk_start + 12..chunk_start + 14] != align.to_le_bytes()
                {
                    return Err(WavError::InvalidHeader);
                }
            }
            fmt = Some((format_tag, channels, sample_rate, bits_per_sample));
        } else if chunk_id == b"data" {
            if data.is_some() {
                return Err(WavError::InvalidHeader);
            }
            data = Some((chunk_start, chunk_size));
        }

        // WAV chunks are word-aligned: an odd-sized chunk is followed by one
        // pad byte that is not part of the chunk.
        offset = chunk_end
            .checked_add(chunk_size % 2)
            .filter(|n| *n <= bytes.len())
            .ok_or(WavError::TruncatedChunk(offset))?;
    }

    let (format_tag, channels, sample_rate, bits_per_sample) =
        fmt.ok_or(WavError::MissingFmtChunk)?;
    if format_tag != 1 {
        return Err(WavError::UnsupportedFormatTag(format_tag));
    }
    if bits_per_sample != 16 {
        return Err(WavError::UnsupportedBitDepth(bits_per_sample));
    }
    let (data_start, data_len) = data.ok_or(WavError::MissingDataChunk)?;
    let frame_bytes = usize::from(channels) * 2;
    if frame_bytes == 0 || data_len % frame_bytes != 0 {
        return Err(WavError::UnalignedDataChunk(data_len as u32, channels));
    }

    let samples = bytes[data_start..data_start + data_len]
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();

    Ok(WavPcm16 {
        sample_rate,
        channels,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trips_mono() {
        let samples: Vec<i16> = vec![0, 100, -100, i16::MAX, i16::MIN, 42];
        let bytes = encode(&samples, 16_000, 1).unwrap();
        assert_eq!(bytes.len(), CANONICAL_HEADER_LEN + samples.len() * 2);
        let decoded = decode(&bytes).expect("decode must succeed");
        assert_eq!(decoded.sample_rate, 16_000);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.samples, samples);
        assert_eq!(decoded.frame_count(), samples.len());
    }

    #[test]
    fn encode_decode_round_trips_stereo_interleaved() {
        let samples: Vec<i16> = vec![1, -1, 2, -2, 3, -3];
        let bytes = encode(&samples, 48_000, 2).unwrap();
        let decoded = decode(&bytes).expect("decode must succeed");
        assert_eq!(decoded.channels, 2);
        assert_eq!(decoded.frame_count(), 3);
        assert_eq!(decoded.samples, samples);
    }

    #[test]
    fn encode_is_byte_identical_across_calls() {
        let samples: Vec<i16> = (0..1000).map(|i| (i % 200) as i16).collect();
        let first = encode(&samples, 16_000, 1).unwrap();
        let second = encode(&samples, 16_000, 1).unwrap();
        assert_eq!(
            first, second,
            "encoding the same input twice must be byte-identical"
        );
    }

    #[test]
    fn empty_samples_encode_to_header_only() {
        let bytes = encode(&[], 16_000, 1).unwrap();
        assert_eq!(bytes.len(), CANONICAL_HEADER_LEN);
        let decoded = decode(&bytes).expect("decode must succeed");
        assert!(decoded.samples.is_empty());
        assert_eq!(decoded.duration_ms(), 0);
    }

    #[test]
    fn duration_ms_matches_frame_count_and_rate() {
        let samples = vec![0i16; 16_000 * 2]; // 2 seconds @ 16 kHz mono
        let bytes = encode(&samples, 16_000, 1).unwrap();
        let decoded = decode(&bytes).expect("decode must succeed");
        assert_eq!(decoded.duration_ms(), 2_000);
    }

    #[test]
    fn rejects_invalid_rates_frames_and_riff_overflow() {
        assert_eq!(encode(&[], 0, 1), Err(WavError::InvalidFormat));
        assert_eq!(encode(&[], u32::MAX, 2), Err(WavError::InvalidFormat));
        assert_eq!(encode(&[], 16000, 0), Err(WavError::InvalidFormat));
        assert_eq!(
            encode(&[1], 16000, 2),
            Err(WavError::UnalignedDataChunk(2, 2))
        );
        assert_eq!(
            encode_samples((0..u32::MAX).map(|_| 0), 16000, 1),
            Err(WavError::TooLarge)
        );
    }

    #[test]
    fn decode_rejects_too_short_buffer() {
        assert_eq!(decode(&[0u8; 10]), Err(WavError::TooShort(10)));
    }

    #[test]
    fn decode_rejects_bad_riff_tag() {
        let mut bytes = encode(&[0i16, 1, 2], 16_000, 1).unwrap();
        bytes[0] = b'X';
        assert_eq!(decode(&bytes), Err(WavError::MissingRiff));
    }

    #[test]
    fn decode_rejects_bad_wave_tag() {
        let mut bytes = encode(&[0i16, 1, 2], 16_000, 1).unwrap();
        bytes[8] = b'X';
        assert_eq!(decode(&bytes), Err(WavError::MissingWave));
    }

    #[test]
    fn decode_rejects_non_pcm_format_tag() {
        let mut bytes = encode(&[0i16, 1, 2], 16_000, 1).unwrap();
        // Offset 20..22 is the format tag; 3 = IEEE float, not PCM.
        bytes[20] = 3;
        bytes[21] = 0;
        assert_eq!(decode(&bytes), Err(WavError::UnsupportedFormatTag(3)));
    }

    #[test]
    fn decode_rejects_non_16_bit_depth() {
        let mut bytes = encode(&[0i16, 1, 2], 16_000, 1).unwrap();
        // Offset 34..36 is bits-per-sample; claim 8-bit.
        bytes[34] = 8;
        bytes[35] = 0;
        assert_eq!(decode(&bytes), Err(WavError::UnsupportedBitDepth(8)));
    }

    #[test]
    fn decode_rejects_truncated_data_chunk() {
        let mut bytes = encode(&[0i16, 1, 2, 3], 16_000, 1).unwrap();
        // Claim the data chunk is far larger than the buffer actually is.
        let data_len_offset = CANONICAL_HEADER_LEN - 4;
        bytes[data_len_offset..data_len_offset + 4].copy_from_slice(&9_999u32.to_le_bytes());
        assert_eq!(decode(&bytes), Err(WavError::TruncatedChunk(36)));
    }

    #[test]
    fn decode_rejects_unaligned_data_chunk_for_channel_count() {
        // 3 bytes of PCM16 stereo data cannot be a whole number of 4-byte frames.
        let mut bytes = encode(&[0i16, 1], 16_000, 2).unwrap();
        let data_len_offset = CANONICAL_HEADER_LEN - 4;
        bytes[data_len_offset..data_len_offset + 4].copy_from_slice(&3u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&40u32.to_le_bytes());
        assert_eq!(decode(&bytes), Err(WavError::UnalignedDataChunk(3, 2)));
    }
}
