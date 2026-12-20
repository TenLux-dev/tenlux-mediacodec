/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Synchronous ByteBuffer video decoder for H.264, H.265, VP8, VP9, AV1, H.263 and MPEG-4 Part 2.
//!
//! The decoder never lets an NDK buffer guard escape its methods. `queue_frame` copies input and releases the input
//! guard; `drain` copies each visible output picture into an owned I420 [`DecodedVideoFrame`] and releases the NDK
//! output guard before returning. That ownership boundary is how the review's "synchronous decode completes before
//! return" invariant is expressed in the type system: callers only ever hold owned frames, never a buffer tied to a
//! mutable codec borrow that could be invalidated by queueing more input.

use crate::error::{ErrorCategory, MediaCodecError, Result};
use crate::ffi::{
    BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_END_OF_STREAM, BUFFER_FLAG_KEY_FRAME, Codec, Format, OutputEvent,
};
use crate::format_spec::{BufferSuffix, FrameTransform};
use crate::video_config::{
    Size, VideoCodec, VideoConfig, frame_nal_units, h263_configuration_from_picture_header,
    nal_unit_is_parameter_set, parse_h264_configuration, parse_h265_configuration, parse_video_configuration,
    vp8_configuration_from_keyframe, vp9_configuration_from_keyframe,
};
use crate::video_pixels::{I420PlaneLayout, OutputLayout, copy_output_to_i420};
use std::collections::VecDeque;

pub const MEDIA_CODEC_DECODER_NAME: &str = "MediaCodec (Android)";

const INPUT_DEQUEUE_TIMEOUT_US: i64 = 5_000;
const INPUT_QUEUE_ATTEMPTS: u32 = 200;
const OUTPUT_DEQUEUE_TIMEOUT_US: i64 = 0;

/// One decoded 8-bit 4:2:0 picture in packed planar I420, completely owned by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    data: Vec<u8>,
    layout: I420PlaneLayout,
    pts_us: i64,
    width: u32,
    height: u32,
}

impl DecodedVideoFrame {
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub const fn layout(&self) -> I420PlaneLayout {
        self.layout
    }

    pub const fn pts_us(&self) -> i64 {
        self.pts_us
    }

    pub const fn width(&self) -> u32 {
        self.width
    }

    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn y_plane(&self) -> &[u8] {
        &self.data[..self.layout.y_size]
    }

    pub fn u_plane(&self) -> &[u8] {
        &self.data[self.layout.u_offset..self.layout.u_offset + self.layout.u_size]
    }

    pub fn v_plane(&self) -> &[u8] {
        &self.data[self.layout.v_offset..self.layout.v_offset + self.layout.v_size]
    }
}

/// Reports whether queueing an access unit only queued data or also replaced the codec configuration. An adapter
/// holding per-configuration metadata (for example a bitstream metadata tracker) resets it on `Reconfigured`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueOutcome {
    Queued,
    Reconfigured,
}

/// Owns a configured, started MediaCodec video decoder. It configures lazily for VP8 and VP9 from the first
/// keyframe and for H.263 from the first intra picture.
pub struct VideoDecoder {
    codec: Option<Codec>,
    codec_kind: VideoCodec,
    config: Option<VideoConfig>,
    output_layout: Option<OutputLayout>,
    /// Trailer policy applied to every queued payload buffer (identity by default). CSD and the empty EOS buffer are
    /// never transformed.
    frame_transform: FrameTransform,
    submitted_frames: VecDeque<i64>,
    pending_frames: VecDeque<DecodedVideoFrame>,
    resubmit_csd: bool,
    eos_pending: bool,
    eos_queued: bool,
    eos_received: bool,
}

