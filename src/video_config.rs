/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Preparation of the configuration expected by an Android MediaCodec video decoder.
//!
//! H.264 and H.265 arrive either as an ISO-BMFF configuration record or as Annex-B parameter sets and are converted
//! to the Annex-B CSD buffers `MediaFormat` accepts. VP8 and VP9 have no parameter sets, so their layout is taken
//! lazily from the first keyframe (for VP8 the keyframe header carries the coded width and height). H.263 has no
//! CSD either: its baseline (and H.263+ custom-format) picture header states the picture size, so the decoder is
//! configured lazily from the first intra picture. MPEG-4 Part 2 takes its `csd-0` from the ESDS
//! `DecoderSpecificInfo` (VOS/VOL bytes) and reads the width/height from a rectangular VOL header when one is
//! present. The parsers are intentionally self-contained and use only the standard library.

use crate::bit_reader::{BitReader, RbspBitReader};
use crate::error::{ErrorCategory, MediaCodecError, Result};

pub const MIME_AVC: &str = "video/avc";
pub const MIME_HEVC: &str = "video/hevc";
pub const MIME_VP9: &str = "video/x-vnd.on2.vp9";
pub const MIME_AV1: &str = "video/av01";
pub const MIME_VP8: &str = "video/x-vnd.on2.vp8";
pub const MIME_AAC: &str = "audio/mp4a-latm";
pub const MIME_H263: &str = "video/3gpp";
pub const MIME_MPEG4: &str = "video/mp4v-es";

const ANNEX_B_START_CODE: [u8; 4] = [0, 0, 0, 1];
const MAXIMUM_REORDER_FRAME_COUNT: u8 = 16;

/// The video codecs understood by this crate. A host adapter maps its own codec identifiers onto this small enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    Vp9,
    Vp8,
    Av1,
    H263,
    Mpeg4,
}

impl VideoCodec {
    pub const fn mime(self) -> &'static str {
        match self {
            Self::H264 => MIME_AVC,
            Self::H265 => MIME_HEVC,
            Self::Vp9 => MIME_VP9,
            Self::Vp8 => MIME_VP8,
            Self::Av1 => MIME_AV1,
            Self::H263 => MIME_H263,
            Self::Mpeg4 => MIME_MPEG4,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    width: u32,
    height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }
}

/// Raw H.273 code points. `2` means unspecified, matching the defaults used by the container formats. Keeping raw
/// numbers makes conversion to any engine's color types a trivial lookup in the adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CodingIndependentCodePoints {
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub video_full_range: Option<bool>,
}

impl Default for CodingIndependentCodePoints {
    fn default() -> Self {
        Self {
            color_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            video_full_range: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorMetadata {
    pub cicp: CodingIndependentCodePoints,
}

/// Everything the video decoder needs to build its `MediaFormat` and split access units.
#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub mime: &'static str,
    /// Decoder input size before cropping.
    pub coded_size: Size,
    /// Visible picture size after cropping or conformance windowing.
    pub display_size: Size,
    /// CSD buffers in `csd-0`, `csd-1`, ... order, each in Annex-B form.
    pub csd: Vec<Vec<u8>>,
    pub nal_unit_length_size: u8,
    pub reorder_frames: u8,
    pub color_metadata: ColorMetadata,
}

impl VideoConfig {
    /// Returns the same configuration with explicit coded and display dimensions, for example the AV1 track size
    /// from the container when the `av1C` `configOBUs` carry no sequence header (or to override a parsed size with
    /// the container's). Both dimensions must be positive and fit `MediaFormat`'s signed 32-bit `width`/`height`;
    /// otherwise this returns `Invalid` (MediaCodec rejects a 0x0 AV1 format with EINVAL).
    pub fn with_dimensions(mut self, width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(MediaCodecError::invalid(format!(
                "VideoConfig dimensions {width}x{height} must be positive"
            )));
        }
        if width > i32::MAX as u32 || height > i32::MAX as u32 {
            return Err(MediaCodecError::invalid(format!(
                "VideoConfig dimensions {width}x{height} do not fit MediaFormat"
            )));
        }
        let size = Size::new(width, height);
        self.coded_size = size;
        self.display_size = size;
        Ok(self)
    }
}

fn annex_b_concat(nal_units: &[&[u8]]) -> Vec<u8> {
    let capacity = nal_units.iter().fold(0usize, |total, nal| {
        total.saturating_add(nal.len()).saturating_add(ANNEX_B_START_CODE.len())
    });
    let mut result = Vec::with_capacity(capacity);
    for nal in nal_units {
        result.extend_from_slice(&ANNEX_B_START_CODE);
        result.extend_from_slice(nal);
    }
    result
}

/// Walks length-prefixed NAL units. Unlike the iterator in a full demuxer, `remaining()` still returns the unread
/// tail after an error so the caller can diagnose truncation.
#[derive(Clone)]
pub struct LengthPrefixedNalUnits<'a> {
    remaining: &'a [u8],
    length_size: u8,
    failed: bool,
}

impl<'a> LengthPrefixedNalUnits<'a> {
    pub fn new(data: &'a [u8], length_size: u8) -> Self {
        Self {
            remaining: data,
            length_size,
            failed: !(1..=4).contains(&length_size),
        }
    }

    pub const fn has_error(&self) -> bool {
        self.failed
    }

    pub const fn remaining(&self) -> &'a [u8] {
        if self.failed { &[] } else { self.remaining }
    }
}

impl<'a> Iterator for LengthPrefixedNalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.failed || self.remaining.is_empty() {
            return None;
        }
        let prefix = usize::from(self.length_size);
        if self.remaining.len() < prefix {
            self.failed = true;
            return None;
        }
        let mut length: usize = 0;
        for &byte in &self.remaining[..prefix] {
            length = (length << 8) | usize::from(byte);
        }
        self.remaining = &self.remaining[prefix..];
        if length == 0 || length > self.remaining.len() {
            self.failed = true;
            return None;
        }
        let nal = &self.remaining[..length];
        self.remaining = &self.remaining[length..];
        Some(nal)
    }
}

/// Walks 3- or 4-byte Annex-B start codes. Trailing zero bytes before the next start code belong to the delimiter,
/// not to the NAL unit.
#[derive(Clone)]
pub struct AnnexBNalUnits<'a> {
    remaining: &'a [u8],
}

impl<'a> AnnexBNalUnits<'a> {
    pub const fn new(data: &'a [u8]) -> Self {
        Self { remaining: data }
    }

    fn find_zero_zero_then(data: &[u8], allow_zero_after: bool) -> Option<usize> {
        data.windows(3).position(|window| {
            window[0] == 0 && window[1] == 0 && (window[2] == 1 || (allow_zero_after && window[2] == 0))
        })
    }
}

impl<'a> Iterator for AnnexBNalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let start = Self::find_zero_zero_then(self.remaining, false)?;
            let data = &self.remaining[start + 3..];
            let end = Self::find_zero_zero_then(data, true).unwrap_or(data.len());
            self.remaining = &data[end..];
            if end > 0 {
                return Some(&data[..end]);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// H.264
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct H264ParameterSets<'a> {
    pub sequence: Vec<&'a [u8]>,
    pub picture: Vec<&'a [u8]>,
    pub nal_unit_length_size: u8,
}

fn profile_has_chroma_format_fields(profile_idc: u8) -> bool {
    [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile_idc)
}

fn skip_scaling_list(reader: &mut RbspBitReader<'_>, entry_count: usize) {
    let mut last_scale: i32 = 8;
    let mut next_scale: i32 = 8;
    for _ in 0..entry_count {
        if next_scale != 0 {
            next_scale = last_scale
                .wrapping_add(reader.read_signed_exp_golomb())
                .wrapping_add(256)
                % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
}

fn skip_h264_hrd_parameters(reader: &mut RbspBitReader<'_>) {
    let count = reader.read_unsigned_exp_golomb().wrapping_add(1).min(32);
    reader.skip_bits(4); // bit_rate_scale
    reader.skip_bits(4); // cpb_size_scale
    for _ in 0..count {
        if reader.has_overrun() {
            return;
        }
        reader.read_unsigned_exp_golomb(); // bit_rate_value_minus1
        reader.read_unsigned_exp_golomb(); // cpb_size_value_minus1
        reader.skip_bits(1); // cbr_flag
    }
    reader.skip_bits(20); // initial/cpb/DPB/output delay length fields
}

fn parse_h264_vui(reader: &mut RbspBitReader<'_>) -> (CodingIndependentCodePoints, Option<u32>) {
    const EXTENDED_SAMPLE_ASPECT_RATIO: u8 = 255;
    let mut cicp = CodingIndependentCodePoints::default();
    let aspect_ratio_info_present_flag = reader.read_bit();
    if aspect_ratio_info_present_flag && reader.read_bits::<u8>(8) == EXTENDED_SAMPLE_ASPECT_RATIO {
        reader.skip_bits(32); // sar_width, sar_height
    }
    if reader.read_bit() {
        reader.skip_bits(1); // overscan_appropriate_flag
    }
    if reader.read_bit() {
        reader.skip_bits(3); // video_format
        cicp.video_full_range = Some(reader.read_bit());
        if reader.read_bit() {
            cicp.color_primaries = reader.read_bits::<u8>(8);
            cicp.transfer_characteristics = reader.read_bits::<u8>(8);
            cicp.matrix_coefficients = reader.read_bits::<u8>(8);
        }
    }
    if reader.read_bit() {
        reader.read_unsigned_exp_golomb(); // chroma_sample_loc_type_top_field
        reader.read_unsigned_exp_golomb(); // chroma_sample_loc_type_bottom_field
    }
    if reader.read_bit() {
        reader.skip_bits(65); // num_units_in_tick, time_scale, fixed_frame_rate_flag
    }
    let has_nal_hrd = reader.read_bit();
    if has_nal_hrd {
        skip_h264_hrd_parameters(reader);
    }
    let has_vcl_hrd = reader.read_bit();
    if has_vcl_hrd {
        skip_h264_hrd_parameters(reader);
    }
    if has_nal_hrd || has_vcl_hrd {
        reader.skip_bits(1); // low_delay_hrd_flag
    }
    reader.skip_bits(1); // pic_struct_present_flag
    if !reader.read_bit() {
        return (cicp, None);
    }
    reader.skip_bits(1); // motion_vectors_over_pic_boundaries_flag
    reader.read_unsigned_exp_golomb(); // max_bytes_per_pic_denom
    reader.read_unsigned_exp_golomb(); // max_bits_per_mb_denom
    reader.read_unsigned_exp_golomb(); // log2_max_mv_length_horizontal
    reader.read_unsigned_exp_golomb(); // log2_max_mv_length_vertical
    let max_num_reorder_frames = reader.read_unsigned_exp_golomb();
    (cicp, Some(max_num_reorder_frames))
}

#[derive(Clone, Copy, Debug)]
pub struct H264Sps {
    pub profile_idc: u8,
    pub constraint_set_flags: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    pub width: u32,
    pub height: u32,
    pub max_num_reorder_frames: u8,
    pub cicp: CodingIndependentCodePoints,
}

fn max_reorder_frame_count_for_level(level_idc: u8, macroblocks_per_frame: u32) -> u8 {
    let max_macroblocks: Option<u32> = match level_idc {
        10 => Some(396),
        11 => Some(900),
        12 | 13 | 20 => Some(2376),
        21 => Some(4752),
        22 | 30 => Some(8100),
        31 => Some(18000),
        32 => Some(20480),
        40 | 41 => Some(32768),
        42 => Some(34816),
        50 => Some(110400),
        51 | 52 => Some(184320),
        60..=62 => Some(696320),
        _ => None,
    };
    let Some(max_macroblocks) = max_macroblocks else {
        return MAXIMUM_REORDER_FRAME_COUNT;
    };
    if macroblocks_per_frame == 0 {
        return MAXIMUM_REORDER_FRAME_COUNT;
    }
    max_macroblocks
        .checked_div(macroblocks_per_frame)
        .unwrap_or(u32::MAX)
        .min(u32::from(MAXIMUM_REORDER_FRAME_COUNT)) as u8
}

/// Parses an H.264 SPS NAL unit (including its one-byte header) through the fields the NDK decoder needs.
pub fn parse_h264_sps(nal_unit: &[u8]) -> Option<H264Sps> {
    if nal_unit.is_empty() || (nal_unit[0] & 0x80) != 0 || (nal_unit[0] & 0x1F) != 7 {
        return None;
    }
    let mut reader = RbspBitReader::new(&nal_unit[1..]);
    let profile_idc = reader.read_bits::<u8>(8);
    let constraint_set_flags = reader.read_bits::<u8>(8);
    let level_idc = reader.read_bits::<u8>(8);
    let sps_id = reader.read_unsigned_exp_golomb();
    if reader.has_overrun() || sps_id > 31 {
        return None;
    }

    let mut chroma_format_idc: u32 = 1;
    let mut separate_colour_plane_flag = false;
    let mut bit_depth_luma_minus8: u32 = 0;
    let mut bit_depth_chroma_minus8: u32 = 0;
    if profile_has_chroma_format_fields(profile_idc) {
        chroma_format_idc = reader.read_unsigned_exp_golomb();
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = reader.read_bit();
        }
        bit_depth_luma_minus8 = reader.read_unsigned_exp_golomb();
        bit_depth_chroma_minus8 = reader.read_unsigned_exp_golomb();
        reader.skip_bits(1); // qpprime_y_zero_transform_bypass_flag
        if reader.read_bit() {
            let scaling_list_count = if chroma_format_idc != 3 { 8 } else { 12 };
            for index in 0..scaling_list_count {
                if reader.read_bit() {
                    skip_scaling_list(&mut reader, if index < 6 { 16 } else { 64 });
                }
            }
        }
    }

    reader.read_unsigned_exp_golomb(); // log2_max_frame_num_minus4
    let pic_order_cnt_type = reader.read_unsigned_exp_golomb();
    if pic_order_cnt_type == 0 {
        reader.read_unsigned_exp_golomb(); // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        reader.skip_bits(1); // delta_pic_order_always_zero_flag
        reader.read_signed_exp_golomb(); // offset_for_non_ref_pic
        reader.read_signed_exp_golomb(); // offset_for_top_to_bottom_field
        let cycle_length = reader.read_unsigned_exp_golomb();
        if cycle_length > 255 {
            return None;
        }
        for _ in 0..cycle_length {
            reader.read_signed_exp_golomb(); // offset_for_ref_frame
        }
    } else if pic_order_cnt_type != 2 {
        return None;
    }

    reader.read_unsigned_exp_golomb(); // max_num_ref_frames
    reader.skip_bits(1); // gaps_in_frame_num_value_allowed_flag
    let width_in_macroblocks = u64::from(reader.read_unsigned_exp_golomb()).checked_add(1)?;
    let height_in_map_units = u64::from(reader.read_unsigned_exp_golomb()).checked_add(1)?;
    let frame_mbs_only_flag = reader.read_bit();
    if !frame_mbs_only_flag {
        reader.skip_bits(1); // mb_adaptive_frame_field_flag
    }
    reader.skip_bits(1); // direct_8x8_inference_flag
    let mut crop_left: u64 = 0;
    let mut crop_right: u64 = 0;
    let mut crop_top: u64 = 0;
    let mut crop_bottom: u64 = 0;
    if reader.read_bit() {
        crop_left = u64::from(reader.read_unsigned_exp_golomb());
        crop_right = u64::from(reader.read_unsigned_exp_golomb());
        crop_top = u64::from(reader.read_unsigned_exp_golomb());
        crop_bottom = u64::from(reader.read_unsigned_exp_golomb());
    }

    let mut cicp = CodingIndependentCodePoints::default();
    let mut stated_reorder_frames = None;
    if reader.read_bit() {
        (cicp, stated_reorder_frames) = parse_h264_vui(&mut reader);
    }
    if reader.has_overrun() || chroma_format_idc > 3 || bit_depth_luma_minus8 > 6 || bit_depth_chroma_minus8 > 6 {
        return None;
    }

    let chroma_array_type = if separate_colour_plane_flag {
        0
    } else {
        chroma_format_idc
    };
    let sub_width_c: u64 = if chroma_array_type == 1 || chroma_array_type == 2 {
        2
    } else {
        1
    };
    let sub_height_c: u64 = if chroma_array_type == 1 { 2 } else { 1 };
    let field_factor: u64 = if frame_mbs_only_flag { 1 } else { 2 };
    let crop_unit_x: u64 = if chroma_array_type == 0 { 1 } else { sub_width_c };
    let crop_unit_y: u64 = (if chroma_array_type == 0 { 1 } else { sub_height_c }).wrapping_mul(field_factor);
    let uncropped_width = width_in_macroblocks.checked_mul(16)?;
    let uncropped_height = height_in_map_units.checked_mul(field_factor)?.checked_mul(16)?;
    if uncropped_width > u64::from(u32::MAX) || uncropped_height > u64::from(u32::MAX) {
        return None;
    }
    let crop_width = crop_unit_x.checked_mul(crop_left.checked_add(crop_right)?)?;
    let crop_height = crop_unit_y.checked_mul(crop_top.checked_add(crop_bottom)?)?;
    let has_size = crop_width < uncropped_width && crop_height < uncropped_height;
    let width = if has_size {
        (uncropped_width - crop_width) as u32
    } else {
        0
    };
    let height = if has_size {
        (uncropped_height - crop_height) as u32
    } else {
        0
    };

    let max_num_reorder_frames = if let Some(stated) = stated_reorder_frames {
        stated.min(u32::from(MAXIMUM_REORDER_FRAME_COUNT)) as u8
    } else if constraint_set_flags & 0x10 != 0 && [44, 86, 100, 110, 122, 244].contains(&profile_idc) {
        0
    } else {
        let macros = width_in_macroblocks
            .saturating_mul(height_in_map_units)
            .saturating_mul(if frame_mbs_only_flag { 1 } else { 2 });
        max_reorder_frame_count_for_level(level_idc, macros.min(u64::from(u32::MAX)) as u32)
    };

    Some(H264Sps {
        profile_idc,
        constraint_set_flags,
        level_idc,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma: (bit_depth_luma_minus8 + 8) as u8,
        bit_depth_chroma: (bit_depth_chroma_minus8 + 8) as u8,
        coded_width: uncropped_width as u32,
        coded_height: uncropped_height as u32,
        width,
        height,
        max_num_reorder_frames,
        cicp,
    })
}

fn read_config_record_nal_units<'a>(
    remaining: &mut &'a [u8],
    count: usize,
    expected_type: u8,
    output: &mut Vec<&'a [u8]>,
) -> bool {
    let mut iterator = LengthPrefixedNalUnits::new(remaining, 2);
    for _ in 0..count {
        let Some(nal) = iterator.next() else {
            return false;
        };
        if nal.first().is_some_and(|byte| (byte & 0x1F) == expected_type) {
            output.push(nal);
        }
    }
    *remaining = iterator.remaining();
    true
}

/// Accepts an AVCDecoderConfigurationRecord or, defensively, raw Annex-B parameter sets.
pub fn h264_parameter_sets(data: &[u8]) -> Option<H264ParameterSets<'_>> {
    let is_avcc = data.len() >= 7 && data[0] == 1 && (data[4] & 0x03) != 2;
    if is_avcc {
        let nal_unit_length_size = (data[4] & 0x03) + 1;
        let sequence_count = usize::from(data[5] & 0x1F);
        let mut remaining = &data[6..];
        let mut sequence = Vec::new();
        if !read_config_record_nal_units(&mut remaining, sequence_count, 7, &mut sequence) {
            return None;
        }
        let mut picture = Vec::new();
        if !remaining.is_empty() {
            let picture_count = usize::from(remaining[0]);
            remaining = &remaining[1..];
            if !read_config_record_nal_units(&mut remaining, picture_count, 8, &mut picture) {
                return None;
            }
        }
        if sequence.is_empty() {
            return None;
        }
        return Some(H264ParameterSets {
            sequence,
            picture,
            nal_unit_length_size,
        });
    }

    let mut sequence = Vec::new();
    let mut picture = Vec::new();
    for nal in AnnexBNalUnits::new(data) {
        match nal.first().map(|byte| byte & 0x1F) {
            Some(7) => sequence.push(nal),
            Some(8) => picture.push(nal),
            _ => {}
        }
    }
    (!sequence.is_empty()).then_some(H264ParameterSets {
        sequence,
        picture,
        nal_unit_length_size: 4,
    })
}

