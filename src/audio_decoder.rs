/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Synchronous ByteBuffer AAC decoder (`audio/mp4a-latm`).
//!
//! The decoder asks the platform for float PCM first and, if the configuration is refused, creates a fresh codec
//! configured for 16-bit PCM. The actual output format is always read back from the codec: some MediaTek decoders
//! accept the float request but emit 16-bit samples and omit `pcm-encoding`. Output is copied into owned planar-f32
//! [`PcmBlock`]s and every NDK guard is released before returning.

use crate::audio_pcm::{AudioSampleSpec, AudioTimeline, ENCODING_PCM_FLOAT, PcmBlock, PcmBuffer, PcmEncoding};
use crate::error::{ErrorCategory, MediaCodecError, Result};
use crate::ffi::{BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_END_OF_STREAM, Codec, Format, OutputEvent};

pub const MEDIA_CODEC_DECODER_NAME: &str = "MediaCodec (Android)";
pub const MIME_AAC: &str = "audio/mp4a-latm";
pub const MIME_OPUS: &str = "audio/opus";

const INPUT_WAIT_TIMEOUT_US: i64 = 5_000;
const INPUT_QUEUE_ATTEMPTS: u32 = 200;
const OUTPUT_WAIT_TIMEOUT_US: i64 = 10_000;
const OUTPUT_WAIT_ATTEMPTS: u32 = 200;

/// AAC decoder for LC, SBR and PS streams carried as raw access units with an AudioSpecificConfig.
pub struct AacDecoder {
    codec: Option<Codec>,
    container_sample_spec: AudioSampleSpec,
    codec_specific_data: Vec<u8>,
    requested_float_samples: bool,
    codec_specific_data_should_be_resubmitted: bool,
    output_sample_spec: Option<AudioSampleSpec>,
    pcm: PcmBuffer,
    timeline: AudioTimeline,
    end_of_stream_pending: bool,
    end_of_stream_queued: bool,
    drained: bool,
}

/// Alias for callers that prefer a codec-neutral high-level name.
pub type AudioDecoder = AacDecoder;

fn parse_audio_output_format(
    format: &Format,
    _container_sample_spec: &AudioSampleSpec,
) -> Result<(AudioSampleSpec, PcmEncoding)> {
    let sample_rate = format.get_i32("sample-rate").unwrap_or(0);
    let channel_count = format.get_i32("channel-count").unwrap_or(0);
    let pcm_encoding = format.get_i32("pcm-encoding");

    if sample_rate <= 0 {
        return Err(MediaCodecError::not_implemented(format!(
            "MediaCodec decoder reported an invalid sample rate {sample_rate} Hz"
        )));
    }
    let sample_rate = u32::try_from(sample_rate)
        .map_err(|_| MediaCodecError::not_implemented("MediaCodec output sample rate does not fit u32"))?;
    let channel_count = u8::try_from(channel_count)
        .map_err(|_| MediaCodecError::not_implemented("MediaCodec output channel count does not fit u8"))?;
    let spec = AudioSampleSpec::new(sample_rate, channel_count)?;
    // Android's default PCM encoding is 16-bit. Only an explicit report says the samples are float.
    let encoding = match pcm_encoding {
        Some(value) => PcmEncoding::from_raw(value).ok_or_else(|| {
            MediaCodecError::not_implemented(format!("MediaCodec decoder produced samples in encoding {value}"))
        })?,
        None => PcmEncoding::Int16,
    };
    Ok((spec, encoding))
}

fn copy_audio_specific_config(audio_specific_config: &[u8]) -> Result<Vec<u8>> {
    if audio_specific_config.is_empty() {
        return Err(MediaCodecError::not_implemented(
            "MediaCodec cannot decode AAC without an AudioSpecificConfig",
        ));
    }
    if audio_specific_config.len() > i32::MAX as usize {
        return Err(MediaCodecError::invalid(
            "Codec configuration is too large for MediaCodec",
        ));
    }
    let mut copy = Vec::new();
    copy.try_reserve_exact(audio_specific_config.len())
        .map_err(|_| MediaCodecError::memory("Failed to allocate the AAC AudioSpecificConfig"))?;
    copy.extend_from_slice(audio_specific_config);
    Ok(copy)
}

