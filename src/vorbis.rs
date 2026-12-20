/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Vorbis (`audio/vorbis`) headers, `MediaFormat` description and synchronous decoder.
//!
//! A Vorbis stream starts with three raw packets: identification (`0x01 "vorbis"`, 30 bytes), comment
//! (`0x03 "vorbis"`) and setup (`0x05 "vorbis"`). Android's MediaCodec Vorbis decoders take the identification header
//! as `csd-0` and the setup header as `csd-1`; the comment header is **not** codec-specific data and is never sent
//! through `MediaFormat`. This module works with the raw packets (Ogg packet payloads, Matroska `XiphExtradata`
//! lacing, MP4 `esds`): Ogg page headers, lacing and CRC are container framing and are **not** handled here.
//!
//! * [`parse_vorbis_identification_header`] validates the full 30-byte identification header (magic, version 0,
//!   channels > 0, sample rate > 0, bitrates, blocksize exponent nibbles 6..=13 with blocksize_0 <= blocksize_1,
//!   framing bit) and keeps exactly those 30 bytes as `csd-0`.
//! * [`parse_vorbis_setup_header`] performs **only minimal validation**: packet type `0x05`, the `"vorbis"` magic
//!   and a non-empty body. The codebook/floor/residue/mapping/mode bitstream and its trailing framing bit are
//!   passed through verbatim; libvorbis (inside the platform decoder) does the full semantic validation.
//! * [`parse_vorbis_comment_header`] parses vendor/comments so a demuxer can skip the comment packet; it is never
//!   put into CSD.
//! * [`VorbisDecoder`] reuses the shared synchronous audio engine with `csd-0`/`csd-1` and PCM16 only (AOSP
//!   `C2SoftVorbisDec` emits native 16-bit signed PCM; float is never requested). Input is one raw Vorbis audio
//!   packet per `queue` call.
//!
//! **AOSP C2 trailer.** AOSP's `C2SoftVorbisDec` reads the last four bytes of every audio input buffer as a
//! native-endian `int32_t numPageFrames`; `-1` means "do not limit". The default buffer policy therefore appends
//! `-1` (`0xFFFFFFFF` on every supported little-endian Android ABI), [`VorbisBufferPolicy::None`] disables the
//! trailer for vendor decoders that do not expect it, and [`VorbisBufferPolicy::Value`] / the generic
//! [`crate::format_spec::FrameTransform`] cover other values and arbitrary custom suffixes.

use crate::audio_decoder::AacDecoder;
use crate::audio_formats::MIME_VORBIS;
use crate::audio_pcm::{AudioSampleSpec, PcmBlock};
use crate::error::{MediaCodecError, Result};
use crate::ffi::Format;
use crate::format_spec::{AudioFormatSpec, BufferSuffix, FrameTransform};

/// Length of the Vorbis identification header packet.
pub const VORBIS_IDENTIFICATION_HEADER_LENGTH: usize = 30;
/// Length of the `0x01 "vorbis"` / `0x03 "vorbis"` / `0x05 "vorbis"` prefix plus the shortest non-empty body.
pub const VORBIS_SETUP_HEADER_MIN_LENGTH: usize = 8;
/// Length of the AOSP C2 Vorbis `int32_t numPageFrames` buffer trailer.
pub const VORBIS_AOSP_TRAILER_LENGTH: usize = 4;

pub const VORBIS_IDENTIFICATION_PACKET_TYPE: u8 = 0x01;
pub const VORBIS_COMMENT_PACKET_TYPE: u8 = 0x03;
pub const VORBIS_SETUP_PACKET_TYPE: u8 = 0x05;
const VORBIS_MAGIC: &[u8; 6] = b"vorbis";

fn check_vorbis_prefix(data: &[u8], packet_type: u8, what: &str) -> Result<()> {
    if data.len() < 7 {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis {what} is truncated: {} bytes, expected the 7-byte packet type and \"vorbis\" magic",
            data.len()
        )));
    }
    if data[0] != packet_type || &data[1..7] != VORBIS_MAGIC {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis {what} does not start with packet type 0x{packet_type:02X} followed by \"vorbis\""
        )));
    }
    Ok(())
}

/// Parsed Vorbis identification header (`0x01 "vorbis"` packet, 30 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VorbisIdentificationHeader {
    pub version: u32,
    pub channel_count: u8,
    pub sample_rate: u32,
    pub bitrate_maximum: i32,
    pub bitrate_nominal: i32,
    pub bitrate_minimum: i32,
    /// Actual blocksize 0 in samples (`64..=8192`, a power of two).
    pub block_size_0: u16,
    /// Actual blocksize 1 in samples (`64..=8192`, a power of two; always >= `block_size_0`).
    pub block_size_1: u16,
    header: [u8; VORBIS_IDENTIFICATION_HEADER_LENGTH],
}

impl VorbisIdentificationHeader {
    /// The canonical 30-byte identification header, byte-for-byte what `MediaFormat` receives as `csd-0`.
    pub fn csd_0(&self) -> &[u8] {
        &self.header
    }

    /// Returns the canonical 30-byte identification header.
    pub fn to_header_bytes(&self) -> [u8; VORBIS_IDENTIFICATION_HEADER_LENGTH] {
        self.header
    }

    /// Nominal bitrate as `MediaFormat`'s optional `bitrate` field, when the header declares a positive value.
    pub const fn nominal_bitrate(&self) -> Option<i32> {
        if self.bitrate_nominal > 0 {
            Some(self.bitrate_nominal)
        } else {
            None
        }
    }
}