pub fn parse_h264_configuration(data: &[u8]) -> Result<VideoConfig> {
    let sets = h264_parameter_sets(data)
        .ok_or_else(|| MediaCodecError::corrupted("H.264 configuration has no readable sequence parameter set"))?;
    let sps_nal = *sets
        .sequence
        .first()
        .ok_or_else(|| MediaCodecError::corrupted("H.264 configuration has no SPS"))?;
    let sps = parse_h264_sps(sps_nal).ok_or_else(|| MediaCodecError::corrupted("Could not parse the H.264 SPS"))?;
    if sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8 || sps.chroma_format_idc != 1 {
        return Err(MediaCodecError::not_implemented(
            "tenlux-mediacodec supports only 8-bit 4:2:0 H.264",
        ));
    }
    if !matches!(sps.profile_idc, 66 | 77 | 88 | 100) {
        return Err(MediaCodecError::not_implemented(
            "tenlux-mediacodec does not support this H.264 profile",
        ));
    }
    if sps.coded_width == 0 || sps.coded_height == 0 || sps.width == 0 || sps.height == 0 {
        return Err(MediaCodecError::corrupted(
            "The H.264 SPS has no usable coded or display size",
        ));
    }
    let mut csd = vec![annex_b_concat(&sets.sequence)];
    if !sets.picture.is_empty() {
        csd.push(annex_b_concat(&sets.picture));
    }
    Ok(VideoConfig {
        codec: VideoCodec::H264,
        mime: MIME_AVC,
        coded_size: Size::new(sps.coded_width, sps.coded_height),
        display_size: Size::new(sps.width, sps.height),
        csd,
        nal_unit_length_size: sets.nal_unit_length_size,
        reorder_frames: sps.max_num_reorder_frames,
        color_metadata: ColorMetadata { cicp: sps.cicp },
    })
}

