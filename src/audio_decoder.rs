/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Synchronous ByteBuffer AAC (`audio/mp4a-latm`) and Opus (`audio/opus`) decoders.
//!
//! `AacDecoder` doubles as the shared synchronous audio engine: FLAC, MP3 and AMR decoders from
//! [`crate::audio_formats`] and [`crate::vorbis::VorbisDecoder`] drive the same codec lifecycle and PCM pipeline
//! (with zero, one, two or three codec-specific buffers, and with or without the float-first attempt).
//!
//! Where float output is supported (AAC, Opus, FLAC), the decoder asks the platform for float PCM first and, if the
//! configuration is refused, creates a fresh codec configured for 16-bit PCM. PCM16-only codecs (MP3, AMR, Vorbis)
//! never request float. The actual output format is always read back from the codec: some MediaTek decoders accept the
//! float request but emit 16-bit samples and omit `pcm-encoding`. Output is copied into owned planar-f32
//! [`PcmBlock`]s and every NDK guard is released before returning.

use crate::audio_pcm::{AudioSampleSpec, AudioTimeline, ENCODING_PCM_FLOAT, PcmBlock, PcmBuffer, PcmEncoding};
use crate::error::{ErrorCategory, MediaCodecError, Result};
use crate::ffi::{BUFFER_FLAG_CODEC_CONFIG, BUFFER_FLAG_END_OF_STREAM, Codec, Format, OutputEvent};
use crate::format_spec::{BufferSuffix, FrameTransform};

pub const MEDIA_CODEC_DECODER_NAME: &str = "MediaCodec (Android)";
pub const MIME_AAC: &str = "audio/mp4a-latm";
pub const MIME_OPUS: &str = "audio/opus";
/// Opus always decodes at 48 kHz; `OpusHead::input_sample_rate` is informational only.
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Seek pre-roll in nanoseconds: AOSP `OggExtractor.cpp` uses `kOpusSeekPreRollUs = 80000` (80 ms), matching the
/// RFC 7845 recommendation. It is passed to MediaCodec as `csd-2` (unsigned 64-bit native-order).
pub const OPUS_SEEK_PREROLL_NS: u64 = 80_000_000;

/// Converts `OpusHead::pre_skip` samples at 48 kHz to codec-delay nanoseconds. This matches AOSP
/// `MyOpusExtractor::verifyOpusHeader`: `pre_skip * 1_000_000_000ll / 48000` (integer division, truncating).
///
/// The result is **not** a fixed `8_000_000`: that value is only what `pre_skip == 384` yields. Typical libopus
/// streams carry `pre_skip == 312`, giving `6_500_000` ns (M8 Moto run, both decoded to exactly N*960 - pre_skip
/// samples). Always derive `csd-1` from the actual `OpusHead::pre_skip`.
pub const fn opus_codec_delay_ns(pre_skip: u16) -> u64 {
    pre_skip as u64 * 1_000_000_000 / OPUS_SAMPLE_RATE as u64
}

const INPUT_WAIT_TIMEOUT_US: i64 = 5_000;
const INPUT_QUEUE_ATTEMPTS: u32 = 200;
const OUTPUT_WAIT_TIMEOUT_US: i64 = 10_000;
const OUTPUT_WAIT_ATTEMPTS: u32 = 200;