/// Parses a Vorbis identification header packet (Ogg packet payload: `0x01 "vorbis"` plus 23 bytes).
///
/// Validated: packet type/magic, minimum length of 30 bytes, `vorbis_version == 0`, `channels > 0`,
/// `audio_sample_rate > 0` (and fitting `MediaFormat`'s signed 32-bit field), both blocksize exponent nibbles in
/// `6..=13` with `blocksize_0 <= blocksize_1`, and the framing bit set. Bytes after the 30-byte header are ignored
/// and are not copied into `csd-0`. Malformed headers return `Corrupted`.
pub fn parse_vorbis_identification_header(data: &[u8]) -> Result<VorbisIdentificationHeader> {
    check_vorbis_prefix(data, VORBIS_IDENTIFICATION_PACKET_TYPE, "identification header")?;
    if data.len() < VORBIS_IDENTIFICATION_HEADER_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis identification header is truncated: {} bytes, expected {VORBIS_IDENTIFICATION_HEADER_LENGTH}",
            data.len()
        )));
    }
    let version = u32::from_le_bytes([data[7], data[8], data[9], data[10]]);
    if version != 0 {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis identification header version {version} is not supported (only version 0 exists)"
        )));
    }
    let channel_count = data[11];
    if channel_count == 0 {
        return Err(MediaCodecError::corrupted(
            "Vorbis identification header channel count is zero",
        ));
    }
    let sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    if sample_rate == 0 {
        return Err(MediaCodecError::corrupted(
            "Vorbis identification header sample rate is zero",
        ));
    }
    if sample_rate > i32::MAX as u32 {
        return Err(MediaCodecError::corrupted(
            "Vorbis identification header sample rate does not fit MediaFormat's 32-bit signed field",
        ));
    }
    let bitrate_maximum = i32::from_le_bytes([data[16], data[17], data[18], data[19]]);
    let bitrate_nominal = i32::from_le_bytes([data[20], data[21], data[22], data[23]]);
    let bitrate_minimum = i32::from_le_bytes([data[24], data[25], data[26], data[27]]);
    let block_size_byte = data[28];
    let block_size_0_exponent = block_size_byte & 0x0F;
    let block_size_1_exponent = block_size_byte >> 4;
    if !(6..=13).contains(&block_size_0_exponent) || !(6..=13).contains(&block_size_1_exponent) {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis identification header blocksize exponents ({block_size_0_exponent}, {block_size_1_exponent}) must both be in 6..=13 (blocks of 64..=8192 samples)"
        )));
    }
    if block_size_0_exponent > block_size_1_exponent {
        return Err(MediaCodecError::corrupted(
            "Vorbis identification header blocksize_0 is larger than blocksize_1",
        ));
    }
    if data[29] & 0x01 != 1 {
        return Err(MediaCodecError::corrupted(
            "Vorbis identification header framing bit is not set",
        ));
    }
    let mut header = [0u8; VORBIS_IDENTIFICATION_HEADER_LENGTH];
    header.copy_from_slice(&data[..VORBIS_IDENTIFICATION_HEADER_LENGTH]);
    Ok(VorbisIdentificationHeader {
        version,
        channel_count,
        sample_rate,
        bitrate_maximum,
        bitrate_nominal,
        bitrate_minimum,
        block_size_0: 1u16 << block_size_0_exponent,
        block_size_1: 1u16 << block_size_1_exponent,
        header,
    })
}

/// Validated-but-opaque Vorbis setup header (`0x05 "vorbis"` packet).
///
/// Only the packet type, the `"vorbis"` magic and a non-empty body are checked here. The complete setup bitstream
/// (codebooks, time-domain transforms, floors, residues, mappings, modes and the trailing framing bit) is **not**
/// parsed or validated by this crate; it is passed through verbatim as `csd-1` and validated by libvorbis inside
/// the platform decoder. A packet with the right magic but corrupt setup payload is therefore accepted by
/// [`parse_vorbis_setup_header`] and fails later when the decoder consumes the CSD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VorbisSetupHeader {
    bytes: Vec<u8>,
}

impl VorbisSetupHeader {
    /// The complete raw setup header packet, byte-for-byte what `MediaFormat` receives as `csd-1`.
    pub fn csd_1(&self) -> &[u8] {
        &self.bytes
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The setup header's `vorbis_codebook_count`: the first payload byte plus one (1..=256).
    pub fn codebook_count(&self) -> u16 {
        u16::from(self.bytes[7]) + 1
    }
}

/// Minimally validates a Vorbis setup header (`0x05 "vorbis"` with a non-empty body) and keeps the packet verbatim.
/// See [`VorbisSetupHeader`] for what is and is not validated.
pub fn parse_vorbis_setup_header(data: &[u8]) -> Result<VorbisSetupHeader> {
    check_vorbis_prefix(data, VORBIS_SETUP_PACKET_TYPE, "setup header")?;
    if data.len() < VORBIS_SETUP_HEADER_MIN_LENGTH {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis setup header has no payload: {} bytes, expected at least {VORBIS_SETUP_HEADER_MIN_LENGTH}",
            data.len()
        )));
    }
    Ok(VorbisSetupHeader {
        bytes: data.to_vec(),
    })
}

/// Parsed Vorbis comment header (`0x03 "vorbis"`). Never part of CSD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VorbisCommentHeader {
    pub vendor: String,
    pub comments: Vec<String>,
}

fn read_comment_u32(data: &[u8], offset: &mut usize, what: &str) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| MediaCodecError::corrupted("Vorbis comment header offset overflow"))?;
    if end > data.len() {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis comment header is truncated while reading {what}"
        )));
    }
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&data[*offset..end]);
    *offset = end;
    Ok(u32::from_le_bytes(bytes))
}

fn read_comment_string(data: &[u8], offset: &mut usize, what: &str) -> Result<String> {
    let length = read_comment_u32(data, offset, what)? as usize;
    let end = offset
        .checked_add(length)
        .ok_or_else(|| MediaCodecError::corrupted("Vorbis comment header string length overflow"))?;
    if end > data.len() {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis comment header is truncated inside {what}"
        )));
    }
    let text = std::str::from_utf8(&data[*offset..end])
        .map_err(|_| MediaCodecError::corrupted(format!("Vorbis comment header {what} is not valid UTF-8")))?;
    *offset = end;
    Ok(text.to_owned())
}

/// Parses the Vorbis comment header (`0x03 "vorbis"`, vendor string, user comments and framing bit). Used by a
/// demuxer to skip the comment packet; the comment header is never passed to `MediaFormat`. All strings must be
/// valid UTF-8 and lengths must fit the packet; a missing/unset framing bit is `Corrupted`. Trailing bytes after the
/// framing byte are ignored. The comment header is not verified to come from the same stream as the identification
/// header.
pub fn parse_vorbis_comment_header(data: &[u8]) -> Result<VorbisCommentHeader> {
    check_vorbis_prefix(data, VORBIS_COMMENT_PACKET_TYPE, "comment header")?;
    let mut offset = 7usize;
    let vendor = read_comment_string(data, &mut offset, "vendor string")?;
    let comment_count = read_comment_u32(data, &mut offset, "user comment count")? as usize;
    if comment_count > data.len() {
        return Err(MediaCodecError::corrupted(format!(
            "Vorbis comment header declares {comment_count} comments, more than the packet can hold"
        )));
    }
    let mut comments = Vec::new();
    comments
        .try_reserve(comment_count)
        .map_err(|_| MediaCodecError::memory("Failed to allocate Vorbis comments"))?;
    for index in 0..comment_count {
        let what = format!("user comment {index}");
        comments.push(read_comment_string(data, &mut offset, &what)?);
    }
    if offset >= data.len() {
        return Err(MediaCodecError::corrupted(
            "Vorbis comment header is truncated before the framing byte",
        ));
    }
    if data[offset] & 0x01 != 1 {
        return Err(MediaCodecError::corrupted(
            "Vorbis comment header framing bit is not set",
        ));
    }
    Ok(VorbisCommentHeader { vendor, comments })
}

