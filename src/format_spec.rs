/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Extensible, low-level format descriptions and per-buffer trailer transforms.
//!
//! The codec-specific wrappers in this crate (`OpusMediaFormatSpec`, `VorbisMediaFormatSpec`, `VideoConfig`, ...)
//! cover the well-known formats. Real devices also ship vendor decoders whose `MediaFormat` keys, CSD layout or
//! per-buffer trailer do not follow an AOSP convention. This module is the escape hatch for those cases:
//!
//! * [`AudioFormatSpec`] / [`VideoFormatSpec`] — caller-supplied `mime`, dimensions, PCM encoding and an arbitrary
//!   number (including zero) of arbitrary CSD buffers, plus optional extra `MediaFormat` fields. [`AudioFormatSpec::plan`]
//!   and [`VideoFormatSpec::plan`] are pure `(key, value)` lists that can be inspected on any host;
//!   [`AudioFormatSpec::to_media_format`] / [`VideoFormatSpec::to_media_format`] write them into a real NDK
//!   `MediaFormat` on Android. [`FormatSink`] and [`FormatRecorder`] run the exact same write path on a host for
//!   tests.
//! * [`BufferSuffix`] / [`FrameTransform`] — a trailer appended by the decoders to every queued payload buffer
//!   (audio or video), never to CSD / codec-config buffers. `queue_with_suffix` on the decoders is the one-call
//!   form; `set_frame_transform` applies a transform to every subsequent payload.
//!
//! The crate only appends bytes and writes the fields it is given. It does not guess vendor semantics, validate
//! that a vendor decoder accepts the supplied data, or demux containers.

use crate::audio_decoder::OpusMediaFormatSpec;
use crate::audio_formats::{AmrMediaFormatSpec, FlacMediaFormatSpec, Mp3MediaFormatSpec};
use crate::error::{MediaCodecError, Result};
use crate::ffi::Format;
use crate::video_config::VideoConfig;
use crate::vorbis::VorbisMediaFormatSpec;

/// Maximum buffer length accepted by `MediaCodec` through an `i32` size.
const MAXIMUM_BUFFER_LEN: usize = i32::MAX as usize;

/// One value written into a `MediaFormat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatValue {
    Int32(i32),
    Int64(i64),
    String(String),
    Bytes(Vec<u8>),
}

/// A pure, NDK-independent description of a `MediaFormat`: the MIME and the ordered key/value fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatPlan {
    pub mime: String,
    pub fields: Vec<(String, FormatValue)>,
}

impl FormatPlan {
    /// Returns the value stored under `key`, if any.
    pub fn get(&self, key: &str) -> Option<&FormatValue> {
        self.fields
            .iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    }

    /// Returns the `csd-N` buffer for `index`.
    pub fn csd(&self, index: usize) -> Option<&[u8]> {
        match self.get(&csd_key(index)) {
            Some(FormatValue::Bytes(data)) => Some(data),
            _ => None,
        }
    }

    /// Writes the plan into any sink: a real NDK `Format` on Android or a host [`FormatRecorder`].
    pub fn write_to(&self, sink: &mut impl FormatSink) -> Result<()> {
        sink.set_mime(&self.mime)?;
        for (key, value) in &self.fields {
            match value {
                FormatValue::Int32(value) => sink.set_i32(key, *value),
                FormatValue::Int64(value) => sink.set_i64(key, *value),
                FormatValue::String(value) => sink.set_string(key, value)?,
                FormatValue::Bytes(value) => sink.set_buffer(key, value),
            }
        }
        Ok(())
    }
}

/// Destination for [`FormatPlan::write_to`]. Implemented for the NDK [`Format`] and for [`FormatRecorder`].
pub trait FormatSink {
    fn set_mime(&mut self, mime: &str) -> Result<()>;
    fn set_i32(&mut self, key: &str, value: i32);
    fn set_i64(&mut self, key: &str, value: i64);
    fn set_string(&mut self, key: &str, value: &str) -> Result<()>;
    fn set_buffer(&mut self, key: &str, value: &[u8]);
}

impl FormatSink for Format {
    fn set_mime(&mut self, mime: &str) -> Result<()> {
        Format::set_mime(self, mime)
    }

    fn set_i32(&mut self, key: &str, value: i32) {
        Format::set_i32(self, key, value);
    }