// ---------------------------------------------------------------------------------------------------------------
// H.265
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct H265ParameterSets<'a> {
    pub video: Vec<&'a [u8]>,
    pub sequence: Vec<&'a [u8]>,
    pub picture: Vec<&'a [u8]>,
    pub nal_unit_length_size: u8,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct H265ProfileTierLevel {
    profile_space: u8,
    profile_idc: u8,
    profile_compatibility_flags: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum H265Profile {
    Main,
    Other,
}

impl H265ProfileTierLevel {
    fn profile(self) -> Option<H265Profile> {
        if self.profile_space != 0 {
            return None;
        }
        const MAIN: u32 = 1 << 1;
        const MAIN_10: u32 = 1 << 2;
        const MAIN_STILL_PICTURE: u32 = 1 << 3;
        if self.profile_compatibility_flags & (MAIN | MAIN_STILL_PICTURE) != 0 {
            return Some(H265Profile::Main);
        }
        if self.profile_compatibility_flags & MAIN_10 != 0 {
            return Some(H265Profile::Other);
        }
        match self.profile_idc {
            1 | 3 => Some(H265Profile::Main),
            2 => Some(H265Profile::Other),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct H265Sps {
    pub profile: H265ProfileTierLevel,
    pub chroma_format_idc: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub pic_width_in_luma_samples: u32,
    pub pic_height_in_luma_samples: u32,
    pub width: u32,
    pub height: u32,
    pub sps_max_num_reorder_pics: u8,
    pub cicp: CodingIndependentCodePoints,
}

fn read_h265_general_profile_tier_level(reader: &mut RbspBitReader<'_>) -> Option<H265ProfileTierLevel> {
    let first = reader.read_bits::<u8>(8);
    let profile = H265ProfileTierLevel {
        profile_space: first >> 6,
        profile_idc: first & 0x1F,
        profile_compatibility_flags: reader.read_bits::<u32>(32),
    };
    reader.skip_bits(48); // progressive/interlaced/non-packed/frame-only flags and 44 constraint/reserved bits
    reader.read_bits::<u8>(8); // general_level_idc
    (!reader.has_overrun()).then_some(profile)
}

fn skip_h265_sub_layer_ptl(reader: &mut RbspBitReader<'_>, max_sub_layers_minus1: u8) {
    if max_sub_layers_minus1 == 0 {
        return;
    }
    let count = usize::from(max_sub_layers_minus1);
    let mut profile_present = [false; 7];
    let mut level_present = [false; 7];
    for index in 0..count {
        profile_present[index] = reader.read_bit();
        level_present[index] = reader.read_bit();
    }
    for _ in count..8 {
        reader.skip_bits(2); // reserved_zero_2bits
    }
    for index in 0..count {
        if profile_present[index] {
            reader.skip_bits(88); // sub-layer profile/constraint flags
        }
        if level_present[index] {
            reader.skip_bits(8); // sub_layer_level_idc
        }
    }
}

const MAXIMUM_SHORT_TERM_REFERENCE_PICTURE_SET_COUNT: u32 = 64;
const MAXIMUM_DECODED_PICTURE_BUFFER_SIZE: u32 = 16;

// ITU-T H.265 (07/2024), 7.3.4: scaling_list_data().
fn skip_h265_scaling_list_data(reader: &mut RbspBitReader<'_>) {
    for size_id in 0u32..4 {
        let mut matrix_id: u32 = 0;
        while matrix_id < 6 {
            let scaling_list_pred_mode_flag = reader.read_bit();
            if !scaling_list_pred_mode_flag {
                reader.read_unsigned_exp_golomb(); // scaling_list_pred_matrix_id_delta
                matrix_id = matrix_id.wrapping_add(if size_id == 3 { 3 } else { 1 });
                continue;
            }
            let coefficient_count = 64u32.min(1u32 << 4u32.wrapping_add(size_id << 1));
            if size_id > 1 {
                reader.read_signed_exp_golomb(); // scaling_list_dc_coef_minus8
            }
            for _index in 0..coefficient_count {
                reader.read_signed_exp_golomb(); // scaling_list_delta_coef
            }
            matrix_id = matrix_id.wrapping_add(if size_id == 3 { 3 } else { 1 });
        }
    }
}

#[derive(Default)]
struct H265ShortTermReferencePictureSet {
    negative_picture_order_count_deltas: Vec<i32>,
    positive_picture_order_count_deltas: Vec<i32>,
}

// ITU-T H.265 (07/2024), 7.3.7: st_ref_pic_set(stRpsIdx), as it appears in an SPS. Only the picture order count
// deltas are retained because a later predicted set is derived from them.
fn parse_h265_short_term_reference_picture_set(
    reader: &mut RbspBitReader<'_>,
    previous_sets: &[H265ShortTermReferencePictureSet],
) -> Option<H265ShortTermReferencePictureSet> {
    let mut result = H265ShortTermReferencePictureSet::default();
    let inter_ref_pic_set_prediction_flag = !previous_sets.is_empty() && reader.read_bit();
    if inter_ref_pic_set_prediction_flag {
        let delta_rps_sign = reader.read_bit();
        let abs_delta_rps_minus1 = reader.read_unsigned_exp_golomb();
        if reader.has_overrun() || abs_delta_rps_minus1 > 0x7FFF {
            return None;
        }
        // In an SPS, delta_idx_minus1 is absent and inferred to be 0: the set predicts from the previous one.
        let reference = previous_sets.last()?;
        let delta_rps = 1i32
            .wrapping_sub(2i32.wrapping_mul(i32::from(delta_rps_sign)))
            .wrapping_mul(abs_delta_rps_minus1.wrapping_add(1) as i32);

        let reference_negative_count = reference.negative_picture_order_count_deltas.len();
        let reference_positive_count = reference.positive_picture_order_count_deltas.len();
        let reference_delta_count = reference_negative_count.wrapping_add(reference_positive_count);
        let mut use_delta_flags: Vec<bool> = Vec::new();
        for _ in 0..=reference_delta_count {
            let used_by_curr_pic_flag = reader.read_bit();
            use_delta_flags.push(used_by_curr_pic_flag || reader.read_bit());
        }
        if reader.has_overrun() {
            return None;
        }

        let append_if_room = |deltas: &mut Vec<i32>, delta: i32| {
            if deltas.len() >= MAXIMUM_DECODED_PICTURE_BUFFER_SIZE as usize {
                return false;
            }
            deltas.push(delta);
            true
        };
        let negative = &mut result.negative_picture_order_count_deltas;
        for j in (0..reference_positive_count).rev() {
            let delta = reference.positive_picture_order_count_deltas[j].wrapping_add(delta_rps);
            if delta < 0
                && use_delta_flags[reference_negative_count.wrapping_add(j)]
                && !append_if_room(negative, delta)
            {
                return None;
            }
        }
        if delta_rps < 0 && use_delta_flags[reference_delta_count] && !append_if_room(negative, delta_rps) {
            return None;
        }
        for (j, reference_delta) in reference.negative_picture_order_count_deltas.iter().enumerate() {
            let delta = reference_delta.wrapping_add(delta_rps);
            if delta < 0 && use_delta_flags[j] && !append_if_room(negative, delta) {
                return None;
            }
        }
        let positive = &mut result.positive_picture_order_count_deltas;
        for j in (0..reference_negative_count).rev() {
            let delta = reference.negative_picture_order_count_deltas[j].wrapping_add(delta_rps);
            if delta > 0 && use_delta_flags[j] && !append_if_room(positive, delta) {
                return None;
            }
        }
        if delta_rps > 0 && use_delta_flags[reference_delta_count] && !append_if_room(positive, delta_rps) {
            return None;
        }
        for j in 0..reference_positive_count {
            let delta = reference.positive_picture_order_count_deltas[j].wrapping_add(delta_rps);
            if delta > 0
                && use_delta_flags[reference_negative_count.wrapping_add(j)]
                && !append_if_room(positive, delta)
            {
                return None;
            }
        }
        return Some(result);
    }

    let num_negative_pics = reader.read_unsigned_exp_golomb();
    let num_positive_pics = reader.read_unsigned_exp_golomb();
    if reader.has_overrun()
        || num_negative_pics > MAXIMUM_DECODED_PICTURE_BUFFER_SIZE
        || num_positive_pics > MAXIMUM_DECODED_PICTURE_BUFFER_SIZE.wrapping_sub(num_negative_pics)
    {
        return None;
    }
    let mut picture_order_count: i32 = 0;
    for _ in 0..num_negative_pics {
        let delta_poc_s0_minus1 = reader.read_unsigned_exp_golomb();
        reader.skip_bits(1); // used_by_curr_pic_s0_flag
        if reader.has_overrun() || delta_poc_s0_minus1 > 0x7FFF {
            return None;
        }
        picture_order_count = picture_order_count.wrapping_sub(delta_poc_s0_minus1.wrapping_add(1) as i32);
        result.negative_picture_order_count_deltas.push(picture_order_count);
    }
    picture_order_count = 0;
    for _ in 0..num_positive_pics {
        let delta_poc_s1_minus1 = reader.read_unsigned_exp_golomb();
        reader.skip_bits(1); // used_by_curr_pic_s1_flag
        if reader.has_overrun() || delta_poc_s1_minus1 > 0x7FFF {
            return None;
        }
        picture_order_count = picture_order_count.wrapping_add(delta_poc_s1_minus1.wrapping_add(1) as i32);
        result.positive_picture_order_count_deltas.push(picture_order_count);
    }
    Some(result)
}

// ITU-T H.265 (07/2024), 7.3.2.2.1: seq_parameter_set_rbsp(), from log2_min_luma_coding_block_size_minus3 through
// the colour description in vui_parameters(). A colour description that cannot be read is reported as absent so
// the caller keeps unspecified CICP rather than rejecting a parameter set that configures decoding correctly.
fn parse_h265_colour_description(
    reader: &mut RbspBitReader<'_>,
    log2_max_pic_order_cnt_lsb_minus4: u32,
) -> Option<CodingIndependentCodePoints> {
    reader.read_unsigned_exp_golomb(); // log2_min_luma_coding_block_size_minus3
    reader.read_unsigned_exp_golomb(); // log2_diff_max_min_luma_coding_block_size
    reader.read_unsigned_exp_golomb(); // log2_min_luma_transform_block_size_minus2
    reader.read_unsigned_exp_golomb(); // log2_diff_max_min_luma_transform_block_size
    reader.read_unsigned_exp_golomb(); // max_transform_hierarchy_depth_inter
    reader.read_unsigned_exp_golomb(); // max_transform_hierarchy_depth_intra
    if reader.read_bit() && reader.read_bit() {
        skip_h265_scaling_list_data(reader);
    }
    if reader.has_overrun() {
        return None;
    }
    reader.skip_bits(1); // amp_enabled_flag
    reader.skip_bits(1); // sample_adaptive_offset_enabled_flag
    if reader.read_bit() {
        reader.skip_bits(8); // pcm_sample_bit_depth_luma/chroma_minus1
        reader.read_unsigned_exp_golomb(); // log2_min_pcm_luma_coding_block_size_minus3
        reader.read_unsigned_exp_golomb(); // log2_diff_max_min_pcm_luma_coding_block_size
        reader.skip_bits(1); // pcm_loop_filter_disabled_flag
    }

    let num_short_term_ref_pic_sets = reader.read_unsigned_exp_golomb();
    if reader.has_overrun() || num_short_term_ref_pic_sets > MAXIMUM_SHORT_TERM_REFERENCE_PICTURE_SET_COUNT {
        return None;
    }
    let mut short_term_reference_picture_sets: Vec<H265ShortTermReferencePictureSet> = Vec::new();
    for _ in 0..num_short_term_ref_pic_sets {
        let set = parse_h265_short_term_reference_picture_set(reader, &short_term_reference_picture_sets)?;
        short_term_reference_picture_sets.push(set);
    }

    if reader.read_bit() {
        let num_long_term_ref_pics_sps = reader.read_unsigned_exp_golomb();
        if reader.has_overrun() || num_long_term_ref_pics_sps > 32 {
            return None;
        }
        for _ in 0..num_long_term_ref_pics_sps {
            reader.skip_bits(log2_max_pic_order_cnt_lsb_minus4.wrapping_add(4) as usize);
            reader.skip_bits(1); // used_by_curr_pic_lt_sps_flag
        }
    }
    reader.skip_bits(1); // sps_temporal_mvp_enabled_flag
    reader.skip_bits(1); // strong_intra_smoothing_enabled_flag
    if !reader.read_bit() {
        return None; // vui_parameters_present_flag
    }

    // ITU-T H.265 (07/2024), E.2.1: vui_parameters(), through matrix_coeffs.
    const EXTENDED_SAMPLE_ASPECT_RATIO: u8 = 255;
    if reader.read_bit() && reader.read_bits::<u8>(8) == EXTENDED_SAMPLE_ASPECT_RATIO {
        reader.skip_bits(32); // sar_width, sar_height
    }
    if reader.read_bit() {
        reader.skip_bits(1); // overscan_appropriate_flag
    }
    if !reader.read_bit() {
        return None; // video_signal_type_present_flag
    }
    reader.skip_bits(3); // video_format
    let mut cicp = CodingIndependentCodePoints {
        video_full_range: Some(reader.read_bit()),
        ..CodingIndependentCodePoints::default()
    };
    if reader.read_bit() {
        cicp.color_primaries = reader.read_bits::<u8>(8);
        cicp.transfer_characteristics = reader.read_bits::<u8>(8);
        cicp.matrix_coefficients = reader.read_bits::<u8>(8);
    }
    (!reader.has_overrun()).then_some(cicp)
}

/// Parses an H.265 SPS NAL unit through the colour description in its VUI, when one is readable.
pub fn parse_h265_sps(nal_unit: &[u8]) -> Option<H265Sps> {
    if nal_unit.len() < 3 || (nal_unit[0] & 0x80) != 0 || ((nal_unit[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    if nal_unit[1] & 0x07 == 0 {
        return None;
    }
    let mut reader = RbspBitReader::new(&nal_unit[2..]);
    reader.read_bits::<u8>(4); // sps_video_parameter_set_id
    let max_sub_layers_minus1 = reader.read_bits::<u8>(3);
    reader.skip_bits(1); // sps_temporal_id_nesting_flag
    if reader.has_overrun() || max_sub_layers_minus1 > 6 {
        return None;
    }
    let profile = read_h265_general_profile_tier_level(&mut reader)?;
    skip_h265_sub_layer_ptl(&mut reader, max_sub_layers_minus1);

    let sps_seq_parameter_set_id = reader.read_unsigned_exp_golomb();
    let chroma_format_idc = reader.read_unsigned_exp_golomb();
    let mut separate_colour_plane_flag = false;
    if chroma_format_idc == 3 {
        separate_colour_plane_flag = reader.read_bit();
    }
    let pic_width_in_luma_samples = reader.read_unsigned_exp_golomb();
    let pic_height_in_luma_samples = reader.read_unsigned_exp_golomb();
    let mut conf_left: u64 = 0;
    let mut conf_right: u64 = 0;
    let mut conf_top: u64 = 0;
    let mut conf_bottom: u64 = 0;
    if reader.read_bit() {
        conf_left = u64::from(reader.read_unsigned_exp_golomb());
        conf_right = u64::from(reader.read_unsigned_exp_golomb());
        conf_top = u64::from(reader.read_unsigned_exp_golomb());
        conf_bottom = u64::from(reader.read_unsigned_exp_golomb());
    }
    let chroma_array_type = if separate_colour_plane_flag {
        0
    } else {
        chroma_format_idc
    };
    let sub_width_c: u64 = if chroma_array_type == 1 || chroma_array_type == 2 {
        2
    } else {
        1
    };
    let sub_height_c: u64 = if chroma_array_type == 1 { 2 } else { 1 };
    let crop_width = sub_width_c.checked_mul(conf_left.checked_add(conf_right)?)?;
    let crop_height = sub_height_c.checked_mul(conf_top.checked_add(conf_bottom)?)?;
    let window_is_in_range =
        crop_width < u64::from(pic_width_in_luma_samples) && crop_height < u64::from(pic_height_in_luma_samples);

    let bit_depth_luma_minus8 = reader.read_unsigned_exp_golomb();
    let bit_depth_chroma_minus8 = reader.read_unsigned_exp_golomb();
    let log2_max_pic_order_cnt_lsb_minus4 = reader.read_unsigned_exp_golomb();
    let sub_layer_ordering_info_is_present = reader.read_bit();
    let first_index = if sub_layer_ordering_info_is_present {
        0
    } else {
        max_sub_layers_minus1
    };
    let mut reorder_pics: u32 = 0;
    for _ in first_index..=max_sub_layers_minus1 {
        reader.read_unsigned_exp_golomb(); // sps_max_dec_pic_buffering_minus1
        reorder_pics = reader.read_unsigned_exp_golomb();
        reader.read_unsigned_exp_golomb(); // sps_max_latency_increase_plus1
    }
    if reader.has_overrun()
        || sps_seq_parameter_set_id > 15
        || chroma_format_idc > 3
        || bit_depth_luma_minus8 > 8
        || bit_depth_chroma_minus8 > 8
        || log2_max_pic_order_cnt_lsb_minus4 > 12
    {
        return None;
    }
    let cicp = parse_h265_colour_description(&mut reader, log2_max_pic_order_cnt_lsb_minus4).unwrap_or_default();
    Some(H265Sps {
        profile,
        chroma_format_idc: chroma_format_idc as u8,
        bit_depth_luma: (bit_depth_luma_minus8 + 8) as u8,
        bit_depth_chroma: (bit_depth_chroma_minus8 + 8) as u8,
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        width: if window_is_in_range {
            (u64::from(pic_width_in_luma_samples) - crop_width) as u32
        } else {
            0
        },
        height: if window_is_in_range {
            (u64::from(pic_height_in_luma_samples) - crop_height) as u32
        } else {
            0
        },
        sps_max_num_reorder_pics: reorder_pics.min(u32::from(MAXIMUM_REORDER_FRAME_COUNT)) as u8,
        cicp,
    })
}

/// Accepts an HEVCDecoderConfigurationRecord or raw Annex-B VPS/SPS/PPS NAL units.
pub fn h265_parameter_sets(data: &[u8]) -> Option<H265ParameterSets<'_>> {
    const FIXED_HEADER_SIZE: usize = 23;
    const ARRAY_HEADER_SIZE: usize = 3;
    if data.len() >= FIXED_HEADER_SIZE {
        let version = data[0];
        let nal_unit_length_size = (data[21] & 0x03) + 1;
        // Only version 1 exists in ISO/IEC 14496-15. Requiring it also prevents an Annex-B byte stream (which
        // starts with zero bytes) from being mistaken for a configuration record.
        if version == 1 && nal_unit_length_size != 3 {
            let array_count = data[22];
            let mut offset = FIXED_HEADER_SIZE;
            let mut sets = H265ParameterSets {
                nal_unit_length_size,
                ..Default::default()
            };
            for _ in 0..array_count {
                if data.len().saturating_sub(offset) < ARRAY_HEADER_SIZE {
                    return Some(sets);
                }
                let count = (usize::from(data[offset + 1]) << 8) | usize::from(data[offset + 2]);
                offset += ARRAY_HEADER_SIZE;
                for _ in 0..count {
                    if data.len().saturating_sub(offset) < 2 {
                        return Some(sets);
                    }
                    let length = (usize::from(data[offset]) << 8) | usize::from(data[offset + 1]);
                    offset += 2;
                    let Some(end) = offset.checked_add(length) else {
                        return Some(sets);
                    };
                    let Some(nal) = data.get(offset..end) else {
                        return Some(sets);
                    };
                    offset = end;
                    if nal.len() < 2 || (nal[0] & 0x80) != 0 {
                        continue;
                    }
                    let nal_type = (nal[0] >> 1) & 0x3F;
                    match nal_type {
                        32 => sets.video.push(nal),
                        33 => sets.sequence.push(nal),
                        34 => sets.picture.push(nal),
                        _ => {}
                    }
                }
            }
            if !sets.sequence.is_empty() {
                return Some(sets);
            }
        }
    }

    let mut sets = H265ParameterSets {
        nal_unit_length_size: 4,
        ..Default::default()
    };
    for nal in AnnexBNalUnits::new(data) {
        if nal.len() < 2 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            32 => sets.video.push(nal),
            33 => sets.sequence.push(nal),
            34 => sets.picture.push(nal),
            _ => {}
        }
    }
    (!sets.sequence.is_empty()).then_some(sets)
}

pub fn parse_h265_configuration(data: &[u8]) -> Result<VideoConfig> {
    let sets = h265_parameter_sets(data)
        .ok_or_else(|| MediaCodecError::corrupted("H.265 configuration has no readable sequence parameter set"))?;
    let sps_nal = *sets
        .sequence
        .first()
        .ok_or_else(|| MediaCodecError::corrupted("H.265 configuration has no SPS"))?;
    let sps = parse_h265_sps(sps_nal).ok_or_else(|| MediaCodecError::corrupted("Could not parse the H.265 SPS"))?;
    if sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8 || sps.chroma_format_idc != 1 {
        return Err(MediaCodecError::not_implemented(
            "tenlux-mediacodec supports only 8-bit 4:2:0 H.265",
        ));
    }
    if sps.profile.profile() != Some(H265Profile::Main) {
        return Err(MediaCodecError::not_implemented(
            "tenlux-mediacodec does not support this H.265 profile",
        ));
    }
    if sps.pic_width_in_luma_samples == 0 || sps.pic_height_in_luma_samples == 0 || sps.width == 0 || sps.height == 0 {
        return Err(MediaCodecError::corrupted(
            "The H.265 SPS has no usable coded or display size",
        ));
    }
    let mut parameter_sets = Vec::new();
    parameter_sets.extend(sets.video.iter().copied());
    parameter_sets.extend(sets.sequence.iter().copied());
    parameter_sets.extend(sets.picture.iter().copied());
    Ok(VideoConfig {
        codec: VideoCodec::H265,
        mime: MIME_HEVC,
        coded_size: Size::new(sps.pic_width_in_luma_samples, sps.pic_height_in_luma_samples),
        display_size: Size::new(sps.width, sps.height),
        csd: vec![annex_b_concat(&parameter_sets)],
        nal_unit_length_size: sets.nal_unit_length_size,
        reorder_frames: sps.sps_max_num_reorder_pics,
        color_metadata: ColorMetadata { cicp: sps.cicp },
    })
}

// ---------------------------------------------------------------------------------------------------------------
// VP9
// ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vp9ColorParameters {
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub cicp: CodingIndependentCodePoints,
}

impl Default for Vp9ColorParameters {
    fn default() -> Self {
        Self {
            subsampling_x: true,
            subsampling_y: true,
            cicp: CodingIndependentCodePoints::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vp9FrameHeader {
    pub profile: u8,
    pub bit_depth: u8,
    pub size: Size,
    pub color_parameters: Vp9ColorParameters,
}

fn split_vp9_superframe(frame: &[u8]) -> Vec<&[u8]> {
    const SUPERFRAME_MARKER_MASK: u8 = 0xE0;
    const SUPERFRAME_MARKER: u8 = 0xC0;
    let mut frames = Vec::new();
    let Some(&marker) = frame.last() else {
        return frames;
    };
    if (marker & SUPERFRAME_MARKER_MASK) != SUPERFRAME_MARKER {
        frames.push(frame);
        return frames;
    }
    let frame_count = usize::from(marker & 0x7).wrapping_add(1);
    let bytes_per_size = usize::from((marker >> 3) & 0x3).wrapping_add(1);
    let index_size = 2usize.wrapping_add(frame_count.wrapping_mul(bytes_per_size));
    if frame.len() < index_size || frame[frame.len() - index_size] != marker {
        frames.push(frame);
        return frames;
    }
    let sizes = &frame[frame.len() - index_size + 1..];
    let frames_size = frame.len() - index_size;
    let mut offset = 0usize;
    for index in 0..frame_count {
        let mut frame_size = 0usize;
        for byte in 0..bytes_per_size {
            frame_size |= usize::from(sizes[index * bytes_per_size + byte]) << (byte * 8);
        }
        if offset.checked_add(frame_size).is_none_or(|end| end > frames_size) {
            break;
        }
        frames.push(&frame[offset..offset + frame_size]);
        offset += frame_size;
    }
    frames
}

fn parse_vp9_color_config(reader: &mut BitReader<'_>, profile: u8) -> Option<(u8, Vp9ColorParameters)> {
    let mut bit_depth = 8u8;
    if profile >= 2 {
        bit_depth = if reader.read_bit() { 12 } else { 10 };
    }
    let matrix = match reader.read_bits::<u8>(3) {
        1 => 5, // BT.470BG
        2 => 1, // BT.709
        3 => 6, // SMPTE 170M / BT.601
        4 => 7, // SMPTE 240M
        5 => 9, // BT.2020 non-constant luminance
        7 => 0, // identity
        _ => 2, // unspecified
    };
    let mut cicp = CodingIndependentCodePoints {
        matrix_coefficients: matrix,
        ..CodingIndependentCodePoints::default()
    };
    let mut color = Vp9ColorParameters::default();
    if matrix == 0 {
        cicp.video_full_range = Some(true);
        color.subsampling_x = false;
        color.subsampling_y = false;
        if profile == 1 || profile == 3 {
            reader.skip_bits(1); // reserved_zero
        }
    } else {
        cicp.video_full_range = Some(reader.read_bit());
        if profile == 1 || profile == 3 {
            color.subsampling_x = reader.read_bit();
            color.subsampling_y = reader.read_bit();
            reader.skip_bits(1); // reserved_zero
        } else {
            color.subsampling_x = true;
            color.subsampling_y = true;
        }
    }
    color.cicp = cicp;
    (!reader.has_overrun()).then_some((bit_depth, color))
}

struct SingleVp9Header {
    header: Vp9FrameHeader,
    is_keyframe: bool,
}

fn parse_single_vp9_header(frame: &[u8]) -> Option<SingleVp9Header> {
    const FRAME_SYNC_CODE: [u8; 3] = [0x49, 0x83, 0x42];
    let mut reader = BitReader::new(frame);
    if reader.read_bits::<u8>(2) != 2 {
        return None;
    }
    let profile_low = reader.read_bits::<u8>(1);
    let profile_high = reader.read_bits::<u8>(1);
    let profile = (profile_high << 1) | profile_low;
    if profile == 3 && reader.read_bit() {
        return None;
    }
    if reader.read_bit() {
        return None; // shows_existing_frame
    }
    let is_keyframe = !reader.read_bit();
    let show_frame = reader.read_bit();
    let error_resilient_mode = reader.read_bit();
    let read_sync_code = |reader: &mut BitReader<'_>| {
        FRAME_SYNC_CODE
            .iter()
            .all(|expected| reader.read_bits::<u8>(8) == *expected)
    };
    let mut header = Vp9FrameHeader {
        profile,
        bit_depth: 8,
        size: Size::default(),
        color_parameters: Vp9ColorParameters::default(),
    };
    if is_keyframe {
        if !read_sync_code(&mut reader) {
            return None;
        }
        let (bit_depth, color) = parse_vp9_color_config(&mut reader, profile)?;
        header.bit_depth = bit_depth;
        header.color_parameters = color;
    } else {
        if show_frame || !reader.read_bit() {
            return None; // not intra-only
        }
        if !error_resilient_mode {
            reader.skip_bits(2); // reset_frame_context
        }
        if !read_sync_code(&mut reader) {
            return None;
        }
        if profile > 0 {
            let (bit_depth, color) = parse_vp9_color_config(&mut reader, profile)?;
            header.bit_depth = bit_depth;
            header.color_parameters = color;
        } else {
            header.color_parameters = Vp9ColorParameters {
                subsampling_x: true,
                subsampling_y: true,
                cicp: CodingIndependentCodePoints {
                    matrix_coefficients: 5,
                    video_full_range: Some(false),
                    ..CodingIndependentCodePoints::default()
                },
            };
        }
        reader.skip_bits(8); // refresh_frame_flags
    }
    let width = reader.read_bits::<u32>(16) + 1;
    let height = reader.read_bits::<u32>(16) + 1;
    header.size = Size::new(width, height);
    (!reader.has_overrun()).then_some(SingleVp9Header { header, is_keyframe })
}

/// Returns the header of the last frame that describes its format in a VP9 coded frame (possibly a superframe).
pub fn parse_vp9_frame_header(coded_frame: &[u8]) -> Option<Vp9FrameHeader> {
    let mut header = None;
    for frame in split_vp9_superframe(coded_frame) {
        if let Some(parsed) = parse_single_vp9_header(frame) {
            header = Some(parsed.header);
        }
    }
    header
}

pub fn vp9_starts_with_keyframe(coded_frame: &[u8]) -> bool {
    let frames = split_vp9_superframe(coded_frame);
    frames
        .first()
        .and_then(|frame| parse_single_vp9_header(frame))
        .is_some_and(|header| header.is_keyframe)
}

/// Builds the VP9 decoder configuration from the first keyframe header.
pub fn vp9_configuration_from_keyframe(data: &[u8]) -> Result<VideoConfig> {
    if !vp9_starts_with_keyframe(data) {
        return Err(MediaCodecError::with_description(
            ErrorCategory::NeedsResubmission,
            "VP9 MediaCodec decoder needs a keyframe to start",
        ));
    }
    let header = parse_vp9_frame_header(data)
        .ok_or_else(|| MediaCodecError::corrupted("Could not parse the VP9 keyframe header"))?;
    if header.bit_depth != 8 || !header.color_parameters.subsampling_x || !header.color_parameters.subsampling_y {
        return Err(MediaCodecError::not_implemented(
            "tenlux-mediacodec supports only 8-bit 4:2:0 VP9",
        ));
    }
    let width = header.size.width();
    let height = header.size.height();
    if width == 0 || height == 0 {
        return Err(MediaCodecError::corrupted("The VP9 keyframe has no usable size"));
    }
    Ok(VideoConfig {
        codec: VideoCodec::Vp9,
        mime: MIME_VP9,
        coded_size: Size::new(width, height),
        display_size: Size::new(width, height),
        csd: Vec::new(),
        nal_unit_length_size: 0,
        reorder_frames: 0,
        color_metadata: ColorMetadata {
            cicp: header.color_parameters.cicp,
        },
    })
}

/// Builds the VP8 decoder configuration from the first keyframe. VP8 has no out-of-band configuration record; the
/// uncompressed keyframe header carries the start code and the 14-bit coded width/height. MediaCodec learns the rest
/// from the bitstream, so the resulting [`VideoConfig`] has no CSD and is submitted as a single frame.
pub fn vp8_configuration_from_keyframe(data: &[u8]) -> Result<VideoConfig> {
    if data.len() < 3 {
        return Err(MediaCodecError::corrupted("VP8 frame is truncated"));
    }
    // Frame tag bit 0: 0 = keyframe, 1 = interframe.
    if data[0] & 1 != 0 {
        return Err(MediaCodecError::with_description(
            ErrorCategory::NeedsResubmission,
            "VP8 MediaCodec decoder needs a keyframe to start",
        ));
    }
    if data.len() < 10 {
        return Err(MediaCodecError::corrupted("VP8 keyframe header is truncated"));
    }
    if data[3..6] != [0x9d, 0x01, 0x2a] {
        return Err(MediaCodecError::corrupted("VP8 keyframe does not contain the start code"));
    }
    let width_field = u16::from_le_bytes([data[6], data[7]]);
    let height_field = u16::from_le_bytes([data[8], data[9]]);
    // The two high bits of each dimension are horizontal/vertical scale factors, which RFC 6386 requires to be zero.
    if width_field & 0xC000 != 0 || height_field & 0xC000 != 0 {
        return Err(MediaCodecError::not_implemented(
            "VP8 keyframe dimension scaling is not supported",
        ));
    }
    let width = u32::from(width_field & 0x3FFF);
    let height = u32::from(height_field & 0x3FFF);
    if width == 0 || height == 0 {
        return Err(MediaCodecError::corrupted("The VP8 keyframe has no usable size"));
    }
    Ok(VideoConfig {
        codec: VideoCodec::Vp8,
        mime: MIME_VP8,
        coded_size: Size::new(width, height),
        display_size: Size::new(width, height),
        csd: Vec::new(),
        nal_unit_length_size: 0,
        reorder_frames: 0,
        color_metadata: ColorMetadata::default(),
    })
}

// ---------------------------------------------------------------------------------------------------------------
// H.263
// ---------------------------------------------------------------------------------------------------------------

/// A picture coding type from the H.263 `PTYPE` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum H263PictureType {
    Intra,
    Inter,
}

/// The source format named by an H.263 picture header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum H263SourceFormat {
    Sqcif,
    Qcif,
    Cif,
    Cif4,
    Cif16,
    Custom,
}

impl H263SourceFormat {
    /// Nominal luma size of a fixed H.263 source format, or `None` for a custom picture format.
    pub const fn size(self) -> Option<Size> {
        match self {
            Self::Sqcif => Some(Size::new(128, 96)),
            Self::Qcif => Some(Size::new(176, 144)),
            Self::Cif => Some(Size::new(352, 288)),
            Self::Cif4 => Some(Size::new(704, 576)),
            Self::Cif16 => Some(Size::new(1408, 1152)),
            Self::Custom => None,
        }
    }
}

/// The fields extracted from an H.263 picture header. Baseline short headers name a fixed source format; the
/// H.263+ extended `PTYPE`/`PLUSPTYPE` form with `UFEP=1` can also carry a custom picture format (`CPFMT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct H263PictureHeader {
    pub temporal_reference: u8,
    pub picture_type: H263PictureType,
    pub source_format: H263SourceFormat,
    /// Coded and display size in luma samples. H.263 has no cropping or conformance window here.
    pub size: Size,
    /// True when the size came from the H.263+ custom picture format (CPFMT) fields.
    pub custom_picture_format: bool,
    /// True when the picture header uses the H.263+ extended `PTYPE` (`PLUSPTYPE`).
    pub plus_ptype: bool,
}

fn h263_standard_format(code: u8) -> Option<(H263SourceFormat, Size)> {
    match code {
        1 => Some((H263SourceFormat::Sqcif, Size::new(128, 96))),
        2 => Some((H263SourceFormat::Qcif, Size::new(176, 144))),
        3 => Some((H263SourceFormat::Cif, Size::new(352, 288))),
        4 => Some((H263SourceFormat::Cif4, Size::new(704, 576))),
        5 => Some((H263SourceFormat::Cif16, Size::new(1408, 1152))),
        _ => None,
    }
}

/// Checks for the byte-aligned 22-bit H.263 picture start code (value `0x20`): the stream starts with
/// `00 00 8x`, because the first 22 bits of the big-endian word `0x00008000` are the PSC and the remaining two
/// bits of the third byte belong to the temporal reference. This is the same test as
/// `(word & 0xFFFFFC00) == 0x00008000`.
pub fn h263_starts_with_picture_start_code(data: &[u8]) -> bool {
    data.len() >= 3 && data[0] == 0 && data[1] == 0 && (data[2] & 0xFC) == 0x80
}

fn h263_read_baseline_ptype(
    reader: &mut BitReader<'_>,
    format: u8,
    temporal_reference: u8,
) -> Result<H263PictureHeader> {
    let (source_format, size) = h263_standard_format(format)
        .ok_or_else(|| MediaCodecError::corrupted("H.263 PTYPE uses the forbidden source format code (0)"))?;
    // Remaining baseline PTYPE bits: picture coding type (0 = intra, 1 = inter), unrestricted/long motion
    // vectors, syntax-based arithmetic coding, advanced prediction and the PB-frame flag.
    let picture_type = if reader.read_bit() {
        H263PictureType::Inter
    } else {
        H263PictureType::Intra
    };
    let _long_vectors = reader.read_bit();
    let _syntax_based_arithmetic_coding = reader.read_bit();
    let _advanced_prediction = reader.read_bit();
    let pb_frame = reader.read_bit();
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("H.263 baseline PTYPE is truncated"));
    }
    if pb_frame {
        return Err(MediaCodecError::not_implemented("H.263 PB-frames are not supported"));
    }
    Ok(H263PictureHeader {
        temporal_reference,
        picture_type,
        source_format,
        size,
        custom_picture_format: false,
        plus_ptype: false,
    })
}

/// Parses the first picture header of a byte-aligned H.263 access unit. The access unit must start with the
/// picture start code; no leading zeros or container framing are skipped.
///
/// Supported picture headers are the H.263 baseline `PTYPE` (fixed SQCIF/QCIF/CIF/4CIF/16CIF source formats), the
/// H.263+ `PLUSPTYPE` with `UFEP=1` for those fixed formats, and the H.263+ custom picture format (`CPFMT`) with
/// `UFEP=1`. PB-frames, improved PB-frames, B-pictures and enhancement-layer pictures are not interpreted and
/// return `NotImplemented`. A `PLUSPTYPE` with `UFEP=0` does not repeat the source format; an intra picture in
/// that form returns `NotImplemented` because the size is only known from a previous picture.
pub fn h263_picture_header(data: &[u8]) -> Result<H263PictureHeader> {
    if !h263_starts_with_picture_start_code(data) {
        return Err(MediaCodecError::corrupted(
            "H.263 picture does not start with the 22-bit picture start code (00 00 8x)",
        ));
    }
    let mut reader = BitReader::new(data);
    let picture_start_code = reader.read_bits::<u32>(22);
    debug_assert_eq!(picture_start_code, 0x20);
    let temporal_reference = reader.read_bits::<u8>(8);

    // PTYPE, first 8 of its 13 bits: marker (1), H.263 id (0), split-screen, camera and freeze-picture flags,
    // followed by the 3-bit source format code.
    let marker = reader.read_bit();
    let h263_identifier = reader.read_bit();
    let _split_screen_indicator = reader.read_bit();
    let _camera_indicator = reader.read_bit();
    let _freeze_picture_release = reader.read_bit();
    let format = reader.read_bits::<u8>(3);
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("H.263 picture header is truncated in PTYPE"));
    }
    if !marker {
        return Err(MediaCodecError::corrupted("H.263 PTYPE marker bit is not set"));
    }
    if h263_identifier {
        return Err(MediaCodecError::corrupted("H.263 PTYPE identifier bit is set"));
    }

    if format != 6 && format != 7 {
        return h263_read_baseline_ptype(&mut reader, format, temporal_reference);
    }

    // H.263+ extended PTYPE: UFEP (3 bits), then when UFEP=1 the 18-bit OPPTYPE and the 9-bit MPPTYPE.
    let ufep = reader.read_bits::<u8>(3);
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("H.263+ picture header is truncated in UFEP"));
    }
    if ufep > 1 {
        return Err(MediaCodecError::corrupted(format!("H.263+ UFEP value {ufep} is reserved")));
    }

    let mut opptype_format = None;
    if ufep == 1 {
        let format = reader.read_bits::<u8>(3);
        let _custom_picture_clock_frequency = reader.read_bit();
        let _unrestricted_motion_vectors = reader.read_bit();
        let _syntax_based_arithmetic_coding = reader.read_bit();
        let _advanced_prediction = reader.read_bit();
        let _advanced_intra_coding = reader.read_bit();
        let _deblocking_filter = reader.read_bit();
        let _slice_structured = reader.read_bit();
        let _reference_picture_selection = reader.read_bit();
        let _independent_segment_decoding = reader.read_bit();
        let _alternative_inter_vlc = reader.read_bit();
        let _modified_quantization = reader.read_bit();
        let opptype_marker = reader.read_bit();
        reader.skip_bits(3);
        if reader.has_overrun() {
            return Err(MediaCodecError::corrupted("H.263+ OPPTYPE is truncated"));
        }
        if !opptype_marker {
            return Err(MediaCodecError::corrupted("H.263+ OPPTYPE marker bit is not set"));
        }
        opptype_format = Some(format);
    }

    // MPPTYPE: picture type code (3 bits), reserved (2 bits), no_rounding (1 bit), reserved (4 bits).
    let picture_type_code = reader.read_bits::<u8>(3);
    reader.skip_bits(2);
    let _no_rounding = reader.read_bit();
    reader.skip_bits(4);
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("H.263+ MPPTYPE is truncated"));
    }
    let picture_type = match picture_type_code {
        0 => H263PictureType::Intra,
        1 => H263PictureType::Inter,
        2 => return Err(MediaCodecError::not_implemented("H.263+ improved PB-frames are not supported")),
        3 => return Err(MediaCodecError::not_implemented("H.263+ B-pictures are not supported")),
        4 | 5 => {
            return Err(MediaCodecError::not_implemented(
                "H.263+ enhancement-layer pictures (EI/EP) are not supported",
            ));
        }
        _ => return Err(MediaCodecError::corrupted("H.263+ MPPTYPE uses a reserved picture type")),
    };
    let Some(opptype_format) = opptype_format else {
        return Err(if picture_type == H263PictureType::Inter {
            MediaCodecError::with_description(
                ErrorCategory::NeedsResubmission,
                "H.263 MediaCodec decoder needs an intra picture to start",
            )
        } else {
            MediaCodecError::not_implemented(
                "H.263+ picture header without OPPTYPE (UFEP=0) does not carry the picture size; \
                 the first picture must use UFEP=1",
            )
        });
    };

    let source_format = if opptype_format == 6 {
        H263SourceFormat::Custom
    } else {
        h263_standard_format(opptype_format).map(|(format, _)| format).ok_or_else(|| {
            MediaCodecError::corrupted("H.263+ OPPTYPE uses the forbidden (0) or reserved (7) source format code")
        })?
    };
    let size = if source_format == H263SourceFormat::Custom {
        // CPFMT: aspect_ratio_info (4 bits), width (9 bits, in units of 4 minus 1), marker, height (9 bits, in
        // units of 4), optional extended pixel aspect ratio (8+8 bits).
        let aspect_ratio_info = reader.read_bits::<u8>(4);
        let width_field = reader.read_bits::<u16>(9);
        let width_marker = reader.read_bit();
        let height_field = reader.read_bits::<u16>(9);
        if reader.has_overrun() {
            return Err(MediaCodecError::corrupted("H.263+ custom picture format (CPFMT) is truncated"));
        }
        if !width_marker {
            return Err(MediaCodecError::corrupted("H.263+ CPFMT marker bit is not set"));
        }
        if aspect_ratio_info == 15 {
            reader.skip_bits(16); // par_width, par_height
            if reader.has_overrun() {
                return Err(MediaCodecError::corrupted("H.263+ CPFMT pixel aspect ratio is truncated"));
            }
        }
        let width = (u32::from(width_field) + 1) * 4;
        let height = u32::from(height_field) * 4;
        if width == 0 || height == 0 {
            return Err(MediaCodecError::corrupted("H.263+ CPFMT states a zero picture size"));
        }
        Size::new(width, height)
    } else {
        h263_standard_format(opptype_format)
            .map(|(_, size)| size)
            .ok_or_else(|| MediaCodecError::corrupted("H.263+ OPPTYPE uses a reserved source format code"))?
    };

    Ok(H263PictureHeader {
        temporal_reference,
        picture_type,
        source_format,
        size,
        custom_picture_format: source_format == H263SourceFormat::Custom,
        plus_ptype: true,
    })
}

