/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Audio-format helpers and decoders beyond AAC and Opus: FLAC (`audio/flac`), MP3 (`audio/mpeg`), AMR-NB
//! (`audio/3gpp`) and AMR-WB (`audio/amr-wb`). Vorbis (`audio/vorbis`, also part of the [`AudioCodec`] enum) lives
//! in [`crate::vorbis`].
//!
//! Everything here is deliberately split between pure, host-testable functions/structs (header parsers, `csd-0`
//! builders and NDK-independent `MediaFormat` descriptions) and thin high-level decoders that reuse the shared
//! synchronous [`AacDecoder`] engine for the actual MediaCodec lifecycle and PCM output.
//!
//! * **FLAC** — input is the `fLaC` metadata stream (`fLaC` marker + a 34-byte STREAMINFO metadata block, optionally
//!   followed by other metadata blocks) or a bare 34-byte STREAMINFO payload (`dfLa` in MP4, `CodecPrivate` in
//!   Matroska without the `fLaC` marker) for [`FlacDecoder::from_codec_private`]. `csd-0` is always the canonical
//!   42-byte `fLaC` + STREAMINFO block (`66 4C 61 43 80 00 00 22` + 34 bytes), **not** the bare 34-byte STREAMINFO.
//!   Queued input is one raw FLAC audio frame per call (frame sync, no `fLaC` metadata and no Ogg pages).
//! * **MP3** — no codec-specific data. The caller supplies whole MPEG audio frames (MPEG-1/2/2.5, Layer I/II/III)
//!   starting with the 4-byte MPEG audio frame header. ID3v1/v2, APE tags, junk before the sync word and container
//!   framing are not stripped here; they belong to the demuxer. Each queued buffer must be exactly one frame.
//! * **AMR-NB / AMR-WB** — no codec-specific data. The caller supplies one storage-format frame per call: a one-byte
//!   ToC (`FM = (toc >> 3) & 0x0F`) followed by the packed speech bits, without the `#!AMR\n` / `#!AMR-WB\n` file
//!   magic and without 3GP/ISOBMFF length framing.
//!
//! None of this has been validated on a physical device; see the README for the per-codec limits.

use crate::audio_decoder::{AacDecoder, MIME_AAC, MIME_OPUS};
use crate::audio_pcm::{AudioSampleSpec, ENCODING_PCM_FLOAT, PcmBlock};
use crate::error::{MediaCodecError, Result};
use crate::ffi::{Format, decoder_is_available};
use crate::format_spec::FrameTransform;

pub const MIME_FLAC: &str = "audio/flac";
/// MPEG audio (MP3) as used by Android MediaCodec (`c2.android.mp3.decoder`).
pub const MIME_MP3: &str = "audio/mpeg";
/// AMR-NB audio. Note that `video/3gpp` is H.263 video, a different MIME.
pub const MIME_AMR_NB: &str = "audio/3gpp";
pub const MIME_AMR_WB: &str = "audio/amr-wb";
/// Vorbis audio. The parsers, `MediaFormat` description and decoder live in [`crate::vorbis`].
pub const MIME_VORBIS: &str = "audio/vorbis";

/// The audio codecs this crate knows about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
    Opus,
    Flac,
    Mp3,
    AmrNb,
    AmrWb,
    Vorbis,
}

impl AudioCodec {
    /// Every supported audio codec, in documentation order.
    pub const ALL: [Self; 7] = [
        Self::Aac,
        Self::Opus,
        Self::Flac,
        Self::Mp3,
        Self::AmrNb,
        Self::AmrWb,
        Self::Vorbis,
    ];

    /// The Android MediaCodec MIME type used to probe/create the decoder.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Aac => MIME_AAC,
            Self::Opus => MIME_OPUS,
            Self::Flac => MIME_FLAC,
            Self::Mp3 => MIME_MP3,
            Self::AmrNb => MIME_AMR_NB,
            Self::AmrWb => MIME_AMR_WB,
            Self::Vorbis => MIME_VORBIS,
        }
    }

    /// Maps a decoder MIME type back to the codec. Returns `None` for MIME types outside this crate.
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            MIME_AAC => Some(Self::Aac),
            MIME_OPUS => Some(Self::Opus),
            MIME_FLAC => Some(Self::Flac),
            MIME_MP3 => Some(Self::Mp3),
            MIME_AMR_NB => Some(Self::AmrNb),
            MIME_AMR_WB => Some(Self::AmrWb),
            MIME_VORBIS => Some(Self::Vorbis),
            _ => None,
        }
    }

    /// Probes whether the platform exposes a decoder for this codec's MIME type. This is
    /// [`decoder_is_available`] with the codec's MIME type; positive probes are cached and negative probes are
    /// retried on every call.
    pub fn is_available(self) -> bool {
        decoder_is_available(self.mime())
    }
}

// -----------------------------------------------------------------------------------------------------------------
// FLAC
// -----------------------------------------------------------------------------------------------------------------

/// Size of the FLAC STREAMINFO metadata block payload in bytes.
pub const FLAC_STREAMINFO_LENGTH: usize = 34;
/// Length of the canonical codec-specific data: `fLaC` (4) + metadata block header (4) + STREAMINFO (34).
pub const FLAC_CSD_LENGTH: usize = 42;
/// Metadata block type of STREAMINFO.
pub const FLAC_METADATA_BLOCK_STREAMINFO: u8 = 0;

/// Parsed FLAC STREAMINFO metadata block (34 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlacStreamInfo {
    pub min_block_size: u16,
    pub max_block_size: u16,
    /// Minimum frame size in bytes, or 0 when unknown.
    pub min_frame_size: u32,
    /// Maximum frame size in bytes, or 0 when unknown.
    pub max_frame_size: u32,
    /// Sample rate in Hz (20-bit field, 1..=655350).
    pub sample_rate: u32,
    /// Channel count 1..=8 (stored as channels - 1 in 3 bits).
    pub channel_count: u8,
    /// Bits per sample; AOSP FLAC accepts 8, 16, 24 or 32.
    pub bits_per_sample: u8,
    /// Total inter-channel samples, or 0 when unknown (36-bit field).
    pub total_samples: u64,
    /// MD5 signature of the unencoded audio data.
    pub md5_signature: [u8; 16],
}

impl FlacStreamInfo {
    /// Serializes the STREAMINFO payload back to its 34-byte big-endian form.
    pub fn to_streaminfo_bytes(&self) -> [u8; FLAC_STREAMINFO_LENGTH] {
        let mut bytes = [0u8; FLAC_STREAMINFO_LENGTH];
        bytes[0..2].copy_from_slice(&self.min_block_size.to_be_bytes());
        bytes[2..4].copy_from_slice(&self.max_block_size.to_be_bytes());
        bytes[4..7].copy_from_slice(&self.min_frame_size.to_be_bytes()[1..4]);
        bytes[7..10].copy_from_slice(&self.max_frame_size.to_be_bytes()[1..4]);
        let packed = (u64::from(self.sample_rate & 0x000F_FFFF) << 44)
            | (u64::from(self.channel_count.saturating_sub(1) & 0x07) << 41)
            | (u64::from(self.bits_per_sample.saturating_sub(1) & 0x1F) << 36)
            | (self.total_samples & 0x0000_000F_FFFF_FFFF);
        bytes[10..18].copy_from_slice(&packed.to_be_bytes());
        bytes[18..34].copy_from_slice(&self.md5_signature);
        bytes
    }

    /// Builds the canonical 42-byte `csd-0` for Android's `audio/flac` decoder: ASCII `fLaC`, the STREAMINFO
    /// metadata block header `80 00 00 22` (last-block flag set, type 0, length 34) and the 34-byte STREAMINFO
    /// payload. This is what `MediaFormat` `csd-0` must contain; the bare STREAMINFO payload is not accepted by
    /// libFLAC.
    pub fn csd_0(&self) -> Vec<u8> {
        let mut csd = Vec::with_capacity(FLAC_CSD_LENGTH);
        csd.extend_from_slice(b"fLaC");
        csd.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        csd.extend_from_slice(&self.to_streaminfo_bytes());
        csd
    }
}

/// Validated FLAC metadata together with the canonical `csd-0` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlacConfiguration {
    pub stream_info: FlacStreamInfo,
    /// `csd-0`: always the canonical 42-byte `fLaC` + STREAMINFO block.
    pub csd_0: Vec<u8>,
}

impl FlacConfiguration {
    /// Builds a configuration from an already parsed STREAMINFO.
    pub fn from_stream_info(stream_info: FlacStreamInfo) -> Self {
        let csd_0 = stream_info.csd_0();
        Self { stream_info, csd_0 }
    }
}

fn flac_bits_per_sample_is_supported(bits_per_sample: u8) -> bool {
    matches!(bits_per_sample, 8 | 16 | 24 | 32)
}

fn validate_flac_stream_info_fields(info: &FlacStreamInfo) -> Result<()> {
    if info.max_block_size == 0 {
        return Err(MediaCodecError::corrupted(
            "FLAC STREAMINFO maximum block size is zero",
        ));
    }
    if info.sample_rate == 0 || info.sample_rate > 655_350 {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO sample rate {} Hz is outside the valid range 1..=655350",
            info.sample_rate
        )));
    }
    // The channel field is channels - 1 in three bits, so the decoded value is always 1..=8.
    if info.channel_count == 0 || info.channel_count > 8 {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO channel count {} is outside the valid range 1..=8",
            info.channel_count
        )));
    }
    if !flac_bits_per_sample_is_supported(info.bits_per_sample) {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO bits per sample {} is not one of 8, 16, 24 or 32",
            info.bits_per_sample
        )));
    }
    Ok(())
}