    fn set_i64(&mut self, key: &str, value: i64) {
        Format::set_i64(self, key, value);
    }

    fn set_string(&mut self, key: &str, value: &str) -> Result<()> {
        Format::set_string(self, key, value)
    }

    fn set_buffer(&mut self, key: &str, value: &[u8]) {
        Format::set_buffer(self, key, value);
    }
}

/// Pure in-memory [`FormatSink`] used to test (and to preview) what a spec writes into `MediaFormat` on a host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatRecorder {
    mime: Option<String>,
    fields: Vec<(String, FormatValue)>,
}

impl FormatRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mime(&self) -> Option<&str> {
        self.mime.as_deref()
    }

    pub fn fields(&self) -> &[(String, FormatValue)] {
        &self.fields
    }

    pub fn get(&self, key: &str) -> Option<&FormatValue> {
        self.fields
            .iter()
            .find_map(|(name, value)| (name == key).then_some(value))
    }

    pub fn int32(&self, key: &str) -> Option<i32> {
        match self.get(key) {
            Some(FormatValue::Int32(value)) => Some(*value),
            _ => None,
        }
    }

    pub fn bytes(&self, key: &str) -> Option<&[u8]> {
        match self.get(key) {
            Some(FormatValue::Bytes(value)) => Some(value),
            _ => None,
        }
    }

    /// Returns the `csd-N` buffer for `index`.
    pub fn csd(&self, index: usize) -> Option<&[u8]> {
        self.bytes(&csd_key(index))
    }
}

impl FormatSink for FormatRecorder {
    fn set_mime(&mut self, mime: &str) -> Result<()> {
        self.mime = Some(mime.to_owned());
        Ok(())
    }

    fn set_i32(&mut self, key: &str, value: i32) {
        self.fields
            .push((key.to_owned(), FormatValue::Int32(value)));
    }

    fn set_i64(&mut self, key: &str, value: i64) {
        self.fields
            .push((key.to_owned(), FormatValue::Int64(value)));
    }

    fn set_string(&mut self, key: &str, value: &str) -> Result<()> {
        self.fields
            .push((key.to_owned(), FormatValue::String(value.to_owned())));
        Ok(())
    }

    fn set_buffer(&mut self, key: &str, value: &[u8]) {
        self.fields
            .push((key.to_owned(), FormatValue::Bytes(value.to_vec())));
    }
}

/// `MediaFormat` key of the `index`-th codec-specific buffer (`csd-0`, `csd-1`, ...).
pub fn csd_key(index: usize) -> String {
    format!("csd-{index}")
}

fn validate_mime(mime: &str, what: &str) -> Result<()> {
    if mime.is_empty() {
        return Err(MediaCodecError::invalid(format!(
            "{what} MIME type must not be empty"
        )));
    }
    if mime.contains('\0') {
        return Err(MediaCodecError::invalid(format!(
            "{what} MIME type contains a NUL byte"
        )));
    }
    Ok(())
}

fn validate_extra_fields(
    extra: &[(String, FormatValue)],
    reserved: &[&str],
) -> Result<()> {
    for (index, (key, value)) in extra.iter().enumerate() {
        if key.is_empty() {
            return Err(MediaCodecError::invalid(
                "extra MediaFormat field name must not be empty",
            ));
        }
        if key.contains('\0') {
            return Err(MediaCodecError::invalid(
                "extra MediaFormat field name contains a NUL byte",
            ));
        }
        if reserved.contains(&key.as_str()) || key.starts_with("csd-") {
            return Err(MediaCodecError::invalid(format!(
                "extra MediaFormat field {key:?} collides with a field the spec already sets"
            )));
        }
        if extra[..index].iter().any(|(earlier, _)| earlier == key) {
            return Err(MediaCodecError::invalid(format!(
                "extra MediaFormat field {key:?} is specified more than once"
            )));
        }
        if let FormatValue::String(text) = value
            && text.contains('\0')
        {
            return Err(MediaCodecError::invalid(format!(
                "extra MediaFormat string field {key:?} contains a NUL byte"
            )));
        }
    }
    Ok(())
}