/// Builds the H.263 decoder configuration from the first intra picture. H.263 has no decoder-specific data
/// (`csd` is empty and `nal_unit_length_size` is 0); the width and height come from the baseline short header's
/// source format bits or from the H.263+ custom picture format (`CPFMT`). Changes of picture size later in the
/// stream are not detected: the decoder is built once and the access units are submitted whole.
pub fn h263_configuration_from_picture_header(data: &[u8]) -> Result<VideoConfig> {
    let header = h263_picture_header(data)?;
    if header.picture_type != H263PictureType::Intra {
        return Err(MediaCodecError::with_description(
            ErrorCategory::NeedsResubmission,
            "H.263 MediaCodec decoder needs an intra picture to start",
        ));
    }
    if header.size.width() == 0 || header.size.height() == 0 {
        return Err(MediaCodecError::corrupted("H.263 picture header states a zero picture size"));
    }
    Ok(VideoConfig {
        codec: VideoCodec::H263,
        mime: MIME_H263,
        coded_size: header.size,
        display_size: header.size,
        csd: Vec::new(),
        nal_unit_length_size: 0,
        reorder_frames: 0,
        color_metadata: ColorMetadata::default(),
    })
}

// ---------------------------------------------------------------------------------------------------------------
// MPEG-4 Part 2 (ISO/IEC 14496-2)
// ---------------------------------------------------------------------------------------------------------------

const ES_DESCRIPTOR_TAG: u8 = 0x03;
const DECODER_CONFIG_DESCRIPTOR_TAG: u8 = 0x04;
const DECODER_SPECIFIC_INFO_TAG: u8 = 0x05;
const MAXIMUM_DESCRIPTOR_LENGTH_BYTES: usize = 4;
const DECODER_CONFIG_FIXED_FIELDS_LENGTH: usize = 13;
const MPEG4_VISUAL_OBJECT_SEQUENCE_START_CODE: u8 = 0xB0;
const MPEG4_VOL_START_CODE_FIRST: u8 = 0x20;
const MPEG4_VOL_START_CODE_LAST: u8 = 0x2F;

/// Reads one MPEG-4 descriptor (tag, expandable size of 1..=4 bytes, payload). Returns the tag, the payload and
/// the offset just past the descriptor within `data`.
fn read_mpeg4_descriptor(data: &[u8], offset: usize) -> Result<(u8, &[u8], usize)> {
    let remaining = data
        .get(offset..)
        .ok_or_else(|| MediaCodecError::corrupted("ESDS descriptor offset is past the end of the input"))?;
    let Some(&tag) = remaining.first() else {
        return Err(MediaCodecError::corrupted("ESDS descriptor tag is truncated"));
    };
    let mut cursor = 1usize;
    let mut length = 0usize;
    let mut length_bytes = 0usize;
    loop {
        let Some(&byte) = remaining.get(cursor) else {
            return Err(MediaCodecError::corrupted("ESDS descriptor length is truncated"));
        };
        cursor += 1;
        length_bytes += 1;
        length = (length << 7) | usize::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            break;
        }
        if length_bytes == MAXIMUM_DESCRIPTOR_LENGTH_BYTES {
            return Err(MediaCodecError::corrupted("ESDS descriptor length uses more than four bytes"));
        }
    }
    let end = cursor
        .checked_add(length)
        .ok_or_else(|| MediaCodecError::corrupted("ESDS descriptor length overflows"))?;
    if end > remaining.len() {
        return Err(MediaCodecError::corrupted(format!(
            "ESDS descriptor 0x{tag:02X} is truncated: its length exceeds the input"
        )));
    }
    Ok((tag, &remaining[cursor..end], offset + end))
}

fn decoder_specific_info_in_decoder_config(content: &[u8]) -> Result<Option<Vec<u8>>> {
    if content.len() < DECODER_CONFIG_FIXED_FIELDS_LENGTH {
        return Err(MediaCodecError::corrupted("ESDS DecoderConfigDescriptor is truncated"));
    }
    // objectTypeIndication (1), streamType/upStream/reserved (1), bufferSizeDB (3), maxBitrate (4), avgBitrate (4).
    let mut offset = DECODER_CONFIG_FIXED_FIELDS_LENGTH;
    while offset < content.len() {
        let (tag, payload, next) = read_mpeg4_descriptor(content, offset)?;
        if tag == DECODER_SPECIFIC_INFO_TAG {
            if payload.is_empty() {
                return Err(MediaCodecError::corrupted("ESDS DecoderSpecificInfo is empty"));
            }
            return Ok(Some(payload.to_vec()));
        }
        offset = next;
    }
    Ok(None)
}

/// Extracts the MPEG-4 `DecoderSpecificInfo` (descriptor tag `0x05`) from an `esds` box payload.
///
/// The input is either a complete ISO-BMFF `esds` box (4-byte box size, `"esds"` type, then the FullBox payload), the
/// FullBox payload itself (4-byte version/flags followed by an `ES_Descriptor`, tag `0x03`) or a bare
/// `ES_Descriptor` starting with tag `0x03`. The descriptor nesting is
/// `ES_Descriptor (0x03)` → `DecoderConfigDescriptor (0x04)` → `DecoderSpecificInfo (0x05)`; the optional ES
/// descriptor fields (stream dependence, URL, OCR stream) and unknown sibling descriptors are skipped. Descriptor
/// lengths may use one to four bytes.
///
/// The returned bytes are the **only** content of `DecoderSpecificInfo` (normally the MPEG-4 Visual VOS/VOL
/// start-code sequence), never the surrounding `esds` box or descriptor headers. The `objectTypeIndication` is not
/// checked by this generic extractor; for `video/mp4v-es` it is normally `0x20`.
pub fn parse_esds_decoder_specific_info(esds: &[u8]) -> Result<Vec<u8>> {
    // Also accept the complete box (`size` + "esds" + FullBox payload), not only its payload.
    let esds = if esds.len() >= 8 && &esds[4..8] == b"esds" {
        let box_size = u32::from_be_bytes([esds[0], esds[1], esds[2], esds[3]]) as usize;
        let end = if box_size == 0 { esds.len() } else { box_size };
        if end < 8 || end > esds.len() {
            return Err(MediaCodecError::corrupted("esds box is truncated or has an invalid size"));
        }
        &esds[8..end]
    } else {
        esds
    };
    let es_descriptor = if esds.first() == Some(&ES_DESCRIPTOR_TAG) {
        esds
    } else if esds.len() >= 5 && esds[4] == ES_DESCRIPTOR_TAG {
        if esds[0] != 0 {
            return Err(MediaCodecError::not_implemented(format!(
                "ESDS FullBox version {} is not supported",
                esds[0]
            )));
        }
        &esds[4..]
    } else {
        return Err(MediaCodecError::corrupted(
            "ESDS does not start with an ES_Descriptor (tag 0x03) or with a FullBox header followed by one",
        ));
    };

    let (tag, es, _) = read_mpeg4_descriptor(es_descriptor, 0)?;
    if tag != ES_DESCRIPTOR_TAG {
        return Err(MediaCodecError::corrupted("ESDS does not start with an ES_Descriptor (tag 0x03)"));
    }
    if es.len() < 3 {
        return Err(MediaCodecError::corrupted("ESDS ES_Descriptor is truncated"));
    }
    let flags = es[2];
    let mut cursor = 3usize;
    if flags & 0x80 != 0 {
        // streamDependenceFlag: dependsOn_ES_ID (16 bits).
        cursor = cursor
            .checked_add(2)
            .ok_or_else(|| MediaCodecError::corrupted("ESDS ES_Descriptor optional fields overflow"))?;
    }
    if flags & 0x40 != 0 {
        // URL_Flag: URLlength (8 bits) followed by URLstring.
        let url_length = *es
            .get(cursor)
            .ok_or_else(|| MediaCodecError::corrupted("ESDS ES_Descriptor URLlength is missing"))?;
        cursor = cursor
            .checked_add(1)
            .and_then(|value| value.checked_add(usize::from(url_length)))
            .ok_or_else(|| MediaCodecError::corrupted("ESDS ES_Descriptor URLstring overflows"))?;
    }
    if flags & 0x20 != 0 {
        // OCRstreamFlag: OCR_ES_ID (16 bits).
        cursor = cursor
            .checked_add(2)
            .ok_or_else(|| MediaCodecError::corrupted("ESDS ES_Descriptor optional fields overflow"))?;
    }
    if cursor > es.len() {
        return Err(MediaCodecError::corrupted("ESDS ES_Descriptor optional fields are truncated"));
    }

    let mut decoder_specific_info = None;
    while cursor < es.len() {
        let (tag, payload, next) = read_mpeg4_descriptor(es, cursor)?;
        if tag == DECODER_CONFIG_DESCRIPTOR_TAG && decoder_specific_info.is_none() {
            decoder_specific_info = decoder_specific_info_in_decoder_config(payload)?;
        }
        cursor = next;
    }
    decoder_specific_info.ok_or_else(|| {
        MediaCodecError::corrupted(
            "ESDS has no DecoderSpecificInfo (tag 0x05) inside a DecoderConfigDescriptor (tag 0x04)",
        )
    })
}

/// Fields of an MPEG-4 Part 2 Video Object Layer header needed for `MediaFormat` configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mpeg4VolHeader {
    pub video_object_type_indication: u8,
    pub video_object_layer_verid: u8,
    pub aspect_ratio_info: u8,
    pub vop_time_increment_resolution: u16,
    pub fixed_vop_rate: bool,
    pub width: u32,
    pub height: u32,
}

fn mpeg4_find_start_code(data: &[u8], predicate: impl Fn(u8) -> bool) -> Option<usize> {
    data.windows(4)
        .position(|window| window[0] == 0 && window[1] == 0 && window[2] == 1 && predicate(window[3]))
}

fn mpeg4_check_marker(reader: &mut BitReader<'_>, field: &str) -> Result<()> {
    let marker = reader.read_bit();
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted(format!(
            "MPEG-4 VOL header is truncated before {field}"
        )));
    }
    if !marker {
        return Err(MediaCodecError::corrupted(format!(
            "MPEG-4 VOL marker bit is not set ({field})"
        )));
    }
    Ok(())
}

/// Parses the first MPEG-4 Part 2 Video Object Layer header found in `data` (a bare VOL header or a
/// `DecoderSpecificInfo` containing VOS/Visual Object/VOL start codes). Only rectangular video object layer
/// shapes are interpreted; binary/shape-coded or grayscale VOLs return `NotImplemented`. Parsing stops after the
/// 13-bit `video_object_layer_width`/`video_object_layer_height` fields and their marker bits.
pub fn parse_mpeg4_vol(data: &[u8]) -> Result<Mpeg4VolHeader> {
    let vol_start = mpeg4_find_start_code(data, |code| {
        (MPEG4_VOL_START_CODE_FIRST..=MPEG4_VOL_START_CODE_LAST).contains(&code)
    })
    .ok_or_else(|| MediaCodecError::corrupted("MPEG-4 data has no VOL start code (00 00 01 20..2F)"))?;
    let mut reader = BitReader::new(&data[vol_start + 4..]);

    let _random_accessible_vol = reader.read_bit();
    let video_object_type_indication = reader.read_bits::<u8>(8);
    let is_object_layer_identifier = reader.read_bit();
    let video_object_layer_verid = if is_object_layer_identifier {
        let version = reader.read_bits::<u8>(4);
        reader.skip_bits(3); // video_object_layer_priority
        version
    } else {
        1
    };
    let aspect_ratio_info = reader.read_bits::<u8>(4);
    if aspect_ratio_info == 15 {
        reader.skip_bits(16); // par_width, par_height
    }
    let vol_control_parameters = reader.read_bit();
    if vol_control_parameters {
        reader.skip_bits(2); // chroma_format
        let _low_delay = reader.read_bit();
        let vbv_parameters = reader.read_bit();
        if vbv_parameters {
            reader.skip_bits(15); // first_half_bit_rate
            mpeg4_check_marker(&mut reader, "after first_half_bit_rate")?;
            reader.skip_bits(15); // latter_half_bit_rate
            mpeg4_check_marker(&mut reader, "after latter_half_bit_rate")?;
            reader.skip_bits(15); // first_half_vbv_buffer_size
            mpeg4_check_marker(&mut reader, "after first_half_vbv_buffer_size")?;
            reader.skip_bits(3); // latter_half_vbv_buffer_size
            reader.skip_bits(11); // first_half_vbv_occupancy
            mpeg4_check_marker(&mut reader, "after first_half_vbv_occupancy")?;
            reader.skip_bits(15); // latter_half_vbv_occupancy
            mpeg4_check_marker(&mut reader, "after latter_half_vbv_occupancy")?;
        }
    }
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("MPEG-4 VOL header is truncated in its control parameters"));
    }

    let video_object_layer_shape = reader.read_bits::<u8>(2);
    if video_object_layer_shape != 0 {
        return Err(MediaCodecError::not_implemented(format!(
            "only rectangular MPEG-4 VOL shape is supported (shape code {video_object_layer_shape})"
        )));
    }
    mpeg4_check_marker(&mut reader, "before vop_time_increment_resolution")?;
    let vop_time_increment_resolution = reader.read_bits::<u16>(16);
    if vop_time_increment_resolution == 0 {
        return Err(MediaCodecError::corrupted("MPEG-4 VOL vop_time_increment_resolution is zero"));
    }
    mpeg4_check_marker(&mut reader, "before fixed_vop_rate")?;
    let fixed_vop_rate = reader.read_bit();
    if fixed_vop_rate {
        // fixed_vop_time_increment uses ceil(log2(vop_time_increment_resolution)) bits, at least one.
        let time_increment_bits = if vop_time_increment_resolution > 1 {
            (u32::BITS - u32::from(vop_time_increment_resolution - 1).leading_zeros()) as usize
        } else {
            1
        };
        reader.skip_bits(time_increment_bits);
    }
    mpeg4_check_marker(&mut reader, "before video_object_layer_width")?;
    let width = u32::from(reader.read_bits::<u16>(13));
    mpeg4_check_marker(&mut reader, "before video_object_layer_height")?;
    let height = u32::from(reader.read_bits::<u16>(13));
    mpeg4_check_marker(&mut reader, "after video_object_layer_height")?;
    if width == 0 || height == 0 {
        return Err(MediaCodecError::corrupted("MPEG-4 VOL states a zero width or height"));
    }
    Ok(Mpeg4VolHeader {
        video_object_type_indication,
        video_object_layer_verid,
        aspect_ratio_info,
        vop_time_increment_resolution,
        fixed_vop_rate,
        width,
        height,
    })
}

