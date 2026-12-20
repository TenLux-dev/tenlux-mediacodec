/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! `tenlux-mediacodec` is an engine-agnostic Rust layer over Android's synchronous NDK MediaCodec ByteBuffer API.
//!
//! It provides:
//!
//! * [`video_decoder::VideoDecoder`] — H.264, H.265, lazily configured VP8/VP9 and H.263, AV1 and MPEG-4 Part 2
//!   decoding into owned planar I420 frames;
//! * [`audio_decoder::AacDecoder`] — AAC (LC/SBR/PS as supported by the platform) into owned planar f32 blocks;
//! * [`audio_decoder::OpusDecoder`] — `audio/opus` raw packets with the three Opus CSD buffers (`csd-0` =
//!   `OpusHead`, `csd-1` = codec delay in ns, `csd-2` = seek pre-roll in ns);
//! * [`audio_formats`] — FLAC (`audio/flac`, canonical 42-byte `fLaC` + STREAMINFO `csd-0`), MP3 (`audio/mpeg`,
//!   CSD-less MPEG audio frames) and AMR-NB/AMR-WB (`audio/3gpp`, `audio/amr-wb`, CSD-less storage-format frames),
//!   with host-testable parsers, `MediaFormat` descriptions, [`audio_formats::AudioCodec`] and high-level decoders;
//! * [`vorbis`] — `audio/vorbis`: identification (`csd-0`) and setup (`csd-1`) header parsers, comment-header
//!   parser (never CSD), `MediaFormat` description and [`vorbis::VorbisDecoder`] with a configurable AOSP C2
//!   `numPageFrames` buffer trailer policy;
//! * [`format_spec`] — the extensible low-level API: [`format_spec::AudioFormatSpec`] /
//!   [`format_spec::VideoFormatSpec`] with arbitrary `csd-0..csd-N` buffers and extra `MediaFormat` fields, plus
//!   [`format_spec::BufferSuffix`] / [`format_spec::FrameTransform`] trailers for audio and video payload buffers;
//! * [`video_config`] — self-contained H.264/H.265 configuration-record, VP8/VP9 keyframe-header, H.263 picture
//!   header, MPEG-4 Part 2 ESDS/VOL and AV1 `av1C`/Sequence Header OBU parsers that build the CSD buffers
//!   `MediaFormat` expects (H.263 has no CSD; MPEG-4 `csd-0` is the ESDS `DecoderSpecificInfo`, not the whole
//!   `esds` box; AV1 `csd-1` is the `configOBUs` bytes verbatim and supplies the coded size);
//! * [`video_pixels`] — crop/stride/slice-height and vendor color-format aware I420 conversion;
//! * [`audio_pcm`] — PCM timeline tracking and interleaved 16-bit/float to planar f32 conversion;
//! * [`ffi`] — RAII over raw NDK handles, buffer guards and status checks.
//!
//! The crate has no dependency on Ladybird or any other media engine. The only external dependency is `ndk-sys`
//! and it is pulled in only when compiling for Android. On other targets the same API exists but codec constructors
//! return [`ErrorCategory::NotImplemented`]; the pure parsers and converters remain fully usable and unit-tested.
//!
//! # Status
//!
//! Alpha. The host-testable core and the Android-compiled NDK paths are present. `0.5.0-alpha.1` was exercised on
//! a Moto G60s (M8 device run: 10 of 11 requested codecs decoded real streams; high-level AV1 failed on a 0x0
//! configure). AV1 now derives dimensions from a Sequence Header OBU in `configOBUs` or takes explicit dimensions
//! and never sends 0x0; `0.5.0-alpha.2` was re-run on the same Moto for AV1: both high-level paths decoded 10/10
//! frames at 320x240 through `c2.android.av1-dav1d.decoder`. See `README.md` for the precise supported subset and
//! limitations.

pub mod audio_decoder;
pub mod audio_formats;
pub mod audio_pcm;
pub mod bit_reader;
pub mod error;
pub mod ffi;
pub mod format_spec;
pub mod video_config;
pub mod video_decoder;
pub mod video_pixels;
pub mod vorbis;