impl VideoDecoder {
    /// Creates, configures and starts the codec. H.264 and H.265 require their configuration record (or Annex-B
    /// parameter sets); AV1 requires an `av1C` box; MPEG-4 Part 2 requires the `DecoderSpecificInfo` bytes from the
    /// ESDS (VOS/VOL start codes, see [`crate::video_config::mpeg4_configuration_from_codec_private`]); VP8, VP9 and
    /// H.263 are configured lazily from the first keyframe/intra picture passed to [`Self::queue_frame`]. H.263 has
    /// no codec-specific data, so `initialization_data` is ignored for it.
    pub fn new(codec: VideoCodec, initialization_data: &[u8]) -> Result<Self> {
        if matches!(codec, VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::H263) {
            return Ok(Self {
                codec: None,
                codec_kind: codec,
                config: None,
                output_layout: None,
                frame_transform: FrameTransform::none(),
                submitted_frames: VecDeque::new(),
                pending_frames: VecDeque::new(),
                resubmit_csd: true,
                eos_pending: false,
                eos_queued: false,
                eos_received: false,
            });
        }
        let config = parse_video_configuration(codec, initialization_data)?;
        let codec_handle = Self::create_codec(&config)?;
        Ok(Self {
            codec: Some(codec_handle),
            codec_kind: codec,
            config: Some(config),
            output_layout: None,
            frame_transform: FrameTransform::none(),
            submitted_frames: VecDeque::new(),
            pending_frames: VecDeque::new(),
            resubmit_csd: true,
            eos_pending: false,
            eos_queued: false,
            eos_received: false,
        })
    }

    fn create_codec(config: &VideoConfig) -> Result<Codec> {
        let mut codec = Codec::create_decoder(config.mime)?;
        let mut format = Format::new()?;
        format.set_mime(config.mime)?;
        let width = i32::try_from(config.coded_size.width())
            .map_err(|_| MediaCodecError::invalid("Video width does not fit MediaFormat"))?;
        let height = i32::try_from(config.coded_size.height())
            .map_err(|_| MediaCodecError::invalid("Video height does not fit MediaFormat"))?;
        format.set_i32("width", width);
        format.set_i32("height", height);
        for (index, csd) in config.csd.iter().enumerate() {
            if csd.len() > i32::MAX as usize {
                return Err(MediaCodecError::invalid("CSD buffer is too large for MediaFormat"));
            }
            format.set_csd(index, csd)?;
        }
        codec.configure(&format)?;
        codec.start()?;
        Ok(codec)
    }

    /// The transform appended to every queued payload buffer (identity by default).
    pub fn frame_transform(&self) -> &FrameTransform {
        &self.frame_transform
    }

    /// Sets the transform applied to every subsequent queued payload buffer. It is not applied to codec-specific
    /// data, codec-config resubmissions or the empty end-of-stream buffer. For H.264/H.265 access units split into
    /// NAL units the suffix is appended to every submitted NAL unit buffer.
    pub fn set_frame_transform(&mut self, transform: FrameTransform) {
        self.frame_transform = transform;
    }

    fn reset_stream_state(&mut self) {
        self.output_layout = None;
        self.submitted_frames.clear();
        self.pending_frames.clear();
        self.resubmit_csd = true;
        self.eos_pending = false;
        self.eos_queued = false;
        self.eos_received = false;
    }

    fn install_config(&mut self, config: VideoConfig) -> Result<()> {
        // Build and start the replacement before assigning it. If creation fails, the old codec stays owned and is
        // untouched; if it succeeds, assigning `self.codec` drops the old handle, which stops and deletes it.
        let codec = Self::create_codec(&config)?;
        self.codec = Some(codec);
        self.config = Some(config);
        self.reset_stream_state();
        Ok(())
    }

    fn install_vp9_keyframe_config(&mut self, keyframe: &[u8]) -> Result<()> {
        let config = vp9_configuration_from_keyframe(keyframe)?;
        self.install_config(config)
    }

    fn install_vp8_keyframe_config(&mut self, keyframe: &[u8]) -> Result<()> {
        let config = vp8_configuration_from_keyframe(keyframe)?;
        self.install_config(config)
    }

    /// Configures and starts an H.263 decoder from the first intra picture's header. Called only while the decoder
    /// is not yet configured; on a host the parse succeeds and only the NDK codec creation returns `NotImplemented`.
    fn install_h263_picture_config(&mut self, picture: &[u8]) -> Result<()> {
        let config = h263_configuration_from_picture_header(picture)?;
        self.install_config(config)
    }

    /// Rebuilds the H.264/H.265/MPEG-4 Part 2 decoder from a new configuration record, for example when the
    /// container announces one. An explicit call always creates a fresh codec (matching the original Ladybird
    /// backend), clears frames and pending timestamps from the old stream, and queues the new CSD before the next
    /// frame. The result is `true` when the codec was replaced; an error from codec creation leaves the old codec
    /// untouched. VP8, VP9 and H.263 are configured lazily and return `Invalid`: H.263 size changes need a new
    /// decoder and an MPEG-4 Part 2 reconfiguration takes new `DecoderSpecificInfo` bytes.
    pub fn reconfigure(&mut self, initialization_data: &[u8]) -> Result<bool> {
        if matches!(self.codec_kind, VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::H263) {
            return Err(MediaCodecError::invalid(
                "VP8, VP9 and H.263 are configured lazily and have no explicit configuration record to reconfigure \
                 from",
            ));
        }
        let config = parse_video_configuration(self.codec_kind, initialization_data)?;
        self.install_config(config)?;
        Ok(true)
    }