/// Builds the MPEG-4 Part 2 decoder configuration from the `DecoderSpecificInfo` bytes (`codec_private` /
/// `csd-0`): the VOS/VOL start-code sequence extracted from the ESDS, not the whole `esds` box.
///
/// `csd-0` is set to `data` verbatim. When the bytes contain a rectangular VOL start code (`00 00 01 20..2F`),
/// `coded_size` and `display_size` are read from the VOL width/height fields. A decoder-specific sequence with
/// only a VOS start code (`00 00 01 B0`) and no VOL is accepted with 0x0 sizes (MediaCodec then learns the size
/// from the bitstream, like the AV1 path); malformed or non-rectangular VOL headers are errors. Input without
/// any VOS or VOL start code is `Corrupted`. In-band VOL headers in later access units are not detected and do
/// not reconfigure the decoder.
pub fn mpeg4_configuration_from_codec_private(data: &[u8]) -> Result<VideoConfig> {
    if data.is_empty() {
        return Err(MediaCodecError::corrupted("MPEG-4 decoder-specific information is empty"));
    }
    let has_vos_start_code = mpeg4_find_start_code(data, |code| {
        code == MPEG4_VISUAL_OBJECT_SEQUENCE_START_CODE
    })
    .is_some();
    let has_vol_start_code = mpeg4_find_start_code(data, |code| {
        (MPEG4_VOL_START_CODE_FIRST..=MPEG4_VOL_START_CODE_LAST).contains(&code)
    })
    .is_some();
    if !has_vos_start_code && !has_vol_start_code {
        return Err(MediaCodecError::corrupted(
            "MPEG-4 decoder-specific information has neither a VOS (00 00 01 B0) nor a VOL (00 00 01 20..2F) \
             start code",
        ));
    }
    let size = if has_vol_start_code {
        let vol = parse_mpeg4_vol(data)?;
        Size::new(vol.width, vol.height)
    } else {
        Size::new(0, 0)
    };
    Ok(VideoConfig {
        codec: VideoCodec::Mpeg4,
        mime: MIME_MPEG4,
        coded_size: size,
        display_size: size,
        csd: vec![data.to_vec()],
        nal_unit_length_size: 0,
        reorder_frames: 0,
        color_metadata: ColorMetadata::default(),
    })
}

/// Alias of [`mpeg4_configuration_from_codec_private`] matching the `parse_*_configuration` naming used by the
/// other codecs.
pub fn parse_mpeg4_configuration(data: &[u8]) -> Result<VideoConfig> {
    mpeg4_configuration_from_codec_private(data)
}

/// Convenience: extracts the `DecoderSpecificInfo` from an `esds` box payload (or bare `ES_Descriptor`) and builds
/// the MPEG-4 `VideoConfig` from it. The resulting `csd-0` is the extracted decoder-specific sequence, never the
/// whole `esds` box.
pub fn mpeg4_configuration_from_esds(esds: &[u8]) -> Result<VideoConfig> {
    let decoder_specific_info = parse_esds_decoder_specific_info(esds)?;
    mpeg4_configuration_from_codec_private(&decoder_specific_info)
}

/// Parses the configuration known before the first frame. VP8, VP9 and H.263 require a keyframe/intra picture and
/// therefore return `NotImplemented` here; use [`vp8_configuration_from_keyframe`],
/// [`vp9_configuration_from_keyframe`] or [`h263_configuration_from_picture_header`] instead. MPEG-4 Part 2 accepts
/// its ESDS `DecoderSpecificInfo` bytes.
pub fn parse_video_configuration(codec: VideoCodec, initialization_data: &[u8]) -> Result<VideoConfig> {
    match codec {
        VideoCodec::H264 => parse_h264_configuration(initialization_data),
        VideoCodec::H265 => parse_h265_configuration(initialization_data),
        VideoCodec::Vp9 => Err(MediaCodecError::not_implemented(
            "VP9 MediaCodec decoder is configured lazily from its first keyframe",
        )),
        VideoCodec::Vp8 => Err(MediaCodecError::not_implemented(
            "VP8 MediaCodec decoder is configured lazily from its first keyframe",
        )),
        VideoCodec::Av1 => parse_av1_configuration(initialization_data),
        VideoCodec::H263 => Err(MediaCodecError::not_implemented(
            "H.263 MediaCodec decoder is configured lazily from its first intra picture and has no CSD",
        )),
        VideoCodec::Mpeg4 => mpeg4_configuration_from_codec_private(initialization_data),
    }
}

/// Splits one access unit into NAL units for separate queueing (needed by some MediaTek decoders). VP8, VP9, AV1,
/// H.263 and MPEG-4 Part 2 are byte streams, not NAL streams, and are returned as a single unit unchanged.
pub fn frame_nal_units(codec: VideoCodec, data: &[u8], nal_unit_length_size: u8) -> Result<Vec<&[u8]>> {
    if data.is_empty() {
        return Err(MediaCodecError::corrupted("A coded frame has no data"));
    }
    match codec {
        VideoCodec::H264 | VideoCodec::H265 => {
            let annex_b = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);
            let units: Vec<&[u8]> = if annex_b {
                AnnexBNalUnits::new(data).collect()
            } else {
                let mut iterator = LengthPrefixedNalUnits::new(data, nal_unit_length_size);
                let units = iterator.by_ref().collect::<Vec<_>>();
                if iterator.has_error() {
                    return Err(MediaCodecError::corrupted(
                        "A coded frame has a malformed NAL unit length",
                    ));
                }
                units
            };
            if units.is_empty() {
                return Err(MediaCodecError::corrupted("A coded frame has no NAL units"));
            }
            Ok(units)
        }
        VideoCodec::Vp9 => Ok(vec![data]),
        VideoCodec::Vp8 | VideoCodec::Av1 | VideoCodec::H263 | VideoCodec::Mpeg4 => Ok(vec![data]),
    }
}

pub fn nal_unit_is_parameter_set(codec: VideoCodec, nal_unit: &[u8]) -> bool {
    let Some(&first) = nal_unit.first() else {
        return false;
    };
    match codec {
        VideoCodec::H264 => matches!(first & 0x1F, 7 | 8),
        VideoCodec::H265 => nal_unit.len() >= 2 && matches!((first >> 1) & 0x3F, 32..=34),
        VideoCodec::Vp9 => false,
        VideoCodec::Vp8 | VideoCodec::Av1 => false,
        VideoCodec::H263 | VideoCodec::Mpeg4 => false,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// AV1
// ---------------------------------------------------------------------------------------------------------------

/// The parsed `av1C` (AV1CodecConfigurationRecord) box, enough to build an Android AV1 MediaFormat CSD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1CodecConfiguration {
    pub profile: u8,
    pub level: u8,
    pub tier: u8,
    pub bit_depth: u8,
    pub monochrome: bool,
    pub chroma_subsampling_x: bool,
    pub chroma_subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub initial_presentation_delay_minus_one: Option<u8>,
    pub config_obus: Vec<u8>,
}

/// Dimensions and profile parsed from an AV1 Sequence Header OBU (`OBU_SEQUENCE_HEADER`, type 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1SequenceHeader {
    pub profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    /// `max_frame_width_minus_1 + 1` from the sequence header.
    pub width: u32,
    /// `max_frame_height_minus_1 + 1` from the sequence header.
    pub height: u32,
}

const AV1_OBU_SEQUENCE_HEADER: u8 = 1;

