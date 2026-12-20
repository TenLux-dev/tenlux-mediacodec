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
//! lazily from the first keyframe (for VP8 the keyframe header carries the coded width and height). The parsers are
//! intentionally self-contained and use only the standard library.

use crate::bit_reader::{BitReader, RbspBitReader};
use crate::error::{ErrorCategory, MediaCodecError, Result};

pub const MIME_AVC: &str = "video/avc";
pub const MIME_HEVC: &str = "video/hevc";
pub const MIME_VP9: &str = "video/x-vnd.on2.vp9";
pub const MIME_AV1: &str = "video/av01";
pub const MIME_VP8: &str = "video/x-vnd.on2.vp8";
pub const MIME_AAC: &str = "audio/mp4a-latm";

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
}

impl VideoCodec {
    pub const fn mime(self) -> &'static str {
        match self {
            Self::H264 => MIME_AVC,
            Self::H265 => MIME_HEVC,
            Self::Vp9 => MIME_VP9,
            Self::Vp8 => MIME_VP8,
            Self::Av1 => MIME_AV1,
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

/// Parses the configuration known before the first frame. VP8 and VP9 require a keyframe and therefore return
/// `NotImplemented` here; use [`vp8_configuration_from_keyframe`] or [`vp9_configuration_from_keyframe`] instead.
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
    }
}

/// Splits one access unit into NAL units for separate queueing (needed by some MediaTek decoders). VP8, VP9 and AV1
/// are returned as a single unit.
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
        VideoCodec::Vp8 | VideoCodec::Av1 => Ok(vec![data]),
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

/// Parses the `av1C` box (AV1CodecConfigurationRecord, ISO-BMFF) the way Android's MediaCodec accepts it as
/// `csd-0`. Only the fixed header and the optional `configOBUs` are read; width/height are intentionally absent
/// (the decoder learns them from the first frame, like VP9). The CSD bytes are the whole box.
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
    let config_obus = if version == 1 {
        if cursor >= data.len() {
            Vec::new()
        } else {
            let mut length = 0u64;
            let mut leb_bytes = 0usize;
            while cursor + leb_bytes < data.len() {
                let byte = data[cursor + leb_bytes];
                leb_bytes += 1;
                length |= ((byte & 0x7F) as u64) << (7 * (leb_bytes - 1));
                if byte & 0x80 == 0 {
                    break;
                }
                if leb_bytes >= 8 {
                    return Err(MediaCodecError::corrupted("AV1 codec configuration leb128 is too long"));
                }
            }
            if leb_bytes == 0 || cursor + leb_bytes > data.len() {
                return Err(MediaCodecError::corrupted("AV1 codec configuration leb128 length is truncated"));
            }
            let start = cursor + leb_bytes;
            let end = start + usize::try_from(length).unwrap_or(usize::MAX);
            if end > data.len() {
                return Err(MediaCodecError::corrupted("AV1 codec configuration OBUs are truncated"));
            }
            let _ = cursor;
            data[start..end].to_vec()
        }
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

/// Builds an AV1 `VideoConfig` from an `av1C` box: width/height are unknown until the first frame (the decoder
/// learns them from `output format changed`), so `coded_size`/`display_size` are 0x0 and the caller must resize
/// after the first decoded frame. The CSD is the av1C bytes as `csd-0`; configOBUs (version==1) are `csd-1`.
pub fn av1_configuration_from_codec_configuration(data: &[u8]) -> Result<VideoConfig> {
    let av1c = parse_av1_codec_configuration(data)?;
    if av1c.bit_depth != 8 {
        return Err(MediaCodecError::not_implemented("tenlux-mediacodec supports only 8-bit AV1"));
    }
    let mut csd = vec![data.to_vec()];
    if !av1c.config_obus.is_empty() {
        csd.push(av1c.config_obus);
    }
    Ok(VideoConfig {
        codec: VideoCodec::Av1,
        mime: MIME_AV1,
        coded_size: Size::new(0, 0),
        display_size: Size::new(0, 0),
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
    }

    #[test]
    fn av1c_rejects_truncated_and_unmarked_and_version2() {
        assert!(parse_av1_codec_configuration(&[0x01, 0x1f]).is_err());
        assert!(parse_av1_codec_configuration(&[0x00, 0x1f, 0x80, 0x00]).is_err());
        assert!(parse_av1_codec_configuration(&[0x82, 0x1f, 0x80, 0x00]).is_err());
    }

    #[test]
    fn av1c_config_obus_version1_leb128_roundtrip() {
        let av1c = [0x81u8, 0x1f, 0x00, 0x00, 0x03, 0x01, 0x02, 0x03];
        let parsed = parse_av1_codec_configuration(&av1c).expect("v1 leb128");
        assert_eq!(parsed.config_obus, vec![0x01, 0x02, 0x03]);
        let config = av1_configuration_from_codec_configuration(&av1c).expect("8-bit av1C -> VideoConfig");
        assert_eq!(config.codec, VideoCodec::Av1);
        assert_eq!(config.mime, MIME_AV1);
        assert_eq!(config.csd.len(), 2);
        assert_eq!(config.csd[0], av1c.to_vec());
        assert_eq!(config.csd[1], vec![0x01, 0x02, 0x03]);
        assert_eq!(config.coded_size, Size::new(0, 0));
    }

    #[test]
    fn av1c_10bit_is_not_implemented_yet() {
        let av1c = [0x81u8, 0x1f, 0x40, 0x00];
        assert!(av1_configuration_from_codec_configuration(&av1c).is_err());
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
}