/// Caller-supplied `MediaFormat` description for an audio decoder.
///
/// `csd` is written as `csd-0`, `csd-1`, ... in order; zero buffers are allowed and there is no hard-coded upper
/// bound. The fields are written verbatim: the crate does not interpret vendor data or check it against a decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFormatSpec {
    pub mime: String,
    pub sample_rate: i32,
    pub channel_count: i32,
    /// `pcm-encoding` value (for example `ENCODING_PCM_FLOAT` or `ENCODING_PCM_16BIT`), or `None` to leave Android's
    /// default.
    pub pcm_encoding: Option<i32>,
    /// Codec-specific buffers in `csd-0`, `csd-1`, ... order; arbitrary count (0..N) and content.
    pub csd: Vec<Vec<u8>>,
    /// Additional `MediaFormat` fields written after the standard ones (for example `bitrate`, `profile`, ...).
    pub extra: Vec<(String, FormatValue)>,
}

impl AudioFormatSpec {
    /// Creates a spec with no CSD, no `pcm-encoding` and no extra fields. Rates and channel counts are validated by
    /// [`Self::plan`] (not by this constructor, so fields can be edited freely before use).
    pub fn new(mime: impl Into<String>, sample_rate: i32, channel_count: i32) -> Self {
        Self {
            mime: mime.into(),
            sample_rate,
            channel_count,
            pcm_encoding: None,
            csd: Vec::new(),
            extra: Vec::new(),
        }
    }

    /// Appends one more `csd-N` buffer.
    pub fn with_csd(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.csd.push(data.into());
        self
    }

    pub fn with_pcm_encoding(mut self, encoding: i32) -> Self {
        self.pcm_encoding = Some(encoding);
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: FormatValue) -> Self {
        self.extra.push((key.into(), value));
        self
    }

    fn validate(&self) -> Result<()> {
        validate_mime(&self.mime, "audio")?;
        if self.sample_rate <= 0 {
            return Err(MediaCodecError::invalid(format!(
                "audio spec sample rate {} must be positive",
                self.sample_rate
            )));
        }
        if self.channel_count <= 0 {
            return Err(MediaCodecError::invalid(format!(
                "audio spec channel count {} must be positive",
                self.channel_count
            )));
        }
        if self.csd.len() > MAXIMUM_BUFFER_LEN {
            return Err(MediaCodecError::invalid(
                "audio spec has too many codec-specific buffers",
            ));
        }
        validate_extra_fields(
            &self.extra,
            &["mime", "sample-rate", "channel-count", "pcm-encoding"],
        )
    }

    /// Pure `(key, value)` plan: `sample-rate`, `channel-count`, optional `pcm-encoding`, every `csd-N` in order and
    /// then the extra fields. Returns `Invalid` for an empty MIME, non-positive rate/channel count or a colliding /
    /// duplicate extra field name.
    pub fn plan(&self) -> Result<FormatPlan> {
        self.validate()?;
        let mut fields = Vec::with_capacity(3 + self.csd.len() + self.extra.len());
        fields.push((
            "sample-rate".to_owned(),
            FormatValue::Int32(self.sample_rate),
        ));
        fields.push((
            "channel-count".to_owned(),
            FormatValue::Int32(self.channel_count),
        ));
        if let Some(encoding) = self.pcm_encoding {
            fields.push(("pcm-encoding".to_owned(), FormatValue::Int32(encoding)));
        }
        for (index, data) in self.csd.iter().enumerate() {
            fields.push((csd_key(index), FormatValue::Bytes(data.clone())));
        }
        fields.extend(self.extra.iter().cloned());
        Ok(FormatPlan {
            mime: self.mime.clone(),
            fields,
        })
    }

    /// Writes the spec into an existing sink (a real NDK [`Format`] or a [`FormatRecorder`]).
    pub fn write_to(&self, sink: &mut impl FormatSink) -> Result<()> {
        self.plan()?.write_to(sink)
    }

    /// Writes the spec into an existing NDK `Format`. On a host the sink is inert and this returns the NDK
    /// `NotImplemented` error; use [`Self::plan`] or [`FormatRecorder`] there.
    pub fn apply_to_format(&self, format: &mut Format) -> Result<()> {
        self.write_to(format)
    }

    /// Creates an NDK `MediaFormat` from the spec. Returns `NotImplemented` on non-Android hosts.
    pub fn to_media_format(&self) -> Result<Format> {
        let mut format = Format::new()?;
        self.apply_to_format(&mut format)?;
        Ok(format)
    }
}