    fn queue_csd(&mut self) -> Result<()> {
        let Some(config) = self.config.as_ref() else {
            return Ok(());
        };
        let csd = config.csd.clone();
        for buffer in &csd {
            self.queue_input_buffer(buffer, 0, BUFFER_FLAG_CODEC_CONFIG)?;
        }
        Ok(())
    }

    fn queue_input_buffer(&mut self, data: &[u8], presentation_time_us: u64, flags: u32) -> Result<()> {
        for _attempt in 0..INPUT_QUEUE_ATTEMPTS {
            {
                let codec = self
                    .codec
                    .as_mut()
                    .ok_or_else(|| MediaCodecError::invalid("MediaCodec video decoder is not configured"))?;
                if let Some(buffer) = codec.dequeue_input_buffer(INPUT_DEQUEUE_TIMEOUT_US)? {
                    // If `data` does not fit, InputBuffer::queue_data returns early and its Drop returns the slot
                    // to the codec empty. This is the input-leak fix called out in the review.
                    return buffer.queue_data(data, presentation_time_us, flags);
                }
            }
            // No free input slot: collect ready outputs so the codec can recycle its buffers.
            self.collect_outputs()?;
            std::thread::yield_now();
        }
        Err(MediaCodecError::with_description(
            ErrorCategory::TryAgain,
            "MediaCodec video decoder has no free input buffer",
        ))
    }

    /// Queues one coded access unit for the presentation timestamp in microseconds. H.264/H.265 access units are
    /// split into NAL units (some MediaTek decoders require that); VP8/VP9/AV1/H.263/MPEG-4 Part 2 are submitted
    /// whole. `keyframe` is supplied by the container and drives the keyframe flag and CSD resubmission. For H.263
    /// the first queued access unit must be an intra picture: its picture header configures width/height (the
    /// `keyframe` flag is still passed through as the buffer flag). For MPEG-4 Part 2 the `keyframe` flag comes from
    /// the container (I-VOP detection and in-band VOL changes are not performed).
    ///
    /// If a H.264/H.265 keyframe carries a complete SPS+PPS (and VPS for H.265) whose decoding configuration differs
    /// from the active one, the codec is transparently rebuilt before this access unit is queued. Use
    /// [`Self::queue_frame_with_outcome`] when per-stream adapter state must be reset on that event.
    pub fn queue_frame(&mut self, data: &[u8], pts_us: i64, keyframe: bool) -> Result<()> {
        self.queue_frame_with_outcome(data, pts_us, keyframe).map(|_| ())
    }

    /// Same as [`Self::queue_frame`], but tells the caller whether the active codec configuration was replaced.
    pub fn queue_frame_with_outcome(&mut self, data: &[u8], pts_us: i64, keyframe: bool) -> Result<QueueOutcome> {
        let transform = self.frame_transform.clone();
        self.queue_frame_with_outcome_and_transform(data, pts_us, keyframe, &transform)
    }

    /// Same as [`Self::queue_frame`], but appends an explicit trailer to every payload buffer submitted for this
    /// access unit. The explicit suffix replaces (not adds to) the configured frame transform for this call.
    /// `&[]` queues the payload raw. Codec-specific data is never transformed.
    pub fn queue_frame_with_suffix(
        &mut self,
        data: &[u8],
        pts_us: i64,
        keyframe: bool,
        suffix: &[u8],
    ) -> Result<()> {
        let transform = FrameTransform::with_suffix(BufferSuffix::new(suffix.to_vec()));
        self.queue_frame_with_outcome_and_transform(data, pts_us, keyframe, &transform)
            .map(|_| ())
    }

    /// Same as [`Self::queue_frame_with_outcome`], but submits this access unit through an explicit
    /// [`FrameTransform`] instead of the configured one.
    pub fn queue_frame_with_transform(
        &mut self,
        data: &[u8],
        pts_us: i64,
        keyframe: bool,
        transform: &FrameTransform,
    ) -> Result<QueueOutcome> {
        self.queue_frame_with_outcome_and_transform(data, pts_us, keyframe, transform)
    }