/// Parses a bare 34-byte STREAMINFO payload (for example the payload of an MP4 `dfLa` box). Extra trailing bytes
/// are ignored; only the first 34 bytes are read. Validates the same fields as AOSP's `FLACDecoder::parseMetadata`:
/// non-zero maximum block size, sample rate 1..=655350 Hz, 1..=8 channels and 8/16/24/32 bits per sample.
pub fn parse_flac_stream_info(data: &[u8]) -> Result<FlacStreamInfo> {
    if data.len() < FLAC_STREAMINFO_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO is truncated: {} bytes, expected {FLAC_STREAMINFO_LENGTH}",
            data.len()
        )));
    }
    let raw = &data[..FLAC_STREAMINFO_LENGTH];
    let min_block_size = u16::from_be_bytes([raw[0], raw[1]]);
    let max_block_size = u16::from_be_bytes([raw[2], raw[3]]);
    let min_frame_size = u32::from_be_bytes([0, raw[4], raw[5], raw[6]]);
    let max_frame_size = u32::from_be_bytes([0, raw[7], raw[8], raw[9]]);
    let packed = u64::from_be_bytes([raw[10], raw[11], raw[12], raw[13], raw[14], raw[15], raw[16], raw[17]]);
    let sample_rate = ((packed >> 44) & 0x000F_FFFF) as u32;
    let channel_count = (((packed >> 41) & 0x07) as u8) + 1;
    let bits_per_sample = (((packed >> 36) & 0x1F) as u8) + 1;
    let total_samples = packed & 0x0000_000F_FFFF_FFFF;
    let mut md5_signature = [0u8; 16];
    md5_signature.copy_from_slice(&raw[18..34]);
    let info = FlacStreamInfo {
        min_block_size,
        max_block_size,
        min_frame_size,
        max_frame_size,
        sample_rate,
        channel_count,
        bits_per_sample,
        total_samples,
        md5_signature,
    };
    validate_flac_stream_info_fields(&info)?;
    Ok(info)
}

/// Parses a FLAC metadata stream that starts with the `fLaC` marker. The first metadata block must be STREAMINFO
/// with a 34-byte payload; its last-block flag may be set or clear (real files usually have more metadata blocks
/// after it). Other metadata blocks (VORBIS_COMMENT, PADDING, PICTURE, ...) are not copied into `csd-0`: the
/// result always carries the canonical 42-byte `fLaC` + STREAMINFO block with the last-block flag set.
pub fn parse_flac_configuration(data: &[u8]) -> Result<FlacConfiguration> {
    if data.len() < 4 {
        return Err(MediaCodecError::corrupted(
            "FLAC metadata stream is truncated: missing the fLaC marker",
        ));
    }
    if !data.starts_with(b"fLaC") {
        return Err(MediaCodecError::corrupted(
            "FLAC metadata stream does not start with the fLaC marker",
        ));
    }
    if data.len() < 8 {
        return Err(MediaCodecError::corrupted(
            "FLAC metadata stream is truncated: missing the first metadata block header",
        ));
    }
    let block_header = &data[4..8];
    let block_type = block_header[0] & 0x7F;
    let block_length =
        (usize::from(block_header[1]) << 16) | (usize::from(block_header[2]) << 8) | usize::from(block_header[3]);
    if block_type != FLAC_METADATA_BLOCK_STREAMINFO {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC metadata stream does not start with a STREAMINFO block (found block type {block_type})"
        )));
    }
    if block_length != FLAC_STREAMINFO_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO metadata block declares {block_length} bytes, expected {FLAC_STREAMINFO_LENGTH}"
        )));
    }
    if data.len() < 8 + FLAC_STREAMINFO_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC STREAMINFO metadata block is truncated: {} bytes after the fLaC marker, expected 38",
            data.len().saturating_sub(4)
        )));
    }
    let stream_info = parse_flac_stream_info(&data[8..8 + FLAC_STREAMINFO_LENGTH])?;
    Ok(FlacConfiguration::from_stream_info(stream_info))
}

/// Parses FLAC metadata stored as codec private data in a container: either a `fLaC` metadata stream (Matroska
/// `CodecPrivate`, native FLAC) or a bare 34-byte STREAMINFO payload (MP4 `dfLa`). The `fLaC` marker and metadata
/// block header are never duplicated: when they are missing from the input, [`FlacConfiguration::csd_0`] adds them.
pub fn parse_flac_codec_private(data: &[u8]) -> Result<FlacConfiguration> {
    if data.starts_with(b"fLaC") {
        return parse_flac_configuration(data);
    }
    if data.len() < FLAC_STREAMINFO_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "FLAC codec private data is truncated: {} bytes, expected fLaC metadata or a {FLAC_STREAMINFO_LENGTH}-byte STREAMINFO",
            data.len()
        )));
    }
    let stream_info = parse_flac_stream_info(&data[..FLAC_STREAMINFO_LENGTH])?;
    Ok(FlacConfiguration::from_stream_info(stream_info))
}

/// Returns whether `data` starts with a FLAC audio frame header sync code (`0xFF 0xF8`/`0xFF 0xF9`). Raw FLAC
/// frames (as opposed to the `fLaC` metadata stream or Ogg pages) always start this way.
pub fn flac_frame_has_sync(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xFE) == 0xF8
}

/// Pure, NDK-independent description of the `MediaFormat` that [`flac_media_format`] applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlacMediaFormatSpec {
    pub mime: &'static str,
    pub sample_rate: i32,
    pub channel_count: i32,
    /// `csd-0`: canonical `fLaC` + STREAMINFO metadata block, 42 bytes.
    pub csd_0: Vec<u8>,
    /// `Some(ENCODING_PCM_FLOAT)` when float output was requested; `None` leaves Android's default 16-bit PCM.
    pub pcm_encoding: Option<i32>,
}

/// Returns the exact values [`flac_media_format`] writes into `MediaFormat`: `sample-rate` and `channel-count` from
/// STREAMINFO, `csd-0` = canonical 42-byte `fLaC` + STREAMINFO block, and, when requested, float `pcm-encoding`.
/// AOSP's `C2SoftFlacDec` supports PCM16 (default) and float only; it does not accept other PCM encodings.
pub fn flac_media_format_description(
    configuration: &FlacConfiguration,
    request_float_samples: bool,
) -> FlacMediaFormatSpec {
    FlacMediaFormatSpec {
        mime: MIME_FLAC,
        sample_rate: configuration.stream_info.sample_rate as i32,
        channel_count: i32::from(configuration.stream_info.channel_count),
        csd_0: configuration.csd_0.clone(),
        pcm_encoding: request_float_samples.then_some(ENCODING_PCM_FLOAT),
    }
}

/// Builds the `audio/flac` `MediaFormat`: `sample-rate`, `channel-count`, canonical `csd-0` and optionally float
/// `pcm-encoding`. Returns `NotImplemented` on non-Android hosts (the pure values are in
/// [`flac_media_format_description`]).
pub fn flac_media_format(configuration: &FlacConfiguration, request_float_samples: bool) -> Result<Format> {
    let spec = flac_media_format_description(configuration, request_float_samples);
    let mut format = Format::new()?;
    format.set_mime(spec.mime)?;
    format.set_i32("sample-rate", spec.sample_rate);
    format.set_i32("channel-count", spec.channel_count);
    if let Some(pcm_encoding) = spec.pcm_encoding {
        format.set_i32("pcm-encoding", pcm_encoding);
    }
    format.set_csd(0, &spec.csd_0)?;
    Ok(format)
}

/// High-level synchronous `audio/flac` decoder. It configures the platform codec with `sample-rate`/`channel-count`
/// from STREAMINFO and the canonical 42-byte `csd-0`, asks for float PCM first and falls back to 16-bit PCM if the
/// platform refuses that (AOSP `C2SoftFlacDec` supports both). Output is converted into owned planar-f32
/// [`PcmBlock`]s by the shared audio pipeline.
///
/// Input is one raw FLAC audio frame per [`Self::queue`] call: no `fLaC` metadata stream and no Ogg pages. AOSP's
/// soft decoder does not support several FLAC frames in one input buffer.
pub struct FlacDecoder {
    inner: AacDecoder,
    configuration: FlacConfiguration,
}

impl FlacDecoder {
    /// Parses a FLAC metadata stream starting with the `fLaC` marker (`fLaC` + STREAMINFO block; further metadata
    /// blocks are allowed and ignored) and creates/starts the decoder. Returns `Corrupted` for malformed metadata
    /// and `NotImplemented` on non-Android hosts.
    pub fn new(flac_metadata: &[u8]) -> Result<Self> {
        Self::from_configuration(parse_flac_configuration(flac_metadata)?)
    }

    /// Like [`Self::new`], but also accepts a bare 34-byte STREAMINFO payload (MP4 `dfLa`, or `CodecPrivate`
    /// without the `fLaC` marker). The canonical `csd-0` is built either way.
    pub fn from_codec_private(codec_private: &[u8]) -> Result<Self> {
        Self::from_configuration(parse_flac_codec_private(codec_private)?)
    }

    /// Creates the decoder from an already parsed configuration.
    pub fn from_configuration(configuration: FlacConfiguration) -> Result<Self> {
        let container_sample_spec = AudioSampleSpec::new(
            configuration.stream_info.sample_rate,
            configuration.stream_info.channel_count,
        )?;
        let inner = AacDecoder::new_with_codec_specific_data_buffers(
            MIME_FLAC,
            container_sample_spec,
            &[&configuration.csd_0],
        )?;
        Ok(Self { inner, configuration })
    }

    /// The validated STREAMINFO/CSD of the active stream.
    pub const fn configuration(&self) -> &FlacConfiguration {
        &self.configuration
    }

    /// Output format reported by the codec once its first output buffer is collected.
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.inner.output_sample_spec()
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.inner.container_sample_spec()
    }

    /// Whether the codec accepted the float PCM request (the shared pipeline prefers float and falls back to 16-bit).
    pub const fn requested_float_samples(&self) -> bool {
        self.inner.requested_float_samples()
    }

    pub const fn is_drained(&self) -> bool {
        self.inner.is_drained()
    }

    /// Queues one raw FLAC audio frame (starting with the frame sync code, without `fLaC` metadata or Ogg
    /// framing) with its presentation timestamp in microseconds.
    pub fn queue(&mut self, frame: &[u8], pts_us: i64) -> Result<()> {
        if !flac_frame_has_sync(frame) {
            return Err(MediaCodecError::corrupted(
                "FLAC decoder expects one raw FLAC audio frame starting with the frame sync code, not fLaC metadata or Ogg framing",
            ));
        }
        self.inner.queue(frame, pts_us)
    }

    /// Like [`Self::queue`], but appends an explicit trailer to this frame only (the configured frame transform is
    /// replaced for this call). See [`crate::format_spec::FrameTransform`].
    pub fn queue_with_suffix(&mut self, frame: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        if !flac_frame_has_sync(frame) {
            return Err(MediaCodecError::corrupted(
                "FLAC decoder expects one raw FLAC audio frame starting with the frame sync code, not fLaC metadata or Ogg framing",
            ));
        }
        self.inner.queue_with_suffix(frame, pts_us, suffix)
    }

    /// Sets the transform applied to every subsequent payload frame (identity by default). CSD is never transformed.
    pub fn set_frame_transform(&mut self, transform: FrameTransform) {
        self.inner.set_frame_transform(transform);
    }

    pub fn frame_transform(&self) -> &FrameTransform {
        self.inner.frame_transform()
    }

    /// Signals end of stream; EOS is queued on the next [`Self::drain`].
    pub fn signal_end_of_stream(&mut self) {
        self.inner.signal_end_of_stream();
    }

    /// Drains decoded PCM blocks.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        self.inner.drain()
    }

    /// Flushes the platform codec and drops queued PCM/timestamps; `csd-0` is queued again as codec-config input
    /// before the next frame.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    /// Stops the codec explicitly and returns the NDK status.
    pub fn release(self) -> Result<()> {
        self.inner.release()
    }

    /// Replaces the FLAC metadata for a mid-stream configuration change. An identical configuration is a no-op;
    /// any change recreates the codec and discards queued PCM/timestamps.
    pub fn reconfigure(&mut self, flac_metadata: &[u8]) -> Result<()> {
        let configuration = parse_flac_configuration(flac_metadata)?;
        if configuration == self.configuration {
            return Ok(());
        }
        let container_sample_spec = AudioSampleSpec::new(
            configuration.stream_info.sample_rate,
            configuration.stream_info.channel_count,
        )?;
        let replacement = vec![configuration.csd_0.clone()];
        self.inner.reconfigure_prepared(container_sample_spec, replacement)?;
        self.configuration = configuration;
        Ok(())
    }
}