/// Caller-supplied `MediaFormat` description for a video decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFormatSpec {
    pub mime: String,
    pub width: i32,
    pub height: i32,
    /// Codec-specific buffers in `csd-0`, `csd-1`, ... order; arbitrary count (0..N) and content.
    pub csd: Vec<Vec<u8>>,
    /// Additional `MediaFormat` fields written after `width`/`height`/CSD.
    pub extra: Vec<(String, FormatValue)>,
}

impl VideoFormatSpec {
    pub fn new(mime: impl Into<String>, width: i32, height: i32) -> Self {
        Self {
            mime: mime.into(),
            width,
            height,
            csd: Vec::new(),
            extra: Vec::new(),
        }
    }

    pub fn with_csd(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.csd.push(data.into());
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: FormatValue) -> Self {
        self.extra.push((key.into(), value));
        self
    }

    fn validate(&self) -> Result<()> {
        validate_mime(&self.mime, "video")?;
        if self.width < 0 || self.height < 0 {
            return Err(MediaCodecError::invalid(format!(
                "video spec dimensions {}x{} must not be negative",
                self.width, self.height
            )));
        }
        if self.csd.len() > MAXIMUM_BUFFER_LEN {
            return Err(MediaCodecError::invalid(
                "video spec has too many codec-specific buffers",
            ));
        }
        validate_extra_fields(&self.extra, &["mime", "width", "height"])
    }

    /// Pure `(key, value)` plan: `width`, `height`, every `csd-N` in order and then the extra fields. Zero width
    /// and/or height is allowed because some codecs (for example AV1 before the first frame) report their size later.
    pub fn plan(&self) -> Result<FormatPlan> {
        self.validate()?;
        let mut fields = Vec::with_capacity(2 + self.csd.len() + self.extra.len());
        fields.push(("width".to_owned(), FormatValue::Int32(self.width)));
        fields.push(("height".to_owned(), FormatValue::Int32(self.height)));
        for (index, data) in self.csd.iter().enumerate() {
            fields.push((csd_key(index), FormatValue::Bytes(data.clone())));
        }
        fields.extend(self.extra.iter().cloned());
        Ok(FormatPlan {
            mime: self.mime.clone(),
            fields,
        })
    }

    pub fn write_to(&self, sink: &mut impl FormatSink) -> Result<()> {
        self.plan()?.write_to(sink)
    }

    pub fn apply_to_format(&self, format: &mut Format) -> Result<()> {
        self.write_to(format)
    }

    /// Creates an NDK `MediaFormat` from the spec. Returns `NotImplemented` on non-Android hosts.
    pub fn to_media_format(&self) -> Result<Format> {
        let mut format = Format::new()?;
        self.apply_to_format(&mut format)?;
        Ok(format)
    }
}

impl TryFrom<&VideoConfig> for VideoFormatSpec {
    type Error = MediaCodecError;

    fn try_from(config: &VideoConfig) -> Result<Self> {
        let width = i32::try_from(config.coded_size.width())
            .map_err(|_| MediaCodecError::invalid("video width does not fit MediaFormat"))?;
        let height = i32::try_from(config.coded_size.height())
            .map_err(|_| MediaCodecError::invalid("video height does not fit MediaFormat"))?;
        Ok(Self {
            mime: config.mime.to_owned(),
            width,
            height,
            csd: config.csd.clone(),
            extra: Vec::new(),
        })
    }
}

impl From<OpusMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: OpusMediaFormatSpec) -> Self {
        let mut result = Self::new(spec.mime, spec.sample_rate, spec.channel_count)
            .with_csd(spec.csd_0)
            .with_csd(spec.csd_1.to_vec())
            .with_csd(spec.csd_2.to_vec());
        result.pcm_encoding = spec.pcm_encoding;
        result
    }
}

impl From<&OpusMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: &OpusMediaFormatSpec) -> Self {
        Self::from(spec.clone())
    }
}

impl From<FlacMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: FlacMediaFormatSpec) -> Self {
        let mut result = Self::new(spec.mime, spec.sample_rate, spec.channel_count).with_csd(spec.csd_0);
        result.pcm_encoding = spec.pcm_encoding;
        result
    }
}

impl From<&FlacMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: &FlacMediaFormatSpec) -> Self {
        Self::from(spec.clone())
    }
}

impl From<Mp3MediaFormatSpec> for AudioFormatSpec {
    fn from(spec: Mp3MediaFormatSpec) -> Self {
        Self::new(spec.mime, spec.sample_rate, spec.channel_count)
    }
}