    fn queue_frame_with_outcome_and_transform(
        &mut self,
        data: &[u8],
        pts_us: i64,
        keyframe: bool,
        transform: &FrameTransform,
    ) -> Result<QueueOutcome> {
        if self.eos_pending || self.eos_queued || self.eos_received {
            return Err(MediaCodecError::with_description(
                ErrorCategory::EndOfStream,
                "MediaCodec video decoder has been drained",
            ));
        }
        if self.codec.is_none() {
            match self.codec_kind {
                VideoCodec::Vp9 => self.install_vp9_keyframe_config(data)?,
                VideoCodec::Vp8 => self.install_vp8_keyframe_config(data)?,
                VideoCodec::H263 => self.install_h263_picture_config(data)?,
                _ => {
                    return Err(MediaCodecError::invalid(
                        "MediaCodec video decoder has no configuration",
                    ));
                }
            }
        }
        let nal_unit_length_size = self
            .config
            .as_ref()
            .map(|config| config.nal_unit_length_size)
            .ok_or_else(|| MediaCodecError::invalid("MediaCodec video decoder has no configuration"))?;
        let nal_units = frame_nal_units(self.codec_kind, data, nal_unit_length_size)?;
        let uses_nal_units = matches!(self.codec_kind, VideoCodec::H264 | VideoCodec::H265);
        let mut outcome = QueueOutcome::Queued;
        if keyframe
            && uses_nal_units
            && nal_units.iter().any(|nal_unit| nal_unit_is_parameter_set(self.codec_kind, nal_unit))
        {
            if let Some(new_config) = in_band_configuration(self.codec_kind, &nal_units) {
                let differs = self
                    .config
                    .as_ref()
                    .is_none_or(|old| !same_decoding_config(old, &new_config));
                if differs {
                    // In-band parameter sets do not change how the container frames access units today, so keep
                    // the active NAL length size even though the Annex-B parser inferred four.
                    let mut new_config = new_config;
                    new_config.nal_unit_length_size = nal_unit_length_size;
                    self.install_config(new_config)?;
                    outcome = QueueOutcome::Reconfigured;
                } else {
                    self.resubmit_csd = true;
                }
            } else {
                // Incomplete/unknown in-band sets: keep the old configuration and resubmit its CSD.
                self.resubmit_csd = true;
            }
        }
        if self.resubmit_csd {
            self.queue_csd()?;
            self.resubmit_csd = false;
        }
        let presentation_time_us = u64::try_from(pts_us).unwrap_or(0);
        if uses_nal_units {
            for (index, nal_unit) in nal_units.iter().enumerate() {
                let flags = if keyframe && index == 0 {
                    BUFFER_FLAG_KEY_FRAME
                } else {
                    0
                };
                if transform.is_identity() {
                    self.queue_input_buffer(nal_unit, presentation_time_us, flags)?;
                } else {
                    let transformed = transform.apply_checked(nal_unit)?;
                    self.queue_input_buffer(&transformed, presentation_time_us, flags)?;
                }
            }
        } else {
            // VP8, VP9, AV1, H.263 and MPEG-4 Part 2 are byte streams without NAL units: queue the access unit whole.
            let flags = if keyframe { BUFFER_FLAG_KEY_FRAME } else { 0 };
            if transform.is_identity() {
                self.queue_input_buffer(data, presentation_time_us, flags)?;
            } else {
                let transformed = transform.apply_checked(data)?;
                self.queue_input_buffer(&transformed, presentation_time_us, flags)?;
            }
        }
        self.submitted_frames.push_back(pts_us);
        Ok(outcome)
    }

    /// Non-blocking collection of every output buffer currently available. Returned frames are owned and their NDK
    /// buffers have already been released.
    pub fn drain(&mut self) -> Result<Vec<DecodedVideoFrame>> {
        self.try_queue_eos()?;
        self.collect_outputs()?;
        Ok(self.pending_frames.drain(..).collect())
    }

    /// Pops one already decoded frame, collecting available outputs if necessary.
    pub fn take_frame(&mut self) -> Result<Option<DecodedVideoFrame>> {
        if self.pending_frames.is_empty() {
            self.try_queue_eos()?;
            self.collect_outputs()?;
        }
        Ok(self.pending_frames.pop_front())
    }