fn av1_read_leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for index in 0..8 {
        let &byte = data.get(index)?;
        value |= u64::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

fn av1_read_uvlc(reader: &mut BitReader<'_>) -> Result<u64> {
    let mut leading_zeros = 0u32;
    while !reader.read_bit() {
        if reader.has_overrun() {
            return Err(MediaCodecError::corrupted("AV1 sequence header timing info is truncated"));
        }
        leading_zeros += 1;
        if leading_zeros >= 32 {
            return Err(MediaCodecError::corrupted("AV1 sequence header uvlc value is too long"));
        }
    }
    let suffix = if leading_zeros == 0 {
        0
    } else {
        let suffix = reader.read_bits::<u64>(leading_zeros as usize);
        if reader.has_overrun() {
            return Err(MediaCodecError::corrupted("AV1 sequence header timing info is truncated"));
        }
        suffix
    };
    Ok(((1u64 << leading_zeros) - 1) + suffix)
}

/// Splits an OBU byte stream (the `configOBUs` field of an `av1C` record or one temporal unit) into
/// `(obu_type, obu_payload)` pairs. Supports the `obu_extension_flag` byte and both sized and unsized OBUs.
fn av1_obus(data: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    let mut obus = Vec::new();
    let mut cursor = 0usize;
    while cursor < data.len() {
        let header = data[cursor];
        if header & 0x80 != 0 {
            return Err(MediaCodecError::corrupted("AV1 OBU has the forbidden bit set"));
        }
        let obu_type = (header >> 3) & 0x0F;
        let extension_flag = header & 0x04 != 0;
        let has_size_field = header & 0x02 != 0;
        cursor += 1;
        if extension_flag {
            if cursor >= data.len() {
                return Err(MediaCodecError::corrupted("AV1 OBU extension header is truncated"));
            }
            cursor += 1;
        }
        if has_size_field {
            let Some((size, consumed)) = av1_read_leb128(&data[cursor..]) else {
                return Err(MediaCodecError::corrupted(
                    "AV1 OBU size field is truncated or longer than 8 bytes",
                ));
            };
            cursor += consumed;
            let size = usize::try_from(size)
                .map_err(|_| MediaCodecError::corrupted("AV1 OBU size does not fit in memory"))?;
            let end = cursor
                .checked_add(size)
                .filter(|&end| end <= data.len())
                .ok_or_else(|| MediaCodecError::corrupted("AV1 OBU payload is truncated"))?;
            obus.push((obu_type, &data[cursor..end]));
            cursor = end;
        } else {
            // An unsized OBU runs to the end of the buffer (allowed for the last OBU of a temporal unit).
            obus.push((obu_type, &data[cursor..]));
            cursor = data.len();
        }
    }
    Ok(obus)
}

/// Parses an AV1 Sequence Header OBU payload (the bytes after the OBU header and size field) up to
/// `max_frame_height_minus_1` and returns the sequence's coded dimensions. Only the fields up to the dimensions
/// are read; timing/decoder-model and operating-point information are skipped structurally. Truncated or
/// overlong headers return `Corrupted`.
pub fn parse_av1_sequence_header(payload: &[u8]) -> Result<Av1SequenceHeader> {
    let mut reader = BitReader::new(payload);
    let profile = reader.read_bits::<u8>(3);
    let still_picture = reader.read_bit();
    let reduced_still_picture_header = reader.read_bit();
    if reduced_still_picture_header {
        reader.skip_bits(5); // seq_level_idx[0]
    } else {
        let timing_info_present_flag = reader.read_bit();
        let mut decoder_model_info_present_flag = false;
        let mut buffer_delay_length_minus_1 = 0usize;
        if timing_info_present_flag {
            reader.skip_bits(32); // num_units_in_display_tick
            reader.skip_bits(32); // time_scale
            if reader.read_bit() {
                av1_read_uvlc(&mut reader)?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present_flag = reader.read_bit();
            if decoder_model_info_present_flag {
                buffer_delay_length_minus_1 = usize::from(reader.read_bits::<u8>(5));
                reader.skip_bits(32); // num_units_in_decoding_tick
                reader.skip_bits(5); // buffer_removal_time_length_minus_1
                reader.skip_bits(5); // frame_presentation_time_length_minus_1
            }
        }
        let initial_display_delay_present_flag = reader.read_bit();
        let operating_points_cnt_minus_1 = reader.read_bits::<u8>(5);
        for _ in 0..=operating_points_cnt_minus_1 {
            reader.skip_bits(12); // operating_point_idc[i]
            let seq_level_idx = reader.read_bits::<u8>(5);
            if seq_level_idx > 7 {
                reader.skip_bits(1); // seq_tier[i]
            }
            if decoder_model_info_present_flag && reader.read_bit() {
                // operating_parameters_info(i)
                reader.skip_bits(buffer_delay_length_minus_1 + 1); // decoder_buffer_delay
                reader.skip_bits(buffer_delay_length_minus_1 + 1); // encoder_buffer_delay
                reader.skip_bits(1); // low_delay_mode_flag
            }
            if initial_display_delay_present_flag && reader.read_bit() {
                reader.skip_bits(4); // initial_display_delay_minus_1[i]
            }
        }
    }
    let frame_width_bits_minus_1 = usize::from(reader.read_bits::<u8>(4));
    let frame_height_bits_minus_1 = usize::from(reader.read_bits::<u8>(4));
    let max_frame_width_minus_1 = reader.read_bits::<u32>(frame_width_bits_minus_1 + 1);
    let max_frame_height_minus_1 = reader.read_bits::<u32>(frame_height_bits_minus_1 + 1);
    if reader.has_overrun() {
        return Err(MediaCodecError::corrupted("AV1 sequence header is truncated"));
    }
    Ok(Av1SequenceHeader {
        profile,
        still_picture,
        reduced_still_picture_header,
        width: max_frame_width_minus_1
            .checked_add(1)
            .ok_or_else(|| MediaCodecError::corrupted("AV1 sequence header width overflows"))?,
        height: max_frame_height_minus_1
            .checked_add(1)
            .ok_or_else(|| MediaCodecError::corrupted("AV1 sequence header height overflows"))?,
    })
}

/// Walks an OBU sequence (`av1C` `configOBUs` or a temporal unit / first frame) and returns the first
/// Sequence Header OBU's dimensions. Returns `Ok(None)` when the data contains no sequence header; malformed OBU
/// framing or a truncated sequence header returns `Corrupted`.
pub fn av1_sequence_header_from_obus(data: &[u8]) -> Result<Option<Av1SequenceHeader>> {
    for (obu_type, payload) in av1_obus(data)? {
        if obu_type == AV1_OBU_SEQUENCE_HEADER {
            return parse_av1_sequence_header(payload).map(Some);
        }
    }
    Ok(None)
}

/// Parses the `av1C` box (AV1CodecConfigurationRecord, ISO-BMFF) the way Android's MediaCodec accepts it as
/// `csd-0`. The record is a 4-byte fixed header followed by an optional `initial_presentation_delay` byte and,
/// for version 1, `configOBUs` that run verbatim to the end of the record — there is **no** length prefix in
/// front of `configOBUs` (ISO/IEC 14496-15 `AV1CodecConfigurationRecord`). The CSD bytes are the whole record.
pub fn parse_av1_codec_configuration(data: &[u8]) -> Result<Av1CodecConfiguration> {
    if data.len() < 4 {
        return Err(MediaCodecError::corrupted("AV1 codec configuration is truncated"));
    }
    let marker_and_version = data[0];
    if marker_and_version & 0x80 == 0 {
        return Err(MediaCodecError::corrupted("AV1 codec configuration marker bit is not set"));
    }
    let version = marker_and_version & 0x7F;
    if version > 1 {
        return Err(MediaCodecError::not_implemented(format!(
            "AV1 codec configuration version {version} is not supported"
        )));
    }
    let byte1 = data[1];
    let profile = byte1 >> 5;
    let level = byte1 & 0x1F;
    let byte2 = data[2];
    let tier = byte2 >> 7;
    let high_bitdepth = (byte2 >> 6) & 1;
    let twelve_bit = (byte2 >> 5) & 1;
    let bit_depth = if twelve_bit != 0 { 12 } else if high_bitdepth != 0 { 10 } else { 8 };
    let monochrome = (byte2 >> 4) & 1 != 0;
    let chroma_subsampling_x = (byte2 >> 3) & 1 != 0;
    let chroma_subsampling_y = (byte2 >> 2) & 1 != 0;
    let chroma_sample_position = byte2 & 0x3;
    let byte3 = data[3];
    let initial_presentation_delay_present = (byte3 >> 5) & 1 != 0;
    let mut cursor = 4usize;
    let initial_presentation_delay_minus_one = if initial_presentation_delay_present {
        if data.len() < cursor + 1 {
            return Err(MediaCodecError::corrupted("AV1 codec configuration delay field is truncated"));
        }
        let value = data[cursor] & 0x0F;
        cursor += 1;
        Some(value)
    } else {
        None
    };
    // configOBUs is the rest of the AV1CodecConfigurationRecord verbatim: a sequence of OBU bytes with no outer
    // length field. (It is not a length-prefixed blob; the first OBU header byte is already part of configOBUs.)
    let config_obus = if version == 1 && cursor < data.len() {
        data[cursor..].to_vec()
    } else {
        Vec::new()
    };
    Ok(Av1CodecConfiguration {
        profile,
        level,
        tier,
        bit_depth,
        monochrome,
        chroma_subsampling_x,
        chroma_subsampling_y,
        chroma_sample_position,
        initial_presentation_delay_minus_one,
        config_obus,
    })
}

/// Builds an AV1 `VideoConfig` from an `av1C` box. The CSD is the av1C record bytes as `csd-0`; `configOBUs`
/// (version 1, everything after the fixed/delay header) are `csd-1` verbatim.
///
/// `coded_size`/`display_size` are taken from a Sequence Header OBU inside `configOBUs` when one is present (the
/// usual libaom/FFmpeg MP4 layout; the M8 sample's `av1C` carries an 11-byte sequence header and yields 320x240).
/// If `configOBUs` has no sequence header they stay 0x0: the codec cannot be configured from this record alone, so
/// call [`VideoConfig::with_dimensions`] with the track/container size (or extract it from the first temporal
/// unit with [`av1_sequence_header_from_obus`]) before handing it to the decoder. `VideoDecoder::new` refuses an
/// AV1 config that still has 0x0 dimensions; use `VideoDecoder::new_with_dimensions` for that case.
pub fn av1_configuration_from_codec_configuration(data: &[u8]) -> Result<VideoConfig> {
    let av1c = parse_av1_codec_configuration(data)?;
    if av1c.bit_depth != 8 {
        return Err(MediaCodecError::not_implemented("tenlux-mediacodec supports only 8-bit AV1"));
    }
    let size = match av1_sequence_header_from_obus(&av1c.config_obus)? {
        Some(header) => Size::new(header.width, header.height),
        None => Size::new(0, 0),
    };
    let mut csd = vec![data.to_vec()];
    if !av1c.config_obus.is_empty() {
        csd.push(av1c.config_obus);
    }
    Ok(VideoConfig {
        codec: VideoCodec::Av1,
        mime: MIME_AV1,
        coded_size: size,
        display_size: size,
        csd,
        nal_unit_length_size: 0,
        reorder_frames: 0,
        color_metadata: ColorMetadata::default(),
    })
}

/// Parses the configuration known before the first frame. AV1 accepts an `av1C` box (AV1CodecConfigurationRecord);
/// VP8 and VP9 are configured lazily from their first keyframe.
pub fn parse_av1_configuration(data: &[u8]) -> Result<VideoConfig> {
    av1_configuration_from_codec_configuration(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from the Ladybird codec test corpus. Keeping a real avcC/HEVCDecoderConfigurationRecord here makes
    // the parser tests useful without pulling in any container or engine crate.
    #[rustfmt::skip]
    const H264_BASELINE_AVCC: [u8; 42] = [
        0x01, 0x42, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5,
        0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc9, 0x20, 0x01, 0x00,
        0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
    ];

    #[rustfmt::skip]
    const H265_MAIN_RECORD: [u8; 111] = [
        0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0xf0, 0x00, 0xfc, 0xfd, 0xf8,
        0xf8, 0x00, 0x00, 0x0f, 0x03, 0xa0, 0x00, 0x01, 0x00, 0x18, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60,
        0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0x95, 0x94, 0x09, 0xa1, 0x00,
        0x01, 0x00, 0x2b, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x96, 0x56, 0x54, 0xa4, 0xc2, 0xf0, 0x16, 0x80,
        0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0c, 0x84, 0xa2, 0x00, 0x01, 0x00, 0x06, 0x44, 0x01, 0xc0,
        0x73, 0xc1, 0x89,
    ];

    #[rustfmt::skip]
    const H265_MAIN10_RECORD: [u8; 113] = [
        0x01, 0x02, 0x20, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0xf0, 0x00, 0xfc, 0xfd, 0xfa,
        0xfa, 0x00, 0x00, 0x0f, 0x03, 0xa0, 0x00, 0x01, 0x00, 0x18, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20,
        0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0x95, 0x94, 0x09, 0xa1, 0x00,
        0x01, 0x00, 0x2d, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xca, 0xd9, 0x65, 0x65, 0x4a, 0x4c, 0x2f, 0x01, 0x68,
        0x08, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x40, 0xa2, 0x00, 0x01, 0x00, 0x06, 0x44,
        0x01, 0xc0, 0x73, 0xc1, 0x89,
    ];

    #[test]
    fn h264_configuration_record_becomes_annex_b_csd() {
        let config = parse_h264_configuration(&H264_BASELINE_AVCC).expect("baseline record");
        assert_eq!(config.mime, MIME_AVC);
        assert_eq!(config.codec, VideoCodec::H264);
        assert_eq!(config.csd.len(), 2);
        assert!(config.csd[0].starts_with(&ANNEX_B_START_CODE));
        assert_eq!(config.csd[0][4] & 0x1F, 7);
        assert!(config.csd[1].starts_with(&ANNEX_B_START_CODE));
        assert_eq!(config.csd[1][4] & 0x1F, 8);
        assert_eq!(config.nal_unit_length_size, 4);
        assert_eq!(config.coded_size, Size::new(1920, 1088));
        assert_eq!(config.display_size, Size::new(1920, 1080));
        assert!(config.display_size.width() > 0 && config.display_size.height() > 0);
    }

    #[test]
    fn h264_annex_b_configuration_is_also_accepted() {
        let record = h264_parameter_sets(&H264_BASELINE_AVCC).expect("record");
        let mut annex_b = annex_b_concat(&record.sequence);
        annex_b.extend_from_slice(&annex_b_concat(&record.picture));
        let from_record = parse_h264_configuration(&H264_BASELINE_AVCC).expect("record config");
        let from_annex_b = parse_h264_configuration(&annex_b).expect("annex-b config");
        assert_eq!(from_record.coded_size, from_annex_b.coded_size);
        assert_eq!(from_record.display_size, from_annex_b.display_size);
        assert_eq!(from_record.csd, from_annex_b.csd);
    }

    #[test]
    fn h264_configuration_without_a_record_or_start_codes_is_rejected() {
        let error = parse_h264_configuration(&[0x11, 0x22, 0x33]).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
    }

    #[test]
    fn h265_configuration_record_becomes_one_annex_b_csd() {
        let config = parse_h265_configuration(&H265_MAIN_RECORD).expect("main record");
        assert_eq!(config.mime, MIME_HEVC);
        assert_eq!(config.codec, VideoCodec::H265);
        assert_eq!(config.csd.len(), 1);
        let csd = &config.csd[0];
        assert!(csd.starts_with(&ANNEX_B_START_CODE));
        let mut types = Vec::new();
        for nal in AnnexBNalUnits::new(csd) {
            types.push((nal[0] >> 1) & 0x3F);
        }
        assert!(types.contains(&32), "VPS missing: {types:?}");
        assert!(types.contains(&33), "SPS missing: {types:?}");
        assert!(types.contains(&34), "PPS missing: {types:?}");
        assert!(config.coded_size.width() >= config.display_size.width());
        assert!(config.coded_size.height() >= config.display_size.height());
        assert!(config.display_size.width() > 0 && config.display_size.height() > 0);
        assert_eq!(config.nal_unit_length_size, 4);
    }

    // A 4:4:4 SPS whose VUI follows scaling lists, PCM, three short-term reference picture sets (the second
    // predicted from the first) and two long-term reference pictures. It states BT.709 primaries, sRGB transfer,
    // identity matrix and full range. Captured from the Ladybird H.265 parser tests.
    #[rustfmt::skip]
    const H265_SPS_WITH_REFERENCE_PICTURE_SETS: [u8; 76] = [
        0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
        0x00, 0x5d, 0x90, 0x01, 0x41, 0x01, 0xe2, 0xcb, 0x2b, 0xc9, 0x27, 0xaa, 0xaa, 0xaa, 0xed, 0x34,
        0xd3, 0x4d, 0x34, 0xd3, 0x4d, 0x34, 0xd3, 0x4d, 0x34, 0xd3, 0x4d, 0x34, 0xd3, 0x4d, 0x34, 0xd3,
        0x4d, 0x34, 0xd3, 0x4d, 0x34, 0xd3, 0x4a, 0xaa, 0xf7, 0x7c, 0x46, 0xbf, 0xf6, 0x15, 0xec, 0x16,
        0x12, 0xff, 0xf0, 0x00, 0x10, 0x00, 0x1b, 0x70, 0x10, 0xd0, 0x00, 0x08,
    ];

    #[test]
    fn h265_sps_reads_colour_description_past_reference_picture_sets() {
        let sps = parse_h265_sps(&H265_SPS_WITH_REFERENCE_PICTURE_SETS).expect("SPS with VUI");
        assert_eq!(sps.chroma_format_idc, 3);
        assert_eq!(sps.sps_max_num_reorder_pics, 2);
        assert_eq!(sps.cicp.color_primaries, 1); // BT.709
        assert_eq!(sps.cicp.transfer_characteristics, 13); // sRGB
        assert_eq!(sps.cicp.matrix_coefficients, 0); // identity
        assert_eq!(sps.cicp.video_full_range, Some(true));
    }

    #[test]
    fn h265_sps_without_readable_colour_description_keeps_unspecified_cicp() {
        let sps = parse_h265_sps(&H265_SPS_WITH_REFERENCE_PICTURE_SETS[..56]).expect("SPS prefix");
        assert_eq!(sps.chroma_format_idc, 3);
        assert_eq!(sps.sps_max_num_reorder_pics, 2);
        assert_eq!(sps.cicp, CodingIndependentCodePoints::default());
    }

    #[test]
    fn h265_main_10_configuration_is_not_claimed() {
        let error = parse_h265_configuration(&H265_MAIN10_RECORD).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn vp9_configuration_comes_from_the_first_keyframe() {
        let keyframe: [u8; 16] = [
            0x82, 0x49, 0x83, 0x42, 0x00, 0x35, 0x50, 0x1d, 0xf6, 0x12, 0x38, 0x24, 0x1c, 0x18, 0xb8, 0x10,
        ];
        let config = vp9_configuration_from_keyframe(&keyframe).expect("vp9 keyframe");
        assert_eq!(config.mime, MIME_VP9);
        assert_eq!(config.codec, VideoCodec::Vp9);
        assert_eq!(config.coded_size, Size::new(854, 480));
        assert_eq!(config.display_size, Size::new(854, 480));
        assert!(config.csd.is_empty());
        assert_eq!(config.nal_unit_length_size, 0);
        assert_eq!(config.color_metadata.cicp.matrix_coefficients, 2);
        let error = vp9_configuration_from_keyframe(&[0x49, 0x83, 0x42]).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NeedsResubmission);
    }

    // A minimal VP8 keyframe header: frame tag (keyframe, show_frame, first-partition size 7), start code,
    // 320x240 little-endian dimensions.
    const VP8_KEYFRAME_320X240: [u8; 10] = [0xF0, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];

    #[test]
    fn vp8_configuration_comes_from_the_first_keyframe() {
        let config = vp8_configuration_from_keyframe(&VP8_KEYFRAME_320X240).expect("vp8 keyframe");
        assert_eq!(config.codec, VideoCodec::Vp8);
        assert_eq!(config.mime, MIME_VP8);
        assert_eq!(config.coded_size, Size::new(320, 240));
        assert_eq!(config.display_size, Size::new(320, 240));
        assert!(config.csd.is_empty());
        assert_eq!(config.nal_unit_length_size, 0);
        // VP8 access units are never split and never carry parameter sets.
        let units = frame_nal_units(VideoCodec::Vp8, &VP8_KEYFRAME_320X240, 0).expect("single unit");
        assert_eq!(units, vec![&VP8_KEYFRAME_320X240[..]]);
        assert!(!nal_unit_is_parameter_set(VideoCodec::Vp8, &VP8_KEYFRAME_320X240));
        assert_eq!(parse_video_configuration(VideoCodec::Vp8, &[]).unwrap_err().category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn vp8_keyframe_parser_rejects_interframes_truncation_and_bad_size() {
        // Frame tag bit 0 set: interframe, not usable to configure the decoder.
        let mut interframe = VP8_KEYFRAME_320X240;
        interframe[0] |= 1;
        assert_eq!(
            vp8_configuration_from_keyframe(&interframe).unwrap_err().category(),
            ErrorCategory::NeedsResubmission
        );
        assert_eq!(
            vp8_configuration_from_keyframe(&VP8_KEYFRAME_320X240[..3]).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        let mut bad_start_code = VP8_KEYFRAME_320X240;
        bad_start_code[3] = 0;
        assert_eq!(
            vp8_configuration_from_keyframe(&bad_start_code).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        let zero_size = [0xF0, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            vp8_configuration_from_keyframe(&zero_size).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
        let scaled = [0xF0, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x41, 0xF0, 0x00];
        assert_eq!(
            vp8_configuration_from_keyframe(&scaled).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
    }

    #[rustfmt::skip]
    const AV1C_8BIT_420_PROFILE0_LEVEL31: [u8; 4] = [
        0x81, 0x1f, 0x00, 0x00,
    ];

    // The av1C from the M8 device-test Moto stream (FFmpeg libaom, 320x240): 4-byte header + a 13-byte sequence of
    // OBUs. configOBUs is NOT length-prefixed: the first byte 0x0a is the OBU header of a Sequence Header OBU
    // (type 1, has_size_field), 0x0b is its size (11), and the following 11 bytes are the sequence header payload.
    #[rustfmt::skip]
    const AV1C_REAL_320X240: [u8; 17] = [
        0x81, 0x00, 0x0c, 0x00,
        0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x00, 0x40,
    ];

    #[test]
    fn av1c_parses_marker_profile_level_tier_bit_depth() {
        let parsed = parse_av1_codec_configuration(&AV1C_8BIT_420_PROFILE0_LEVEL31).expect("av1C 8-bit");
        assert_eq!(parsed.profile, 0);
        assert_eq!(parsed.level, 31);
        assert_eq!(parsed.tier, 0);
        assert_eq!(parsed.bit_depth, 8);
        assert!(!parsed.monochrome);
        assert!(!parsed.chroma_subsampling_x);
        assert!(!parsed.chroma_subsampling_y);
        assert!(parsed.config_obus.is_empty());
    }

    #[test]
    fn av1c_rejects_truncated_and_unmarked_and_version2() {
        // Shorter than the 4-byte fixed header.
        for prefix in [&[][..], &[0x81][..], &[0x81, 0x1f][..], &[0x81, 0x1f, 0x00][..]] {
            let error = parse_av1_codec_configuration(prefix).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::Corrupted, "{prefix:02x?}");
        }
        // Marker bit missing.
        let error = parse_av1_codec_configuration(&[0x00, 0x1f, 0x80, 0x00]).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        // Version 2 is not understood.
        let error = parse_av1_codec_configuration(&[0x82, 0x1f, 0x80, 0x00]).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
        // initial_presentation_delay_present = 1 but the delay byte is missing (byte3 bit 5).
        let error = parse_av1_codec_configuration(&[0x81, 0x1f, 0x00, 0x20]).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        // With the delay byte present the record parses; configOBUs start after it.
        let with_delay = [0x81, 0x1f, 0x00, 0x20, 0x05, 0x0a, 0x01, 0xAA];
        let parsed = parse_av1_codec_configuration(&with_delay).expect("delay byte");
        assert_eq!(parsed.initial_presentation_delay_minus_one, Some(5));
        assert_eq!(parsed.config_obus, vec![0x0a, 0x01, 0xAA]);
    }

    #[test]
    fn av1c_config_obus_are_the_remaining_record_bytes_without_a_length_prefix() {
        let parsed = parse_av1_codec_configuration(&AV1C_REAL_320X240).expect("real av1C");
        assert_eq!(parsed.profile, 0);
        assert_eq!(parsed.level, 0);
        assert_eq!(parsed.bit_depth, 8);
        assert!(parsed.chroma_subsampling_x);
        assert!(parsed.chroma_subsampling_y);
        // Exactly the 13 bytes from the M8 report, starting with the OBU header 0x0a — not the 10-byte garbage
        // `0b 00 00 00 04 3c ff bc da f9` that the old leb128-prefix parser produced.
        assert_eq!(
            parsed.config_obus,
            vec![0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xff, 0xbc, 0xda, 0xf9, 0x00, 0x40]
        );
        assert_eq!(parsed.config_obus.len(), 13);

        let config = av1_configuration_from_codec_configuration(&AV1C_REAL_320X240).expect("real av1C -> config");
        assert_eq!(config.codec, VideoCodec::Av1);
        assert_eq!(config.mime, MIME_AV1);
        assert_eq!(config.csd.len(), 2);
        assert_eq!(config.csd[0], AV1C_REAL_320X240.to_vec());
        assert_eq!(config.csd[1], parsed.config_obus);
        // Dimensions come from the Sequence Header OBU in configOBUs.
        assert_eq!(config.coded_size, Size::new(320, 240));
        assert_eq!(config.display_size, Size::new(320, 240));
    }

    #[test]
    fn av1c_empty_or_non_sequence_config_obus_leave_dimensions_unknown() {
        // No configOBUs at all: csd-1 is absent and the size stays 0x0 (the decoder must then get explicit dims).
        let config = av1_configuration_from_codec_configuration(&AV1C_8BIT_420_PROFILE0_LEVEL31).expect("4-byte av1C");
        assert_eq!(config.csd.len(), 1);
        assert_eq!(config.csd[0], AV1C_8BIT_420_PROFILE0_LEVEL31.to_vec());
        assert_eq!(config.coded_size, Size::new(0, 0));
        assert_eq!(config.display_size, Size::new(0, 0));

        // configOBUs present but only a Metadata OBU (type 5, header 0x2a, size 2): kept in csd-1 verbatim, no
        // sequence header, so still unknown size.
        let metadata_only = [0x81u8, 0x00, 0x0c, 0x00, 0x2a, 0x02, 0xAA, 0xBB];
        let parsed = parse_av1_codec_configuration(&metadata_only).expect("metadata only");
        assert_eq!(parsed.config_obus, vec![0x2a, 0x02, 0xAA, 0xBB]);
        let config = av1_configuration_from_codec_configuration(&metadata_only).expect("metadata config");
        assert_eq!(config.csd.len(), 2);
        assert_eq!(config.csd[1], vec![0x2a, 0x02, 0xAA, 0xBB]);
        assert_eq!(config.coded_size, Size::new(0, 0));

        // An explicit size resolves the unknown size.
        let sized = config.clone().with_dimensions(320, 240).expect("explicit dimensions");
        assert_eq!(sized.coded_size, Size::new(320, 240));
        assert_eq!(sized.display_size, Size::new(320, 240));
        assert_eq!(
            config.clone().with_dimensions(0, 240).unwrap_err().category(),
            ErrorCategory::Invalid
        );
        assert_eq!(
            config.clone().with_dimensions(320, 0).unwrap_err().category(),
            ErrorCategory::Invalid
        );
        assert_eq!(
            config.clone().with_dimensions(u32::MAX, 240).unwrap_err().category(),
            ErrorCategory::Invalid
        );
    }

    #[test]
    fn av1c_truncated_obus_in_config_obus_are_corrupted() {
        let with_obus = |obus: &[u8]| {
            let mut record = AV1C_8BIT_420_PROFILE0_LEVEL31.to_vec();
            record.extend_from_slice(obus);
            record
        };
        // OBU header without its size field.
        for obus in [
            &[0x0a][..],
            &[0x0a, 0x0b, 0x00, 0x01][..],         // size says 11 bytes, only 2 follow
            &[0x0a, 0x0b, 0x00, 0x00, 0x00, 0x04][..], // sequence header payload cut short
            &[0x8a, 0x00][..],                     // forbidden bit set
            &[0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00][..], // leb128 > 8 bytes
        ] {
            let record = with_obus(obus);
            // The record parser itself only slices bytes; the sequence-header walk is what rejects malformed OBUs.
            assert!(parse_av1_codec_configuration(&record).is_ok(), "{obus:02x?}");
            let error = av1_configuration_from_codec_configuration(&record).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::Corrupted, "{obus:02x?}");
        }
    }

    #[test]
    fn av1_sequence_header_obus_yield_dimensions() {
        // The real OBU from the M8 av1C: 0x0a header (sequence header, sized), 0x0b size = 11.
        let real_obus = &AV1C_REAL_320X240[4..];
        let header = av1_sequence_header_from_obus(real_obus).expect("sequence header").expect("present");
        assert_eq!(header.profile, 0);
        assert!(!header.still_picture);
        assert!(!header.reduced_still_picture_header);
        assert_eq!(header.width, 320);
        assert_eq!(header.height, 240);
        assert_eq!(parse_av1_sequence_header(&real_obus[2..]).unwrap(), header);

        // A temporal delimiter OBU (type 2, header 0x12, size 0) before the sequence header is skipped.
        let mut temporal_unit = vec![0x12, 0x00];
        temporal_unit.extend_from_slice(real_obus);
        assert_eq!(av1_sequence_header_from_obus(&temporal_unit).unwrap(), Some(header.clone()));
        // A temporal unit with no sequence header (e.g. a later inter frame) reports None.
        assert_eq!(av1_sequence_header_from_obus(&[0x12, 0x00, 0x32, 0x01, 0xAA]).unwrap(), None);
        assert_eq!(av1_sequence_header_from_obus(&[]).unwrap(), None);

        // reduced_still_picture_header = 1 branch: profile 0, still picture, level index 4, 8-bit width/height
        // fields, width_minus_1 = 127 (128) and height_minus_1 = 95 (96).
        let mut writer = TestBitWriter::new();
        writer.write_bits(0, 3); // seq_profile
        writer.write_bits(1, 1); // still_picture
        writer.write_bits(1, 1); // reduced_still_picture_header
        writer.write_bits(4, 5); // seq_level_idx[0]
        writer.write_bits(7, 4); // frame_width_bits_minus_1
        writer.write_bits(7, 4); // frame_height_bits_minus_1
        writer.write_bits(127, 8); // max_frame_width_minus_1
        writer.write_bits(95, 8); // max_frame_height_minus_1
        writer.write_bits(0, 6); // trailing bits pad the 34-bit header to whole bytes
        let reduced = parse_av1_sequence_header(&writer.bytes).expect("reduced still picture header");
        assert_eq!(reduced.profile, 0);
        assert!(reduced.still_picture);
        assert!(reduced.reduced_still_picture_header);
        assert_eq!(reduced.width, 128);
        assert_eq!(reduced.height, 96);

        // Every prefix of the real payload is handled without panicking. Prefixes shorter than the 54 bits up to
        // and including max_frame_height_minus_1 (7 bytes) are Corrupted; longer prefixes already carry both sizes.
        let real_payload = &real_obus[2..];
        for end in 0..real_payload.len() {
            let parsed = std::panic::catch_unwind(|| parse_av1_sequence_header(&real_payload[..end]));
            assert!(parsed.is_ok(), "sequence header parser panicked at prefix length {end}");
        }
        for end in 0..7 {
            assert_eq!(
                parse_av1_sequence_header(&real_payload[..end]).unwrap_err().category(),
                ErrorCategory::Corrupted,
                "prefix length {end}"
            );
        }
    }

    #[test]
    fn av1c_10bit_is_not_implemented_yet() {
        let av1c = [0x81u8, 0x1f, 0x40, 0x00];
        assert_eq!(
            av1_configuration_from_codec_configuration(&av1c).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
    }

    #[test]
    fn vp9_header_reads_stated_matrix_and_superframe() {
        let keyframe: [u8; 16] = [
            0x82, 0x49, 0x83, 0x42, 0x40, 0x27, 0xf0, 0x16, 0x76, 0x00, 0x38, 0x24, 0x1c, 0x19, 0x72, 0x10,
        ];
        let header = parse_vp9_frame_header(&keyframe).expect("header");
        assert_eq!(header.size, Size::new(640, 360));
        assert_eq!(header.color_parameters.cicp.matrix_coefficients, 1);
    }

    #[test]
    fn frame_nal_units_splits_length_prefixed_and_annex_b_frames() {
        let length_prefixed = [0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 1, 0x06];
        let units = frame_nal_units(VideoCodec::H264, &length_prefixed, 4).expect("units");
        assert_eq!(units, vec![&[0x65, 0x88][..], &[0x06][..]]);
        let annex_b = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0x83];
        let units = frame_nal_units(VideoCodec::H264, &annex_b, 4).expect("annex-b units");
        assert_eq!(units, vec![&[0x67, 0x42][..], &[0x68, 0x83][..]]);
        let truncated = [0, 0, 0, 5, 0x65];
        let error = frame_nal_units(VideoCodec::H265, &truncated, 4).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
    }

    #[test]
    fn h265_annex_b_configuration_is_also_accepted() {
        let record = h265_parameter_sets(&H265_MAIN_RECORD).expect("record");
        let mut annex_b = Vec::new();
        for group in [&record.video, &record.sequence, &record.picture] {
            for nal in group {
                annex_b.extend_from_slice(&ANNEX_B_START_CODE);
                annex_b.extend_from_slice(nal);
            }
        }
        let from_record = parse_h265_configuration(&H265_MAIN_RECORD).expect("record config");
        let from_annex_b = parse_h265_configuration(&annex_b).expect("annex-b config");
        assert_eq!(from_record.coded_size, from_annex_b.coded_size);
        assert_eq!(from_record.display_size, from_annex_b.display_size);
        assert_eq!(from_record.reorder_frames, from_annex_b.reorder_frames);
    }

    #[test]
    fn truncated_configuration_records_are_rejected_without_panicking() {
        // A prefix that still contains a complete SPS (and for H.264, no PPS yet) can legitimately configure a
        // decoder; the parser accepts those. The invariant checked here is that no truncated prefix panics.
        for end in 0..H264_BASELINE_AVCC.len() {
            let parsed = std::panic::catch_unwind(|| parse_h264_configuration(&H264_BASELINE_AVCC[..end]));
            assert!(parsed.is_ok(), "H.264 parser panicked at prefix length {end}");
        }
        for end in 0..H265_MAIN_RECORD.len() {
            let parsed = std::panic::catch_unwind(|| parse_h265_configuration(&H265_MAIN_RECORD[..end]));
            assert!(parsed.is_ok(), "H.265 parser panicked at prefix length {end}");
        }
        // Prefixes that end before the first SPS fit into the remaining data are always rejected.
        assert!(parse_h264_configuration(&H264_BASELINE_AVCC[..10]).is_err());
        assert!(parse_h265_configuration(&H265_MAIN_RECORD[..24]).is_err());
    }

    #[test]
    fn parameter_set_detection_knows_h264_and_h265_types() {
        assert!(nal_unit_is_parameter_set(VideoCodec::H264, &[0x67]));
        assert!(nal_unit_is_parameter_set(VideoCodec::H264, &[0x68]));
        assert!(!nal_unit_is_parameter_set(VideoCodec::H264, &[0x65]));
        assert!(nal_unit_is_parameter_set(VideoCodec::H265, &[32 << 1, 1]));
        assert!(nal_unit_is_parameter_set(VideoCodec::H265, &[34 << 1, 1]));
        assert!(!nal_unit_is_parameter_set(VideoCodec::H265, &[19 << 1, 1]));
    }

    struct TestBitWriter {
        bytes: Vec<u8>,
        bit_count: usize,
    }

    impl TestBitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                bit_count: 0,
            }
        }

        fn write_bits(&mut self, value: u32, count: usize) {
            assert!(count <= 32);
            for shift in (0..count).rev() {
                if self.bit_count.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> shift) & 1) as u8;
                let last = self.bytes.len() - 1;
                self.bytes[last] = (self.bytes[last] << 1) | bit;
                self.bit_count += 1;
            }
        }
    }

    // H.263 baseline picture header: PSC (22 bits), TR (8), PTYPE (13), then PQUANT/CPM/PEI and a payload
    // stand-in. Format codes: 1 = SQCIF, 2 = QCIF, 3 = CIF, 4 = 4CIF, 5 = 16CIF.
    fn h263_baseline_header(format: u8, inter: bool, pb_frame: bool) -> Vec<u8> {
        let mut writer = TestBitWriter::new();
        writer.write_bits(0x20, 22); // PSC
        writer.write_bits(0x2A, 8); // TR
        writer.write_bits(1, 1); // PTYPE marker
        writer.write_bits(0, 1); // H.263 id
        writer.write_bits(0, 1); // split screen
        writer.write_bits(0, 1); // camera
        writer.write_bits(0, 1); // freeze picture release
        writer.write_bits(u32::from(format), 3);
        writer.write_bits(u32::from(inter), 1);
        writer.write_bits(0, 1); // long motion vectors
        writer.write_bits(0, 1); // syntax-based arithmetic coding
        writer.write_bits(0, 1); // advanced prediction
        writer.write_bits(u32::from(pb_frame), 1);
        writer.write_bits(5, 5); // PQUANT
        writer.write_bits(0, 1); // CPM
        writer.write_bits(0, 1); // PEI
        writer.write_bits(0, 16); // payload stand-in
        writer.bytes
    }

    // H.263+ picture header with PLUSPTYPE. With UFEP=1 OPPTYPE is present; source format 6 carries CPFMT.
    fn h263_plus_header(
        ufep: u8,
        opptype_format: u8,
        mpptype_picture_type: u8,
        custom_size: Option<(u32, u32)>,
        aspect: u8,
    ) -> Vec<u8> {
        let mut writer = TestBitWriter::new();
        writer.write_bits(0x20, 22);
        writer.write_bits(0, 8);
        writer.write_bits(1, 1);
        writer.write_bits(0, 1);
        writer.write_bits(0, 1);
        writer.write_bits(0, 1);
        writer.write_bits(0, 1);
        writer.write_bits(6, 3); // extended PTYPE (PLUSPTYPE)
        writer.write_bits(u32::from(ufep), 3);
        if ufep == 1 {
            writer.write_bits(u32::from(opptype_format), 3);
            for _ in 0..11 {
                writer.write_bits(0, 1); // optional H.263+ mode flags
            }
            writer.write_bits(1, 1); // OPPTYPE marker
            writer.write_bits(0, 3); // reserved
        }
        writer.write_bits(u32::from(mpptype_picture_type), 3);
        writer.write_bits(0, 2); // reserved
        writer.write_bits(0, 1); // no_rounding
        writer.write_bits(0, 4); // reserved
        if ufep == 1 && opptype_format == 6 {
            let (width, height) = custom_size.expect("custom size");
            writer.write_bits(u32::from(aspect), 4);
            writer.write_bits(width / 4 - 1, 9);
            writer.write_bits(1, 1); // marker
            writer.write_bits(height / 4, 9);
            if aspect == 15 {
                writer.write_bits(1, 8); // par_width
                writer.write_bits(1, 8); // par_height
            }
        }
        writer.write_bits(5, 5); // PQUANT
        writer.write_bits(0, 16); // payload stand-in
        writer.bytes
    }

    #[test]
    fn h263_baseline_source_format_bits_give_the_picture_size() {
        let expected = [
            (1u8, H263SourceFormat::Sqcif, 128u32, 96u32),
            (2, H263SourceFormat::Qcif, 176, 144),
            (3, H263SourceFormat::Cif, 352, 288),
            (4, H263SourceFormat::Cif4, 704, 576),
            (5, H263SourceFormat::Cif16, 1408, 1152),
        ];
        for (code, format, width, height) in expected {
            let picture = h263_baseline_header(code, false, false);
            assert_eq!(format.size(), Some(Size::new(width, height)));
            assert!(h263_starts_with_picture_start_code(&picture));
            assert_eq!(&picture[..3], &[0x00, 0x00, 0x80], "22-bit PSC 0x20 lives in 00 00 8x");
            let header = h263_picture_header(&picture).expect("baseline header");
            assert_eq!(header.picture_type, H263PictureType::Intra);
            assert_eq!(header.source_format, format);
            assert_eq!(header.size, Size::new(width, height));
            assert_eq!(header.temporal_reference, 0x2A);
            assert!(!header.plus_ptype);
            assert!(!header.custom_picture_format);

            let config = h263_configuration_from_picture_header(&picture).expect("H.263 config");
            assert_eq!(config.codec, VideoCodec::H263);
            assert_eq!(config.mime, MIME_H263);
            assert_eq!(config.mime, "video/3gpp");
            assert_eq!(config.coded_size, Size::new(width, height));
            assert_eq!(config.display_size, Size::new(width, height));
            assert!(config.csd.is_empty(), "H.263 has no decoder-specific data");
            assert_eq!(config.nal_unit_length_size, 0);
            assert_eq!(config.reorder_frames, 0);
        }
    }

    #[test]
    fn h263_short_header_rejects_bad_psc_truncation_inter_and_pb() {
        let qcif = h263_baseline_header(2, false, false);
        // Bad PSC: neither 00 00 8x nor the 22-bit value 0x20.
        for bad in [
            Vec::new(),
            vec![0x00, 0x00],
            vec![0x00, 0x00, 0x40, 0, 0, 0, 0, 0, 0],
            vec![0x00, 0x00, 0x00, 0x01, 0x20, 0, 0, 0, 0],
            vec![0x61, 0x00, 0x00, 0, 0, 0, 0, 0, 0],
        ] {
            assert!(!h263_starts_with_picture_start_code(&bad));
            assert_eq!(
                h263_picture_header(&bad).unwrap_err().category(),
                ErrorCategory::Corrupted,
                "bad start code must be rejected: {bad:02X?}"
            );
            assert_eq!(
                h263_configuration_from_picture_header(&bad).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
        }
        assert!(!h263_starts_with_picture_start_code(&qcif[..2]));
        assert!(h263_starts_with_picture_start_code(&qcif[..3]));

        // The 13 PTYPE bits end at bit 43 (6 bytes); every shorter prefix is truncated.
        for end in 0..6 {
            let error = h263_picture_header(&qcif[..end]).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::Corrupted, "prefix length {end}");
        }
        assert!(h263_picture_header(&qcif[..6]).is_ok());

        // Inter (P) pictures cannot configure a lazy decoder.
        let inter = h263_baseline_header(2, true, false);
        assert_eq!(h263_picture_header(&inter).unwrap().picture_type, H263PictureType::Inter);
        assert_eq!(
            h263_configuration_from_picture_header(&inter).unwrap_err().category(),
            ErrorCategory::NeedsResubmission
        );

        // PB-frames are not part of the supported baseline I/P path.
        let pb_frame = h263_baseline_header(2, false, true);
        assert_eq!(h263_picture_header(&pb_frame).unwrap_err().category(), ErrorCategory::NotImplemented);
        assert_eq!(
            h263_configuration_from_picture_header(&pb_frame).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );

        // Source format code 0 is forbidden, 6/7 would be H.263+ (their third byte is identical, so this only
        // checks the baseline helper's rejection of format 0).
        let forbidden = h263_baseline_header(0, false, false);
        assert_eq!(h263_picture_header(&forbidden).unwrap_err().category(), ErrorCategory::Corrupted);

        // Clearing the PTYPE marker bit (bit 30 overall: byte 3, bit mask 0x02) is rejected.
        let mut bad_marker = qcif.clone();
        bad_marker[3] &= !0x02;
        assert_eq!(h263_picture_header(&bad_marker).unwrap_err().category(), ErrorCategory::Corrupted);
    }

    #[test]
    fn h263_plus_custom_picture_format_and_standard_formats_are_parsed() {
        let custom = h263_plus_header(1, 6, 0, Some((640, 480)), 1);
        let header = h263_picture_header(&custom).expect("H.263+ custom header");
        assert!(header.plus_ptype);
        assert!(header.custom_picture_format);
        assert_eq!(header.source_format, H263SourceFormat::Custom);
        assert_eq!(header.size, Size::new(640, 480));
        assert_eq!(header.picture_type, H263PictureType::Intra);
        let config = h263_configuration_from_picture_header(&custom).expect("custom H.263 config");
        assert_eq!(config.coded_size, Size::new(640, 480));
        assert_eq!(config.display_size, Size::new(640, 480));
        assert!(config.csd.is_empty());

        // Extended pixel aspect ratio (aspect_ratio_info == 15) adds par_width/par_height after the height.
        let extended_aspect = h263_plus_header(1, 6, 0, Some((320, 240)), 15);
        assert_eq!(h263_picture_header(&extended_aspect).unwrap().size, Size::new(320, 240));

        // PLUSPTYPE can also repeat a fixed source format instead of using CPFMT.
        let plus_cif = h263_plus_header(1, 3, 0, None, 0);
        let header = h263_picture_header(&plus_cif).expect("H.263+ CIF header");
        assert!(header.plus_ptype);
        assert!(!header.custom_picture_format);
        assert_eq!(header.source_format, H263SourceFormat::Cif);
        assert_eq!(header.size, Size::new(352, 288));

        // The CPFMT bits need bit 91, i.e. 12 bytes from the start of the picture.
        for end in 0..12 {
            assert_eq!(
                h263_picture_header(&custom[..end]).unwrap_err().category(),
                ErrorCategory::Corrupted,
                "custom header prefix length {end}"
            );
        }
        assert!(h263_picture_header(&custom[..12]).is_ok());
    }

    #[test]
    fn h263_plus_rejects_unsupported_picture_types_and_reserved_ufep() {
        // Improved PB-frame (MPPTYPE 010) and B-picture (011) are not supported.
        for picture_type in [2u8, 3] {
            let picture = h263_plus_header(1, 3, picture_type, None, 0);
            assert_eq!(
                h263_picture_header(&picture).unwrap_err().category(),
                ErrorCategory::NotImplemented,
                "MPPTYPE picture type {picture_type}"
            );
        }
        // Inter picture with UFEP=1 is still a non-intra picture for lazy configuration.
        let inter = h263_plus_header(1, 3, 1, None, 0);
        assert_eq!(h263_picture_header(&inter).unwrap().picture_type, H263PictureType::Inter);
        assert_eq!(
            h263_configuration_from_picture_header(&inter).unwrap_err().category(),
            ErrorCategory::NeedsResubmission
        );
        // UFEP=0 intra repeats no OPPTYPE and therefore carries no picture size on the first picture.
        let no_opptype = h263_plus_header(0, 0, 0, None, 0);
        assert_eq!(h263_picture_header(&no_opptype).unwrap_err().category(), ErrorCategory::NotImplemented);
        // UFEP=0 inter is still recognizably a non-intra picture.
        let no_opptype_inter = h263_plus_header(0, 0, 1, None, 0);
        assert_eq!(
            h263_picture_header(&no_opptype_inter).unwrap_err().category(),
            ErrorCategory::NeedsResubmission
        );
        // UFEP values other than 0 and 1 are reserved.
        let reserved_ufep = h263_plus_header(2, 0, 0, None, 0);
        assert_eq!(h263_picture_header(&reserved_ufep).unwrap_err().category(), ErrorCategory::Corrupted);
        // A custom format with zero height is corrupted.
        let zero_height = h263_plus_header(1, 6, 0, Some((320, 0)), 1);
        assert_eq!(h263_picture_header(&zero_height).unwrap_err().category(), ErrorCategory::Corrupted);
        // A reserved OPPTYPE source format (7) is rejected.
        let reserved_format = h263_plus_header(1, 7, 0, None, 0);
        assert_eq!(h263_picture_header(&reserved_format).unwrap_err().category(), ErrorCategory::Corrupted);
    }

    #[test]
    fn h263_access_units_pass_through_unchanged_and_have_no_in_band_csd() {
        let picture = h263_baseline_header(3, false, false);
        let units = frame_nal_units(VideoCodec::H263, &picture, 0).expect("single access unit");
        assert_eq!(units, vec![&picture[..]]);
        assert!(!nal_unit_is_parameter_set(VideoCodec::H263, &picture));
        assert!(!nal_unit_is_parameter_set(VideoCodec::H263, &[0, 0, 0x80]));
        assert_eq!(
            parse_video_configuration(VideoCodec::H263, &[]).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        assert_eq!(
            parse_video_configuration(VideoCodec::H263, &picture).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        assert_eq!(VideoCodec::H263.mime(), MIME_H263);
        assert!(frame_nal_units(VideoCodec::H263, &[], 0).is_err());
    }

    fn mpeg4_vol_payload_ex(width: u32, height: u32, with_vbv: bool, fixed_vop_rate: bool, shape: u8) -> Vec<u8> {
        let mut writer = TestBitWriter::new();
        writer.write_bits(0, 1); // random_accessible_vol
        writer.write_bits(1, 8); // video_object_type_indication (Simple)
        writer.write_bits(1, 1); // is_object_layer_identifier
        writer.write_bits(1, 4); // video_object_layer_verid
        writer.write_bits(0, 3); // video_object_layer_priority
        writer.write_bits(1, 4); // aspect_ratio_info = square
        writer.write_bits(u32::from(with_vbv), 1); // vol_control_parameters
        if with_vbv {
            writer.write_bits(1, 2); // chroma_format = 4:2:0
            writer.write_bits(0, 1); // low_delay
            writer.write_bits(1, 1); // vbv_parameters
            writer.write_bits(0x1234, 15);
            writer.write_bits(1, 1); // marker
            writer.write_bits(0x2345, 15);
            writer.write_bits(1, 1); // marker
            writer.write_bits(0x3456, 15);
            writer.write_bits(1, 1); // marker
            writer.write_bits(5, 3); // latter_half_vbv_buffer_size
            writer.write_bits(0x456, 11); // first_half_vbv_occupancy
            writer.write_bits(1, 1); // marker
            writer.write_bits(0x5678, 15); // latter_half_vbv_occupancy
            writer.write_bits(1, 1); // marker
        }
        writer.write_bits(u32::from(shape), 2);
        if shape != 0 {
            writer.write_bits(0, 16);
            return writer.bytes;
        }
        writer.write_bits(1, 1); // marker before vop_time_increment_resolution
        writer.write_bits(1000, 16);
        writer.write_bits(1, 1); // marker before fixed_vop_rate
        writer.write_bits(u32::from(fixed_vop_rate), 1);
        if fixed_vop_rate {
            writer.write_bits(500, 10); // ceil(log2(1000)) = 10 bits
        }
        writer.write_bits(1, 1); // marker before video_object_layer_width
        writer.write_bits(width, 13);
        writer.write_bits(1, 1); // marker before video_object_layer_height
        writer.write_bits(height, 13);
        writer.write_bits(1, 1); // marker after video_object_layer_height
        writer.write_bits(0, 16); // trailing VOL payload stand-in
        writer.bytes
    }

    fn mpeg4_vol_payload(width: u32, height: u32) -> Vec<u8> {
        mpeg4_vol_payload_ex(width, height, false, false, 0)
    }

    fn mpeg4_vol_header_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut result = vec![0x00, 0x00, 0x01, 0x20];
        result.extend_from_slice(&mpeg4_vol_payload(width, height));
        result
    }

    fn mpeg4_dsi(width: u32, height: u32) -> Vec<u8> {
        // VOS (00 00 01 B0 + profile_and_level_indication 0x01) followed by a VOL start code and VOL header.
        let mut result = vec![0x00, 0x00, 0x01, 0xB0, 0x01];
        result.extend_from_slice(&mpeg4_vol_header_bytes(width, height));
        result
    }

    #[test]
    fn mpeg4_vol_parser_reads_dimensions_and_timing_fields() {
        let vol = mpeg4_vol_header_bytes(640, 480);
        let header = parse_mpeg4_vol(&vol).expect("rectangular VOL");
        assert_eq!(header.width, 640);
        assert_eq!(header.height, 480);
        assert_eq!(header.video_object_type_indication, 1);
        assert_eq!(header.video_object_layer_verid, 1);
        assert_eq!(header.aspect_ratio_info, 1);
        assert_eq!(header.vop_time_increment_resolution, 1000);
        assert!(!header.fixed_vop_rate);

        // A DSI is scanned for its VOL start code; VOS and VOS profile bytes in front are skipped.
        let dsi = mpeg4_dsi(640, 480);
        assert_eq!(parse_mpeg4_vol(&dsi).unwrap(), header);

        // vol_control_parameters + vbv_parameters and a fixed VOP rate (10 bits for resolution 1000).
        let mut vbv_vol = vec![0x00, 0x00, 0x01, 0x21];
        vbv_vol.extend_from_slice(&mpeg4_vol_payload_ex(720, 576, true, true, 0));
        let header = parse_mpeg4_vol(&vbv_vol).expect("VOL with VBV parameters and fixed VOP rate");
        assert_eq!(header.width, 720);
        assert_eq!(header.height, 576);
        assert!(header.fixed_vop_rate);
        assert_eq!(header.vop_time_increment_resolution, 1000);

        // A DSI with only a VOS start code has no VOL dimensions.
        let vos_only = [0x00, 0x00, 0x01, 0xB0, 0x01];
        assert_eq!(
            parse_mpeg4_vol(&vos_only).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
    }

    #[test]
    fn mpeg4_configuration_keeps_dsi_as_csd_zero_and_reports_vol_size() {
        let dsi = mpeg4_dsi(640, 480);
        let config = mpeg4_configuration_from_codec_private(&dsi).expect("MPEG-4 config");
        assert_eq!(config.codec, VideoCodec::Mpeg4);
        assert_eq!(config.mime, MIME_MPEG4);
        assert_eq!(config.mime, "video/mp4v-es");
        assert_eq!(config.csd.len(), 1);
        assert_eq!(config.csd[0], dsi, "csd-0 is the decoder-specific info verbatim");
        assert_eq!(config.coded_size, Size::new(640, 480));
        assert_eq!(config.display_size, Size::new(640, 480));
        assert_eq!(config.nal_unit_length_size, 0);
        assert_eq!(config.reorder_frames, 0);
        assert_eq!(parse_mpeg4_configuration(&dsi).unwrap().csd[0], dsi);
        assert_eq!(parse_video_configuration(VideoCodec::Mpeg4, &dsi).unwrap().coded_size, Size::new(640, 480));

        // A bare VOL header without VOS is accepted too.
        let vol_only = mpeg4_vol_header_bytes(352, 288);
        let config = mpeg4_configuration_from_codec_private(&vol_only).expect("bare VOL");
        assert_eq!(config.coded_size, Size::new(352, 288));
        assert_eq!(config.csd[0], vol_only);

        // VOS without a VOL is accepted with unknown size (0x0), like the AV1 path; csd-0 is still the DSI.
        let vos_only = [0x00, 0x00, 0x01, 0xB0, 0x01];
        let config = mpeg4_configuration_from_codec_private(&vos_only).expect("VOS-only DSI");
        assert_eq!(config.coded_size, Size::new(0, 0));
        assert_eq!(config.display_size, Size::new(0, 0));
        assert_eq!(config.csd[0], vos_only);
    }

    #[test]
    fn mpeg4_configuration_rejects_bad_start_codes_truncated_and_non_rectangular_vol() {
        for bad in [
            Vec::new(),
            vec![0x11, 0x22, 0x33, 0x44],
            vec![0x00, 0x00, 0x00, 0x01, 0x20, 0x00, 0x00, 0x00, 0x00],
            vec![0x00, 0x00, 0x01, 0xB6, 0x00, 0x00, 0x00, 0x00],
        ] {
            assert_eq!(
                mpeg4_configuration_from_codec_private(&bad).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
            assert_eq!(
                parse_video_configuration(VideoCodec::Mpeg4, &bad).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
        }

        let dsi = mpeg4_dsi(640, 480);
        // VOS is 5 bytes, the VOL start code 4 bytes and the parsed VOL fields 9 bytes: cuts inside the VOL
        // fields are truncated rather than VOS-only.
        for end in [10usize, 12, 15, 17] {
            assert_eq!(
                mpeg4_configuration_from_codec_private(&dsi[..end]).unwrap_err().category(),
                ErrorCategory::Corrupted,
                "DSI prefix length {end}"
            );
        }
        assert!(mpeg4_configuration_from_codec_private(&dsi[..18]).is_ok());

        // Clear the marker bit before vop_time_increment_resolution (payload byte 3, MSB; DSI offset 9).
        let mut bad_marker = dsi.clone();
        assert_eq!(bad_marker[9 + 3] & 0x80, 0x80);
        bad_marker[9 + 3] &= 0x7F;
        assert_eq!(
            parse_mpeg4_vol(&bad_marker).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // Zero width/height in the VOL is rejected.
        let mut zero_width = vec![0x00, 0x00, 0x01, 0x20];
        zero_width.extend_from_slice(&mpeg4_vol_payload(0, 480));
        assert_eq!(parse_mpeg4_vol(&zero_width).unwrap_err().category(), ErrorCategory::Corrupted);
        let mut zero_height = vec![0x00, 0x00, 0x01, 0x20];
        zero_height.extend_from_slice(&mpeg4_vol_payload(640, 0));
        assert_eq!(parse_mpeg4_vol(&zero_height).unwrap_err().category(), ErrorCategory::Corrupted);

        // Non-rectangular shapes (e.g. binary-only, code 2) are not interpreted.
        let mut non_rectangular = vec![0x00, 0x00, 0x01, 0x20];
        non_rectangular.extend_from_slice(&mpeg4_vol_payload_ex(640, 480, false, false, 2));
        assert_eq!(
            parse_mpeg4_vol(&non_rectangular).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
    }

    #[test]
    fn mpeg4_vop_access_units_pass_through_and_vol_is_not_a_parameter_set() {
        let vop = [0x00, 0x00, 0x01, 0xB6, 0x5A, 0x11, 0x22, 0x33];
        let units = frame_nal_units(VideoCodec::Mpeg4, &vop, 0).expect("single VOP access unit");
        assert_eq!(units, vec![&vop[..]]);
        let vol = mpeg4_vol_header_bytes(640, 480);
        assert!(!nal_unit_is_parameter_set(VideoCodec::Mpeg4, &vop));
        assert!(!nal_unit_is_parameter_set(VideoCodec::Mpeg4, &vol));
        assert_eq!(VideoCodec::Mpeg4.mime(), MIME_MPEG4);
        assert!(frame_nal_units(VideoCodec::Mpeg4, &[], 0).is_err());
    }

    // --- ESDS descriptor tests ---------------------------------------------------------------------------------

    fn mpeg4_descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
        // Minimal base-128 encoding of the expandable size: most significant 7-bit group first, the continuation
        // bit set on every byte but the last.
        let mut length_bytes = vec![(payload.len() & 0x7F) as u8];
        let mut remaining = payload.len() >> 7;
        while remaining > 0 {
            length_bytes.push(((remaining & 0x7F) as u8) | 0x80);
            remaining >>= 7;
        }
        length_bytes.reverse();
        let mut result = vec![tag];
        result.extend_from_slice(&length_bytes);
        result.extend_from_slice(payload);
        result
    }

    fn mpeg4_descriptor_fixed_length(tag: u8, payload: &[u8], length_bytes: usize) -> Vec<u8> {
        assert!((1..=4).contains(&length_bytes));
        let mut size = payload.len();
        let mut encoded = vec![0u8; length_bytes];
        for index in (0..length_bytes).rev() {
            encoded[index] = (size & 0x7F) as u8;
            if index + 1 < length_bytes {
                encoded[index] |= 0x80;
            }
            size >>= 7;
        }
        assert_eq!(size, 0, "payload does not fit into {length_bytes} length bytes");
        let mut result = vec![tag];
        result.extend_from_slice(&encoded);
        result.extend_from_slice(payload);
        result
    }

    fn mpeg4_decoder_config_payload(dsi: &[u8]) -> Vec<u8> {
        // objectTypeIndication (0x20 = MPEG-4 Visual), streamType (0x11), bufferSizeDB (3), max/avg bitrate (4+4).
        let mut payload = vec![0x20, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        payload.extend_from_slice(&mpeg4_descriptor(0x05, dsi));
        payload
    }

    fn mpeg4_es_descriptor_payload(dsi: &[u8]) -> Vec<u8> {
        let mut payload = vec![0x00, 0x01, 0x00]; // ES_ID, no stream flags
        payload.extend_from_slice(&mpeg4_descriptor(0x04, &mpeg4_decoder_config_payload(dsi)));
        payload.extend_from_slice(&mpeg4_descriptor(0x06, &[0x02])); // SLConfigDescriptor
        payload
    }

    fn mpeg4_esds_full_box(dsi: &[u8]) -> Vec<u8> {
        let mut result = vec![0x00, 0x00, 0x00, 0x00]; // FullBox version/flags
        result.extend_from_slice(&mpeg4_descriptor(0x03, &mpeg4_es_descriptor_payload(dsi)));
        result
    }

    #[test]
    fn esds_extracts_decoder_specific_info_not_the_box() {
        let dsi = mpeg4_dsi(640, 480);
        let full_box = mpeg4_esds_full_box(&dsi);
        let extracted = parse_esds_decoder_specific_info(&full_box).expect("ESDS FullBox");
        assert_eq!(extracted, dsi);
        assert_ne!(extracted, full_box);

        // A bare ES_Descriptor (starting with tag 0x03, no FullBox header) is accepted as well.
        let bare_es = mpeg4_descriptor(0x03, &mpeg4_es_descriptor_payload(&dsi));
        assert_eq!(parse_esds_decoder_specific_info(&bare_es).expect("bare ES_Descriptor"), dsi);

        // The complete ISO-BMFF box (size + "esds" + FullBox payload) is accepted too.
        let mut whole_box = Vec::new();
        whole_box.extend_from_slice(&((8 + full_box.len()) as u32).to_be_bytes());
        whole_box.extend_from_slice(b"esds");
        whole_box.extend_from_slice(&full_box);
        assert_eq!(parse_esds_decoder_specific_info(&whole_box).expect("whole esds box"), dsi);

        let config = mpeg4_configuration_from_esds(&full_box).expect("MPEG-4 config from ESDS");
        assert_eq!(config.csd.len(), 1);
        assert_eq!(config.csd[0], dsi, "csd-0 must be only the DecoderSpecificInfo bytes");
        assert_ne!(config.csd[0], full_box);
        assert_eq!(config.coded_size, Size::new(640, 480));
        assert_eq!(config.display_size, Size::new(640, 480));
        assert_eq!(config.mime, MIME_MPEG4);
    }

    #[test]
    fn esds_handles_long_lengths_optional_es_fields_and_multiple_descriptor_tags() {
        // Optional ES_Descriptor fields: streamDependenceFlag, URL_Flag (URLlength + URLstring), OCRstreamFlag.
        let dsi = mpeg4_dsi(640, 480);
        let mut es_payload = vec![0x00, 0x01, 0xE0];
        es_payload.extend_from_slice(&[0x00, 0x02]); // dependsOn_ES_ID
        es_payload.push(2);
        es_payload.extend_from_slice(b"hi"); // URLstring
        es_payload.extend_from_slice(&[0x00, 0x03]); // OCR_ES_ID
        // An unknown descriptor before DecoderConfigDescriptor and SLConfig after it.
        es_payload.extend_from_slice(&mpeg4_descriptor(0x0A, &[0xDE, 0xAD]));
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &mpeg4_decoder_config_payload(&dsi)));
        es_payload.extend_from_slice(&mpeg4_descriptor(0x06, &[0x02]));
        let mut esds = vec![0x00, 0x00, 0x00, 0x00];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(parse_esds_decoder_specific_info(&esds).expect("ES optional fields"), dsi);

        // Non-minimal 4-byte lengths on all three nested descriptors (as some muxers write them).
        let mut decoder_config = mpeg4_decoder_config_payload(&dsi);
        decoder_config.extend_from_slice(&mpeg4_descriptor(0x14, &[0x01])); // profileLevelIndicationIndexDescriptor
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor_fixed_length(0x04, &decoder_config, 4));
        let mut esds = vec![0x00, 0x00, 0x00, 0x00];
        esds.extend_from_slice(&mpeg4_descriptor_fixed_length(0x03, &es_payload, 4));
        assert_eq!(parse_esds_decoder_specific_info(&esds).expect("4-byte lengths"), dsi);

        // A payload longer than 127 bytes needs a two-byte length; the minimal encoder emits 0x81 0x48 for 200.
        let large_dsi = vec![0xA5u8; 200];
        let large_config = mpeg4_decoder_config_payload(&large_dsi);
        assert!(large_config.len() > 127);
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &large_config));
        let mut esds = vec![0x00, 0x00, 0x00, 0x00];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(parse_esds_decoder_specific_info(&esds).expect("two-byte length"), large_dsi);
        // 1-byte, 2-byte and 3-byte fixed encodings of the same short DSI are all accepted.
        for length_bytes in 1..=3 {
            let mut config_payload = vec![0x20, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            config_payload.extend_from_slice(&mpeg4_descriptor_fixed_length(0x05, &dsi, length_bytes));
            let mut es_payload = vec![0x00, 0x01, 0x00];
            es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &config_payload));
            let mut esds = vec![0, 0, 0, 0];
            esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
            assert_eq!(parse_esds_decoder_specific_info(&esds).expect("fixed length"), dsi);
        }
    }

    #[test]
    fn esds_rejects_truncated_missing_and_malformed_descriptors() {
        let dsi = mpeg4_dsi(640, 480);
        let valid = mpeg4_esds_full_box(&dsi);

        for bad in [
            Vec::new(),
            vec![0x00, 0x00, 0x00, 0x00],
            vec![0x11, 0x22, 0x33, 0x44, 0x55],
        ] {
            assert_eq!(
                parse_esds_decoder_specific_info(&bad).unwrap_err().category(),
                ErrorCategory::Corrupted
            );
        }
        // Unsupported FullBox version (the first byte is the version, followed by three flag bytes and tag 0x03).
        let unsupported_version = [0x01, 0x00, 0x00, 0x00, 0x03, 0x80];
        assert_eq!(
            parse_esds_decoder_specific_info(&unsupported_version).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );

        // Every proper prefix of the valid FullBox is truncated somewhere inside the ES_Descriptor.
        for end in 0..valid.len() {
            assert!(
                parse_esds_decoder_specific_info(&valid[..end]).is_err(),
                "a truncated ESDS prefix ({end}) must be rejected"
            );
        }
        assert_eq!(parse_esds_decoder_specific_info(&valid).unwrap(), dsi);

        // ES_Descriptor with a DecoderConfigDescriptor that has no DecoderSpecificInfo (only SLConfig).
        let mut no_dsi_config = vec![0x20, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        no_dsi_config.extend_from_slice(&mpeg4_descriptor(0x06, &[0x02]));
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &no_dsi_config));
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(
            parse_esds_decoder_specific_info(&esds).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // ES_Descriptor without any DecoderConfigDescriptor.
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x06, &[0x02]));
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(
            parse_esds_decoder_specific_info(&esds).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // DecoderConfigDescriptor shorter than its 13 fixed bytes.
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &[0x20, 0x11, 0x00]));
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(
            parse_esds_decoder_specific_info(&esds).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // Descriptor length using five bytes (four continuation bits) is not a valid expandable size.
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&[0x04, 0x81, 0x80, 0x80, 0x80, 0x00]);
        let bad_length = [&[0x03u8, 0x80, 0x80, 0x80, 0x80, 0x00][..], &es_payload].concat();
        assert_eq!(
            parse_esds_decoder_specific_info(&bad_length).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // Empty DecoderSpecificInfo (tag 0x05 with length 0).
        let mut config_payload = vec![0x20, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        config_payload.extend_from_slice(&[0x05, 0x00]);
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &config_payload));
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(
            parse_esds_decoder_specific_info(&esds).unwrap_err().category(),
            ErrorCategory::Corrupted
        );

        // A descriptor whose declared length exceeds the input is truncated.
        let mut es_payload = vec![0x00, 0x01, 0x00];
        es_payload.extend_from_slice(&mpeg4_descriptor(0x04, &[0x20, 0x11]));
        es_payload.extend_from_slice(&[0x06, 0x05, 0x02]); // declares 5 bytes, only 1 present
        let mut esds = vec![0, 0, 0, 0];
        esds.extend_from_slice(&mpeg4_descriptor(0x03, &es_payload));
        assert_eq!(
            parse_esds_decoder_specific_info(&esds).unwrap_err().category(),
            ErrorCategory::Corrupted
        );
    }

    #[test]
    fn new_video_mimes_and_host_availability_gates_are_wired() {
        assert_eq!(MIME_H263, "video/3gpp");
        assert_eq!(MIME_MPEG4, "video/mp4v-es");
        assert_eq!(crate::MIME_H263, "video/3gpp");
        assert_eq!(crate::MIME_MPEG4, "video/mp4v-es");
        assert_eq!(VideoCodec::H263.mime(), MIME_H263);
        assert_eq!(VideoCodec::Mpeg4.mime(), MIME_MPEG4);
        assert_eq!(VideoCodec::H264.mime(), MIME_AVC);
        assert_eq!(VideoCodec::H265.mime(), MIME_HEVC);
        assert_eq!(VideoCodec::Vp8.mime(), MIME_VP8);
        assert_eq!(VideoCodec::Vp9.mime(), MIME_VP9);
        assert_eq!(VideoCodec::Av1.mime(), MIME_AV1);

        // Host stubs have no MediaCodec: the shared availability gate returns false for the new MIME types
        // (negative probes are not cached; this holds on repeated calls too).
        for mime in [MIME_H263, MIME_MPEG4, "video/3gpp", "video/mp4v-es"] {
            assert!(!crate::decoder_is_available(mime), "{mime} must be unavailable on a host");
            assert!(!crate::decoder_is_available(mime), "negative probe must not be cached for {mime}");
        }
    }
}