/// Validated Vorbis configuration: the identification header (`csd-0`) and setup header (`csd-1`). The comment
/// header is not included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VorbisConfiguration {
    pub identification: VorbisIdentificationHeader,
    pub setup: VorbisSetupHeader,
}

impl VorbisConfiguration {
    /// Parses the identification and setup headers. The comment header is neither accepted nor needed here.
    pub fn from_headers(identification_header: &[u8], setup_header: &[u8]) -> Result<Self> {
        Ok(Self {
            identification: parse_vorbis_identification_header(identification_header)?,
            setup: parse_vorbis_setup_header(setup_header)?,
        })
    }

    /// `csd-0`: canonical 30-byte identification header.
    pub fn csd_0(&self) -> &[u8] {
        self.identification.csd_0()
    }

    /// `csd-1`: raw setup header packet.
    pub fn csd_1(&self) -> &[u8] {
        self.setup.csd_1()
    }

    pub const fn sample_rate(&self) -> u32 {
        self.identification.sample_rate
    }

    pub const fn channel_count(&self) -> u8 {
        self.identification.channel_count
    }
}

/// Parses the identification and setup header packets into a [`VorbisConfiguration`].
pub fn parse_vorbis_headers(identification_header: &[u8], setup_header: &[u8]) -> Result<VorbisConfiguration> {
    VorbisConfiguration::from_headers(identification_header, setup_header)
}

/// Pure, NDK-independent description of the `MediaFormat` that [`vorbis_media_format`] applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VorbisMediaFormatSpec {
    pub mime: &'static str,
    pub sample_rate: i32,
    pub channel_count: i32,
    /// `csd-0`: canonical 30-byte identification header.
    pub csd_0: Vec<u8>,
    /// `csd-1`: raw setup header packet (the comment header is never included).
    pub csd_1: Vec<u8>,
    /// Always `None`: AOSP `C2SoftVorbisDec` outputs native signed 16-bit PCM only and does not implement float
    /// `pcm-encoding`, so the default encoding is left untouched. Use [`AudioFormatSpec`] to request something else
    /// from a vendor decoder.
    pub pcm_encoding: Option<i32>,
}

/// Returns the exact values [`vorbis_media_format`] writes into `MediaFormat`: MIME `audio/vorbis`, `sample-rate`
/// and `channel-count` from the identification header, `csd-0` = the 30-byte identification header, `csd-1` = the
/// setup header, and no `pcm-encoding` (AOSP Vorbis is PCM16-only). The comment header is not included.
pub fn vorbis_media_format_description(configuration: &VorbisConfiguration) -> VorbisMediaFormatSpec {
    VorbisMediaFormatSpec {
        mime: MIME_VORBIS,
        // The parser rejects rates above i32::MAX, so this conversion is exact.
        sample_rate: configuration.identification.sample_rate as i32,
        channel_count: i32::from(configuration.identification.channel_count),
        csd_0: configuration.identification.csd_0().to_vec(),
        csd_1: configuration.setup.csd_1().to_vec(),
        pcm_encoding: None,
    }
}

/// Builds the `audio/vorbis` `MediaFormat` (`mime`, `sample-rate`, `channel-count`, `csd-0` = identification
/// header, `csd-1` = setup header; no `pcm-encoding`). Returns `NotImplemented` on non-Android hosts; the pure
/// values are in [`vorbis_media_format_description`].
pub fn vorbis_media_format(configuration: &VorbisConfiguration) -> Result<Format> {
    AudioFormatSpec::from(vorbis_media_format_description(configuration)).to_media_format()
}

/// Which trailer the [`VorbisDecoder`] appends to each queued audio packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VorbisBufferPolicy {
    /// Append a native-endian `int32_t` `-1` (`0xFFFFFFFF` on little-endian ABIs): AOSP `C2SoftVorbisDec` reads the
    /// last four bytes of every audio buffer as `numPageFrames` and `-1` means "do not limit". This is the
    /// [`VorbisDecoder`] default because the crate targets AOSP's soft decoder, and it is the only policy verified
    /// to decode the M8 stream fully on the Moto G60s (`c2.android.vorbis.decoder`: 48704 samples, expected
    /// 48704). See the other variants for why they must not be used on AOSP C2.
    #[default]
    AospNumPageFramesMinusOne,
    /// Append nothing: the raw audio packet is queued as-is. **Not for AOSP C2.** On the Moto G60s
    /// `c2.android.vorbis.decoder` reads the last four payload bytes as `numPageFrames` and stops early without an
    /// NDK error (M8 `vorbis_none`: 10 blocks, 18766 samples instead of ~48800, premature EOS). Intended for
    /// vendor/other environments whose decoder does not require the AOSP C2 trailer and accepts raw packets.
    None,
    /// Append `value` as a native-endian `int32_t` `numPageFrames`. **Not for AOSP C2.** On the Moto G60s
    /// `c2.android.vorbis.decoder` `Value(1)` produced one block / 48 samples and a premature EOS (M8
    /// `vorbis_value1`), again without any NDK error. For AOSP C2 a non-negative value bounds the frames the
    /// decoder may emit from the buffer, and the correct value depends on Ogg page framing, which this crate does
    /// not parse. Intended for vendor/other environments that expect a specific trailer value.
    Value(i32),
}

impl VorbisBufferPolicy {
    /// The `numPageFrames` value that will be appended, or `None` when nothing is appended.
    pub const fn trailer_frame_count(self) -> Option<i32> {
        match self {
            Self::AospNumPageFramesMinusOne => Some(-1),
            Self::None => None,
            Self::Value(value) => Some(value),
        }
    }

    /// The exact four trailer bytes (native-endian `int32_t`), or `None` for [`Self::None`].
    pub const fn suffix(self) -> Option<[u8; VORBIS_AOSP_TRAILER_LENGTH]> {
        match self.trailer_frame_count() {
            Some(value) => Some(value.to_ne_bytes()),
            None => None,
        }
    }

    /// Trailer bytes as a vector: four bytes for every variant except [`Self::None`].
    pub fn suffix_bytes(self) -> Vec<u8> {
        self.suffix().map_or_else(Vec::new, |bytes| bytes.to_vec())
    }

    /// Equivalent [`FrameTransform`] (empty suffix for [`Self::None`]).
    pub fn transform(self) -> FrameTransform {
        match self.suffix() {
            Some(bytes) => FrameTransform::with_suffix(BufferSuffix::new(bytes)),
            None => FrameTransform::none(),
        }
    }