// -----------------------------------------------------------------------------------------------------------------
// MP3 (MPEG audio)
// -----------------------------------------------------------------------------------------------------------------

const MP3_BITRATES_V1_L1: [u16; 16] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0];
const MP3_BITRATES_V1_L2: [u16; 16] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0];
const MP3_BITRATES_V1_L3: [u16; 16] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
const MP3_BITRATES_V2_L1: [u16; 16] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0];
const MP3_BITRATES_V2_L2_L3: [u16; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];

/// MPEG audio version as encoded in the frame header. `Mpeg25` is the unofficial MPEG 2.5 extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MpegAudioVersion {
    Mpeg1,
    Mpeg2,
    Mpeg25,
}

/// MPEG audio layer as encoded in the frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MpegAudioLayer {
    Layer1,
    Layer2,
    Layer3,
}

/// Parsed 4-byte MPEG audio frame header (MPEG-1, MPEG-2 or MPEG-2.5 Layer I/II/III).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp3FrameHeader {
    pub version: MpegAudioVersion,
    pub layer: MpegAudioLayer,
    /// Bitrate in kbit/s (free-format frames are rejected as `NotImplemented`).
    pub bitrate_kbps: u16,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// 1 for mono channel mode, 2 for stereo/joint stereo/dual channel.
    pub channel_count: u8,
    /// Total frame length in bytes including the 4-byte header, CRC (if present) and padding byte.
    pub frame_length: usize,
    /// PCM samples per channel produced by one frame (Layer I: 384; Layer II: 1152; Layer III: 1152 for MPEG-1,
    /// 576 for MPEG-2/2.5).
    pub samples_per_frame: u16,
    /// True when the protection bit is clear and a 16-bit CRC follows the header.
    pub has_crc: bool,
}

impl Mp3FrameHeader {
    /// PCM samples **per channel** produced by one frame: the same value as the `samples_per_frame` field
    /// (Layer I: 384; Layer II: 1152; Layer III: 1152 for MPEG-1, 576 for MPEG-2/2.5). This value is not divided
    /// by the channel count: every channel is decoded with this many samples, so a stereo MPEG-1 Layer III frame
    /// yields 1152 samples for the left channel and 1152 for the right (2304 individual samples in total, see
    /// [`Self::total_samples_per_frame`]).
    pub const fn samples_per_frame(&self) -> u16 {
        self.samples_per_frame
    }

    /// Total number of individual PCM samples produced by one frame across all channels:
    /// `samples_per_frame * channel_count` (2304 for MPEG-1 Layer III stereo, 1152 for mono).
    pub const fn total_samples_per_frame(&self) -> u32 {
        self.samples_per_frame as u32 * self.channel_count as u32
    }

    /// Deprecated alias of [`Self::samples_per_frame`]. It returns PCM samples per channel per frame (1152 for
    /// MPEG-1 Layer III stereo), **not** `samples_per_frame / channel_count` (576 would be wrong: both channels
    /// carry the full 1152 samples). Kept for backward compatibility with `0.5.0-alpha.2`; use
    /// [`Self::samples_per_frame`], or [`Self::total_samples_per_frame`] for the count across all channels.
    #[deprecated(
        since = "0.5.0-alpha.3",
        note = "use Mp3FrameHeader::samples_per_frame(); it returns PCM samples per channel per frame (not divided by channel_count); see total_samples_per_frame() for the total across channels"
    )]
    pub const fn samples_per_channel(&self) -> u16 {
        self.samples_per_frame
    }
}

/// Parses the 4-byte MPEG audio frame header at the start of `data` and computes the frame length, sample rate,
/// channel count and samples per frame. `data` only needs to contain the header. Returns `Corrupted` for
/// truncated/reserved/malformed headers (including input that does not start with an MPEG sync word, such as ID3/APE
/// tags) and `NotImplemented` for free-format bitrate frames or ID3v2 tags.
pub fn mp3_frame_header(data: &[u8]) -> Result<Mp3FrameHeader> {
    if data.len() < 4 {
        return Err(MediaCodecError::corrupted(format!(
            "MP3 frame header is truncated: {} bytes, expected 4",
            data.len()
        )));
    }
    if data.starts_with(b"ID3") {
        return Err(MediaCodecError::not_implemented(
            "MP3 ID3 tags are not handled by this crate; pass a clean MPEG audio frame from the demuxer",
        ));
    }
    let header = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if (header >> 21) & 0x7FF != 0x7FF {
        return Err(MediaCodecError::corrupted(
            "MP3 frame does not start with an MPEG audio sync word (expected 11 set bits; ID3v1/APE tags and junk before sync are not skipped)",
        ));
    }
    let version = match (header >> 19) & 0x03 {
        0 => MpegAudioVersion::Mpeg25,
        2 => MpegAudioVersion::Mpeg2,
        3 => MpegAudioVersion::Mpeg1,
        _ => {
            return Err(MediaCodecError::corrupted(
                "MP3 frame header uses the reserved MPEG version bits",
            ));
        }
    };
    let layer = match (header >> 17) & 0x03 {
        1 => MpegAudioLayer::Layer3,
        2 => MpegAudioLayer::Layer2,
        3 => MpegAudioLayer::Layer1,
        _ => {
            return Err(MediaCodecError::corrupted(
                "MP3 frame header uses the reserved MPEG layer bits",
            ));
        }
    };
    let has_crc = (header >> 16) & 0x01 == 0;
    let bitrate_index = ((header >> 12) & 0x0F) as usize;
    let sample_rate_index = ((header >> 10) & 0x03) as usize;
    let padding = (header >> 9) & 0x01;
    let channel_mode = (header >> 6) & 0x03;

    if bitrate_index == 0 {
        return Err(MediaCodecError::not_implemented(
            "MP3 free-format frames (bitrate index 0) are not supported",
        ));
    }
    if bitrate_index == 0x0F {
        return Err(MediaCodecError::corrupted(
            "MP3 frame header uses the invalid bitrate index 15",
        ));
    }
    if sample_rate_index == 0x03 {
        return Err(MediaCodecError::corrupted(
            "MP3 frame header uses the reserved sample rate index 3",
        ));
    }
    const BASE_SAMPLE_RATES: [u32; 3] = [44_100, 48_000, 32_000];
    let sample_rate = match version {
        MpegAudioVersion::Mpeg1 => BASE_SAMPLE_RATES[sample_rate_index],
        MpegAudioVersion::Mpeg2 => BASE_SAMPLE_RATES[sample_rate_index] / 2,
        MpegAudioVersion::Mpeg25 => BASE_SAMPLE_RATES[sample_rate_index] / 4,
    };
    let bitrate_table: &[u16; 16] = match (version, layer) {
        (MpegAudioVersion::Mpeg1, MpegAudioLayer::Layer1) => &MP3_BITRATES_V1_L1,
        (MpegAudioVersion::Mpeg1, MpegAudioLayer::Layer2) => &MP3_BITRATES_V1_L2,
        (MpegAudioVersion::Mpeg1, MpegAudioLayer::Layer3) => &MP3_BITRATES_V1_L3,
        (_, MpegAudioLayer::Layer1) => &MP3_BITRATES_V2_L1,
        (_, MpegAudioLayer::Layer2 | MpegAudioLayer::Layer3) => &MP3_BITRATES_V2_L2_L3,
    };
    let bitrate_kbps = bitrate_table[bitrate_index];
    let bitrate_bps = u32::from(bitrate_kbps) * 1000;
    let (frame_length, samples_per_frame) = match layer {
        MpegAudioLayer::Layer1 => (((12 * bitrate_bps / sample_rate) + padding) * 4, 384),
        MpegAudioLayer::Layer2 => ((144 * bitrate_bps / sample_rate) + padding, 1152),
        MpegAudioLayer::Layer3 => match version {
            MpegAudioVersion::Mpeg1 => ((144 * bitrate_bps / sample_rate) + padding, 1152),
            MpegAudioVersion::Mpeg2 | MpegAudioVersion::Mpeg25 => {
                ((72 * bitrate_bps / sample_rate) + padding, 576)
            }
        },
    };
    let channel_count = if channel_mode == 0x03 { 1 } else { 2 };
    Ok(Mp3FrameHeader {
        version,
        layer,
        bitrate_kbps,
        sample_rate,
        channel_count,
        frame_length: frame_length as usize,
        samples_per_frame,
        has_crc,
    })
}

/// Validates that `data` is exactly one whole MPEG audio frame (header + declared frame length, no trailing bytes,
/// no tags) and returns its parsed header. `Corrupted` for truncated frames or trailing bytes, `NotImplemented` for
/// ID3v2 tags/free-format frames.
pub fn parse_mp3_frame(data: &[u8]) -> Result<Mp3FrameHeader> {
    let header = mp3_frame_header(data)?;
    if data.len() < header.frame_length {
        return Err(MediaCodecError::corrupted(format!(
            "MP3 frame is truncated: header declares {} bytes, got {}",
            header.frame_length,
            data.len()
        )));
    }
    if data.len() > header.frame_length {
        return Err(MediaCodecError::corrupted(format!(
            "MP3 input contains {} bytes after one MPEG audio frame; queue exactly one frame per call",
            data.len() - header.frame_length
        )));
    }
    Ok(header)
}

/// Pure, NDK-independent description of the `MediaFormat` that [`mp3_media_format`] applies. MP3 has no
/// codec-specific data, so there are no `csd_*` fields; `pcm-encoding` is not set (AOSP's soft MP3 decoder emits
/// 16-bit PCM).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp3MediaFormatSpec {
    pub mime: &'static str,
    pub sample_rate: i32,
    pub channel_count: i32,
}