pub use audio_decoder::{
    AacDecoder, AudioDecoder, OPUS_SAMPLE_RATE, OPUS_SEEK_PREROLL_NS, OpusChannelMapping, OpusDecoder, OpusHead,
    OpusMediaFormatSpec, opus_codec_delay_ns, opus_media_format, opus_media_format_description, parse_opus_head,
};
pub use audio_formats::{
    AmrDecoder, AmrFrameHeader, AmrMediaFormatSpec, AmrVariant, AudioCodec, FLAC_CSD_LENGTH,
    FLAC_METADATA_BLOCK_STREAMINFO, FLAC_STREAMINFO_LENGTH, FlacConfiguration, FlacDecoder, FlacMediaFormatSpec,
    FlacStreamInfo, MIME_AMR_NB, MIME_AMR_WB, MIME_FLAC, MIME_MP3, MIME_VORBIS, Mp3Decoder,
    Mp3FrameHeader, Mp3MediaFormatSpec, MpegAudioLayer, MpegAudioVersion, amr_frame_size,
    amr_media_format, amr_media_format_description, flac_frame_has_sync, flac_media_format,
    flac_media_format_description, mp3_frame_header, mp3_media_format, mp3_media_format_description,
    parse_amr_frame, parse_flac_codec_private, parse_flac_configuration, parse_flac_stream_info, parse_mp3_frame,
};
pub use audio_pcm::{
    AudioSampleSpec, AudioTimeline, ENCODING_PCM_16BIT, ENCODING_PCM_FLOAT, PcmBlock, PcmBuffer, PcmEncoding,
};
pub use error::{ErrorCategory, MediaCodecError, Result};
pub use ffi::{clear_decoder_availability_cache, decoder_is_available};
pub use format_spec::{
    AudioFormatSpec, BufferSuffix, FormatPlan, FormatRecorder, FormatSink, FormatValue, FrameTransform, VideoFormatSpec,
    csd_key,
};
pub use video_config::{
    Av1CodecConfiguration, Av1SequenceHeader, CodingIndependentCodePoints, ColorMetadata, H263PictureHeader,
    H263PictureType, H263SourceFormat, Mpeg4VolHeader, Size, VideoCodec, VideoConfig,
    av1_configuration_from_codec_configuration, av1_sequence_header_from_obus, frame_nal_units,
    h263_configuration_from_picture_header, h263_picture_header, h263_starts_with_picture_start_code,
    mpeg4_configuration_from_codec_private, mpeg4_configuration_from_esds, parse_av1_codec_configuration,
    parse_av1_configuration, parse_av1_sequence_header, parse_esds_decoder_specific_info, parse_h264_configuration,
    parse_h265_configuration, parse_mpeg4_configuration, parse_mpeg4_vol, parse_video_configuration,
    vp8_configuration_from_keyframe, vp9_configuration_from_keyframe,
};
pub use video_decoder::{DecodedVideoFrame, QueueOutcome, VideoDecoder, video_configure_plan};
pub use video_pixels::{I420PlaneLayout, OutputColorFormat, OutputLayout, copy_output_to_i420};
pub use vorbis::{
    VORBIS_AOSP_TRAILER_LENGTH, VORBIS_IDENTIFICATION_HEADER_LENGTH, VORBIS_SETUP_HEADER_MIN_LENGTH,
    VorbisBufferPolicy, VorbisCommentHeader, VorbisConfiguration, VorbisDecoder, VorbisIdentificationHeader,
    VorbisMediaFormatSpec, VorbisSetupHeader, parse_vorbis_comment_header, parse_vorbis_headers,
    parse_vorbis_identification_header, parse_vorbis_setup_header, vorbis_media_format,
    vorbis_media_format_description,
};

pub const MIME_AVC: &str = video_config::MIME_AVC;
pub const MIME_HEVC: &str = video_config::MIME_HEVC;
pub const MIME_VP9: &str = video_config::MIME_VP9;
pub const MIME_AV1: &str = video_config::MIME_AV1;
pub const MIME_VP8: &str = video_config::MIME_VP8;
pub const MIME_H263: &str = video_config::MIME_H263;
pub const MIME_MPEG4: &str = video_config::MIME_MPEG4;
pub const MIME_AAC: &str = video_config::MIME_AAC;
pub const MIME_OPUS: &str = audio_decoder::MIME_OPUS;

/// Version of this crate from Cargo, useful in diagnostics without a separate build script.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