    /// Pure helper returning the exact buffer the decoder queues for `payload` under this policy.
    pub fn apply(self, payload: &[u8]) -> Vec<u8> {
        self.transform().apply(payload)
    }

    /// Length of the queued buffer for a payload of `payload_len` bytes, or `None` on overflow.
    pub const fn transformed_len(self, payload_len: usize) -> Option<usize> {
        match self.suffix() {
            Some(_) => payload_len.checked_add(VORBIS_AOSP_TRAILER_LENGTH),
            None => Some(payload_len),
        }
    }
}

impl From<VorbisBufferPolicy> for FrameTransform {
    fn from(policy: VorbisBufferPolicy) -> Self {
        policy.transform()
    }
}

/// Checks that `data` looks like a raw Vorbis audio packet: non-empty, Vorbis audio packet type bit 0 (first byte
/// even), and not an Ogg page. Header packets (`0x01`/`0x03`/`0x05`) and container framing are rejected with `Invalid`.
fn validate_vorbis_audio_packet(data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return Err(MediaCodecError::corrupted(
            "Vorbis decoder expects a non-empty raw audio packet",
        ));
    }
    if data.starts_with(b"OggS") {
        return Err(MediaCodecError::invalid(
            "Vorbis decoder expects a raw Vorbis audio packet, not an Ogg page; demux Ogg outside the crate",
        ));
    }
    if data[0] & 0x01 != 0 {
        return Err(MediaCodecError::invalid(
            "Vorbis decoder expects an audio packet (packet type bit 0); header packets belong in CSD",
        ));
    }
    Ok(())
}

/// High-level synchronous `audio/vorbis` decoder.
///
/// Configured with `csd-0` = identification header and `csd-1` = setup header, PCM16 only (AOSP `C2SoftVorbisDec`
/// has no float `pcm-encoding`), sharing the owned planar-f32 PCM pipeline with the other audio decoders.
///
/// Every [`Self::queue`] appends the configured [`VorbisBufferPolicy`] trailer to the raw audio packet. The default
/// ([`VorbisBufferPolicy::AospNumPageFramesMinusOne`]) appends the native-endian `int32_t` `-1` that AOSP C2
/// expects; use [`Self::from_headers_with_policy`] / [`Self::set_policy`] for [`VorbisBufferPolicy::None`] or
/// [`VorbisBufferPolicy::Value`], or [`Self::queue_with_suffix`] / [`Self::queue_with_transform`] for arbitrary
/// custom trailer bytes. Trailer bytes are appended only to audio payloads, never to CSD or the empty EOS buffer.
///
/// Device-verified on the Moto G60s with AOSP `c2.android.vorbis.decoder` (M8): the default policy decoded the
/// test stream fully (48704 samples, 24 blocks). `None` and `Value(1)` are **not** usable on AOSP C2 there: they
/// produced truncated output (18766 and 48 samples) with a premature EOS and no NDK error. AOSP C2's trailer is
/// an implementation detail, not part of the documented MediaCodec CSD table; vendor/other decoders that do not
/// read a trailer may use `None`, and ones with another convention may use `Value`/custom suffixes.
pub struct VorbisDecoder {
    inner: AacDecoder,
    configuration: VorbisConfiguration,
    policy: VorbisBufferPolicy,
}

impl VorbisDecoder {
    /// Default buffer policy, chosen for AOSP `C2SoftVorbisDec`.
    pub const DEFAULT_BUFFER_POLICY: VorbisBufferPolicy = VorbisBufferPolicy::AospNumPageFramesMinusOne;

    /// Parses the identification and setup headers and creates/starts the decoder with the default AOSP buffer
    /// policy. Returns `Corrupted` for malformed headers and `NotImplemented` on non-Android hosts after validation.
    pub fn new(identification_header: &[u8], setup_header: &[u8]) -> Result<Self> {
        Self::from_headers(identification_header, setup_header)
    }

    /// Same as [`Self::new`]: parses the identification (`csd-0`) and setup (`csd-1`) headers and uses
    /// [`VorbisBufferPolicy::AospNumPageFramesMinusOne`].
    pub fn from_headers(identification_header: &[u8], setup_header: &[u8]) -> Result<Self> {
        Self::from_headers_with_policy(
            identification_header,
            setup_header,
            Self::DEFAULT_BUFFER_POLICY,
        )
    }

    /// Like [`Self::from_headers`], with an explicit buffer policy (`None`, `Value(n)` or the AOSP default).
    pub fn from_headers_with_policy(
        identification_header: &[u8],
        setup_header: &[u8],
        policy: VorbisBufferPolicy,
    ) -> Result<Self> {
        let configuration = VorbisConfiguration::from_headers(identification_header, setup_header)?;
        Self::from_configuration(configuration, policy)
    }

    /// Creates the decoder from an already validated [`VorbisConfiguration`].
    pub fn from_configuration(configuration: VorbisConfiguration, policy: VorbisBufferPolicy) -> Result<Self> {
        let identification = &configuration.identification;
        let container_sample_spec = AudioSampleSpec::new(identification.sample_rate, identification.channel_count)?;
        let inner = AacDecoder::new_with_codec_specific_data_buffers_pcm16(
            MIME_VORBIS,
            container_sample_spec,
            &[configuration.csd_0(), configuration.csd_1()],
        )?;
        let mut decoder = Self {
            inner,
            configuration,
            policy,
        };
        decoder.inner.set_frame_transform(policy.transform());
        Ok(decoder)
    }

    /// The validated identification/setup headers (`csd-0`/`csd-1`) of the active stream.
    pub const fn configuration(&self) -> &VorbisConfiguration {
        &self.configuration
    }

    pub const fn identification_header(&self) -> &VorbisIdentificationHeader {
        &self.configuration.identification
    }

    pub const fn setup_header(&self) -> &VorbisSetupHeader {
        &self.configuration.setup
    }

    /// The active trailer policy.
    pub const fn policy(&self) -> VorbisBufferPolicy {
        self.policy
    }

    /// Changes the trailer policy for subsequent [`Self::queue`] calls. It does not touch CSD or already queued
    /// input. Use this to disable the AOSP trailer (`None`) or set a specific `numPageFrames` (`Value(n)`).
    pub fn set_policy(&mut self, policy: VorbisBufferPolicy) {
        self.policy = policy;
        self.inner.set_frame_transform(policy.transform());
    }