/// Returns the exact values [`mp3_media_format`] writes into `MediaFormat`: MIME `audio/mpeg`, `sample-rate` and
/// `channel-count` from the MPEG frame header passed in. AOSP's soft decoder also updates both from the first
/// frame's header and reports `OutputFormatChanged` if they change mid-stream.
pub fn mp3_media_format_description(header: &Mp3FrameHeader) -> Mp3MediaFormatSpec {
    Mp3MediaFormatSpec {
        mime: MIME_MP3,
        sample_rate: header.sample_rate as i32,
        channel_count: i32::from(header.channel_count),
    }
}

/// Builds the `audio/mpeg` `MediaFormat` (`mime`, `sample-rate`, `channel-count`; no CSD, no `pcm-encoding`).
/// Returns `NotImplemented` on non-Android hosts.
pub fn mp3_media_format(header: &Mp3FrameHeader) -> Result<Format> {
    let spec = mp3_media_format_description(header);
    let mut format = Format::new()?;
    format.set_mime(spec.mime)?;
    format.set_i32("sample-rate", spec.sample_rate);
    format.set_i32("channel-count", spec.channel_count);
    Ok(format)
}

/// High-level synchronous `audio/mpeg` decoder. It configures the codec with `sample-rate` and `channel-count`
/// from the first MPEG frame header and no codec-specific data, then decodes whole MPEG audio frames as 16-bit PCM
/// (AOSP `C2SoftMp3Dec` does not implement float output, so float is never requested). Output is converted into
/// owned planar-f32 [`PcmBlock`]s by the shared audio pipeline.
///
/// Each [`Self::queue`] call must contain exactly one whole MPEG audio frame starting with its 4-byte header.
/// ID3v1/v2, APE tags, junk before the sync word and container framing are not handled; the demuxer must strip
/// them and pass clean frames.
///
/// Gapless/decoder-delay handling is **per decoder**, and this crate does no extra trimming or compensation.
/// AOSP's soft MP3 decoder subtracts its 529-sample decoder delay from the first output and appends 529 zero
/// samples at end of stream itself. On the Moto G60s the platform selects the vendor `OMX.MTK.AUDIO.DECODER.MP3`
/// (rank 6, ahead of the AOSP soft decoder's rank 8); M8 showed that this vendor decoder compensated the
/// 529-sample delay itself: a 43-frame MPEG-1 Layer III 48 kHz stream expecting 49536 samples decoded to 49007 =
/// 49536 - 529 samples. Do not apply another 529-sample trim on top, and do not assume the same output count on a
/// device that uses a different MP3 decoder (e.g. AOSP soft).
pub struct Mp3Decoder {
    inner: AacDecoder,
}

impl Mp3Decoder {
    /// Parses and validates the first whole MPEG audio frame (needed for `sample-rate`/`channel-count`) and
    /// creates/starts the decoder. Validation happens before the NDK boundary on every target, like the other
    /// decoders: a malformed/truncated frame, or a buffer that is not exactly one whole frame (extra trailing
    /// bytes, for example 627 bytes with header `FF FB B0 00`, which declares 626; a 627-byte frame needs the
    /// padding bit set, `FF FB B2 00`), returns `Corrupted`. On non-Android hosts a valid whole frame then returns
    /// `NotImplemented`, the same as `FlacDecoder::new`, `OpusDecoder::new`, `AmrDecoder::new` and
    /// `VorbisDecoder::new`.
    pub fn new(first_frame: &[u8]) -> Result<Self> {
        let header = parse_mp3_frame(first_frame)?;
        let container_sample_spec = AudioSampleSpec::new(header.sample_rate, header.channel_count)?;
        let inner = AacDecoder::new_csd_less_pcm16(MIME_MP3, container_sample_spec)?;
        Ok(Self { inner })
    }

    /// Output format reported by the codec once its first output buffer is collected (sample rate and channel
    /// count can change mid-stream on AOSP).
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.inner.output_sample_spec()
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.inner.container_sample_spec()
    }

    pub const fn is_drained(&self) -> bool {
        self.inner.is_drained()
    }

    /// Queues exactly one whole MPEG audio frame with its presentation timestamp in microseconds.
    pub fn queue(&mut self, frame: &[u8], pts_us: i64) -> Result<()> {
        let _header = parse_mp3_frame(frame)?;
        self.inner.queue(frame, pts_us)
    }

    /// Like [`Self::queue`], but appends an explicit trailer to this frame only (the configured frame transform is
    /// replaced for this call). See [`crate::format_spec::FrameTransform`].
    pub fn queue_with_suffix(&mut self, frame: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        let _header = parse_mp3_frame(frame)?;
        self.inner.queue_with_suffix(frame, pts_us, suffix)
    }

    /// Sets the transform applied to every subsequent payload frame (identity by default). CSD is never transformed.
    pub fn set_frame_transform(&mut self, transform: FrameTransform) {
        self.inner.set_frame_transform(transform);
    }

    pub fn frame_transform(&self) -> &FrameTransform {
        self.inner.frame_transform()
    }

    /// Signals end of stream; EOS is queued on the next [`Self::drain`].
    pub fn signal_end_of_stream(&mut self) {
        self.inner.signal_end_of_stream();
    }

    /// Drains decoded PCM blocks.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        self.inner.drain()
    }

    /// Flushes the platform codec and drops queued PCM/timestamps. MP3 has no codec-specific data to resubmit.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    /// Stops the codec explicitly and returns the NDK status.
    pub fn release(self) -> Result<()> {
        self.inner.release()
    }

    /// Reconfigures the decoder for a stream whose sample rate or channel count changed (pass the header bytes of
    /// the first frame of the new configuration). An identical sample rate/channel count is a no-op; otherwise the
    /// codec is recreated and queued PCM/timestamps are discarded.
    pub fn reconfigure(&mut self, first_frame_header: &[u8]) -> Result<()> {
        let header = mp3_frame_header(first_frame_header)?;
        let container_sample_spec = AudioSampleSpec::new(header.sample_rate, header.channel_count)?;
        self.inner.reconfigure_prepared(container_sample_spec, Vec::new())
    }
}

// -----------------------------------------------------------------------------------------------------------------
// AMR-NB and AMR-WB
// -----------------------------------------------------------------------------------------------------------------

/// AMR speech codec variant: narrowband (`audio/3gpp`) or wideband (`audio/amr-wb`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AmrVariant {
    Narrowband,
    Wideband,
}

impl AmrVariant {
    /// Android MediaCodec MIME type: `audio/3gpp` for AMR-NB, `audio/amr-wb` for AMR-WB.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Narrowband => MIME_AMR_NB,
            Self::Wideband => MIME_AMR_WB,
        }
    }

    /// Decoder output sample rate: 8000 Hz (NB) or 16000 Hz (WB).
    pub const fn sample_rate(self) -> u32 {
        match self {
            Self::Narrowband => 8_000,
            Self::Wideband => 16_000,
        }
    }

    /// AMR is always mono.
    pub const fn channel_count(self) -> u8 {
        1
    }

    /// PCM samples produced by one 20 ms frame: 160 (NB) or 320 (WB).
    pub const fn samples_per_frame(self) -> u16 {
        match self {
            Self::Narrowband => 160,
            Self::Wideband => 320,
        }
    }

    /// Duration of one AMR frame in microseconds (20 ms).
    pub const fn frame_duration_us(self) -> u32 {
        20_000
    }

    /// The AMR file format magic that must NOT be passed to the frame API (it belongs to `.amr` files, not frames).
    pub const fn file_magic(self) -> &'static [u8] {
        match self {
            Self::Narrowband => b"#!AMR\n",
            Self::Wideband => b"#!AMR-WB\n",
        }
    }

    /// Human-readable codec name for diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Narrowband => "AMR-NB",
            Self::Wideband => "AMR-WB",
        }
    }
}

/// Total storage-format frame sizes in bytes including the one-byte ToC header (AOSP `C2SoftAmrDec.cpp`
/// `getFrameSize`: speech-bit table size + 1). 0 marks reserved/invalid frame types.
const AMR_NB_FRAME_SIZES: [u8; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 7, 6, 6, 0, 0, 0, 1];
const AMR_WB_FRAME_SIZES: [u8; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 0, 0, 0, 0, 1, 1];

/// Parsed AMR frame header (the one-byte ToC) plus the derived storage-format frame size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmrFrameHeader {
    pub variant: AmrVariant,
    /// Frame type `FM = (toc >> 3) & 0x0F`: 0..7 speech modes for NB, 0..8 for WB, SID and no-data/speech-lost modes.
    pub frame_type: u8,
    /// The ToC quality bit `Q = (toc & 0x04) != 0`.
    pub quality_bit: bool,
    /// Total frame size in bytes including the ToC byte.
    pub frame_size: usize,
    /// PCM samples per channel produced by this frame (160 for NB, 320 for WB).
    pub samples_per_frame: u16,
}

impl AmrFrameHeader {
    /// Duration of the frame in microseconds (20 ms).
    pub const fn duration_us(&self) -> u32 {
        self.variant.frame_duration_us()
    }
}

fn amr_frame_type_size(variant: AmrVariant, frame_type: u8) -> Result<usize> {
    let sizes = match variant {
        AmrVariant::Narrowband => &AMR_NB_FRAME_SIZES,
        AmrVariant::Wideband => &AMR_WB_FRAME_SIZES,
    };
    let size = usize::from(sizes[usize::from(frame_type & 0x0F)]);
    if size == 0 {
        return Err(MediaCodecError::corrupted(format!(
            "{} frame type {frame_type} is reserved/invalid and has no frame size",
            variant.name()
        )));
    }
    Ok(size)
}