impl AacDecoder {
    /// Creates and starts an AAC decoder. `audio_specific_config` is the AudioSpecificConfig (for example the ESDS
    /// DecoderSpecificInfo); raw AAC frames without ADTS are then passed to [`Self::queue`].
    pub fn new(sample_rate: u32, channel_count: u8, audio_specific_config: &[u8]) -> Result<Self> {
        let container_sample_spec = AudioSampleSpec::new(sample_rate, channel_count)?;
        let codec_specific_data = copy_audio_specific_config(audio_specific_config)?;

        let mut decoder = Self {
            codec: None,
            container_sample_spec,
            codec_specific_data,
            requested_float_samples: false,
            codec_specific_data_should_be_resubmitted: false,
            output_sample_spec: None,
            pcm: PcmBuffer::new(),
            timeline: AudioTimeline::default(),
            end_of_stream_pending: false,
            end_of_stream_queued: false,
            drained: false,
        };
        decoder.create_codec()?;
        Ok(decoder)
    }

    fn start_new_codec(&self, request_float_samples: bool) -> Result<Codec> {
        let mut codec = Codec::create_decoder(MIME_AAC)?;
        let mut format = Format::new()?;
        format.set_mime(MIME_AAC)?;
        let sample_rate = i32::try_from(self.container_sample_spec.sample_rate())
            .map_err(|_| MediaCodecError::invalid("Sample rate does not fit MediaFormat"))?;
        format.set_i32("sample-rate", sample_rate);
        format.set_i32("channel-count", i32::from(self.container_sample_spec.channel_count()));
        if request_float_samples {
            format.set_i32("pcm-encoding", ENCODING_PCM_FLOAT);
        }
        // NDK copies the AudioSpecificConfig into csd-0.
        format.set_csd(0, &self.codec_specific_data)?;
        codec.configure(&format)?;
        codec.start()?;
        Ok(codec)
    }

    fn reset_stream_state(&mut self) {
        self.pcm.reset();
        self.timeline.clear();
        self.output_sample_spec = None;
        self.codec_specific_data_should_be_resubmitted = false;
        self.end_of_stream_pending = false;
        self.end_of_stream_queued = false;
        self.drained = false;
    }

    /// Replaces the AudioSpecificConfig for a mid-stream configuration change. The old codec is stopped/deleted by
    /// dropping it, queued PCM and timestamps are discarded, and a fresh codec is created for the new configuration.
    /// An identical configuration is a no-op. If creation of the replacement fails, the decoder is left without a
    /// codec rather than continuing to emit samples under the old configuration.
    pub fn reconfigure(&mut self, audio_specific_config: &[u8]) -> Result<()> {
        let replacement = copy_audio_specific_config(audio_specific_config)?;
        if replacement == self.codec_specific_data {
            return Ok(());
        }
        self.codec = None;
        self.codec_specific_data = replacement;
        self.reset_stream_state();
        self.create_codec()
    }

    fn create_codec(&mut self) -> Result<()> {
        // A configured codec cannot be reconfigured. The float attempt owns its codec, so a refused request can be
        // retried from scratch with a 16-bit configuration.
        self.codec = None;
        match self.start_new_codec(true) {
            Ok(codec) => {
                self.codec = Some(codec);
                self.requested_float_samples = true;
                Ok(())
            }
            Err(_) => {
                let codec = self.start_new_codec(false)?;
                self.codec = Some(codec);
                self.requested_float_samples = false;
                eprintln!("tenlux-mediacodec: AAC decoder refused float PCM; using 16-bit PCM");
                Ok(())
            }
        }
    }