/// AAC decoder for LC, SBR and PS streams carried as raw access units with an AudioSpecificConfig.
pub struct AacDecoder {
    codec: Option<Codec>,
    mime: &'static str,
    container_sample_spec: AudioSampleSpec,
    codec_specific_data: Vec<Vec<u8>>,
    requested_float_samples: bool,
    /// Whether the codec supports float PCM output and should be asked for it first. AAC, Opus and FLAC do; the
    /// AOSP MP3 and AMR soft decoders only produce 16-bit PCM, so those never make a float attempt.
    try_float_samples: bool,
    /// Trailer policy applied to every queued payload buffer (identity by default). CSD and the EOS buffer are
    /// never transformed.
    frame_transform: FrameTransform,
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

fn copy_codec_specific_data(codec_specific_data: &[u8]) -> Result<Vec<u8>> {
    if codec_specific_data.is_empty() {
        return Err(MediaCodecError::not_implemented(
            "MediaCodec cannot decode without codec-specific data",
        ));
    }
    if codec_specific_data.len() > i32::MAX as usize {
        return Err(MediaCodecError::invalid(
            "Codec configuration is too large for MediaCodec",
        ));
    }
    let mut copy = Vec::new();
    copy.try_reserve_exact(codec_specific_data.len())
        .map_err(|_| MediaCodecError::memory("Failed to allocate the codec-specific data"))?;
    copy.extend_from_slice(codec_specific_data);
    Ok(copy)
}

fn copy_codec_specific_data_buffers(buffers: &[&[u8]]) -> Result<Vec<Vec<u8>>> {
    if buffers.is_empty() {
        return Err(MediaCodecError::not_implemented(
            "MediaCodec cannot decode without codec-specific data",
        ));
    }
    buffers.iter().map(|buffer| copy_codec_specific_data(buffer)).collect()
}

impl AacDecoder {
    /// Creates and starts an AAC decoder. `audio_specific_config` is the AudioSpecificConfig (for example the ESDS
    /// DecoderSpecificInfo); raw AAC frames without ADTS are then passed to [`Self::queue`].
    pub fn new(sample_rate: u32, channel_count: u8, audio_specific_config: &[u8]) -> Result<Self> {
        let container_sample_spec = AudioSampleSpec::new(sample_rate, channel_count)?;
        Self::new_with_codec_specific_data_buffers(
            MIME_AAC,
            container_sample_spec,
            &[audio_specific_config],
        )
    }

    pub(crate) fn new_with_codec_specific_data_buffers(
        mime: &'static str,
        container_sample_spec: AudioSampleSpec,
        codec_specific_data: &[&[u8]],
    ) -> Result<Self> {
        let codec_specific_data = copy_codec_specific_data_buffers(codec_specific_data)?;
        Self::new_with_prepared(mime, container_sample_spec, codec_specific_data, true)
    }

    /// Like [`Self::new_with_codec_specific_data_buffers`], but never requests float PCM (PCM16-only codecs such as
    /// Vorbis, whose AOSP C2 decoder has no float `pcm-encoding`).
    pub(crate) fn new_with_codec_specific_data_buffers_pcm16(
        mime: &'static str,
        container_sample_spec: AudioSampleSpec,
        codec_specific_data: &[&[u8]],
    ) -> Result<Self> {
        let codec_specific_data = copy_codec_specific_data_buffers(codec_specific_data)?;
        Self::new_with_prepared(mime, container_sample_spec, codec_specific_data, false)
    }

    /// Creates a CSD-less, 16-bit-PCM-only audio decoder (MP3, AMR-NB, AMR-WB). MediaCodec is configured with
    /// `mime`, `sample-rate` and `channel-count` only: no `csd-*`, no `pcm-encoding`. The platform never receives
    /// a float request for these codecs.
    pub(crate) fn new_csd_less_pcm16(mime: &'static str, container_sample_spec: AudioSampleSpec) -> Result<Self> {
        Self::new_with_prepared(mime, container_sample_spec, Vec::new(), false)
    }