impl From<&Mp3MediaFormatSpec> for AudioFormatSpec {
    fn from(spec: &Mp3MediaFormatSpec) -> Self {
        Self::from(*spec)
    }
}

impl From<AmrMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: AmrMediaFormatSpec) -> Self {
        Self::new(spec.mime, spec.sample_rate, spec.channel_count)
    }
}

impl From<&AmrMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: &AmrMediaFormatSpec) -> Self {
        Self::from(*spec)
    }
}

impl From<VorbisMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: VorbisMediaFormatSpec) -> Self {
        let mut result = Self::new(spec.mime, spec.sample_rate, spec.channel_count)
            .with_csd(spec.csd_0)
            .with_csd(spec.csd_1);
        result.pcm_encoding = spec.pcm_encoding;
        result
    }
}

impl From<&VorbisMediaFormatSpec> for AudioFormatSpec {
    fn from(spec: &VorbisMediaFormatSpec) -> Self {
        Self::from(spec.clone())
    }
}

/// Trailer appended to a queued payload buffer. `BufferSuffix::none()` appends nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BufferSuffix {
    bytes: Vec<u8>,
}

impl BufferSuffix {
    /// No suffix bytes.
    pub const fn none() -> Self {
        Self { bytes: Vec::new() }
    }

    /// Creates a suffix from arbitrary bytes (possibly empty).
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            bytes: bytes.into(),
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Returns `payload` followed by the suffix, as a new allocation. The input is never modified.
    pub fn append_to(&self, payload: &[u8]) -> Vec<u8> {
        let mut result = Vec::with_capacity(payload.len().saturating_add(self.bytes.len()));
        result.extend_from_slice(payload);
        result.extend_from_slice(&self.bytes);
        result
    }

    /// Length of `payload` with the suffix appended, or `None` on overflow. The caller can then check the
    /// `MediaCodec` `i32` limit before allocating with [`FrameTransform::apply_checked`].
    pub const fn appended_len(&self, payload_len: usize) -> Option<usize> {
        payload_len.checked_add(self.bytes.len())
    }
}

impl From<Vec<u8>> for BufferSuffix {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

impl From<&[u8]> for BufferSuffix {
    fn from(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
        }
    }
}

impl<const N: usize> From<[u8; N]> for BufferSuffix {
    fn from(bytes: [u8; N]) -> Self {
        Self {
            bytes: bytes.to_vec(),
        }
    }
}

/// Policy for turning a payload buffer into the bytes submitted to MediaCodec. The only transform currently
/// provided is an appended suffix/trailer; identity (`FrameTransform::none()`) leaves the payload untouched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameTransform {
    suffix: BufferSuffix,
}

impl FrameTransform {
    /// Identity transform: no bytes added.
    pub const fn none() -> Self {
        Self {
            suffix: BufferSuffix::none(),
        }
    }

    /// Appends `suffix` to every queued payload buffer.
    pub fn with_suffix(suffix: BufferSuffix) -> Self {
        Self { suffix }
    }

    pub fn suffix(&self) -> &BufferSuffix {
        &self.suffix
    }

    pub fn suffix_bytes(&self) -> &[u8] {
        self.suffix.as_bytes()
    }

    pub fn is_identity(&self) -> bool {
        self.suffix.is_empty()
    }

    pub fn set_suffix(&mut self, suffix: BufferSuffix) {
        self.suffix = suffix;
    }

    pub const fn transformed_len(&self, payload_len: usize) -> Option<usize> {
        self.suffix.appended_len(payload_len)
    }

    /// Returns `payload` with the suffix appended. Infallible helper for callers that already enforced size limits;
    /// the decoders use [`Self::apply_checked`].
    pub fn apply(&self, payload: &[u8]) -> Vec<u8> {
        self.suffix.append_to(payload)
    }