    /// Configures the AAC decoder with its AudioSpecificConfig, requests float output, and starts it.
    /// Returns `NotImplemented` on non-Android hosts.
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.output_sample_spec
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.container_sample_spec
    }

    pub const fn requested_float_samples(&self) -> bool {
        self.requested_float_samples
    }

    pub const fn is_drained(&self) -> bool {
        self.drained
    }

    fn queue_input_buffer(&mut self, data: &[u8], presentation_time_us: u64, flags: u32) -> Result<()> {
        for attempt in 0..INPUT_QUEUE_ATTEMPTS {
            let timeout_us = if attempt == 0 { 0 } else { INPUT_WAIT_TIMEOUT_US };
            {
                let codec = self
                    .codec
                    .as_mut()
                    .ok_or_else(|| MediaCodecError::invalid("MediaCodec audio decoder is not configured"))?;
                if let Some(buffer) = codec.dequeue_input_buffer(timeout_us)? {
                    // Too-large input returns an error here; the guard's Drop returns the slot empty.
                    return buffer.queue_data(data, presentation_time_us, flags);
                }
            }
            // Synchronous codecs return input slots only after decoded output has been collected.
            self.collect_outputs(false)?;
        }
        Err(MediaCodecError::with_description(
            ErrorCategory::Unknown,
            "MediaCodec decoder stopped accepting input",
        ))
    }

    fn queue_end_of_stream(&mut self) -> Result<()> {
        self.queue_input_buffer(&[], 0, BUFFER_FLAG_END_OF_STREAM)?;
        self.end_of_stream_pending = false;
        self.end_of_stream_queued = true;
        Ok(())
    }

    fn resubmit_codec_specific_data_if_needed(&mut self) -> Result<()> {
        if !self.codec_specific_data_should_be_resubmitted {
            return Ok(());
        }
        self.codec_specific_data_should_be_resubmitted = false;
        let data = self.codec_specific_data.clone();
        // A flush may drop codec-specific data; put the AudioSpecificConfig back as a codec-config input buffer.
        self.queue_input_buffer(&data, 0, BUFFER_FLAG_CODEC_CONFIG)
    }

    /// Queues one raw AAC access unit with its presentation timestamp in microseconds.
    pub fn queue(&mut self, data: &[u8], pts_us: i64) -> Result<()> {
        if self.end_of_stream_pending || self.end_of_stream_queued || self.drained {
            return Err(MediaCodecError::with_description(
                ErrorCategory::EndOfStream,
                "MediaCodec audio decoder has been drained",
            ));
        }
        self.resubmit_codec_specific_data_if_needed()?;
        let presentation_time_us = u64::try_from(pts_us).unwrap_or(0);
        self.queue_input_buffer(data, presentation_time_us, 0)?;
        self.timeline.push_coded_frame_timestamp(pts_us);
        Ok(())
    }

    /// Tells the decoder that no more input follows. EOS is queued on the next `drain`.
    pub fn signal_end_of_stream(&mut self) {
        if self.end_of_stream_pending || self.end_of_stream_queued {
            return;
        }
        self.end_of_stream_pending = true;
    }

    /// Collects currently available output and returns it as planar f32 blocks. After EOS is signalled, this waits a
    /// bounded time for the end-of-stream buffer and converts every complete sample frame that was produced.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        if self.end_of_stream_pending && !self.end_of_stream_queued {
            self.queue_end_of_stream()?;
        }
        self.collect_outputs(self.end_of_stream_queued)?;
        let mut blocks = Vec::new();
        while self.pcm.has_unwritten_frames() {
            match self.pcm.write_into_block(&mut self.timeline) {
                Ok(block) => blocks.push(block),
                Err(error) if error.category() == ErrorCategory::NeedsMoreInput => break,
                Err(error) => return Err(error),
            }
        }
        Ok(blocks)
    }

    fn collect_outputs(&mut self, wait_for_end_of_stream: bool) -> Result<()> {
        let mut attempt = 0u32;
        loop {
            // The codec states its output format before its first buffer and again when the stream changes it.
            // Parse it before dequeueing so a held buffer guard never has to be released just to read the format.
            if self.output_sample_spec.is_none() {
                let format = {
                    let codec = self
                        .codec
                        .as_mut()
                        .ok_or_else(|| MediaCodecError::invalid("MediaCodec audio decoder is not configured"))?;
                    codec.output_format()?
                };
                let (sample_spec, encoding) = parse_audio_output_format(&format, &self.container_sample_spec)?;
                self.output_sample_spec = Some(sample_spec);
                self.pcm.set_output_format(sample_spec, encoding);
            }

            let should_wait = wait_for_end_of_stream && !self.drained && attempt < OUTPUT_WAIT_ATTEMPTS;
            let timeout_us = if should_wait { OUTPUT_WAIT_TIMEOUT_US } else { 0 };
            let event = {
                let codec = self
                    .codec
                    .as_mut()
                    .ok_or_else(|| MediaCodecError::invalid("MediaCodec audio decoder is not configured"))?;
                codec.dequeue_output_buffer(timeout_us)?
            };
            match event {
                OutputEvent::TryAgain => {
                    if !should_wait {
                        return Ok(());
                    }
                    attempt = attempt.wrapping_add(1);
                    if attempt >= OUTPUT_WAIT_ATTEMPTS {
                        // Some vendor decoders never mark EOS; treat the bounded wait as drained.
                        self.drained = true;
                        return Ok(());
                    }
                    continue;
                }
                OutputEvent::OutputFormatChanged => {
                    self.output_sample_spec = None;
                    attempt = attempt.wrapping_add(1);
                    continue;
                }
                OutputEvent::OutputBuffersChanged => {
                    attempt = attempt.wrapping_add(1);
                    continue;
                }
                OutputEvent::Buffer(buffer) => {
                    let info = buffer.info();
                    if info.is_end_of_stream() {
                        let release_result = buffer.release(false);
                        release_result?;
                        self.drained = true;
                        return Ok(());
                    }
                    if info.size() > 0 {
                        if info.offset() < 0 {
                            let _ = buffer.release(false);
                            return Err(MediaCodecError::corrupted(
                                "MediaCodec decoder produced an output buffer with an invalid offset",
                            ));
                        }
                        // Copy while the buffer is alive, then release it before touching the PCM timeline. Both
                        // results are checked, so a release failure is never hidden by successful sample conversion.
                        let bytes = buffer.data().to_vec();
                        let release_result = buffer.release(false);
                        release_result?;
                        self.timeline.process_output(info.presentation_time_us())?;
                        self.pcm.append(&bytes)?;
                    } else {
                        buffer.release(false)?;
                    }
                    attempt = attempt.wrapping_add(1);
                }
            }
        }
    }

    /// Flushes the codec and drops queued samples while keeping the stated output format. The NDK flush status is
    /// propagated.
    pub fn flush(&mut self) -> Result<()> {
        if let Some(codec) = self.codec.as_mut() {
            codec.flush()?;
        }
        self.pcm.clear_samples();
        self.timeline.clear();
        self.end_of_stream_pending = false;
        self.end_of_stream_queued = false;
        self.drained = false;
        self.codec_specific_data_should_be_resubmitted = !self.codec_specific_data.is_empty();
        Ok(())
    }

    /// Stops the codec explicitly and returns the status. Drop also stops and deletes the codec.
    pub fn release(mut self) -> Result<()> {
        if let Some(mut codec) = self.codec.take() {
            codec.stop()?;
        }
        self.pcm.clear_samples();
        self.timeline.clear();
        Ok(())
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;

    #[test]
    fn host_construction_is_rejected_before_any_codec_is_created() {
        let config = [0x12, 0x10]; // AAC-LC, 44.1 kHz, stereo.
        let error = match AacDecoder::new(44_100, 2, &config) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn audio_specific_config_copy_rejects_empty_and_keeps_bytes_exact() {
        assert_eq!(
            copy_audio_specific_config(&[]).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        let asc = [0x12, 0x10, 0x56, 0xE5, 0x00];
        assert_eq!(copy_audio_specific_config(&asc).unwrap(), asc);
    }

    #[test]
    fn empty_audio_specific_config_is_reported_without_touching_the_platform() {
        let error = match AacDecoder::new(48_000, 2, &[]) {
            Ok(_) => panic!("an empty configuration must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }
    #[test]
    fn opus_head_parses_48khz_stereo_pre_skip() {
        // OpusHead, version 1, 2 channels, pre-skip 384, 48000 Hz, gain 0, family 0
        let packet = [0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x02, 0x80, 0x01, 0x80, 0xbb, 0x00, 0x00, 0x00, 0x00, 0x00];
        let head = parse_opus_head(&packet).expect("OpusHead 48kHz stereo");
        assert_eq!(head.version, 1);
        assert_eq!(head.channel_count, 2);
        assert_eq!(head.pre_skip, 384);
        assert_eq!(head.input_sample_rate, 48000);
        assert_eq!(head.mapping_family, 0);
    }

    #[test]
    fn opus_head_rejects_truncated_bad_magic_family2_and_version0() {
        assert!(parse_opus_head(&[0x4f, 0x70]).is_err());
        let mut bad = [0u8; 19];
        bad[..8].copy_from_slice(b"OpusHead");
        bad[8] = 1;
        bad[9] = 2;
        bad[18] = 2;
        assert!(parse_opus_head(&bad).is_err());
        let mut v = [0u8; 19];
        v[..8].copy_from_slice(b"OpusHead");
        v[8] = 0;
        assert!(parse_opus_head(&v).is_err());
    }
}


/// Opus identification header (the `OpusHead` packet / CodecPrivate / OpusSpecificBox payload).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusHead {
    pub version: u8,
    pub channel_count: u8,
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    pub output_gain: i16,
    pub mapping_family: u8,
}

/// Parses the OpusHead packet (magic `OpusHead`, version, channels, pre-skip, input rate, output gain,
/// mapping family). Returns `Corrupted` on malformed bytes. Container parsers (Matroska/WebM `CodecPrivate`,
/// Ogg `OpusHead`, ISOBMFF `dOps`) feed the raw packet here; an `audio/opus` decoder cannot be configured
/// without the identification header.
pub fn parse_opus_head(data: &[u8]) -> Result<OpusHead> {
    if data.len() < 19 {
        return Err(MediaCodecError::corrupted("OpusHead packet is truncated"));
    }
    if !data.starts_with(b"OpusHead") {
        return Err(MediaCodecError::corrupted("OpusHead packet does not start with the OpusHead magic"));
    }
    let version = data[8];
    if version != 1 {
        return Err(MediaCodecError::not_implemented(format!("OpusHead version {version} is not supported")));
    }
    let channel_count = data[9];
    if channel_count == 0 || channel_count > 8 {
        return Err(MediaCodecError::corrupted("OpusHead channel count is out of the supported range"));
    }
    let pre_skip = u16::from_le_bytes([data[10], data[11]]);
    let input_sample_rate = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    if input_sample_rate == 0 || input_sample_rate > 768_000 {
        return Err(MediaCodecError::not_implemented("OpusHead input sample rate is outside the handled range"));
    }
    let output_gain = i16::from_le_bytes([data[16], data[17]]);
    let mapping_family = data[18];
    if mapping_family > 1 {
        return Err(MediaCodecError::not_implemented(format!(
            "Opus mapping family {mapping_family} is not supported yet"
        )));
    }
    Ok(OpusHead {
        version,
        channel_count,
        pre_skip,
        input_sample_rate,
        output_gain,
        mapping_family,
    })
}

/// Builds the `audio/opus` `MediaFormat` from an `OpusHead`: `csd-0` = the raw OpusHead packet (Android accepts
/// the identification header as codec-specific data), `sample-rate`/`channel-count` from the header. The caller
/// reads `pre_skip` and discards those samples after the first drain; this crate does not drop them.
pub fn opus_media_format(head: &OpusHead, request_float_samples: bool) -> Result<Format> {
    let mut format = Format::new()?;
    format.set_mime(MIME_OPUS)?;
    let sample_rate = i32::try_from(head.input_sample_rate)
        .map_err(|_| MediaCodecError::invalid("Opus sample rate does not fit MediaFormat"))?;
    format.set_i32("sample-rate", sample_rate);
    format.set_i32("channel-count", i32::from(head.channel_count));
    if request_float_samples {
        format.set_i32("pcm-encoding", ENCODING_PCM_FLOAT);
    }
    // The NDK does not parse OpusHead itself: the whole packet is the csd-0 the platform expects (identification
    // header, not the codec-private of container): copy it verbatim so the platform sees version/channels/pre-skip.
    let mut csd = Vec::new();
    csd.try_reserve_exact(head.pre_skip as usize + 19)
        .map_err(|_| MediaCodecError::memory("Failed to allocate the OpusHead csd-0"))?;
    csd.extend_from_slice(&head.pre_skip.to_le_bytes());
    format.set_csd(0, &csd)?;
    Ok(format)
}