    fn new_with_prepared(
        mime: &'static str,
        container_sample_spec: AudioSampleSpec,
        codec_specific_data: Vec<Vec<u8>>,
        try_float_samples: bool,
    ) -> Result<Self> {
        let mut decoder = Self {
            codec: None,
            mime,
            container_sample_spec,
            codec_specific_data,
            requested_float_samples: false,
            try_float_samples,
            frame_transform: FrameTransform::none(),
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
        let mut codec = Codec::create_decoder(self.mime)?;
        let mut format = Format::new()?;
        format.set_mime(self.mime)?;
        let sample_rate = i32::try_from(self.container_sample_spec.sample_rate())
            .map_err(|_| MediaCodecError::invalid("Sample rate does not fit MediaFormat"))?;
        format.set_i32("sample-rate", sample_rate);
        format.set_i32("channel-count", i32::from(self.container_sample_spec.channel_count()));
        if request_float_samples {
            format.set_i32("pcm-encoding", ENCODING_PCM_FLOAT);
        }
        // NDK copies each codec-specific buffer into csd-0, csd-1, ...; AAC has one (AudioSpecificConfig), while
        // Opus needs all three (OpusHead, codec delay in ns, seek pre-roll in ns).
        for (index, data) in self.codec_specific_data.iter().enumerate() {
            format.set_csd(index, data)?;
        }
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
        let replacement = copy_codec_specific_data(audio_specific_config)?;
        self.reconfigure_prepared(self.container_sample_spec, vec![replacement])
    }

    pub(crate) fn reconfigure_prepared(
        &mut self,
        container_sample_spec: AudioSampleSpec,
        replacement: Vec<Vec<u8>>,
    ) -> Result<()> {
        if replacement == self.codec_specific_data && container_sample_spec == self.container_sample_spec {
            return Ok(());
        }
        self.codec = None;
        self.container_sample_spec = container_sample_spec;
        self.codec_specific_data = replacement;
        self.reset_stream_state();
        self.create_codec()
    }

    fn create_codec(&mut self) -> Result<()> {
        // A configured codec cannot be reconfigured. The float attempt owns its codec, so a refused request can be
        // retried from scratch with a 16-bit configuration.
        self.codec = None;
        if self.try_float_samples {
            match self.start_new_codec(true) {
                Ok(codec) => {
                    self.codec = Some(codec);
                    self.requested_float_samples = true;
                    return Ok(());
                }
                Err(_) => {
                    let codec = self.start_new_codec(false)?;
                    self.codec = Some(codec);
                    self.requested_float_samples = false;
                    eprintln!(
                        "tenlux-mediacodec: {} decoder refused float PCM; using 16-bit PCM",
                        self.mime
                    );
                    return Ok(());
                }
            }
        }
        let codec = self.start_new_codec(false)?;
        self.codec = Some(codec);
        self.requested_float_samples = false;
        Ok(())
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

    /// The transform appended to every queued payload buffer (identity by default).
    pub fn frame_transform(&self) -> &FrameTransform {
        &self.frame_transform
    }

    /// Sets the transform applied to every subsequent payload buffer. It is not applied to codec-specific data,
    /// codec-config resubmissions or the empty end-of-stream buffer.
    pub fn set_frame_transform(&mut self, transform: FrameTransform) {
        self.frame_transform = transform;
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
        let buffers = self.codec_specific_data.clone();
        // A flush may drop codec-specific data; put the configured buffers back as codec-config input buffers.
        for data in &buffers {
            self.queue_input_buffer(data, 0, BUFFER_FLAG_CODEC_CONFIG)?;
        }
        Ok(())
    }

    /// Queues one raw AAC access unit with its presentation timestamp in microseconds. The active
    /// [`Self::frame_transform`] (identity by default) is applied to the payload before it is submitted.
    pub fn queue(&mut self, data: &[u8], pts_us: i64) -> Result<()> {
        let transform = self.frame_transform.clone();
        self.queue_with_transform(data, pts_us, &transform)
    }

    /// Queues one payload buffer with an explicit trailer appended for this call only. The explicit suffix replaces
    /// the configured frame transform for this buffer. `&[]` queues the raw payload.
    pub fn queue_with_suffix(&mut self, data: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        let transform = FrameTransform::with_suffix(BufferSuffix::new(suffix.to_vec()));
        self.queue_with_transform(data, pts_us, &transform)
    }

    /// Queues one payload buffer through an explicit [`FrameTransform`] for this call only; the configured
    /// transform is replaced, not composed. Codec-specific data is resubmitted as before and is never transformed.
    pub fn queue_with_transform(&mut self, data: &[u8], pts_us: i64, transform: &FrameTransform) -> Result<()> {
        if self.end_of_stream_pending || self.end_of_stream_queued || self.drained {
            return Err(MediaCodecError::with_description(
                ErrorCategory::EndOfStream,
                "MediaCodec audio decoder has been drained",
            ));
        }
        self.resubmit_codec_specific_data_if_needed()?;
        let presentation_time_us = u64::try_from(pts_us).unwrap_or(0);
        if transform.is_identity() {
            self.queue_input_buffer(data, presentation_time_us, 0)?;
        } else {
            let transformed = transform.apply_checked(data)?;
            self.queue_input_buffer(&transformed, presentation_time_us, 0)?;
        }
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
    fn codec_specific_data_copy_rejects_empty_and_keeps_bytes_exact() {
        assert_eq!(
            copy_codec_specific_data(&[]).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
        let asc = [0x12, 0x10, 0x56, 0xE5, 0x00];
        assert_eq!(copy_codec_specific_data(&asc).unwrap(), asc);
        let buffers: [&[u8]; 3] = [&[1, 2], &[3], &[4, 5, 6]];
        assert_eq!(
            copy_codec_specific_data_buffers(&buffers).unwrap(),
            vec![vec![1, 2], vec![3], vec![4, 5, 6]]
        );
        assert_eq!(
            copy_codec_specific_data_buffers(&[]).unwrap_err().category(),
            ErrorCategory::NotImplemented
        );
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

    const OPUS_HEAD_48K_STEREO: [u8; 19] = [
        0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x02, 0x80, 0x01, 0x80, 0xbb, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    fn opus_head_family1_4ch() -> [u8; 25] {
        let mut packet = [0u8; 25];
        packet[..19].copy_from_slice(&OPUS_HEAD_48K_STEREO);
        packet[9] = 4;
        packet[18] = 1;
        packet[19] = 2; // stream count
        packet[20] = 2; // coupled stream count
        packet[21..25].copy_from_slice(&[0, 1, 2, 3]);
        packet
    }

    #[test]
    fn opus_media_format_description_keeps_the_whole_opus_head_in_csd0() {
        let head = parse_opus_head(&OPUS_HEAD_48K_STEREO).expect("stereo OpusHead");
        assert_eq!(head.csd(), &OPUS_HEAD_48K_STEREO[..]);
        assert_eq!(head.pre_skip, 384);
        assert!(head.channel_mapping.is_none());
        let spec = opus_media_format_description(&head, false);
        assert_eq!(spec.mime, MIME_OPUS);
        assert_eq!(spec.mime, "audio/opus");
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.channel_count, 2);
        assert_eq!(spec.csd_0, OPUS_HEAD_48K_STEREO.to_vec());
        assert_eq!(spec.csd_0.len(), 19);
        // csd-1: 384 samples at 48 kHz = 8,000,000 ns, eight bytes in native byte order.
        assert_eq!(spec.csd_1.len(), 8);
        assert_eq!(spec.csd_1, 8_000_000u64.to_ne_bytes());
        assert_eq!(u64::from_ne_bytes(spec.csd_1), 8_000_000);
        // csd-2: 80 ms seek pre-roll = 80,000,000 ns, eight bytes in native byte order.
        assert_eq!(spec.csd_2.len(), 8);
        assert_eq!(spec.csd_2, 80_000_000u64.to_ne_bytes());
        assert_eq!(u64::from_ne_bytes(spec.csd_2), 80_000_000);
        assert_eq!(OPUS_SEEK_PREROLL_NS, 80_000_000);
        #[cfg(target_endian = "little")]
        {
            // aarch64/x86-64: little-endian u64 (AOSP writes int64_t/uint64_t in native order).
            assert_eq!(spec.csd_1, [0x00, 0x12, 0x7A, 0x00, 0x00, 0x00, 0x00, 0x00]);
            assert_eq!(spec.csd_2, [0x00, 0xB4, 0xC4, 0x04, 0x00, 0x00, 0x00, 0x00]);
        }
        assert_eq!(spec.pcm_encoding, None);
        let float = opus_media_format_description(&head, true);
        assert_eq!(float.pcm_encoding, Some(ENCODING_PCM_FLOAT));
        // The input rate in OpusHead is informational: the format always requests 48 kHz.
        let mut at_44100 = OPUS_HEAD_48K_STEREO;
        at_44100[12..16].copy_from_slice(&44_100u32.to_le_bytes());
        let head = parse_opus_head(&at_44100).expect("44.1 kHz input-rate field");
        assert_eq!(head.input_sample_rate, 44_100);
        assert_eq!(opus_media_format_description(&head, false).sample_rate, 48_000);
        // On a non-Android host the real NDK Format cannot be created; that is the only failure.
        let error = opus_media_format(&head, false).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn opus_codec_delay_is_pre_skip_samples_in_nanoseconds() {
        // AOSP MyOpusExtractor::verifyOpusHeader: pre_skip * 1_000_000_000ll / 48000.
        assert_eq!(opus_codec_delay_ns(312), 6_500_000);
        assert_eq!(opus_codec_delay_ns(384), 8_000_000);
        assert_eq!(opus_codec_delay_ns(0), 0);
        // Integer division truncates, exactly like the AOSP C++ expression.
        assert_eq!(opus_codec_delay_ns(1), 20_833);
        let mut head_with_pre_skip_312 = OPUS_HEAD_48K_STEREO;
        head_with_pre_skip_312[10..12].copy_from_slice(&312u16.to_le_bytes());
        let head = parse_opus_head(&head_with_pre_skip_312).expect("pre-skip 312");
        assert_eq!(head.pre_skip, 312);
        let spec = opus_media_format_description(&head, false);
        assert_eq!(spec.csd_1, 6_500_000u64.to_ne_bytes());
        assert_eq!(spec.csd_1.len(), 8);
        assert_eq!(u64::from_ne_bytes(spec.csd_1), 6_500_000);
        assert_eq!(spec.csd_2, 80_000_000u64.to_ne_bytes());
        assert_eq!(spec.csd_0, head_with_pre_skip_312.to_vec());
        let error = opus_media_format(&head, false).unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
        let error = match OpusDecoder::new(&head_with_pre_skip_312) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn opus_head_parses_family1_channel_mapping_table() {
        let packet = opus_head_family1_4ch();
        let head = parse_opus_head(&packet).expect("family 1 4-channel OpusHead");
        assert_eq!(head.mapping_family, 1);
        assert_eq!(head.channel_count, 4);
        let mapping = head.channel_mapping.as_ref().expect("channel mapping table");
        assert_eq!(mapping.stream_count, 2);
        assert_eq!(mapping.coupled_count, 2);
        assert_eq!(mapping.channel_mapping, vec![0, 1, 2, 3]);
        assert_eq!(head.csd(), &packet[..]);
        let spec = opus_media_format_description(&head, false);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(spec.channel_count, 4);
        assert_eq!(spec.csd_0, packet.to_vec());
        assert_eq!(spec.csd_1, 8_000_000u64.to_ne_bytes());
        assert_eq!(spec.csd_2, 80_000_000u64.to_ne_bytes());
        // A silent mapped channel (255) is valid per RFC 7845.
        let mut with_silence = packet;
        with_silence[24] = 255;
        assert!(parse_opus_head(&with_silence).is_ok());
        // Trailing container bytes after the mapping table do not become part of csd-0.
        let mut with_padding = packet.to_vec();
        with_padding.extend_from_slice(&[0xaa, 0xbb]);
        let head = parse_opus_head(&with_padding).expect("trailing bytes are ignored");
        assert_eq!(head.csd(), &packet[..]);
    }

    #[test]
    fn opus_head_rejects_malformed_family1_and_family0_multichannel() {
        let packet = opus_head_family1_4ch();
        let category = |data: &[u8]| parse_opus_head(data).unwrap_err().category();
        assert_eq!(category(&packet[..24]), ErrorCategory::Corrupted);
        let mut zero_streams = packet;
        zero_streams[19] = 0;
        assert_eq!(category(&zero_streams), ErrorCategory::Corrupted);
        let mut too_many_coupled = packet;
        too_many_coupled[20] = 3;
        assert_eq!(category(&too_many_coupled), ErrorCategory::Corrupted);
        let mut wrong_total = packet;
        wrong_total[19] = 3;
        assert_eq!(category(&wrong_total), ErrorCategory::Corrupted);
        let mut bad_index = packet;
        bad_index[24] = 4;
        assert_eq!(category(&bad_index), ErrorCategory::Corrupted);
        let mut family0_four_channels = OPUS_HEAD_48K_STEREO;
        family0_four_channels[9] = 4;
        assert_eq!(category(&family0_four_channels), ErrorCategory::Corrupted);
    }

    #[test]
    fn opus_decoder_validates_the_header_then_reports_not_implemented_on_host() {
        let error = match OpusDecoder::new(&opus_head_family1_4ch()) {
            Ok(_) => panic!("host must not create an Android codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
        let error = match OpusDecoder::new(&[0x4f, 0x70]) {
            Ok(_) => panic!("a truncated OpusHead must be rejected before the codec"),
            Err(error) => error,
        };
        assert_eq!(error.category(), ErrorCategory::Corrupted);
    }
}


/// Channel mapping table of an `OpusHead` with mapping family 1 (RFC 7845 section 5.1.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusChannelMapping {
    pub stream_count: u8,
    pub coupled_count: u8,
    /// One output-channel index per channel: `0..streams+coupled-1`, or 255 for a silent channel.
    pub channel_mapping: Vec<u8>,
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
    /// Present for mapping family 1; `None` for family 0 (mono/stereo, no table).
    pub channel_mapping: Option<OpusChannelMapping>,
    csd: Vec<u8>,
}

impl OpusHead {
    /// The complete raw `OpusHead` packet (including the family-1 channel mapping table). This is byte-for-byte what
    /// [`opus_media_format`] puts into `csd-0`.
    pub fn csd(&self) -> &[u8] {
        &self.csd
    }
}

/// Parses the `OpusHead` packet (magic `OpusHead`, version, channels, pre-skip, input rate, output gain,
/// mapping family, and the family-1 channel mapping table). Returns `Corrupted` on malformed bytes and
/// `NotImplemented` for unsupported versions or mapping families above 1. Matroska/WebM `CodecPrivate` and Ogg
/// `OpusHead` carry this raw packet; an `audio/opus` decoder cannot be configured without the identification header.
/// ISOBMFF `dOps` (OpusSpecificBox) has a different layout and must be converted by the caller. Trailing bytes after
/// the mapping table are ignored.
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
    let (channel_mapping, csd_length) = if mapping_family == 0 {
        // Family 0 has an implicit stereo/mono layout and no mapping table.
        if channel_count > 2 {
            return Err(MediaCodecError::corrupted(
                "Opus mapping family 0 supports only one or two channels",
            ));
        }
        (None, 19usize)
    } else {
        let csd_length = 21 + usize::from(channel_count);
        if data.len() < csd_length {
            return Err(MediaCodecError::corrupted("OpusHead channel mapping table is truncated"));
        }
        let stream_count = data[19];
        let coupled_count = data[20];
        if stream_count == 0 {
            return Err(MediaCodecError::corrupted("OpusHead stream count is zero"));
        }
        if coupled_count > stream_count {
            return Err(MediaCodecError::corrupted(
                "OpusHead coupled stream count exceeds the stream count",
            ));
        }
        let coded_channels = u16::from(stream_count) + u16::from(coupled_count);
        if coded_channels != u16::from(channel_count) {
            return Err(MediaCodecError::corrupted(
                "OpusHead stream and coupled counts do not add up to the channel count",
            ));
        }
        let mapping = &data[21..csd_length];
        if mapping
            .iter()
            .any(|&index| index != 255 && u16::from(index) >= coded_channels)
        {
            return Err(MediaCodecError::corrupted(
                "OpusHead channel mapping index is out of range",
            ));
        }
        (
            Some(OpusChannelMapping {
                stream_count,
                coupled_count,
                channel_mapping: mapping.to_vec(),
            }),
            csd_length,
        )
    };
    Ok(OpusHead {
        version,
        channel_count,
        pre_skip,
        input_sample_rate,
        output_gain,
        mapping_family,
        channel_mapping,
        csd: data[..csd_length].to_vec(),
    })
}

/// Pure, NDK-independent description of the `MediaFormat` that [`opus_media_format`] applies. Kept separate so the
/// exact MIME, sample rate, channel count, `csd-0` bytes and optional float encoding can be asserted on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusMediaFormatSpec {
    pub mime: &'static str,
    pub sample_rate: i32,
    pub channel_count: i32,
    /// `csd-0`: the complete raw `OpusHead` packet.
    pub csd_0: Vec<u8>,
    /// `csd-1`: pre-skip (codec delay) in nanoseconds, unsigned 64-bit native-order.
    pub csd_1: [u8; 8],
    /// `csd-2`: seek pre-roll in nanoseconds, unsigned 64-bit native-order.
    pub csd_2: [u8; 8],
    pub pcm_encoding: Option<i32>,
}

/// Returns the exact values [`opus_media_format`] writes into `MediaFormat`. `sample-rate` is always
/// [`OPUS_SAMPLE_RATE`] (48 kHz): Opus decoding is always 48 kHz and `OpusHead::input_sample_rate` is informational.
/// The three codec-specific buffers follow Android's MediaCodec "Codec-specific Data" table for Opus:
/// `csd-0` = raw `OpusHead`, `csd-1` = pre-skip/codec delay in nanoseconds (`pre_skip * 1e9 / 48000`, native-order
/// `u64`; it overrides the pre-skip in `OpusHead`), `csd-2` = seek pre-roll in nanoseconds (80 ms =
/// [`OPUS_SEEK_PREROLL_NS`], native-order `u64`). `csd-1` is computed from the header's `pre_skip`, not a fixed
/// constant: `pre_skip == 384` gives `8_000_000`, while the typical libopus `pre_skip == 312` gives `6_500_000`
/// (M8 Moto run: both decoded correctly, 48576 and 48648 samples respectively). `csd-2` stays `80_000_000` in
/// both cases. AOSP `MyOpusExtractor::verifyOpusHeader` writes exactly these three buffers, and `C2SoftOpusDec`
/// consumes them as codec-config input buffers.
pub fn opus_media_format_description(head: &OpusHead, request_float_samples: bool) -> OpusMediaFormatSpec {
    OpusMediaFormatSpec {
        mime: MIME_OPUS,
        sample_rate: OPUS_SAMPLE_RATE as i32,
        channel_count: i32::from(head.channel_count),
        csd_0: head.csd.clone(),
        csd_1: opus_codec_delay_ns(head.pre_skip).to_ne_bytes(),
        csd_2: OPUS_SEEK_PREROLL_NS.to_ne_bytes(),
        pcm_encoding: request_float_samples.then_some(ENCODING_PCM_FLOAT),
    }
}

/// Builds the `audio/opus` `MediaFormat` from an `OpusHead`, with all three CSD buffers required by Android's
/// MediaCodec Opus contract:
/// - `csd-0` = complete raw `OpusHead` packet (including the family-1 channel mapping table);
/// - `csd-1` = pre-skip/codec delay in nanoseconds, unsigned 64-bit native-order, computed from `pre_skip` as
///   `pre_skip * 1_000_000_000 / 48000` (overrides the header's pre-skip). This is `8_000_000` only for
///   `pre_skip == 384`; a typical libopus stream with `pre_skip == 312` gets `6_500_000`. It is not always
///   8_000_000 — compute it from the header;
/// - `csd-2` = seek pre-roll in nanoseconds, unsigned 64-bit native-order (80 ms = 80,000,000 ns, constant).
///
/// `sample-rate` is always 48000 and `channel-count` comes from the header; optionally requests float
/// `pcm-encoding`. AOSP's `C2SoftOpusDec` turns `csd-1` into `mSamplesToDiscard = codecDelay` and discards the
/// codec delay itself, so the caller must not discard `pre_skip` again. Without `csd-1`/`csd-2` the same decoder
/// treats the first two real packets as delay/pre-roll values instead.
pub fn opus_media_format(head: &OpusHead, request_float_samples: bool) -> Result<Format> {
    let spec = opus_media_format_description(head, request_float_samples);
    let mut format = Format::new()?;
    format.set_mime(spec.mime)?;
    format.set_i32("sample-rate", spec.sample_rate);
    format.set_i32("channel-count", spec.channel_count);
    if let Some(pcm_encoding) = spec.pcm_encoding {
        format.set_i32("pcm-encoding", pcm_encoding);
    }
    format.set_csd(0, &spec.csd_0)?;
    format.set_csd(1, &spec.csd_1)?;
    format.set_csd(2, &spec.csd_2)?;
    Ok(format)
}

/// High-level synchronous `audio/opus` decoder. It configures the codec with the three Opus codec-specific buffers
/// (`csd-0` = raw `OpusHead`, `csd-1` = codec delay in ns, `csd-2` = seek pre-roll in ns, as described on
/// [`opus_media_format`]) and decodes raw Opus packets queued with their presentation timestamps, reusing the same
/// owned planar-f32 PCM pipeline as [`AacDecoder`]. Opus always decodes at 48 kHz.
///
/// With AOSP's `C2SoftOpusDec` the codec delay from `csd-1` is converted to samples and discarded by the decoder
/// (`mSamplesToDiscard = mCodecDelay`); the caller must NOT drop `pre_skip` samples a second time. This crate
/// performs no extra pre-skip trimming.
pub struct OpusDecoder {
    inner: AacDecoder,
    head: OpusHead,
}

impl OpusDecoder {
    /// Parses `opus_head` (the raw identification header) and creates/starts the codec with `csd-0` = the whole packet,
    /// `csd-1` = codec delay in ns and `csd-2` = seek pre-roll in ns. Returns `NotImplemented` on non-Android hosts,
    /// after the header has been validated.
    pub fn new(opus_head: &[u8]) -> Result<Self> {
        Self::from_head(parse_opus_head(opus_head)?)
    }

    /// Creates the decoder from an already parsed [`OpusHead`].
    pub fn from_head(head: OpusHead) -> Result<Self> {
        let container_sample_spec = AudioSampleSpec::new(OPUS_SAMPLE_RATE, head.channel_count)?;
        let format = opus_media_format_description(&head, false);
        let buffers: [&[u8]; 3] = [head.csd(), &format.csd_1, &format.csd_2];
        let inner = AacDecoder::new_with_codec_specific_data_buffers(MIME_OPUS, container_sample_spec, &buffers)?;
        Ok(Self { inner, head })
    }

    /// The parsed identification header of the active stream.
    pub const fn head(&self) -> &OpusHead {
        &self.head
    }

    /// Output format reported by the codec once its first output buffer is collected.
    pub fn output_sample_spec(&self) -> Option<AudioSampleSpec> {
        self.inner.output_sample_spec()
    }

    pub const fn container_sample_spec(&self) -> AudioSampleSpec {
        self.inner.container_sample_spec()
    }

    pub const fn requested_float_samples(&self) -> bool {
        self.inner.requested_float_samples()
    }

    pub const fn is_drained(&self) -> bool {
        self.inner.is_drained()
    }

    /// Queues one raw Opus packet with its presentation timestamp in microseconds.
    pub fn queue(&mut self, data: &[u8], pts_us: i64) -> Result<()> {
        self.inner.queue(data, pts_us)
    }

    /// Queues one raw Opus packet with an explicit trailer appended for this call only; it replaces the configured
    /// frame transform for this buffer.
    pub fn queue_with_suffix(&mut self, data: &[u8], pts_us: i64, suffix: &[u8]) -> Result<()> {
        self.inner.queue_with_suffix(data, pts_us, suffix)
    }

    /// Queues one raw Opus packet through an explicit [`FrameTransform`] for this call only.
    pub fn queue_with_transform(&mut self, data: &[u8], pts_us: i64, transform: &FrameTransform) -> Result<()> {
        self.inner.queue_with_transform(data, pts_us, transform)
    }

    /// Sets the transform applied to every subsequent payload packet (identity by default; CSD is never transformed).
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

    /// Drains decoded PCM blocks. With AOSP `C2SoftOpusDec` the codec delay from `csd-1` is discarded by the decoder
    /// itself; this method performs no additional `pre_skip` trimming.
    pub fn drain(&mut self) -> Result<Vec<PcmBlock>> {
        self.inner.drain()
    }

    /// Flushes the platform codec and drops queued PCM/timestamps; the three Opus CSD buffers are queued again as
    /// codec-config input data before the next packet.
    pub fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    /// Stops the codec explicitly and returns the NDK status.
    pub fn release(self) -> Result<()> {
        self.inner.release()
    }

    /// Replaces the `OpusHead` for a mid-stream configuration change. An identical header is a no-op; a changed
    /// channel layout recreates the codec and discards queued PCM/timestamps.
    pub fn reconfigure(&mut self, opus_head: &[u8]) -> Result<()> {
        let head = parse_opus_head(opus_head)?;
        let container_sample_spec = AudioSampleSpec::new(OPUS_SAMPLE_RATE, head.channel_count)?;
        let format = opus_media_format_description(&head, false);
        let buffers: [&[u8]; 3] = [head.csd(), &format.csd_1, &format.csd_2];
        let replacement = copy_codec_specific_data_buffers(&buffers)?;
        self.inner.reconfigure_prepared(container_sample_spec, replacement)?;
        self.head = head;
        Ok(())
    }
}