    /// Checked version used by the decoders: rejects overflow / buffers larger than `i32::MAX` with `Invalid` and
    /// allocation failure with `Memory`, so an oversized suffix cannot reach `MediaCodec`.
    pub fn apply_checked(&self, payload: &[u8]) -> Result<Vec<u8>> {
        let total = self.transformed_len(payload.len()).ok_or_else(|| {
            MediaCodecError::invalid("payload length with suffix overflows usize")
        })?;
        if total > MAXIMUM_BUFFER_LEN {
            return Err(MediaCodecError::invalid(
                "payload length with suffix is too large for MediaCodec",
            ));
        }
        if self.is_identity() {
            return Ok(payload.to_vec());
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(total)
            .map_err(|_| MediaCodecError::memory("Failed to allocate the transformed buffer"))?;
        result.extend_from_slice(payload);
        result.extend_from_slice(self.suffix.as_bytes());
        Ok(result)
    }
}

impl From<BufferSuffix> for FrameTransform {
    fn from(suffix: BufferSuffix) -> Self {
        Self::with_suffix(suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_decoder::{opus_media_format_description, parse_opus_head};
    use crate::error::ErrorCategory;

    fn sample_opus_spec() -> OpusMediaFormatSpec {
        let head = [
            0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 0x01, 0x02, 0x80, 0x01, 0x80, 0xbb, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        let head = parse_opus_head(&head).expect("valid OpusHead");
        opus_media_format_description(&head, false)
    }

    #[test]
    fn audio_spec_records_arbitrary_csd_lengths_and_extra_fields() {
        let csd: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0x01],
            vec![0x02, 0x03],
            (0..17).map(|value| value as u8).collect(),
            vec![0xAA; 256],
            vec![0x10, 0x20, 0x30, 0x40, 0x50],
        ];
        let spec = AudioFormatSpec::new("audio/x-vendor-codec", 48_000, 2)
            .with_pcm_encoding(crate::audio_pcm::ENCODING_PCM_FLOAT)
            .with_extra("bitrate", FormatValue::Int32(128_000))
            .with_extra("durationUs", FormatValue::Int64(123_456_789))
            .with_extra("vendor-profile", FormatValue::String("main".to_owned()))
            .with_extra("vendor-blob", FormatValue::Bytes(vec![0xDE, 0xAD]));
        let mut spec = spec;
        spec.csd = csd.clone();
        let plan = spec.plan().expect("valid audio spec");
        assert_eq!(plan.mime, "audio/x-vendor-codec");
        assert_eq!(
            plan.get("sample-rate"),
            Some(&FormatValue::Int32(48_000))
        );
        assert_eq!(
            plan.get("channel-count"),
            Some(&FormatValue::Int32(2))
        );
        assert_eq!(
            plan.get("pcm-encoding"),
            Some(&FormatValue::Int32(crate::audio_pcm::ENCODING_PCM_FLOAT))
        );
        for (index, expected) in csd.iter().enumerate() {
            assert_eq!(plan.csd(index), Some(expected.as_slice()));
        }
        // Arbitrary count: there is no csd-6.
        assert_eq!(plan.csd(csd.len()), None);
        assert_eq!(plan.get("bitrate"), Some(&FormatValue::Int32(128_000)));
        assert_eq!(
            plan.get("durationUs"),
            Some(&FormatValue::Int64(123_456_789))
        );

        // The same plan written through the same FormatSink path as an NDK Format lands in the recorder.
        let mut recorder = FormatRecorder::new();
        spec.write_to(&mut recorder).expect("recorder never refuses");
        assert_eq!(recorder.mime(), Some("audio/x-vendor-codec"));
        assert_eq!(recorder.int32("sample-rate"), Some(48_000));
        assert_eq!(recorder.int32("channel-count"), Some(2));
        assert_eq!(recorder.int32("pcm-encoding"), Some(crate::audio_pcm::ENCODING_PCM_FLOAT));
        assert_eq!(recorder.int32("bitrate"), Some(128_000));
        assert_eq!(recorder.bytes("vendor-blob"), Some(&[0xDE, 0xAD][..]));
        for (index, expected) in csd.iter().enumerate() {
            assert_eq!(recorder.csd(index), Some(expected.as_slice()));
        }
        assert_eq!(recorder.csd(csd.len()), None);

        // Zero CSD is valid as well.
        let no_csd = AudioFormatSpec::new("audio/x-raw-vendor", 8_000, 1);
        let plan = no_csd.plan().expect("zero CSD is allowed");
        assert_eq!(plan.csd(0), None);
        assert_eq!(plan.fields.len(), 2);
        assert_eq!(plan.get("pcm-encoding"), None);

        // On a host there is no NDK format; the failure happens only at the NDK boundary.
        let error = spec.to_media_format().unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn video_spec_records_dimensions_and_arbitrary_csd_buffers() {
        let csd = vec![
            vec![0x01, 0x42, 0xC0],
            Vec::new(),
            vec![0x00; 512],
            (0..33).map(|value| value as u8).collect(),
            vec![0xFF, 0xEE],
        ];
        let mut spec = VideoFormatSpec::new("video/x-vendor-h264", 1920, 1080)
            .with_extra("frame-rate", FormatValue::Int32(30))
            .with_extra("max-input-size", FormatValue::Int64(0x0040_0000))
            .with_extra("vendor-role", FormatValue::String("decoder".to_owned()));
        spec.csd = csd.clone();
        let plan = spec.plan().expect("valid video spec");
        assert_eq!(plan.mime, "video/x-vendor-h264");
        assert_eq!(plan.get("width"), Some(&FormatValue::Int32(1920)));
        assert_eq!(plan.get("height"), Some(&FormatValue::Int32(1080)));
        for (index, expected) in csd.iter().enumerate() {
            assert_eq!(plan.csd(index), Some(expected.as_slice()));
        }
        assert_eq!(plan.csd(csd.len()), None);
        assert_eq!(plan.get("frame-rate"), Some(&FormatValue::Int32(30)));

        let mut recorder = FormatRecorder::new();
        spec.write_to(&mut recorder).expect("recorder never refuses");
        assert_eq!(recorder.mime(), Some("video/x-vendor-h264"));
        assert_eq!(recorder.int32("width"), Some(1920));
        assert_eq!(recorder.int32("height"), Some(1080));
        assert_eq!(recorder.int32("frame-rate"), Some(30));
        for (index, expected) in csd.iter().enumerate() {
            assert_eq!(recorder.csd(index), Some(expected.as_slice()));
        }
        // Zero CSD and zero dimensions are allowed (AV1-like "size comes from the first output").
        let lazy = VideoFormatSpec::new("video/x-vendor-lazy", 0, 0);
        let plan = lazy.plan().expect("zero dimensions and CSD are allowed");
        assert_eq!(plan.csd(0), None);
        assert_eq!(plan.get("width"), Some(&FormatValue::Int32(0)));
        let error = spec.to_media_format().unwrap_err();
        assert_eq!(error.category(), ErrorCategory::NotImplemented);
    }

    #[test]
    fn format_specs_reject_invalid_values_and_colliding_extra_fields() {
        let category = |spec: &AudioFormatSpec| spec.plan().unwrap_err().category();
        assert_eq!(
            category(&AudioFormatSpec::new("", 48_000, 2)),
            ErrorCategory::Invalid
        );
        assert_eq!(
            category(&AudioFormatSpec::new("audio/x-vendor", 0, 2)),
            ErrorCategory::Invalid
        );
        assert_eq!(
            category(&AudioFormatSpec::new("audio/x-vendor", 48_000, 0)),
            ErrorCategory::Invalid
        );
        assert_eq!(
            category(&AudioFormatSpec::new("audio/x-vendor", -1, 2)),
            ErrorCategory::Invalid
        );
        for reserved in ["mime", "sample-rate", "channel-count", "pcm-encoding", "csd-0", "csd-7"] {
            let spec = AudioFormatSpec::new("audio/x-vendor", 48_000, 2)
                .with_extra(reserved, FormatValue::Int32(1));
            assert_eq!(category(&spec), ErrorCategory::Invalid, "{reserved}");
        }
        let duplicate = AudioFormatSpec::new("audio/x-vendor", 48_000, 2)
            .with_extra("bitrate", FormatValue::Int32(1))
            .with_extra("bitrate", FormatValue::Int32(2));
        assert_eq!(category(&duplicate), ErrorCategory::Invalid);
        let nul = AudioFormatSpec::new("audio/x-vendor", 48_000, 2)
            .with_extra("vendor\u{0}key", FormatValue::Int32(1));
        assert_eq!(category(&nul), ErrorCategory::Invalid);
        let nul_value = AudioFormatSpec::new("audio/x-vendor", 48_000, 2)
            .with_extra("vendor-key", FormatValue::String("a\u{0}b".to_owned()));
        assert_eq!(category(&nul_value), ErrorCategory::Invalid);

        let video_category = |spec: &VideoFormatSpec| spec.plan().unwrap_err().category();
        assert_eq!(
            video_category(&VideoFormatSpec::new("", 640, 480)),
            ErrorCategory::Invalid
        );
        assert_eq!(
            video_category(&VideoFormatSpec::new("video/x-vendor", -1, 480)),
            ErrorCategory::Invalid
        );
        assert_eq!(
            video_category(&VideoFormatSpec::new("video/x-vendor", 640, -1)),
            ErrorCategory::Invalid
        );
        for reserved in ["mime", "width", "height", "csd-0"] {
            let spec = VideoFormatSpec::new("video/x-vendor", 640, 480)
                .with_extra(reserved, FormatValue::Int32(1));
            assert_eq!(video_category(&spec), ErrorCategory::Invalid, "{reserved}");
        }
    }

    #[test]
    fn existing_format_specs_convert_to_the_extensible_spec() {
        let opus = sample_opus_spec();
        let extensible = AudioFormatSpec::from(&opus);
        assert_eq!(extensible.mime, "audio/opus");
        assert_eq!(extensible.sample_rate, 48_000);
        assert_eq!(extensible.channel_count, 2);
        assert_eq!(
            extensible.csd,
            vec![opus.csd_0.clone(), opus.csd_1.to_vec(), opus.csd_2.to_vec()]
        );
        assert_eq!(extensible.pcm_encoding, None);
        let plan = extensible.plan().expect("valid converted Opus spec");
        assert_eq!(plan.csd(0), Some(opus.csd_0.as_slice()));
        assert_eq!(plan.csd(2), Some(opus.csd_2.as_slice()));
        assert_eq!(plan.csd(3), None);
        // Opus's numeric specs round-trip into the same csd-1/csd-2 bytes.
        assert_eq!(plan.csd(1), Some(opus.csd_1.as_slice()));
        assert_eq!(extensible.clone().with_pcm_encoding(2).pcm_encoding, Some(2));
    }

    #[test]
    fn frame_transform_appends_the_suffix_without_touching_the_payload() {
        let payload = [0x11, 0x22, 0x33, 0x44, 0x55];
        let suffix = BufferSuffix::new(vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let transform = FrameTransform::with_suffix(suffix.clone());
        assert!(!transform.is_identity());
        assert_eq!(transform.suffix_bytes(), &[0xDE, 0xAD, 0xBE, 0xEF]);
        let transformed = transform.apply(&payload);
        assert_eq!(transformed, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(transformed.len(), payload.len() + suffix.len());
        assert_eq!(payload, [0x11, 0x22, 0x33, 0x44, 0x55], "input must not be modified");
        assert_eq!(transform.apply_checked(&payload).unwrap(), transformed);
        assert_eq!(transform.transformed_len(payload.len()), Some(9));
        assert_eq!(transform.transformed_len(usize::MAX), None);
        assert_eq!(suffix.appended_len(payload.len()), Some(9));
        assert_eq!(suffix.appended_len(usize::MAX), None);

        // Empty suffix is the identity.
        let identity = FrameTransform::with_suffix(BufferSuffix::from(Vec::new()));
        assert!(identity.is_identity());
        assert_eq!(identity.apply(&payload), payload.to_vec());
        assert_eq!(FrameTransform::none().apply(&payload), payload.to_vec());

        // Empty payload + suffix is exactly the suffix.
        assert_eq!(transform.apply(&[]), vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(suffix.append_to(&payload), transformed);
        // A suffix can be arbitrary length, e.g. a longer vendor trailer.
        let long = FrameTransform::with_suffix(BufferSuffix::new((0..300).map(|i| i as u8).collect::<Vec<u8>>()));
        let result = long.apply_checked(&payload).unwrap();
        assert_eq!(result.len(), payload.len() + 300);
        assert_eq!(&result[..payload.len()], &payload[..]);
        assert_eq!(&result[payload.len()..], long.suffix_bytes());

        // Suffix bytes do not leak into the format plan / CSD of a spec.
        let spec = AudioFormatSpec::new("audio/x-vendor", 48_000, 2).with_csd(vec![0x01, 0x02, 0x03]);
        let mut recorder = FormatRecorder::new();
        spec.write_to(&mut recorder).unwrap();
        assert_eq!(recorder.csd(0), Some(&[0x01, 0x02, 0x03][..]));
        let plan = spec.plan().unwrap();
        assert_eq!(plan.csd(0), Some(&[0x01, 0x02, 0x03][..]));
    }
}