    fn try_queue_eos(&mut self) -> Result<()> {
        if !self.eos_pending || self.eos_queued || self.eos_received {
            return Ok(());
        }
        let Some(codec) = self.codec.as_mut() else {
            self.eos_received = true;
            return Ok(());
        };
        let buffer = codec.dequeue_input_buffer(0)?;
        let Some(buffer) = buffer else {
            return Ok(());
        };
        buffer.queue(0, 0, BUFFER_FLAG_END_OF_STREAM)?;
        self.eos_queued = true;
        self.eos_pending = false;
        Ok(())
    }

    fn collect_outputs(&mut self) -> Result<usize> {
        let mut processed = 0usize;
        loop {
            if self.output_layout.is_none() {
                let Some(codec) = self.codec.as_mut() else {
                    break;
                };
                let format = codec.output_format()?;
                let fallback = self
                    .config
                    .as_ref()
                    .map(|config| config.display_size)
                    .ok_or_else(|| MediaCodecError::invalid("Video decoder has no configuration"))?;
                self.output_layout = Some(output_layout_from_format(&format, fallback)?);
            }
            let Some(codec) = self.codec.as_mut() else {
                break;
            };
            let event = codec.dequeue_output_buffer(OUTPUT_DEQUEUE_TIMEOUT_US)?;
            let buffer = match event {
                OutputEvent::TryAgain => break,
                OutputEvent::OutputBuffersChanged => {
                    processed += 1;
                    continue;
                }
                OutputEvent::OutputFormatChanged => {
                    self.output_layout = None;
                    processed += 1;
                    continue;
                }
                OutputEvent::Buffer(buffer) => buffer,
            };

            let info = buffer.info();
            if info.is_end_of_stream() {
                buffer.release(false)?;
                self.eos_received = true;
                processed += 1;
                break;
            }
            if info.is_codec_config() || info.is_partial_frame() {
                buffer.release(false)?;
                processed += 1;
                continue;
            }
            let layout = *self.output_layout.as_ref().ok_or_else(|| {
                MediaCodecError::with_description(ErrorCategory::Unknown, "MediaCodec output layout is unknown")
            })?;
            let plane_layout = I420PlaneLayout::new(layout.width, layout.height)?;
            let mut data = Vec::new();
            data.try_reserve_exact(plane_layout.total_byte_count)
                .map_err(|_| MediaCodecError::memory("Failed to allocate decoded video frame"))?;
            data.resize(plane_layout.total_byte_count, 0);

            // Copy while the NDK buffer is alive and always attempt the release, even if the copy fails. The copy
            // error is returned before the release status; Drop is still the last-resort release path.
            let process_result =
                copy_output_to_i420(buffer.data(), &layout, &plane_layout, data.len(), |offset, row| {
                    data[offset..offset + row.len()].copy_from_slice(row);
                });
            let release_result = buffer.release(false);
            process_result?;
            release_result?;

            let output_timestamp = info.presentation_time_us();
            let pts_us = take_submitted_timestamp(&mut self.submitted_frames, output_timestamp);
            self.pending_frames.push_back(DecodedVideoFrame {
                data,
                layout: plane_layout,
                pts_us,
                width: layout.width,
                height: layout.height,
            });
            processed += 1;
        }
        Ok(processed)
    }

    /// Tells the decoder that no more input follows. EOS is queued into the next free input slot during `drain`.
    pub fn signal_end_of_stream(&mut self) {
        self.eos_pending = true;
    }

    /// Flushes the codec and forgets all queued output. The flush status is propagated rather than discarded.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(codec) = self.codec.as_mut() {
            codec.flush()?;
        }
        self.submitted_frames.clear();
        self.pending_frames.clear();
        self.output_layout = None;
        self.resubmit_csd = true;
        self.eos_pending = false;
        self.eos_queued = false;
        self.eos_received = false;
        Ok(())
    }

    /// Stops the codec explicitly and reports the status. Dropping the decoder also stops and deletes it.
    pub fn release(mut self) -> Result<()> {
        if let Some(mut codec) = self.codec.take() {
            codec.stop()?;
        }
        self.submitted_frames.clear();
        self.pending_frames.clear();
        Ok(())
    }

    pub const fn codec(&self) -> VideoCodec {
        self.codec_kind
    }

    /// True after the decoder has consumed the end-of-stream buffer.
    pub const fn is_drained(&self) -> bool {
        self.eos_received
    }
}

fn same_decoding_config(old: &VideoConfig, new: &VideoConfig) -> bool {
    old.codec == new.codec
        && old.csd == new.csd
        && old.coded_size == new.coded_size
        && old.display_size == new.display_size
        && old.reorder_frames == new.reorder_frames
        && old.color_metadata == new.color_metadata
}

