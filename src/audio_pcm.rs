/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! PCM buffering, conversion to planar `f32`, and presentation timeline bookkeeping.
//!
//! MediaCodec hands out interleaved 16-bit or float samples, possibly split in the middle of a sample frame. The
//! buffer keeps incomplete frames until more bytes arrive. Its storage is a `VecDeque<u8>` consumed from the front,
//! so draining a hot decoder path does not repeatedly memmove the unread tail as `Vec::drain(..offset)` would.

use crate::error::{ErrorCategory, MediaCodecError, Result};
use std::collections::VecDeque;

pub const ENCODING_PCM_16BIT: i32 = 2;
pub const ENCODING_PCM_FLOAT: i32 = 4;

/// Maximum number of f32 samples across all channels in one output block, matching the host engine's budget
/// without depending on its `AudioBlock` type.
pub const PCM_SAMPLE_CAPACITY: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PcmEncoding {
    #[default]
    Int16,
    Float32,
}

impl PcmEncoding {
    pub const fn from_raw(value: i32) -> Option<Self> {
        match value {
            ENCODING_PCM_16BIT => Some(Self::Int16),
            ENCODING_PCM_FLOAT => Some(Self::Float32),
            _ => None,
        }
    }

    pub const fn sample_size(self) -> usize {
        match self {
            Self::Int16 => size_of::<i16>(),
            Self::Float32 => size_of::<f32>(),
        }
    }
}

/// Engine-independent sample format. Channel *layout* (for example 5.1 ordering) is the caller's concern; this crate
/// only keeps the interleaved channel order reported by the platform codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AudioSampleSpec {
    sample_rate: u32,
    channel_count: u8,
}

impl AudioSampleSpec {
    pub fn new(sample_rate: u32, channel_count: u8) -> Result<Self> {
        if sample_rate == 0 || sample_rate > 768_000 {
            return Err(MediaCodecError::not_implemented(format!(
                "Unsupported PCM sample rate {sample_rate} Hz"
            )));
        }
        if channel_count == 0 || channel_count > 8 {
            return Err(MediaCodecError::not_implemented(format!(
                "Unsupported PCM channel count {channel_count}"
            )));
        }
        Ok(Self {
            sample_rate,
            channel_count,
        })
    }

    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    pub const fn channel_count(self) -> u8 {
        self.channel_count
    }

    pub const fn max_frame_count(self) -> usize {
        PCM_SAMPLE_CAPACITY / self.channel_count as usize
    }
}

/// One block of decoded audio in planar f32. Each inner vector has exactly `frame_count()` samples.
#[derive(Clone, Debug, PartialEq)]
pub struct PcmBlock {
    spec: AudioSampleSpec,
    timestamp_us: i64,
    channels: Vec<Vec<f32>>,
}

impl PcmBlock {
    pub const fn spec(&self) -> AudioSampleSpec {
        self.spec
    }

    pub const fn timestamp_us(&self) -> i64 {
        self.timestamp_us
    }

    pub const fn sample_rate(&self) -> u32 {
        self.spec.sample_rate()
    }

    pub const fn channel_count(&self) -> usize {
        self.spec.channel_count() as usize
    }

    pub fn frame_count(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    pub fn channels(&self) -> &[Vec<f32>] {
        &self.channels
    }

    pub fn channel(&self, index: usize) -> Option<&[f32]> {
        self.channels.get(index).map(Vec::as_slice)
    }

    pub fn into_channels(self) -> Vec<Vec<f32>> {
        self.channels
    }

    /// Interleaves the planar channels back into one vector, which is convenient for simple sinks and tests.
    pub fn to_interleaved(&self) -> Vec<f32> {
        let channel_count = self.channel_count();
        let mut output = Vec::with_capacity(self.frame_count().saturating_mul(channel_count));
        for frame in 0..self.frame_count() {
            for channel in &self.channels {
                output.push(channel[frame]);
            }
        }
        output
    }
}

/// Tracks decoded sample time across output buffers. A codec may stamp output samples with the timestamp of the
/// coded frame they came from, or leave them untimestamped so time continues from the last matched frame.
#[derive(Default, Debug)]
pub struct AudioTimeline {
    pending_coded_frame_timestamps: VecDeque<i64>,
    output_timeline_start: Option<i64>,
    frames_output_on_timeline: i64,
}

impl AudioTimeline {
    pub fn push_coded_frame_timestamp(&mut self, timestamp_us: i64) {
        self.pending_coded_frame_timestamps.push_back(timestamp_us);
    }