/// Returns the total storage-format size in bytes (ToC byte + speech bits) of the AMR frame at the start of `data`,
/// or a typed error:
/// * `Corrupted` if `data` is empty or starts with the AMR file magic (`#!AMR\n` / `#!AMR-WB\n`) instead of a ToC;
/// * `Corrupted` for a reserved/invalid frame type (NB: 12..=14; WB: 10..=13);
/// * `Corrupted` if `data` is shorter than the declared frame.
///
/// Extra bytes after the frame are allowed (for example when splitting a stream of concatenated frames); use
/// [`parse_amr_frame`] when exactly one frame per buffer is required.
pub fn amr_frame_size(variant: AmrVariant, data: &[u8]) -> Result<usize> {
    if data.is_empty() {
        return Err(MediaCodecError::corrupted(format!(
            "{} frame is truncated: the one-byte ToC header is missing",
            variant.name()
        )));
    }
    // Both file magics start with `#!AMR` (`#!AMR\n` for NB, `#!AMR-WB\n` for WB). Reject either one regardless
    // of the variant so that a file header can never be mistaken for a ToC (and a wrong-variant header is caught too).
    if data.starts_with(b"#!AMR") {
        return Err(MediaCodecError::corrupted(format!(
            "{} file magic is not a frame: strip the `#!AMR`/`#!AMR-WB` file header and pass storage-format frames (ToC + speech bits)",
            variant.name()
        )));
    }
    let frame_type = (data[0] >> 3) & 0x0F;
    let size = amr_frame_type_size(variant, frame_type)?;
    if data.len() < size {
        return Err(MediaCodecError::corrupted(format!(
            "{} frame type {frame_type} is truncated: requires {size} bytes including the ToC, got {}",
            variant.name(),
            data.len()
        )));
    }
    Ok(size)
}

/// Parses exactly one storage-format AMR frame (one-byte ToC + speech bits, no file magic, no container framing)
/// and returns its ToC fields and derived size. `data.len()` must equal the declared total frame size: a shorter
/// slice is `Corrupted` (truncated) and a longer one is `Corrupted` (more than one frame, or trailing bytes).
/// Reserved/invalid frame types and the `#!AMR`/`#!AMR-WB` file magic are rejected as `Corrupted`.
pub fn parse_amr_frame(variant: AmrVariant, data: &[u8]) -> Result<AmrFrameHeader> {
    let size = amr_frame_size(variant, data)?;
    if data.len() != size {
        return Err(MediaCodecError::corrupted(format!(
            "{} input has {} bytes after one storage-format frame; queue exactly one frame per call",
            variant.name(),
            data.len() - size
        )));
    }
    let toc = data[0];
    Ok(AmrFrameHeader {
        variant,
        frame_type: (toc >> 3) & 0x0F,
        quality_bit: (toc & 0x04) != 0,
        frame_size: size,
        samples_per_frame: variant.samples_per_frame(),
    })
}

/// Pure, NDK-independent description of the `MediaFormat` that [`amr_media_format`] applies. AMR has no
/// codec-specific data, so there are no `csd_*` fields; `pcm-encoding` is not set (AOSP's soft AMR decoders emit
/// 16-bit PCM only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmrMediaFormatSpec {
    pub mime: &'static str,
    pub sample_rate: i32,
    pub channel_count: i32,
}

/// Returns the exact values [`amr_media_format`] writes into `MediaFormat`: MIME `audio/3gpp` (NB) or
/// `audio/amr-wb` (WB), `sample-rate` = 8000/16000 and `channel-count` = 1. AOSP's `C2SoftAmrDec` requires exactly
/// these values and no CSD.
pub fn amr_media_format_description(variant: AmrVariant) -> AmrMediaFormatSpec {
    AmrMediaFormatSpec {
        mime: variant.mime(),
        sample_rate: variant.sample_rate() as i32,
        channel_count: i32::from(variant.channel_count()),
    }
}

/// Builds the AMR `MediaFormat` (`mime`, `sample-rate`, `channel-count`; no CSD, no `pcm-encoding`). Returns
/// `NotImplemented` on non-Android hosts.
pub fn amr_media_format(variant: AmrVariant) -> Result<Format> {
    let spec = amr_media_format_description(variant);
    let mut format = Format::new()?;
    format.set_mime(spec.mime)?;
    format.set_i32("sample-rate", spec.sample_rate);
    format.set_i32("channel-count", spec.channel_count);
    Ok(format)
}

/// High-level synchronous AMR-NB (`audio/3gpp`) or AMR-WB (`audio/amr-wb`) decoder. It configures the platform
/// codec with the variant's MIME, sample rate (8000/16000 Hz) and one channel, without codec-specific data, and
/// decodes 16-bit PCM (AOSP soft AMR decoders do not implement float output, so float is never requested) into
/// owned planar-f32 [`PcmBlock`]s via the shared audio pipeline.
///
/// Each [`Self::queue`] call must contain exactly one storage-format AMR frame: the one-byte ToC plus packed
/// speech bits. Do not pass the `#!AMR\n` / `#!AMR-WB\n` file magic or 3GP/ISOBMFF length framing; the demuxer
/// must strip those. Every frame produces 160 (NB) or 320 (WB) PCM samples per channel (20 ms). On AOSP, WB
/// output has its two least-significant bits cleared (14-bit output), and SID/speech-lost/no-data frames produce
/// silence. Device decoding was not tested.
pub struct AmrDecoder {
    inner: AacDecoder,
    variant: AmrVariant,
}

impl AmrDecoder {
    /// Creates and starts the decoder for `variant` (8000 Hz mono NB or 16000 Hz mono WB). Returns `NotImplemented`
    /// on non-Android hosts.
    pub fn new(variant: AmrVariant) -> Result<Self> {
        let container_sample_spec = AudioSampleSpec::new(variant.sample_rate(), variant.channel_count())?;
        let inner = AacDecoder::new_csd_less_pcm16(variant.mime(), container_sample_spec)?;
        Ok(Self { inner, variant })
    }

    /// The AMR variant (speech codec) of this decoder.
    pub const fn variant(&self) -> AmrVariant {
        self.variant
    }