fn nal_type(nal_unit: &[u8]) -> Option<u8> {
    let first = *nal_unit.first()?;
    Some(first & 0x1F)
}

fn h265_nal_type(nal_unit: &[u8]) -> Option<u8> {
    let first = *nal_unit.first()?;
    (nal_unit.len() >= 2).then_some((first >> 1) & 0x3F)
}

fn in_band_configuration(codec: VideoCodec, nal_units: &[&[u8]]) -> Option<VideoConfig> {
    let complete_sets = match codec {
        VideoCodec::H264 => {
            nal_units.iter().any(|nal| nal_type(nal) == Some(7)) && nal_units.iter().any(|nal| nal_type(nal) == Some(8))
        }
        VideoCodec::H265 => {
            nal_units.iter().any(|nal| h265_nal_type(nal) == Some(32))
                && nal_units.iter().any(|nal| h265_nal_type(nal) == Some(33))
                && nal_units.iter().any(|nal| h265_nal_type(nal) == Some(34))
        }
        VideoCodec::Vp9 | VideoCodec::Vp8 | VideoCodec::Av1 | VideoCodec::H263 | VideoCodec::Mpeg4 => return None,
    };
    if !complete_sets {
        return None;
    }
    let mut annex_b = Vec::new();
    for nal in nal_units {
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(nal);
    }
    match codec {
        VideoCodec::H264 => parse_h264_configuration(&annex_b).ok(),
        VideoCodec::H265 => parse_h265_configuration(&annex_b).ok(),
        VideoCodec::Vp9 | VideoCodec::Vp8 | VideoCodec::Av1 | VideoCodec::H263 | VideoCodec::Mpeg4 => None,
    }
}

fn take_submitted_timestamp(submitted: &mut VecDeque<i64>, output_timestamp: i64) -> i64 {
    if let Some(index) = submitted.iter().position(|&timestamp| timestamp == output_timestamp) {
        let result = submitted.remove(index).unwrap_or(output_timestamp);
        for _ in 0..index {
            let _ = submitted.pop_front();
        }
        result
    } else {
        // Some codecs change the timestamp; pair the output with the oldest access unit still awaiting a picture.
        submitted.pop_front().unwrap_or(output_timestamp)
    }
}