    /// Consumes the coded frame times that the output buffer's timestamp has reached (or starts from the oldest
    /// pending frame if the codec stated no timestamp).
    pub fn process_output(&mut self, presentation_time_us: i64) -> Result<()> {
        if presentation_time_us >= 0 {
            while let Some(&first) = self.pending_coded_frame_timestamps.front() {
                if first > presentation_time_us {
                    break;
                }
                self.output_timeline_start = self.pending_coded_frame_timestamps.pop_front();
                self.frames_output_on_timeline = 0;
            }
        }
        if self.output_timeline_start.is_none() {
            let Some(first) = self.pending_coded_frame_timestamps.pop_front() else {
                return Err(MediaCodecError::corrupted(
                    "MediaCodec decoder produced samples that belong to no frame",
                ));
            };
            self.output_timeline_start = Some(first);
            self.frames_output_on_timeline = 0;
        }
        Ok(())
    }

    /// Returns the timestamp of the next block and advances the timeline by `frame_count` samples.
    pub fn next_block_timestamp_and_advance(&mut self, frame_count: usize, sample_rate: u32) -> Result<i64> {
        let Some(start) = self.output_timeline_start else {
            return Err(MediaCodecError::corrupted(
                "MediaCodec decoder produced samples without a time",
            ));
        };
        if sample_rate == 0 {
            return Err(MediaCodecError::invalid("PCM sample rate must not be zero"));
        }
        let offset = (i128::from(self.frames_output_on_timeline) * 1_000_000) / i128::from(sample_rate);
        let timestamp = i128::from(start)
            .checked_add(offset)
            .and_then(|value| i64::try_from(value).ok())
            .ok_or_else(|| MediaCodecError::corrupted("PCM presentation timestamp overflowed"))?;
        self.frames_output_on_timeline = self
            .frames_output_on_timeline
            .checked_add(i64::try_from(frame_count).unwrap_or(i64::MAX))
            .ok_or_else(|| MediaCodecError::corrupted("PCM frame count overflowed"))?;
        Ok(timestamp)
    }

    pub fn clear(&mut self) {
        self.pending_coded_frame_timestamps.clear();
        self.output_timeline_start = None;
        self.frames_output_on_timeline = 0;
    }
}

/// Buffers interleaved decoded PCM bytes and writes whole sample frames into owned planar-f32 blocks.
#[derive(Default, Debug)]
pub struct PcmBuffer {
    bytes: VecDeque<u8>,
    sample_spec: Option<AudioSampleSpec>,
    encoding: PcmEncoding,
}

impl PcmBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_output_format(&mut self, sample_spec: AudioSampleSpec, encoding: PcmEncoding) {
        self.sample_spec = Some(sample_spec);
        self.encoding = encoding;
    }

    /// Forgets the output format as well as the samples; used when a new codec instance is created.
    pub fn reset(&mut self) {
        self.bytes.clear();
        self.sample_spec = None;
        self.encoding = PcmEncoding::Int16;
    }

    /// Drops samples in flight but keeps the output format the codec stated, as a flush does.
    pub fn clear_samples(&mut self) {
        self.bytes.clear();
    }

    pub fn append(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.bytes
            .try_reserve(data.len())
            .map_err(|_| MediaCodecError::memory("Failed to buffer decoded audio samples"))?;
        self.bytes.extend(data.iter().copied());
        Ok(())
    }

    fn frame_byte_count(&self) -> Option<usize> {
        let spec = self.sample_spec?;
        self.encoding
            .sample_size()
            .checked_mul(usize::from(spec.channel_count()))
    }

    pub const fn output_format(&self) -> Option<AudioSampleSpec> {
        self.sample_spec
    }

    pub fn buffered_byte_count(&self) -> usize {
        self.bytes.len()
    }

    pub fn has_unwritten_frames(&self) -> bool {
        let Some(frame_byte_count) = self.frame_byte_count() else {
            return false;
        };
        frame_byte_count != 0 && self.bytes.len() >= frame_byte_count
    }