    /// Output format reported by the codec once its first output buffer is collected.
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.inner.output_sample_spec()
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.inner.container_sample_spec()
    }

    pub const fn is_drained(&self) -> bool {
        self.inner.is_drained()
    }

    /// Queues exactly one storage-format AMR frame (ToC + speech bits, no file magic) with its presentation
    /// timestamp in microseconds.
    pub fn queue(&mut self, frame: &[u8], pts_us: i64) -> Result<()> {
        let _header = parse_amr_frame(self.variant, frame)?;
        self.inner.queue(frame, pts_us)
    }

    /// Like [`Self::queue`], but appends an explicit trailer to this frame only (the configured frame transform is
    /// replaced for this call). See [`crate::format_spec::FrameTransform`].
    pub fn queue_with_suffix(&mut self, frame: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        let _header = parse_amr_frame(self.variant, frame)?;
        self.inner.queue_with_suffix(frame, pts_us, suffix)
    }

    /// Sets the transform applied to every subsequent payload frame (identity by default). CSD is never transformed.
    pub fn set_frame_transform(&mut self, transform: FrameTransform) {
        self.inner.set_frame_transform(transform);
    }

    pub fn frame_transform(&self) -> &FrameTransform {
        self.inner.frame_transform()
    }

    /// Signals end of stream; EOS is queued on the next [`Self::drain`].
    pub fn signal_end_of_stream(&mut self) {
        self.inner.signal_end_of_stream();
    }

    /// Drains decoded PCM blocks.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        self.inner.drain()
    }

    /// Flushes the platform codec and drops queued PCM/timestamps. AMR has no codec-specific data to resubmit.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    /// Stops the codec explicitly and returns the NDK status.
    pub fn release(self) -> Result<()> {
        self.inner.release()
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::error::ErrorCategory;

    #[allow(clippy::too_many_arguments)]
    fn make_flac_streaminfo(
        min_block_size: u16,
        max_block_size: u16,
        min_frame_size: u32,
        max_frame_size: u32,
        sample_rate: u32,
        channel_count: u8,
        bits_per_sample: u8,
        total_samples: u64,
    ) -> [u8; 34] {
        let mut raw = [0u8; 34];
        raw[0..2].copy_from_slice(&min_block_size.to_be_bytes());
        raw[2..4].copy_from_slice(&max_block_size.to_be_bytes());
        raw[4..7].copy_from_slice(&min_frame_size.to_be_bytes()[1..4]);
        raw[7..10].copy_from_slice(&max_frame_size.to_be_bytes()[1..4]);
        let packed = (u64::from(sample_rate & 0x000F_FFFF) << 44)
            | (u64::from(channel_count.saturating_sub(1) & 0x07) << 41)
            | (u64::from(bits_per_sample.saturating_sub(1) & 0x1F) << 36)
            | (total_samples & 0x0000_000F_FFFF_FFFF);
        raw[10..18].copy_from_slice(&packed.to_be_bytes());
        for (index, byte) in raw[18..34].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(17).wrapping_add(3);
        }
        raw
    }

    fn flac_metadata_stream(streaminfo: &[u8; 34]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"fLaC");
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x22]); // STREAMINFO, not last
        data.extend_from_slice(streaminfo);
        data.extend_from_slice(&[0x84, 0x00, 0x00, 0x04]); // VORBIS_COMMENT, last, length 4
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        data
    }

    #[test]
    fn flac_streaminfo_parses_and_builds_the_canonical_42_byte_csd() {
        let raw = make_flac_streaminfo(1024, 4096, 1234, 5678, 44_100, 2, 16, 0x1_2345_6789);
        let info = parse_flac_stream_info(&raw).expect("valid STREAMINFO");
        assert_eq!(info.min_block_size, 1024);
        assert_eq!(info.max_block_size, 4096);
        assert_eq!(info.min_frame_size, 1234);
        assert_eq!(info.max_frame_size, 5678);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channel_count, 2);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.total_samples, 0x1_2345_6789);
        assert_eq!(info.md5_signature, raw[18..34]);
        assert_eq!(info.to_streaminfo_bytes(), raw);

        let csd = info.csd_0();
        assert_eq!(csd.len(), 42);
        assert_eq!(&csd[..4], b"fLaC");
        assert_eq!(&csd[4..8], &[0x80, 0x00, 0x00, 0x22]);
        assert_eq!(&csd[8..42], &raw[..]);
        // The bare 34-byte STREAMINFO is NOT the csd.
        assert_ne!(csd, raw.to_vec());

        // fLaC marker + STREAMINFO with last-flag clear plus a following VORBIS_COMMENT block: canonical csd only.
        let stream = flac_metadata_stream(&raw);
        let configuration = parse_flac_configuration(&stream).expect("fLaC metadata stream");
        assert_eq!(configuration.stream_info, info);
        assert_eq!(configuration.csd_0, csd);
        // A bare 34-byte STREAMINFO (MP4 dfLa / Matroska CodecPrivate without fLaC) gets the magic/header added.
        let from_private = parse_flac_codec_private(&raw).expect("bare STREAMINFO");
        assert_eq!(from_private, configuration);
        let from_marker = parse_flac_codec_private(&stream).expect("fLaC stream");
        assert_eq!(from_marker, configuration);

        let spec = flac_media_format_description(&configuration, false);
        assert_eq!(spec.mime, MIME_FLAC);
        assert_eq!(spec.mime, "audio/flac");
        assert_eq!(spec.sample_rate, 44_100);
        assert_eq!(spec.channel_count, 2);
        assert_eq!(spec.csd_0, csd);
        assert_eq!(spec.pcm_encoding, None);
        let float = flac_media_format_description(&configuration, true);
        assert_eq!(float.pcm_encoding, Some(ENCODING_PCM_FLOAT));
        assert_eq!(float.csd_0, csd);

        // On a host the NDK Format/codec cannot be created; valid input fails only at that boundary.
        assert_eq!(
            flac_media_format(&configuration, false).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        assert_eq!(
            FlacDecoder::new(&stream).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
        assert_eq!(
            FlacDecoder::from_codec_private(&raw).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
    }

    #[test]
    fn flac_accepts_all_supported_bits_and_boundary_rates_and_channels() {
        for bits in [8, 16, 24, 32] {
            let raw = make_flac_streaminfo(4096, 4096, 0, 0, 48_000, 1, bits, 0);
            let info = parse_flac_stream_info(&raw).expect("supported bits per sample");
            assert_eq!(info.bits_per_sample, bits);
            assert_eq!(info.sample_rate, 48_000);
            assert_eq!(info.channel_count, 1);
            assert_eq!(info.total_samples, 0, "unknown total samples is valid");
            assert_eq!(info.csd_0(), {
                let mut csd = b"fLaC\x80\x00\x00\x22".to_vec();
                csd.extend_from_slice(&raw);
                csd
            });
        }
        // 20-bit sample rate field maximum within the FLAC specification is 655350 Hz; 8 channels is the maximum.
        let raw = make_flac_streaminfo(16, 65_535, 0, 0x00FF_FFFF, 655_350, 8, 24, 0x0F_FFFF_FFFF);
        let info = parse_flac_stream_info(&raw).expect("boundary rate and 8 channels");
        assert_eq!(info.sample_rate, 655_350);
        assert_eq!(info.channel_count, 8);
        assert_eq!(info.max_frame_size, 0x00FF_FFFF);
        assert_eq!(info.total_samples, 0x0F_FFFF_FFFF);
        assert_eq!(info.to_streaminfo_bytes(), raw);
        assert!(flac_media_format(&FlacConfiguration::from_stream_info(info), false).is_err());
    }

    #[test]
    fn flac_rejects_bad_magic_truncation_block_headers_and_invalid_fields() {
        let category = |data: &[u8]| parse_flac_configuration(data).unwrap_err().category();
        let raw = make_flac_streaminfo(4096, 4096, 0, 0, 48_000, 2, 16, 0);
        let mut stream = flac_metadata_stream(&raw);

        assert_eq!(category(&[]), ErrorCategory::Corrupted);
        assert_eq!(category(b"fLa"), ErrorCategory::Corrupted);
        assert_eq!(category(b"OggS\x00\x02"), ErrorCategory::Corrupted);
        assert_eq!(category(b"fLaX\x80\x00\x00\x22"), ErrorCategory::Corrupted);
        assert_eq!(category(&stream[..7]), ErrorCategory::Corrupted);
        assert_eq!(category(&stream[..8 + 33]), ErrorCategory::Corrupted);
        // Truncated STREAMINFO payload (the block header promises 34 bytes).
        assert_eq!(category(&stream[..8 + 34 - 1]), ErrorCategory::Corrupted);

        // Wrong block type in the first metadata block.
        let mut wrong_type = stream.clone();
        wrong_type[4] = 0x84; // VORBIS_COMMENT instead of STREAMINFO, last flag set
        assert_eq!(category(&wrong_type), ErrorCategory::Corrupted);
        // Wrong STREAMINFO block length (33 and 35).
        let mut wrong_length = stream.clone();
        wrong_length[7] = 0x21;
        assert_eq!(category(&wrong_length), ErrorCategory::Corrupted);
        let mut wrong_length = stream.clone();
        wrong_length[7] = 0x23;
        assert_eq!(category(&wrong_length), ErrorCategory::Corrupted);

        // Raw (dfLa) parser: truncated and field validation.
        let raw_category = |data: &[u8]| parse_flac_stream_info(data).unwrap_err().category();
        assert_eq!(raw_category(&raw[..33]), ErrorCategory::Corrupted);
        // zero maximum block size
        let zero_blocksize = make_flac_streaminfo(4096, 0, 0, 0, 48_000, 2, 16, 0);
        assert_eq!(raw_category(&zero_blocksize), ErrorCategory::Corrupted);
        // zero sample rate and 655351 Hz (above the 20-bit FLAC limit used by AOSP)
        assert_eq!(
            raw_category(&make_flac_streaminfo(4096, 4096, 0, 0, 0, 2, 16, 0)),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            raw_category(&make_flac_streaminfo(4096, 4096, 0, 0, 655_351, 2, 16, 0)),
            ErrorCategory::Corrupted
        );
        // Sample rate 0xFFFFF (1048575) is also rejected (> 655350).
        assert_eq!(
            raw_category(&make_flac_streaminfo(4096, 4096, 0, 0, 0x000F_FFFF, 2, 16, 0)),
            ErrorCategory::Corrupted
        );
        // Bits per sample outside {8,16,24,32}: 12, 20 and 33 are invalid.
        for bits in [1, 4, 12, 20, 33] {
            assert_eq!(
                raw_category(&make_flac_streaminfo(4096, 4096, 0, 0, 48_000, 2, bits, 0)),
                ErrorCategory::Corrupted,
                "bps {bits}"
            );
        }
        // Codec-private helper rejects too-short and wrong-magic data.
        assert_eq!(
            parse_flac_codec_private(&raw[..20]).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            parse_flac_codec_private(b"not flac data at all, much too long for a STREAMINFO")
                .unwrap_err()
                .category(),
            ErrorCategory::Corrupted
        );

        // A bad STREAMINFO inside a valid-looking fLaC stream is rejected too.
        let mut bad_field = stream.clone();
        bad_field[8 + 2..8 + 4].copy_from_slice(&0u16.to_be_bytes()); // max block size 0
        stream = bad_field;
        assert_eq!(category(&stream), ErrorCategory::Corrupted);
    }

    #[test]
    fn flac_frame_sync_helper_distinguishes_raw_frames_from_metadata_and_ogg() {
        assert!(flac_frame_has_sync(&[0xFF, 0xF8]));
        assert!(flac_frame_has_sync(&[0xFF, 0xF9, 0x00]));
        assert!(!flac_frame_has_sync(&[0xFF]));
        assert!(!flac_frame_has_sync(&[0xFF, 0xF0]));
        assert!(!flac_frame_has_sync(&[0xFF, 0xFA]));
        assert!(!flac_frame_has_sync(b"fLaC"));
        assert!(!flac_frame_has_sync(b"OggS"));
        assert!(!flac_frame_has_sync(&[]));
    }

    fn mp3_frame_with_header(header: [u8; 4], length: usize) -> Vec<u8> {
        let mut frame = vec![0u8; length];
        frame[..4].copy_from_slice(&header);
        frame
    }

    #[test]
    fn mp3_frame_header_parses_mpeg1_layer3_128k_44100_stereo() {
        // FF FB 90 00: MPEG-1, Layer III, no CRC, 128 kbit/s, 44100 Hz, no padding, stereo.
        let header = mp3_frame_header(&[0xFF, 0xFB, 0x90, 0x00]).expect("MPEG-1 Layer III 128k/44.1k");
        assert_eq!(header.version, MpegAudioVersion::Mpeg1);
        assert_eq!(header.layer, MpegAudioLayer::Layer3);
        assert!(!header.has_crc);
        assert_eq!(header.bitrate_kbps, 128);
        assert_eq!(header.sample_rate, 44_100);
        assert_eq!(header.channel_count, 2);
        assert_eq!(header.frame_length, 417); // floor(144 * 128000 / 44100)
        assert_eq!(header.samples_per_frame, 1152);
        assert_eq!(header.samples_per_frame(), 1152);
        assert_eq!(header.total_samples_per_frame(), 2304);
        #[allow(deprecated)]
        {
            // Backward-compatible alias: the same 1152 per channel, not 1152 / 2.
            assert_eq!(header.samples_per_channel(), 1152);
        }

        let spec = mp3_media_format_description(&header);
        assert_eq!(spec.mime, MIME_MP3);
        assert_eq!(spec.mime, "audio/mpeg");
        assert_eq!(spec.sample_rate, 44_100);
        assert_eq!(spec.channel_count, 2);
        assert_eq!(
            mp3_media_format(&header).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );

        let frame = mp3_frame_with_header([0xFF, 0xFB, 0x90, 0x00], 417);
        assert_eq!(parse_mp3_frame(&frame).expect("whole MPEG frame"), header);
        assert_eq!(
            Mp3Decoder::new(&frame).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
        // A valid frame is accepted on a host up to the NDK boundary; invalid frames are rejected earlier.
        assert_eq!(
            Mp3Decoder::new(&[0xFF, 0xFB]).err().map(|error| error.category()),
            Some(ErrorCategory::Corrupted)
        );
    }

    #[test]
    fn mp3_decoder_host_contract_is_not_implemented_for_a_whole_frame_and_corrupted_for_a_trailing_byte() {
        // M7 QA used the MPEG-1 Layer III 192 kbit/s 44.1 kHz stereo header `FF FB B0 00` and a 627-byte buffer.
        // That header has padding = 0 (padding is bit 1 of the third header byte, `0xB0`), so the frame length is
        // floor(144 * 192000 / 44100) = 626; the 627-byte buffer has one trailing byte and is not a whole frame.
        let unpadded_header = mp3_frame_header(&[0xFF, 0xFB, 0xB0, 0x00]).expect("MPEG-1 L3 192k/44.1k header");
        assert_eq!(unpadded_header.version, MpegAudioVersion::Mpeg1);
        assert_eq!(unpadded_header.layer, MpegAudioLayer::Layer3);
        assert_eq!(unpadded_header.bitrate_kbps, 192);
        assert_eq!(unpadded_header.sample_rate, 44_100);
        assert_eq!(unpadded_header.channel_count, 2);
        assert_eq!(unpadded_header.frame_length, 626);
        assert_eq!(unpadded_header.samples_per_frame(), 1152);
        assert_eq!(unpadded_header.total_samples_per_frame(), 2304);

        let whole_unpadded = mp3_frame_with_header([0xFF, 0xFB, 0xB0, 0x00], 626);
        assert_eq!(parse_mp3_frame(&whole_unpadded).expect("626-byte whole frame"), unpadded_header);
        // A valid whole frame passes validation and fails only at the host NDK boundary -> NotImplemented.
        assert_eq!(
            Mp3Decoder::new(&whole_unpadded).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );

        // The QA buffer (627 bytes with the same padding=0 header) has one trailing byte: the whole-frame contract
        // rejects it as Corrupted before the NDK boundary, on hosts and on Android alike.
        let mut qa_buffer = whole_unpadded.clone();
        qa_buffer.push(0x00);
        assert_eq!(qa_buffer.len(), 627);
        assert_eq!(
            parse_mp3_frame(&qa_buffer).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        let error = Mp3Decoder::new(&qa_buffer)
            .err()
            .expect("627-byte buffer with the padding=0 header must be rejected as a trailing byte");
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        assert!(error.to_string().contains("after one MPEG audio frame"), "{error}");

        // A real 627-byte frame sets the padding bit: `FF FB B2 00` declares 626 + 1 padding byte = 627.
        let padded_header = mp3_frame_header(&[0xFF, 0xFB, 0xB2, 0x00]).expect("padded header");
        assert_eq!(padded_header.frame_length, 627);
        assert_eq!(padded_header.bitrate_kbps, 192);
        assert_eq!(padded_header.sample_rate, 44_100);
        let whole_padded = mp3_frame_with_header([0xFF, 0xFB, 0xB2, 0x00], 627);
        assert_eq!(parse_mp3_frame(&whole_padded).expect("627-byte whole frame"), padded_header);
        assert_eq!(
            Mp3Decoder::new(&whole_padded).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
    }

    #[test]
    fn mp3_frame_header_covers_versions_layers_padding_crc_and_mono() {
        // MPEG-1 Layer II, CRC present, 128 kbit/s, 48000 Hz, padding 1, mono.
        // byte1 = 1111 1100 (version 11, layer 10, protection 0 = CRC present), byte2 = 1000 0110, byte3 = 1100 0000.
        let header = mp3_frame_header(&[0xFF, 0xFC, 0x86, 0xC0]).expect("MPEG-1 Layer II");
        assert_eq!(header.version, MpegAudioVersion::Mpeg1);
        assert_eq!(header.layer, MpegAudioLayer::Layer2);
        assert!(header.has_crc);
        assert_eq!(header.bitrate_kbps, 128);
        assert_eq!(header.sample_rate, 48_000);
        assert_eq!(header.channel_count, 1);
        assert_eq!(header.frame_length, 385); // 144 * 128000 / 48000 + 1 padding
        assert_eq!(header.samples_per_frame, 1152);

        // MPEG-2 Layer III, no CRC, 64 kbit/s, 22050 Hz, mono.
        // byte1 = 1111 0011 (version 10, layer 01, protection 1), byte2 = 1000 0000, byte3 = 1100 0000.
        let header = mp3_frame_header(&[0xFF, 0xF3, 0x80, 0xC0]).expect("MPEG-2 Layer III");
        assert_eq!(header.version, MpegAudioVersion::Mpeg2);
        assert_eq!(header.layer, MpegAudioLayer::Layer3);
        assert_eq!(header.bitrate_kbps, 64);
        assert_eq!(header.sample_rate, 22_050);
        assert_eq!(header.channel_count, 1);
        assert_eq!(header.frame_length, 208); // floor(72 * 64000 / 22050)
        assert_eq!(header.samples_per_frame, 576);

        // MPEG-2.5 Layer III, 32 kbit/s, 12000 Hz, stereo.
        // byte1 = 1110 0011 (version 00, layer 01, protection 1), byte2 = 0100 0100, byte3 = 0000 0000.
        let header = mp3_frame_header(&[0xFF, 0xE3, 0x44, 0x00]).expect("MPEG-2.5 Layer III");
        assert_eq!(header.version, MpegAudioVersion::Mpeg25);
        assert_eq!(header.layer, MpegAudioLayer::Layer3);
        assert_eq!(header.bitrate_kbps, 32);
        assert_eq!(header.sample_rate, 12_000);
        assert_eq!(header.channel_count, 2);
        assert_eq!(header.frame_length, 192); // 72 * 32000 / 12000
        assert_eq!(header.samples_per_frame, 576);

        // MPEG-1 Layer I, 32 kbit/s, 44100 Hz, stereo: byte1 FF, byte2 = 0001 0000, byte3 00.
        let header = mp3_frame_header(&[0xFF, 0xFF, 0x10, 0x00]).expect("MPEG-1 Layer I");
        assert_eq!(header.version, MpegAudioVersion::Mpeg1);
        assert_eq!(header.layer, MpegAudioLayer::Layer1);
        assert_eq!(header.bitrate_kbps, 32);
        assert_eq!(header.sample_rate, 44_100);
        assert_eq!(header.channel_count, 2);
        assert_eq!(header.frame_length, 32); // (floor(12*32000/44100) + 0) * 4 = 8 * 4
        assert_eq!(header.samples_per_frame, 384);

        // MPEG-2 Layer I, 48 kbit/s, 22050 Hz, mono: byte1 = 1111 0111, byte2 = 0010 0000, byte3 = 1100 0000.
        let header = mp3_frame_header(&[0xFF, 0xF7, 0x20, 0xC0]).expect("MPEG-2 Layer I");
        assert_eq!(header.version, MpegAudioVersion::Mpeg2);
        assert_eq!(header.layer, MpegAudioLayer::Layer1);
        assert_eq!(header.bitrate_kbps, 48);
        assert_eq!(header.sample_rate, 22_050);
        assert_eq!(header.channel_count, 1);
        assert_eq!(header.frame_length, 104); // (12 * 48000 / 22050 = 26) * 4
        assert_eq!(header.samples_per_frame, 384);

        // MPEG-2 Layer II uses the 144 factor and 1152 samples: 16 kbit/s at 24000 Hz (byte1 F5, byte2 2000?).
        // byte1 = 1111 0101 (version 10, layer 10, protection 1), byte2 = 0010 0000 (index 2 -> 16k, rate 0),
        // Wait: MPEG-2 Layer II bitrate index 2 = 16 kbit/s, rate index 0 = 22050 Hz, mono.
        let header = mp3_frame_header(&[0xFF, 0xF5, 0x20, 0xC0]).expect("MPEG-2 Layer II");
        assert_eq!(header.version, MpegAudioVersion::Mpeg2);
        assert_eq!(header.layer, MpegAudioLayer::Layer2);
        assert_eq!(header.bitrate_kbps, 16);
        assert_eq!(header.sample_rate, 22_050);
        assert_eq!(header.frame_length, 104); // 144 * 16000 / 22050 = 104
        assert_eq!(header.samples_per_frame, 1152);
    }

    #[test]
    fn mp3_parser_rejects_bad_sync_reserved_free_format_tags_and_bad_frame_lengths() {
        let category = |data: &[u8]| mp3_frame_header(data).unwrap_err().category();
        assert_eq!(category(&[]), ErrorCategory::Corrupted);
        assert_eq!(category(&[0xFF, 0xFB, 0x90]), ErrorCategory::Corrupted);
        // ID3v2 tag (not a frame).
        assert_eq!(category(b"ID3\x04\x00\x00\x00\x00\x00\x00"), ErrorCategory::NotImplemented);
        // No sync word: junk / ID3v1 trailing tag / APE tag.
        assert_eq!(category(b"TAGhello"), ErrorCategory::Corrupted);
        assert_eq!(category(b"APETAGEX"), ErrorCategory::Corrupted);
        assert_eq!(category(&[0x00, 0x00, 0x00, 0x00]), ErrorCategory::Corrupted);
        // Reserved MPEG version bits (01): FF EB ...
        assert_eq!(category(&[0xFF, 0xEB, 0x90, 0x00]), ErrorCategory::Corrupted);
        // Reserved layer bits (00): FF F9 ...
        assert_eq!(category(&[0xFF, 0xF9, 0x90, 0x00]), ErrorCategory::Corrupted);
        // Free-format bitrate index 0: FF FB 00 00.
        assert_eq!(category(&[0xFF, 0xFB, 0x00, 0x00]), ErrorCategory::NotImplemented);
        // Bad bitrate index 15: FF FB F0 00.
        assert_eq!(category(&[0xFF, 0xFB, 0xF0, 0x00]), ErrorCategory::Corrupted);
        // Reserved sample rate index 3: FF FB 9C 00.
        assert_eq!(category(&[0xFF, 0xFB, 0x9C, 0x00]), ErrorCategory::Corrupted);

        // Exact frame length is enforced by parse_mp3_frame (and by Mp3Decoder::queue).
        assert_eq!(parse_mp3_frame(&vec![0u8; 416]).unwrap_err().category(), ErrorCategory::Corrupted);
        let truncated = mp3_frame_with_header([0xFF, 0xFB, 0x90, 0x00], 416);
        assert_eq!(parse_mp3_frame(&truncated).unwrap_err().category(), ErrorCategory::Corrupted);
        let mut trailing = mp3_frame_with_header([0xFF, 0xFB, 0x90, 0x00], 417);
        trailing.push(0x00);
        assert_eq!(parse_mp3_frame(&trailing).unwrap_err().category(), ErrorCategory::Corrupted);
        // Two concatenated frames in one buffer are not one access unit.
        let mut two_frames = mp3_frame_with_header([0xFF, 0xFB, 0x90, 0x00], 417);
        two_frames.extend_from_slice(&mp3_frame_with_header([0xFF, 0xFB, 0x90, 0x00], 417));
        assert_eq!(parse_mp3_frame(&two_frames).unwrap_err().category(), ErrorCategory::Corrupted);
        // parse_mp3_frame with an ID3 tag reports NotImplemented before length checks.
        assert_eq!(parse_mp3_frame(b"ID3\x04\x00").unwrap_err().category(), ErrorCategory::NotImplemented);
    }

    const AMR_NB_SIZES: [usize; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 7, 6, 6, 0, 0, 0, 1];
    const AMR_WB_SIZES: [usize; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 0, 0, 0, 0, 1, 1];

    #[test]
    fn amr_nb_frame_sizes_match_all_storage_modes() {
        assert_eq!(AmrVariant::Narrowband.name(), "AMR-NB");
        assert_eq!(AmrVariant::Narrowband.mime(), "audio/3gpp");
        assert_eq!(AmrVariant::Narrowband.sample_rate(), 8_000);
        assert_eq!(AmrVariant::Narrowband.channel_count(), 1);
        assert_eq!(AmrVariant::Narrowband.samples_per_frame(), 160);
        assert_eq!(AmrVariant::Narrowband.frame_duration_us(), 20_000);
        assert_eq!(AmrVariant::Narrowband.file_magic(), b"#!AMR\n");

        for (frame_type, &expected_size) in AMR_NB_SIZES.iter().enumerate() {
            let frame_type = frame_type as u8;
            let toc = frame_type << 3;
            if expected_size == 0 {
                // Reserved/invalid NB frame types 12, 13, 14.
                let data = vec![toc; 40];
                assert_eq!(
                    amr_frame_size(AmrVariant::Narrowband, &data).unwrap_err().category(),
                    ErrorCategory::Corrupted,
                    "NB FM {frame_type}"
                );
                assert_eq!(
                    parse_amr_frame(AmrVariant::Narrowband, &data).unwrap_err().category(),
                    ErrorCategory::Corrupted
                );
                continue;
            }
            let mut data = vec![0u8; expected_size];
            data[0] = toc;
            assert_eq!(
                amr_frame_size(AmrVariant::Narrowband, &data).unwrap(),
                expected_size,
                "NB FM {frame_type}"
            );
            let header = parse_amr_frame(AmrVariant::Narrowband, &data).expect("valid NB frame");
            assert_eq!(header.variant, AmrVariant::Narrowband);
            assert_eq!(header.frame_type, frame_type);
            assert_eq!(header.frame_size, expected_size);
            assert_eq!(header.samples_per_frame, 160);
            assert_eq!(header.duration_us(), 20_000);
            assert!(!header.quality_bit);
            // Speech modes 0..=7, SID 8, SID-like 9..=11, no-data 15.
            if frame_type <= 11 || frame_type == 15 {
                assert_eq!(header.frame_type, frame_type);
            }
        }
        // The Q bit is data[0] bit 2.
        let mut data = vec![0u8; 20];
        data[0] = (4 << 3) | 0x04;
        let header = parse_amr_frame(AmrVariant::Narrowband, &data).expect("NB mode 4 with Q set");
        assert_eq!(header.frame_type, 4);
        assert!(header.quality_bit);
        assert_eq!(header.frame_size, 20);

        let spec = amr_media_format_description(AmrVariant::Narrowband);
        assert_eq!(spec.mime, "audio/3gpp");
        assert_eq!(spec.sample_rate, 8_000);
        assert_eq!(spec.channel_count, 1);
        assert_eq!(
            amr_media_format(AmrVariant::Narrowband).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        assert_eq!(
            AmrDecoder::new(AmrVariant::Narrowband).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
    }

    #[test]
    fn amr_wb_frame_sizes_match_all_storage_modes() {
        assert_eq!(AmrVariant::Wideband.name(), "AMR-WB");
        assert_eq!(AmrVariant::Wideband.mime(), "audio/amr-wb");
        assert_eq!(AmrVariant::Wideband.sample_rate(), 16_000);
        assert_eq!(AmrVariant::Wideband.channel_count(), 1);
        assert_eq!(AmrVariant::Wideband.samples_per_frame(), 320);
        assert_eq!(AmrVariant::Wideband.frame_duration_us(), 20_000);
        assert_eq!(AmrVariant::Wideband.file_magic(), b"#!AMR-WB\n");

        for (frame_type, &expected_size) in AMR_WB_SIZES.iter().enumerate() {
            let frame_type = frame_type as u8;
            let toc = (frame_type << 3) | 0x04; // quality bit intentionally set to exercise bit masking
            if expected_size == 0 {
                // Reserved/invalid WB frame types 10..=13.
                let data = vec![toc; 70];
                assert_eq!(
                    amr_frame_size(AmrVariant::Wideband, &data).unwrap_err().category(),
                    ErrorCategory::Corrupted,
                    "WB FM {frame_type}"
                );
                continue;
            }
            let mut data = vec![0u8; expected_size];
            data[0] = toc;
            assert_eq!(
                amr_frame_size(AmrVariant::Wideband, &data).unwrap(),
                expected_size,
                "WB FM {frame_type}"
            );
            let header = parse_amr_frame(AmrVariant::Wideband, &data).expect("valid WB frame");
            assert_eq!(header.variant, AmrVariant::Wideband);
            assert_eq!(header.frame_type, frame_type);
            assert_eq!(header.frame_size, expected_size);
            assert_eq!(header.samples_per_frame, 320);
            // The ToC layout is the same as NB: quality bit is not part of the frame type field.
            assert!(header.quality_bit);
        }
        let spec = amr_media_format_description(AmrVariant::Wideband);
        assert_eq!(spec.mime, "audio/amr-wb");
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.channel_count, 1);
        assert_eq!(
            amr_media_format(AmrVariant::Wideband).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        assert_eq!(
            AmrDecoder::new(AmrVariant::Wideband).err().map(|error| error.category()),
            Some(ErrorCategory::NotImplemented)
        );
    }

    #[test]
    fn amr_rejects_file_magic_reserved_types_truncated_and_trailing_data() {
        // File magic is never a frame, even when enough bytes follow to satisfy what would be a valid mode.
        let mut nb_file = b"#!AMR\n".to_vec();
        nb_file.extend_from_slice(&[0x04; 64]); // would look like NB frame type 0 (size 13)
        assert_eq!(
            amr_frame_size(AmrVariant::Narrowband, &nb_file).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        let mut wb_file = b"#!AMR-WB\n".to_vec();
        wb_file.extend_from_slice(&[0x04; 64]);
        assert_eq!(
            amr_frame_size(AmrVariant::Wideband, &wb_file).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        // Even the wrong variant's file header is rejected (both magics start with `#!AMR`).
        assert_eq!(
            amr_frame_size(AmrVariant::Wideband, &nb_file).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            amr_frame_size(AmrVariant::Narrowband, &wb_file).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        // Empty input.
        assert_eq!(
            amr_frame_size(AmrVariant::Narrowband, &[]).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            parse_amr_frame(AmrVariant::Wideband, &[]).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        // Reserved frame types.
        for frame_type in [12u8, 13, 14] {
            let data = vec![frame_type << 3; 40];
            assert_eq!(
                amr_frame_size(AmrVariant::Narrowband, &data).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
        }
        for frame_type in [10u8, 11, 12, 13] {
            let data = vec![frame_type << 3; 70];
            assert_eq!(
                amr_frame_size(AmrVariant::Wideband, &data).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
        }
        // Truncated frame: FM 0 NB needs 13 bytes.
        let category = |variant: AmrVariant, data: &[u8]| parse_amr_frame(variant, data).unwrap_err().category();
        assert_eq!(category(AmrVariant::Narrowband, &[0u8; 12]), ErrorCategory::Corrupted);
        assert_eq!(category(AmrVariant::Narrowband, &[0u8; 1]), ErrorCategory::Corrupted);
        assert_eq!(category(AmrVariant::Wideband, &[0u8; 17]), ErrorCategory::Corrupted);
        // One-byte no-data frames (NB FM 15, WB FM 14 "speech lost" and FM 15 "no data").
        let nb_no_data = [15u8 << 3];
        let header = parse_amr_frame(AmrVariant::Narrowband, &nb_no_data).expect("NB no data ToC only");
        assert_eq!(header.frame_size, 1);
        assert_eq!(header.frame_type, 15);
        let wb_lost = parse_amr_frame(AmrVariant::Wideband, &[14u8 << 3]).expect("WB speech lost ToC only");
        assert_eq!(wb_lost.frame_type, 14);
        assert_eq!(wb_lost.frame_size, 1);
        let wb_no_data = parse_amr_frame(AmrVariant::Wideband, &[15u8 << 3]).expect("WB no data ToC only");
        assert_eq!(wb_no_data.frame_type, 15);
        // Trailing bytes after a complete frame: amr_frame_size returns the declared size (stream splitting),
        // parse_amr_frame requires exactly one frame.
        let mut frame_and_more = vec![0u8; 13 + 5];
        assert_eq!(amr_frame_size(AmrVariant::Narrowband, &frame_and_more).unwrap(), 13);
        assert_eq!(
            parse_amr_frame(AmrVariant::Narrowband, &frame_and_more).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        frame_and_more.truncate(13);
        assert!(parse_amr_frame(AmrVariant::Narrowband, &frame_and_more).is_ok());
        // Two concatenated NB frames: the sizer reports the first size, the single-frame parser rejects the pair.
        let mut two_frames = vec![0u8; 13 + 13];
        assert_eq!(amr_frame_size(AmrVariant::Narrowband, &two_frames).unwrap(), 13);
        assert_eq!(
            parse_amr_frame(AmrVariant::Narrowband, &two_frames).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        two_frames.truncate(13);
        assert!(parse_amr_frame(AmrVariant::Narrowband, &two_frames).is_ok());
    }

    #[test]
    fn audio_codec_maps_every_mime_and_host_availability_is_false_without_negative_caching() {
        assert_eq!(AudioCodec::ALL.len(), 7);
        let expected = [
            (AudioCodec::Aac, "audio/mp4a-latm"),
            (AudioCodec::Opus, "audio/opus"),
            (AudioCodec::Flac, "audio/flac"),
            (AudioCodec::Mp3, "audio/mpeg"),
            (AudioCodec::AmrNb, "audio/3gpp"),
            (AudioCodec::AmrWb, "audio/amr-wb"),
            (AudioCodec::Vorbis, "audio/vorbis"),
        ];
        for (codec, mime) in expected {
            let listed = AudioCodec::ALL.contains(&codec);
            assert!(listed, "{codec:?}");
            assert_eq!(codec.mime(), mime);
            assert_eq!(AudioCodec::from_mime(mime), Some(codec));
            // The Android MIMEs are distinct; `audio/3gpp` is audio while `video/3gpp` is H.263 video.
            assert_eq!(AudioCodec::from_mime(mime).unwrap().mime(), mime);
            // On a host no NDK codec can be created: the gate is false and, because only positive results are
            // cached, asking again still probes and still returns false.
            assert!(!codec.is_available(), "{mime} must be unavailable on a host");
            assert!(!codec.is_available(), "negative probe must not be cached for {mime}");
            assert!(!decoder_is_available(mime));
        }
        assert_eq!(MIME_FLAC, "audio/flac");
        assert_eq!(MIME_MP3, "audio/mpeg");
        assert_eq!(MIME_AMR_NB, "audio/3gpp");
        assert_eq!(MIME_AMR_WB, "audio/amr-wb");
        assert_eq!(MIME_VORBIS, "audio/vorbis");
        assert_eq!(AudioCodec::from_mime("video/3gpp"), None);
        assert_eq!(AudioCodec::from_mime("audio/vorbis-not"), None);
        assert_eq!(AudioCodec::from_mime("audio/mp3"), None);
        assert_eq!(AudioCodec::from_mime(""), None);
    }
}