fn output_layout_from_format(format: &Format, fallback_display_size: Size) -> Result<OutputLayout> {
    let get_u32 = |key: &str| format.get_i32(key).and_then(|value| u32::try_from(value).ok());
    let width = get_u32("width").unwrap_or(fallback_display_size.width());
    let height = get_u32("height").unwrap_or(fallback_display_size.height());
    let stride = get_u32("stride");
    let slice_height = get_u32("slice-height");
    let crop_left = format.get_i32("crop-left");
    let crop_top = format.get_i32("crop-top");
    let crop_right = format.get_i32("crop-right");
    let crop_bottom = format.get_i32("crop-bottom");
    let color_format = format
        .get_i32("color-format")
        .ok_or_else(|| MediaCodecError::not_implemented("MediaCodec output format does not state a color format"))?;
    OutputLayout::from_format_values(
        width,
        height,
        stride,
        slice_height,
        crop_left,
        crop_top,
        crop_right,
        crop_bottom,
        color_format,
    )
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;

    #[test]
    fn host_construction_reports_not_implemented_for_a_valid_configuration() {
        const H264_BASELINE_AVCC: [u8; 42] = [
            0x01, 0x42, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5,
            0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc9, 0x20, 0x01, 0x00,
            0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
        ];
        let error = match VideoDecoder::new(VideoCodec::H264, &H264_BASELINE_AVCC) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn lazy_vp8_and_vp9_construction_succeeds_on_host_and_only_ndk_creation_fails() {
        // A minimal VP8 keyframe: keyframe tag, start code, 320x240.
        const VP8_KEYFRAME: [u8; 10] = [0xF0, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        // The VP9 keyframe used by the parser tests.
        const VP9_KEYFRAME: [u8; 16] = [
            0x82, 0x49, 0x83, 0x42, 0x00, 0x35, 0x50, 0x1d, 0xf6, 0x12, 0x38, 0x24, 0x1c, 0x18, 0xb8, 0x10,
        ];
        const VP8_INTERFRAME: [u8; 10] = [0xF1, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        // Not a keyframe: parse_single_vp9_header's show-existing/interframe bits reject it for lazy setup.
        const VP9_INTERFRAME: [u8; 3] = [0x49, 0x83, 0x42];

        for (codec, keyframe, interframe) in [
            (VideoCodec::Vp8, &VP8_KEYFRAME[..], &VP8_INTERFRAME[..]),
            (VideoCodec::Vp9, &VP9_KEYFRAME[..], &VP9_INTERFRAME[..]),
        ] {
            // No configuration record is parsed and no NDK codec is created during `new`.
            let mut decoder = VideoDecoder::new(codec, &[]).expect("lazy construction is accepted");
            // The first keyframe is parsed and installs a config; only the NDK call itself fails on this host.
            let error = decoder.queue_frame(keyframe, 0, true).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::NotImplemented);

            let mut decoder = VideoDecoder::new(codec, &[]).expect("lazy construction is accepted");
            let error = decoder.queue_frame(interframe, 0, false).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::NeedsResubmission);

            let mut decoder = VideoDecoder::new(codec, &[]).expect("lazy construction is accepted");
            let error = decoder.reconfigure(&[]).unwrap_err();
            assert_eq!(error.category(), ErrorCategory::Invalid);
        }
    }

    #[test]
    fn in_band_parameter_sets_build_a_configuration_that_ignores_nal_length_size() {
        const H264_BASELINE_AVCC: [u8; 42] = [
            0x01, 0x42, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5,
            0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc9, 0x20, 0x01, 0x00,
            0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
        ];
        let sets = crate::video_config::h264_parameter_sets(&H264_BASELINE_AVCC).expect("parameter sets");
        let mut nals: Vec<&[u8]> = sets.sequence.clone();
        nals.extend(sets.picture.iter().copied());
        let in_band = in_band_configuration(VideoCodec::H264, &nals).expect("complete in-band sets");
        let mut container = parse_h264_configuration(&H264_BASELINE_AVCC).expect("container config");
        assert!(same_decoding_config(&container, &in_band));
        container.nal_unit_length_size = 2;
        assert!(same_decoding_config(&container, &in_band));
        container.display_size = Size::new(1280, 720);
        assert!(!same_decoding_config(&container, &in_band));
        // An SPS without its PPS is not enough to rebuild a decoder configuration safely.
        assert!(in_band_configuration(VideoCodec::H264, &sets.sequence).is_none());
    }

    #[test]
    fn submitted_timestamp_pairs_exact_pts_then_falls_back_to_oldest() {
        let mut timestamps = VecDeque::from([10, 20, 30]);
        assert_eq!(take_submitted_timestamp(&mut timestamps, 20), 20);
        assert_eq!(timestamps, VecDeque::from([30]));
        let mut timestamps = VecDeque::from([100, 200]);
        assert_eq!(take_submitted_timestamp(&mut timestamps, 999), 100);
        assert_eq!(take_submitted_timestamp(&mut timestamps, 999), 200);
        assert_eq!(take_submitted_timestamp(&mut timestamps, 999), 999);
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
            for shift in (0..count).rev() {
                if self.bit_count.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let last = self.bytes.len() - 1;
                self.bytes[last] = (self.bytes[last] << 1) | (((value >> shift) & 1) as u8);
                self.bit_count += 1;
            }
        }
    }

    fn h263_short_header(format: u8, inter: bool) -> Vec<u8> {
        let mut writer = TestBitWriter::new();
        writer.write_bits(0x20, 22); // PSC
        writer.write_bits(0, 8); // TR
        writer.write_bits(1, 1); // PTYPE marker
        writer.write_bits(0, 4); // id, split screen, camera, freeze
        writer.write_bits(u32::from(format), 3);
        writer.write_bits(u32::from(inter), 1);
        writer.write_bits(0, 4); // long vectors, SAC, advanced prediction, PB-frame
        writer.write_bits(5, 5); // PQUANT
        writer.write_bits(0, 1); // CPM
        writer.write_bits(0, 1); // PEI
        writer.write_bits(0, 16); // payload stand-in
        writer.bytes
    }

    fn mpeg4_vol_dsi(width: u32, height: u32) -> Vec<u8> {
        let mut writer = TestBitWriter::new();
        writer.write_bits(0, 1); // random_accessible_vol
        writer.write_bits(1, 8); // video_object_type_indication
        writer.write_bits(0, 1); // is_object_layer_identifier
        writer.write_bits(1, 4); // aspect_ratio_info
        writer.write_bits(0, 1); // vol_control_parameters
        writer.write_bits(0, 2); // rectangular shape
        writer.write_bits(1, 1); // marker
        writer.write_bits(1000, 16); // vop_time_increment_resolution
        writer.write_bits(1, 1); // marker
        writer.write_bits(0, 1); // fixed_vop_rate
        writer.write_bits(1, 1); // marker
        writer.write_bits(width, 13);
        writer.write_bits(1, 1); // marker
        writer.write_bits(height, 13);
        writer.write_bits(1, 1); // marker
        writer.write_bits(0, 16); // trailing VOL payload stand-in
        let mut result = vec![0x00, 0x00, 0x01, 0xB0, 0x01, 0x00, 0x00, 0x01, 0x20];
        result.extend_from_slice(&writer.bytes);
        result
    }

    #[test]
    fn lazy_h263_construction_succeeds_on_host_and_only_ndk_creation_fails() {
        let intra_qcif = h263_short_header(2, false);
        let inter_qcif = h263_short_header(2, true);

        // No configuration record is parsed and no NDK codec is created during `new` (initialization data is
        // ignored because H.263 never sends codec-specific data).
        let mut decoder = VideoDecoder::new(VideoCodec::H263, &[]).expect("lazy H.263 construction");
        assert_eq!(decoder.codec(), VideoCodec::H263);
        // The first intra picture is parsed (176x144) and installs a config; only the NDK creation fails on a host.
        let error = decoder.queue_frame(&intra_qcif, 0, true).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);

        let mut decoder = VideoDecoder::new(VideoCodec::H263, &[0xDE, 0xAD]).expect("lazy H.263 construction");
        let error = decoder.queue_frame(&intra_qcif, 0, true).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);

        // An inter picture cannot configure a lazy H.263 decoder.
        let mut decoder = VideoDecoder::new(VideoCodec::H263, &[]).expect("lazy H.263 construction");
        let error = decoder.queue_frame(&inter_qcif, 0, false).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NeedsResubmission);

        // A bad start code is rejected by the parser before any codec creation.
        let mut decoder = VideoDecoder::new(VideoCodec::H263, &[]).expect("lazy H.263 construction");
        let error = decoder.queue_frame(&[0x00, 0x00, 0x40, 0, 0, 0, 0, 0], 0, true).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);

        // H.263 has no explicit configuration record to reconfigure from.
        let mut decoder = VideoDecoder::new(VideoCodec::H263, &[]).expect("lazy H.263 construction");
        let error = decoder.reconfigure(&intra_qcif).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Invalid);
    }

    #[test]
    fn mpeg4_dsi_configuration_reaches_ndk_and_bad_dsi_is_rejected_first() {
        let dsi = mpeg4_vol_dsi(640, 480);

        // A valid DecoderSpecificInfo (VOS + VOL, 640x480) is parsed into a config; on a host only the NDK codec
        // creation step fails, which proves the CSD path was accepted.
        let error = match VideoDecoder::new(VideoCodec::Mpeg4, &dsi) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);

        // A DSI with only VOS (no VOL dimensions yet) also reaches the NDK boundary with 0x0 sizes.
        let error = match VideoDecoder::new(VideoCodec::Mpeg4, &[0x00, 0x00, 0x01, 0xB0, 0x01]) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);

        // Empty or non-start-code data fails in the parser, before codec creation.
        for bad in [&[][..], &[0x11, 0x22, 0x33][..], &[0x00, 0x00, 0x01, 0xB6, 0x00][..]] {
            let error = match VideoDecoder::new(VideoCodec::Mpeg4, bad) {
                Ok(_) => panic!("invalid DSI must not construct a decoder"),
                Err(error) => error,
            };
            assert_eq!(error.category(), ErrorCategory::Corrupted);
        }
    }

    #[test]
    fn h263_and_mpeg4_have_no_in_band_parameter_set_reconfiguration() {
        let h263_intra = h263_short_header(2, false);
        assert!(in_band_configuration(VideoCodec::H263, &[&h263_intra]).is_none());
        let vol = [0x00, 0x00, 0x01, 0x20, 0x00, 0x00];
        let vop = [0x00, 0x00, 0x01, 0xB6, 0x00, 0x00];
        assert!(in_band_configuration(VideoCodec::Mpeg4, &[&vol, &vop]).is_none());
        assert!(!nal_unit_is_parameter_set(VideoCodec::H263, &h263_intra));
        assert!(!nal_unit_is_parameter_set(VideoCodec::Mpeg4, &vol));
    }
}