    /// Consumes at most `AudioSampleSpec::max_frame_count()` whole frames and returns them as planar f32.
    pub fn write_into_block(&mut self, timeline: &mut AudioTimeline) -> Result<PcmBlock> {
        let Some(spec) = self.sample_spec else {
            return Err(MediaCodecError::with_description(
                ErrorCategory::NeedsMoreInput,
                "MediaCodec decoder has no output sample format yet",
            ));
        };
        let channel_count = usize::from(spec.channel_count());
        let sample_size = self.encoding.sample_size();
        let frame_byte_count = sample_size
            .checked_mul(channel_count)
            .ok_or_else(|| MediaCodecError::corrupted("MediaCodec output frame size overflowed"))?;
        if frame_byte_count == 0 {
            return Err(MediaCodecError::corrupted("MediaCodec output has no channels"));
        }
        let available_frame_count = self.bytes.len() / frame_byte_count;
        let frame_count = available_frame_count.min(spec.max_frame_count());
        if frame_count == 0 {
            return Err(MediaCodecError::with_description(
                ErrorCategory::NeedsMoreInput,
                "MediaCodec decoder has no whole frame of samples yet",
            ));
        }

        let timestamp_us = timeline.next_block_timestamp_and_advance(frame_count, spec.sample_rate())?;
        let mut channels = vec![vec![0.0f32; frame_count]; channel_count];
        let consumed = frame_count * frame_byte_count;
        {
            let bytes = self.bytes.make_contiguous();
            let source = &bytes[..consumed];
            for frame in 0..frame_count {
                for (channel, output) in channels.iter_mut().enumerate() {
                    let byte_offset = (frame * channel_count + channel) * sample_size;
                    let sample = &source[byte_offset..byte_offset + sample_size];
                    output[frame] = match self.encoding {
                        PcmEncoding::Float32 => f32::from_ne_bytes(sample.try_into().expect("four bytes")),
                        PcmEncoding::Int16 => {
                            f32::from(i16::from_ne_bytes(sample.try_into().expect("two bytes"))) / 32768.0
                        }
                    };
                }
            }
        }
        // VecDeque removes elements from the front in O(consumed); no memmove of the unread tail on every block.
        self.bytes.drain(..consumed);
        Ok(PcmBlock {
            spec,
            timestamp_us,
            channels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(sample_rate: u32) -> AudioSampleSpec {
        AudioSampleSpec::new(sample_rate, 2).unwrap()
    }

    #[test]
    fn pcm_encodings_have_android_values_and_sample_sizes() {
        assert_eq!(PcmEncoding::from_raw(2), Some(PcmEncoding::Int16));
        assert_eq!(PcmEncoding::from_raw(4), Some(PcmEncoding::Float32));
        assert_eq!(PcmEncoding::from_raw(1), None);
        assert_eq!(PcmEncoding::Int16.sample_size(), 2);
        assert_eq!(PcmEncoding::Float32.sample_size(), 4);
        assert_eq!(stereo(48_000).max_frame_count(), 2048);
        assert!(AudioSampleSpec::new(0, 2).is_err());
        assert!(AudioSampleSpec::new(48_000, 0).is_err());
    }

    #[test]
    fn int16_interleaved_samples_become_planar_f32_with_timestamps() {
        let mut timeline = AudioTimeline::default();
        timeline.push_coded_frame_timestamp(100_000);
        timeline.process_output(100_000).unwrap();
        let mut pcm = PcmBuffer::new();
        pcm.set_output_format(stereo(48_000), PcmEncoding::Int16);
        let mut bytes = Vec::new();
        for value in [0i16, 16384, i16::MIN, 0] {
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        pcm.append(&bytes).unwrap();
        assert!(pcm.has_unwritten_frames());
        let block = pcm.write_into_block(&mut timeline).unwrap();
        assert_eq!(block.frame_count(), 2);
        assert_eq!(block.sample_rate(), 48_000);
        assert_eq!(block.channel_count(), 2);
        assert_eq!(block.timestamp_us(), 100_000);
        assert_eq!(block.channel(0), Some(&[0.0, -1.0][..]));
        assert_eq!(block.channel(1), Some(&[0.5, 0.0][..]));
        assert_eq!(block.to_interleaved(), [0.0, 0.5, -1.0, 0.0]);
        assert!(!pcm.has_unwritten_frames());
    }

    #[test]
    fn float_samples_split_inside_a_frame_are_kept_until_complete() {
        let mut timeline = AudioTimeline::default();
        timeline.push_coded_frame_timestamp(20_000);
        timeline.process_output(-1).unwrap();
        let mut pcm = PcmBuffer::new();
        pcm.set_output_format(stereo(44_100), PcmEncoding::Float32);
        let mut bytes = Vec::new();
        for value in [0.25f32, -0.5] {
            bytes.extend_from_slice(&value.to_ne_bytes());
        }
        pcm.append(&bytes[..6]).unwrap();
        assert!(!pcm.has_unwritten_frames());
        let error = pcm.write_into_block(&mut timeline).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NeedsMoreInput);
        pcm.append(&bytes[6..]).unwrap();
        assert!(pcm.has_unwritten_frames());
        let block = pcm.write_into_block(&mut timeline).unwrap();
        assert_eq!(block.frame_count(), 1);
        assert_eq!(block.channel(0), Some(&[0.25][..]));
        assert_eq!(block.channel(1), Some(&[-0.5][..]));
    }

    #[test]
    fn block_count_is_limited_and_the_timeline_advances_by_the_written_frames() {
        let mut timeline = AudioTimeline::default();
        timeline.push_coded_frame_timestamp(500_000);
        timeline.process_output(500_000).unwrap();
        let mut pcm = PcmBuffer::new();
        pcm.set_output_format(stereo(48_000), PcmEncoding::Int16);
        let total_frames = 3000usize;
        pcm.append(&vec![0u8; total_frames * 4]).unwrap();
        let first = pcm.write_into_block(&mut timeline).unwrap();
        let max = AudioSampleSpec::new(48_000, 2).unwrap().max_frame_count();
        assert_eq!(first.frame_count(), max);
        assert_eq!(first.timestamp_us(), 500_000);
        let second = pcm.write_into_block(&mut timeline).unwrap();
        assert_eq!(second.frame_count(), total_frames - max);
        assert_eq!(second.timestamp_us(), 500_000 + (max as i64 * 1_000_000 / 48_000));
        assert!(!pcm.has_unwritten_frames());
    }

    #[test]
    fn timeline_consumes_coded_frames_reached_by_the_output_timestamp() {
        let mut timeline = AudioTimeline::default();
        timeline.push_coded_frame_timestamp(100_000);
        timeline.push_coded_frame_timestamp(200_000);
        timeline.process_output(150_000).unwrap();
        assert_eq!(timeline.next_block_timestamp_and_advance(10, 1000).unwrap(), 100_000);
        // A codec with no timestamp continues the current timeline.
        timeline.process_output(-1).unwrap();
        assert_eq!(timeline.next_block_timestamp_and_advance(10, 1000).unwrap(), 110_000);
        timeline.process_output(250_000).unwrap();
        assert_eq!(timeline.next_block_timestamp_and_advance(0, 1000).unwrap(), 200_000);

        let mut empty = AudioTimeline::default();
        let error = empty.process_output(-1).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
        timeline.clear();
        let error = timeline.next_block_timestamp_and_advance(1, 1000).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::Corrupted);
    }

    #[test]
    fn flush_keeps_the_format_but_drops_the_buffered_samples() {
        let mut pcm = PcmBuffer::new();
        pcm.set_output_format(stereo(48_000), PcmEncoding::Int16);
        pcm.append(&[1, 2, 3, 4]).unwrap();
        assert!(pcm.has_unwritten_frames());
        pcm.clear_samples();
        assert!(!pcm.has_unwritten_frames());
        assert_eq!(pcm.output_format(), Some(stereo(48_000)));
        pcm.reset();
        assert_eq!(pcm.output_format(), None);
    }

    #[test]
    fn many_small_blocks_keep_fifo_order_without_retaining_consumed_bytes() {
        let mut timeline = AudioTimeline::default();
        timeline.push_coded_frame_timestamp(0);
        timeline.process_output(-1).unwrap();
        let mut pcm = PcmBuffer::new();
        let spec = AudioSampleSpec::new(48_000, 2).unwrap();
        pcm.set_output_format(spec, PcmEncoding::Int16);
        let mut expected = Vec::new();
        for block in 0..3000i32 {
            let left = (block % 30000) as i16;
            let right = -(block % 20000) as i16;
            let bytes = [left.to_ne_bytes(), right.to_ne_bytes()].concat();
            pcm.append(&bytes).unwrap();
            expected.push(left as f32 / 32768.0);
            if pcm.has_unwritten_frames() {
                let out = pcm.write_into_block(&mut timeline).unwrap();
                assert_eq!(out.frame_count(), 1);
                assert_eq!(out.channel(0).unwrap()[0], expected[block as usize]);
            }
            assert!(pcm.buffered_byte_count() < 8, "consumed samples must not accumulate");
        }
        assert_eq!(pcm.buffered_byte_count(), 0);
    }
}