    /// Output format reported by the codec once its first output buffer is collected.
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.inner.output_sample_spec()
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.inner.container_sample_spec()
    }

    /// Whether float PCM was requested from the codec. Always `false`: AOSP Vorbis is PCM16-only.
    pub const fn requested_float_samples(&self) -> bool {
        self.inner.requested_float_samples()
    }

    pub const fn is_drained(&self) -> bool {
        self.inner.is_drained()
    }

    /// Queues one raw Vorbis audio packet (an Ogg packet payload or container equivalent, no Ogg page framing) with
    /// its presentation timestamp in microseconds. The active [`VorbisBufferPolicy`] trailer is appended before the
    /// buffer is submitted; the packet passed by the caller is not modified.
    pub fn queue(&mut self, packet: &[u8], pts_us: i64) -> Result<()> {
        validate_vorbis_audio_packet(packet)?;
        self.inner.queue(packet, pts_us)
    }

    /// Queues one raw Vorbis audio packet with an explicit trailer for this call only. The explicit `suffix`
    /// replaces (does not add to) the configured [`VorbisBufferPolicy`]; `&[]` queues the raw packet.
    pub fn queue_with_suffix(&mut self, packet: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        validate_vorbis_audio_packet(packet)?;
        self.inner.queue_with_suffix(packet, pts_us, suffix)
    }

    /// Queues one raw Vorbis audio packet through an arbitrary [`FrameTransform`] for this call only; it replaces the
    /// configured policy trailer for this packet.
    pub fn queue_with_transform(
        &mut self,
        packet: &[u8],
        pts_us: i64,
        transform: &FrameTransform,
    ) -> Result<()> {
        validate_vorbis_audio_packet(packet)?;
        self.inner.queue_with_transform(packet, pts_us, transform)
    }

    /// Signals end of stream; EOS is queued on the next [`Self::drain`] as an empty buffer without any trailer.
    pub fn signal_end_of_stream(&mut self) {
        self.inner.signal_end_of_stream();
    }

    /// Drains decoded PCM blocks.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        self.inner.drain()
    }

    /// Flushes the platform codec and drops queued PCM/timestamps; `csd-0`/`csd-1` are queued again as codec-config
    /// input before the next packet.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    /// Stops the codec explicitly and returns the NDK status.
    pub fn release(self) -> Result<()> {
        self.inner.release()
    }

    /// Replaces the identification/setup headers for a mid-stream configuration change. An identical configuration is
    /// a no-op; a changed sample rate, channel count or CSD recreates the codec and discards queued PCM/timestamps.
    /// The active buffer policy is kept.
    pub fn reconfigure(&mut self, identification_header: &[u8], setup_header: &[u8]) -> Result<()> {
        let configuration = VorbisConfiguration::from_headers(identification_header, setup_header)?;
        if configuration == self.configuration {
            return Ok(());
        }
        let container_sample_spec = AudioSampleSpec::new(
            configuration.identification.sample_rate,
            configuration.identification.channel_count,
        )?;
        let replacement = vec![
            configuration.identification.csd_0().to_vec(),
            configuration.setup.csd_1().to_vec(),
        ];
        self.inner.reconfigure_prepared(container_sample_spec, replacement)?;
        self.configuration = configuration;
        Ok(())
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use crate::audio_formats::AudioCodec;
    use crate::error::ErrorCategory;
    use crate::ffi::decoder_is_available;
    use crate::format_spec::{FormatRecorder, FormatValue};

    fn identification_header(
        sample_rate: u32,
        channels: u8,
        block_size_0_exponent: u8,
        block_size_1_exponent: u8,
    ) -> [u8; VORBIS_IDENTIFICATION_HEADER_LENGTH] {
        let mut header = [0u8; VORBIS_IDENTIFICATION_HEADER_LENGTH];
        header[0] = VORBIS_IDENTIFICATION_PACKET_TYPE;
        header[1..7].copy_from_slice(VORBIS_MAGIC);
        header[7..11].copy_from_slice(&0u32.to_le_bytes());
        header[11] = channels;
        header[12..16].copy_from_slice(&sample_rate.to_le_bytes());
        header[16..20].copy_from_slice(&(-1i32).to_le_bytes());
        header[20..24].copy_from_slice(&128_000i32.to_le_bytes());
        header[24..28].copy_from_slice(&(-1i32).to_le_bytes());
        header[28] = (block_size_1_exponent << 4) | block_size_0_exponent;
        header[29] = 0x01;
        header
    }

    fn setup_header(payload: &[u8]) -> Vec<u8> {
        let mut header = Vec::with_capacity(7 + payload.len());
        header.push(VORBIS_SETUP_PACKET_TYPE);
        header.extend_from_slice(VORBIS_MAGIC);
        header.extend_from_slice(payload);
        header
    }

    fn comment_header(vendor: &str, comments: &[&str]) -> Vec<u8> {
        let mut header = Vec::new();
        header.push(VORBIS_COMMENT_PACKET_TYPE);
        header.extend_from_slice(VORBIS_MAGIC);
        header.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        header.extend_from_slice(vendor.as_bytes());
        header.extend_from_slice(&(comments.len() as u32).to_le_bytes());
        for comment in comments {
            header.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            header.extend_from_slice(comment.as_bytes());
        }
        header.push(0x01);
        header
    }

    #[test]
    fn vorbis_identification_header_parses_fields_and_keeps_canonical_csd0() {
        let mut raw = identification_header(44_100, 2, 8, 11);
        raw[16..20].copy_from_slice(&320_000i32.to_le_bytes());
        raw[20..24].copy_from_slice(&128_000i32.to_le_bytes());
        raw[24..28].copy_from_slice(&64_000i32.to_le_bytes());
        let header = parse_vorbis_identification_header(&raw).expect("valid identification header");
        assert_eq!(header.version, 0);
        assert_eq!(header.channel_count, 2);
        assert_eq!(header.sample_rate, 44_100);
        assert_eq!(header.bitrate_maximum, 320_000);
        assert_eq!(header.bitrate_nominal, 128_000);
        assert_eq!(header.bitrate_minimum, 64_000);
        assert_eq!(header.block_size_0, 256);
        assert_eq!(header.block_size_1, 2048);
        assert_eq!(header.csd_0().len(), 30);
        assert_eq!(header.csd_0(), &raw[..]);
        assert_eq!(header.to_header_bytes(), raw);
        assert_eq!(header.nominal_bitrate(), Some(128_000));
        assert_eq!(&header.csd_0()[..7], &[0x01, b'v', b'o', b'r', b'b', b'i', b's']);

        // Extreme valid blocksizes: both 64 and both 8192; channels up to 255; a 96 kHz stream.
        for (rate, channels, block0, block1) in [(8_000, 1, 6, 6), (96_000, 8, 13, 13), (192_000, 255, 6, 13)] {
            let raw = identification_header(rate, channels, block0, block1);
            let header = parse_vorbis_identification_header(&raw).expect("boundary header");
            assert_eq!(header.sample_rate, rate);
            assert_eq!(header.channel_count, channels);
            assert_eq!(header.block_size_0, 1u16 << block0);
            assert_eq!(header.block_size_1, 1u16 << block1);
        }

        // Trailing bytes after the 30-byte header are ignored and do not become part of csd-0.
        let mut with_trailing = raw.to_vec();
        with_trailing.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let header = parse_vorbis_identification_header(&with_trailing).expect("trailing bytes tolerated");
        assert_eq!(header.csd_0(), &raw[..]);
        assert_eq!(header.csd_0().len(), 30);
    }

    #[test]
    fn vorbis_identification_header_rejects_bad_magic_version_framing_and_truncation() {
        let valid = identification_header(48_000, 2, 8, 11);
        let category = |data: &[u8]| parse_vorbis_identification_header(data).unwrap_err().category();

        // Every truncation below 30 bytes (including an empty input) is Corrupted.
        for length in 0..VORBIS_IDENTIFICATION_HEADER_LENGTH {
            assert_eq!(category(&valid[..length]), ErrorCategory::Corrupted, "length {length}");
        }
        let mut bad_type = valid;
        bad_type[0] = VORBIS_SETUP_PACKET_TYPE;
        assert_eq!(category(&bad_type), ErrorCategory::Corrupted);
        let mut bad_magic = valid;
        bad_magic[1] = b'V';
        assert_eq!(category(&bad_magic), ErrorCategory::Corrupted);
        let mut bad_magic_last = valid;
        bad_magic_last[6] = b'S';
        assert_eq!(category(&bad_magic_last), ErrorCategory::Corrupted);
        let mut wrong_version = valid;
        wrong_version[7] = 1;
        assert_eq!(category(&wrong_version), ErrorCategory::Corrupted);
        let mut wrong_version_high = valid;
        wrong_version_high[10] = 0x80;
        assert_eq!(category(&wrong_version_high), ErrorCategory::Corrupted);
        let mut framing_zero = valid;
        framing_zero[29] = 0x00;
        assert_eq!(category(&framing_zero), ErrorCategory::Corrupted);
        let mut framing_high_bits_only = valid;
        framing_high_bits_only[29] = 0xFE;
        assert_eq!(category(&framing_high_bits_only), ErrorCategory::Corrupted);
        // Other bits in the framing byte are not inspected (libvorbis reads only the single flag bit).
        let mut framing_with_extra_bits = valid;
        framing_with_extra_bits[29] = 0x81;
        assert!(parse_vorbis_identification_header(&framing_with_extra_bits).is_ok());
        // An Ogg page is not an identification header.
        assert_eq!(category(b"OggS\x00\x02\x00\x00"), ErrorCategory::Corrupted);
    }

    #[test]
    fn vorbis_identification_header_rejects_invalid_channels_rate_and_block_sizes() {
        let category = |data: &[u8]| parse_vorbis_identification_header(data).unwrap_err().category();
        let mut zero_channels = identification_header(48_000, 0, 8, 11);
        assert_eq!(category(&zero_channels), ErrorCategory::Corrupted);
        let zero_rate = identification_header(0, 2, 8, 11);
        assert_eq!(category(&zero_rate), ErrorCategory::Corrupted);
        let mut huge_rate = identification_header(48_000, 2, 8, 11);
        huge_rate[12..16].copy_from_slice(&(u32::MAX).to_le_bytes());
        assert_eq!(category(&huge_rate), ErrorCategory::Corrupted);
        for (block0, block1) in [(5, 11), (8, 5), (8, 14), (14, 14), (15, 8), (0, 0), (7, 15)] {
            let raw = identification_header(48_000, 2, block0, block1);
            assert_eq!(category(&raw), ErrorCategory::Corrupted, "{block0}/{block1}");
        }
        // blocksize_0 == blocksize_1 is valid in the bitstream header parser.
        assert!(parse_vorbis_identification_header(&identification_header(48_000, 2, 9, 9)).is_ok());
        zero_channels[11] = 1;
        assert!(parse_vorbis_identification_header(&zero_channels).is_ok());
    }

    #[test]
    fn vorbis_setup_header_validates_magic_and_minimum_size_only() {
        let valid = setup_header(&[0x00]);
        assert_eq!(valid.len(), VORBIS_SETUP_HEADER_MIN_LENGTH);
        let setup = parse_vorbis_setup_header(&valid).expect("minimal setup header");
        assert_eq!(setup.csd_1(), &valid[..]);
        assert_eq!(setup.as_bytes(), &valid[..]);
        assert_eq!(setup.len(), 8);
        assert!(!setup.is_empty());
        assert_eq!(setup.codebook_count(), 1);

        let longer = setup_header(&[0x2A, 0x00, 0x00, 0x42, 0x99, 0x01]);
        let setup = parse_vorbis_setup_header(&longer).expect("opaque setup body");
        assert_eq!(setup.csd_1(), &longer[..]);
        assert_eq!(setup.codebook_count(), 0x2A + 1);
        assert_eq!(setup.csd_1().len(), longer.len());

        let category = |data: &[u8]| parse_vorbis_setup_header(data).unwrap_err().category();
        for length in 0..VORBIS_SETUP_HEADER_MIN_LENGTH {
            assert_eq!(category(&valid[..length]), ErrorCategory::Corrupted, "length {length}");
        }
        let mut bad_type = valid.clone();
        bad_type[0] = VORBIS_IDENTIFICATION_PACKET_TYPE;
        assert_eq!(category(&bad_type), ErrorCategory::Corrupted);
        let mut comment_type = valid.clone();
        comment_type[0] = VORBIS_COMMENT_PACKET_TYPE;
        assert_eq!(category(&comment_type), ErrorCategory::Corrupted);
        let mut bad_magic = valid.clone();
        bad_magic[3] = b'x';
        assert_eq!(category(&bad_magic), ErrorCategory::Corrupted);

        // Only minimal validation is performed: a right-magic, non-empty but semantically garbage setup body is
        // passed through verbatim. Documented limit: libvorbis in the platform decoder checks the real syntax.
        let garbage = setup_header(&[0xFF, 0xFF, 0xFF]);
        let setup = parse_vorbis_setup_header(&garbage).expect("minimal validation accepts opaque body");
        assert_eq!(setup.csd_1(), &garbage[..]);
    }

    #[test]
    fn vorbis_comment_header_parses_and_is_never_codec_specific_data() {
        let raw = comment_header("TenLux test encoder", &["TITLE=Hello", "ARTIST=Тест", "EMPTY="]);
        let comment = parse_vorbis_comment_header(&raw).expect("valid comment header");
        assert_eq!(comment.vendor, "TenLux test encoder");
        assert_eq!(comment.comments, vec!["TITLE=Hello", "ARTIST=Тест", "EMPTY="]);

        let empty = comment_header("", &[]);
        let comment = parse_vorbis_comment_header(&empty).expect("empty comment list");
        assert_eq!(comment.vendor, "");
        assert!(comment.comments.is_empty());

        // The comment header does not pass as setup or identification.
        assert_eq!(
            parse_vorbis_setup_header(&raw).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            parse_vorbis_identification_header(&raw).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        let category = |data: &[u8]| parse_vorbis_comment_header(data).unwrap_err().category();
        for length in 0..raw.len() - 1 {
            assert_eq!(category(&raw[..length]), ErrorCategory::Corrupted, "length {length}");
        }
        let mut no_framing = raw.clone();
        *no_framing.last_mut().unwrap() = 0x00;
        assert_eq!(category(&no_framing), ErrorCategory::Corrupted);
        let mut bad_type = raw.clone();
        bad_type[0] = VORBIS_SETUP_PACKET_TYPE;
        assert_eq!(category(&bad_type), ErrorCategory::Corrupted);
        let mut bad_utf8 = comment_header("ok", &["ok"]);
        // Replace the final 'k' of the comment with an invalid UTF-8 byte.
        let last_comment_end = bad_utf8.len() - 2;
        bad_utf8[last_comment_end] = 0xFF;
        assert_eq!(category(&bad_utf8), ErrorCategory::Corrupted);
        let mut huge_count = comment_header("ok", &[]);
        huge_count[7 + 4 + "ok".len()..7 + 4 + "ok".len() + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(category(&huge_count), ErrorCategory::Corrupted);
        // Trailing bytes after the framing byte are ignored.
        let mut with_trailing = raw.clone();
        with_trailing.extend_from_slice(&[0xEE, 0xFF]);
        assert_eq!(parse_vorbis_comment_header(&with_trailing).unwrap(), comment_header_result(&raw));
    }

    fn comment_header_result(raw: &[u8]) -> VorbisCommentHeader {
        parse_vorbis_comment_header(raw).expect("known-good comment header")
    }

    #[test]
    fn vorbis_configuration_builds_two_csd_buffers_and_the_format_description() {
        let identification = identification_header(44_100, 2, 8, 11);
        let setup = setup_header(&[0x01, 0x02, 0x03, 0x04]);
        let comment = comment_header("vendor", &["TITLE=x"]);
        let configuration = parse_vorbis_headers(&identification, &setup).expect("valid headers");
        assert_eq!(configuration.csd_0(), &identification[..]);
        assert_eq!(configuration.csd_1(), &setup[..]);
        assert_eq!(configuration.sample_rate(), 44_100);
        assert_eq!(configuration.channel_count(), 2);
        assert!(!configuration.csd_0().starts_with(&comment[..7]));

        let spec = vorbis_media_format_description(&configuration);
        assert_eq!(spec.mime, MIME_VORBIS);
        assert_eq!(spec.mime, "audio/vorbis");
        assert_eq!(spec.sample_rate, 44_100);
        assert_eq!(spec.channel_count, 2);
        assert_eq!(spec.csd_0, identification.to_vec());
        assert_eq!(spec.csd_0.len(), VORBIS_IDENTIFICATION_HEADER_LENGTH);
        assert_eq!(spec.csd_1, setup);
        assert_eq!(spec.csd_1.len(), 11);
        assert_eq!(spec.pcm_encoding, None);
        assert_eq!(VorbisConfiguration::from_headers(&identification, &setup).unwrap(), configuration);

        // The generic extensible spec carries exactly the two CSD buffers in csd-0/csd-1 order and no comment.
        let generic = AudioFormatSpec::from(&spec);
        assert_eq!(generic.mime, "audio/vorbis");
        assert_eq!(generic.csd.len(), 2);
        assert_eq!(generic.csd[0], identification.to_vec());
        assert_eq!(generic.csd[1], setup);
        assert_eq!(generic.pcm_encoding, None);
        let plan = generic.plan().expect("valid Vorbis audio spec");
        assert_eq!(plan.csd(0), Some(identification.as_slice()));
        assert_eq!(plan.csd(1), Some(setup.as_slice()));
        assert_eq!(plan.csd(2), None);
        let mut recorder = FormatRecorder::new();
        generic.write_to(&mut recorder).expect("recorder");
        assert_eq!(recorder.mime(), Some("audio/vorbis"));
        assert_eq!(recorder.int32("sample-rate"), Some(44_100));
        assert_eq!(recorder.int32("channel-count"), Some(2));
        assert_eq!(recorder.int32("pcm-encoding"), None);
        assert_eq!(recorder.csd(0), Some(identification.as_slice()));
        assert_eq!(recorder.csd(1), Some(setup.as_slice()));
        // A caller can override the CSD with arbitrary data through the extensible API.
        let custom = AudioFormatSpec::new("audio/vorbis", 48_000, 6)
            .with_csd(vec![0x01, 0xAA, 0xBB])
            .with_csd(vec![0x05, 0xCC])
            .with_csd(vec![0x99; 77])
            .with_extra("bitrate", FormatValue::Int32(128_000));
        let plan = custom.plan().expect("custom spec");
        assert_eq!(plan.csd(0), Some(&[0x01, 0xAA, 0xBB][..]));
        assert_eq!(plan.csd(1), Some(&[0x05, 0xCC][..]));
        assert_eq!(plan.csd(2), Some(&[0x99; 77][..]));
        assert_eq!(plan.csd(3), None);

        // On a host the real NDK Format cannot be created: the failure is only at the NDK boundary.
        let error = vorbis_media_format(&configuration).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn vorbis_buffer_policy_appends_the_native_endian_num_page_frames() {
        let payload = [0x02, 0x10, 0x00, 0xAA, 0xBB, 0xCC];
        assert_eq!(VorbisDecoder::DEFAULT_BUFFER_POLICY, VorbisBufferPolicy::AospNumPageFramesMinusOne);
        assert_eq!(VorbisBufferPolicy::default(), VorbisBufferPolicy::AospNumPageFramesMinusOne);

        let aosp = VorbisBufferPolicy::AospNumPageFramesMinusOne;
        assert_eq!(aosp.trailer_frame_count(), Some(-1));
        assert_eq!(aosp.suffix(), Some([0xFF, 0xFF, 0xFF, 0xFF]));
        assert_eq!(aosp.suffix_bytes(), vec![0xFF, 0xFF, 0xFF, 0xFF]);
        let queued = aosp.apply(&payload);
        assert_eq!(queued.len(), payload.len() + VORBIS_AOSP_TRAILER_LENGTH);
        assert_eq!(&queued[..payload.len()], &payload[..]);
        assert_eq!(&queued[payload.len()..], &[0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(i32::from_ne_bytes(queued[payload.len()..].try_into().unwrap()), -1);
        assert_eq!(aosp.transformed_len(payload.len()), Some(10));
        assert_eq!(payload, [0x02, 0x10, 0x00, 0xAA, 0xBB, 0xCC], "caller payload untouched");

        // The generic transform produces the same bytes as the policy helper.
        let transform = aosp.transform();
        assert_eq!(transform.apply(&payload), queued);
        assert_eq!(FrameTransform::from(aosp).apply(&payload), queued);
        assert_eq!(BufferSuffix::new([0xFFu8; 4]).append_to(&payload), queued);

        // None: raw packet, no trailer.
        let none = VorbisBufferPolicy::None;
        assert_eq!(none.trailer_frame_count(), None);
        assert_eq!(none.suffix(), None);
        assert!(none.suffix_bytes().is_empty());
        assert_eq!(none.apply(&payload), payload.to_vec());
        assert_eq!(none.transformed_len(payload.len()), Some(payload.len()));
        assert!(none.transform().is_identity());

        // Value(n): native-endian int32 (positive, zero and negative values are written verbatim).
        for value in [0i32, 1, 7, 1024, -2, i32::MAX, i32::MIN] {
            let policy = VorbisBufferPolicy::Value(value);
            assert_eq!(policy.trailer_frame_count(), Some(value));
            assert_eq!(policy.suffix(), Some(value.to_ne_bytes()));
            let queued = policy.apply(&payload);
            assert_eq!(queued.len(), payload.len() + 4);
            assert_eq!(&queued[..payload.len()], &payload[..]);
            assert_eq!(i32::from_ne_bytes(queued[payload.len()..].try_into().unwrap()), value);
            assert_eq!(&queued[payload.len()..], &value.to_ne_bytes());
            assert_eq!(policy.transformed_len(payload.len()), Some(payload.len() + 4));
            assert_eq!(policy.transformed_len(usize::MAX), None);
            #[cfg(target_endian = "little")]
            assert_eq!(&queued[payload.len()..], &value.to_le_bytes());
        }
        #[cfg(target_endian = "little")]
        {
            // Exact bytes for the AOSP default and a concrete value on every Android ABI this crate targets.
            assert_eq!(aosp.apply(&payload)[payload.len()..], [0xFF, 0xFF, 0xFF, 0xFF]);
            assert_eq!(VorbisBufferPolicy::Value(7).apply(&payload)[payload.len()..], [7, 0, 0, 0]);
            assert_eq!(VorbisBufferPolicy::Value(0x0102_0304).apply(&payload)[payload.len()..], [4, 3, 2, 1]);
            assert_eq!(VorbisBufferPolicy::Value(-2).apply(&payload)[payload.len()..], [0xFE, 0xFF, 0xFF, 0xFF]);
        }
        // Empty payload + trailer is exactly the four trailer bytes.
        assert_eq!(aosp.apply(&[]), vec![0xFF; 4]);
        assert_eq!(VorbisBufferPolicy::Value(3).apply(&[]), 3i32.to_ne_bytes().to_vec());
    }

    #[test]
    fn vorbis_decoder_validates_headers_and_packets_before_host_ndk_boundary() {
        let identification = identification_header(48_000, 2, 8, 11);
        let setup = setup_header(&[0x00]);
        // Valid headers: the only failure on a host is the NDK boundary (NotImplemented).
        let error = match VorbisDecoder::new(&identification, &setup) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
        for policy in [
            VorbisBufferPolicy::AospNumPageFramesMinusOne,
            VorbisBufferPolicy::None,
            VorbisBufferPolicy::Value(3),
        ] {
            let error = match VorbisDecoder::from_headers_with_policy(&identification, &setup, policy) {
                Ok(_) => panic!("host must not create an Android codec"),
                Err(error) => error,
            };
            assert_eq!(error.category(), ErrorCategory::NotImplemented);
        }
        let configuration = parse_vorbis_headers(&identification, &setup).unwrap();
        let error = match VorbisDecoder::from_configuration(configuration, VorbisBufferPolicy::None) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);

        // Malformed identification or setup headers fail before any NDK call.
        let error = match VorbisDecoder::new(&identification[..20], &setup) {
            Ok(_) => panic!("truncated identification header must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        let error = match VorbisDecoder::from_headers(&identification, &setup[..4]) {
            Ok(_) => panic!("truncated setup header must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        let error = match VorbisDecoder::from_headers_with_policy(&identification, &comment_header("v", &[]), VorbisBufferPolicy::None) {
            Ok(_) => panic!("a comment header is not a setup header"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::Corrupted);

        // Packet validation helper: raw audio packets pass; Ogg pages, headers and empty buffers are rejected.
        assert!(validate_vorbis_audio_packet(&[0x00]).is_ok());
        assert!(validate_vorbis_audio_packet(&[0x02, 0x10, 0x00]).is_ok());
        assert_eq!(
            validate_vorbis_audio_packet(&[]).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        assert_eq!(
            validate_vorbis_audio_packet(b"OggS\x00\x02\x00\x00").unwrap_err().category(),
            ErrorCategory::Invalid
        );
        assert_eq!(
            validate_vorbis_audio_packet(&identification).unwrap_err().category(),
            ErrorCategory::Invalid
        );
        assert_eq!(
            validate_vorbis_audio_packet(&setup).unwrap_err().category(),
            ErrorCategory::Invalid
        );
    }

    #[test]
    fn vorbis_audio_codec_mime_roundtrip_and_host_availability_gate() {
        assert_eq!(AudioCodec::Vorbis.mime(), "audio/vorbis");
        assert_eq!(AudioCodec::from_mime("audio/vorbis"), Some(AudioCodec::Vorbis));
        assert!(AudioCodec::ALL.contains(&AudioCodec::Vorbis));
        assert_eq!(AudioCodec::ALL.len(), 7);
        // Existing MIME mappings are unchanged.
        for codec in [
            AudioCodec::Aac,
            AudioCodec::Opus,
            AudioCodec::Flac,
            AudioCodec::Mp3,
            AudioCodec::AmrNb,
            AudioCodec::AmrWb,
        ] {
            assert_eq!(AudioCodec::from_mime(codec.mime()), Some(codec));
        }
        // On a host there is no platform decoder; negative probes are not cached.
        assert!(!decoder_is_available("audio/vorbis"));
        assert!(!AudioCodec::Vorbis.is_available());
        crate::ffi::clear_decoder_availability_cache();
        assert!(!AudioCodec::Vorbis.is_available());
    }
}
