/*
 * Copyright (c) 2026-present, TenLux.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Host-side surface mirroring the Android FFI layer. Construction always fails with `NotImplemented`, which keeps
//! the high-level API compiling and lets callers fail cleanly instead of trying to load `libmediandk` on a desktop.

use crate::error::{ErrorCategory, MediaCodecError, Result};
use std::fmt;
use std::marker::PhantomData;

pub const BUFFER_FLAG_KEY_FRAME: u32 = 1;
pub const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
pub const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
pub const BUFFER_FLAG_PARTIAL_FRAME: u32 = 8;

fn unavailable(operation: &'static str) -> MediaCodecError {
    MediaCodecError::new(ErrorCategory::NotImplemented, operation, 0)
}

/// Inert host stand-in for `AMediaFormat`.
pub struct Format {
    _private: (),
}

impl Format {
    pub fn new() -> Result<Self> {
        Err(unavailable("AMediaFormat_new"))
    }

    pub fn set_i32(&mut self, _key: &str, _value: i32) {}
    pub fn set_i64(&mut self, _key: &str, _value: i64) {}
    pub fn get_i32(&self, _key: &str) -> Option<i32> {
        None
    }
    pub fn get_i64(&self, _key: &str) -> Option<i64> {
        None
    }
    pub fn set_string(&mut self, _key: &str, _value: &str) -> Result<()> {
        Err(unavailable("AMediaFormat_setString"))
    }
    pub fn get_string(&self, _key: &str) -> Option<String> {
        None
    }
    pub fn get_buffer(&self, _key: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn set_buffer(&mut self, _key: &str, _data: &[u8]) {}
    pub fn set_mime(&mut self, _mime: &str) -> Result<()> {
        Err(unavailable("AMediaFormat_setString"))
    }
    pub fn mime(&self) -> Option<String> {
        None
    }
    pub fn set_csd(&mut self, _index: usize, _data: &[u8]) -> Result<()> {
        Err(unavailable("set_csd"))
    }
    pub fn csd(&self, _index: usize) -> Option<Vec<u8>> {
        None
    }
    pub fn to_string_lossy(&self) -> String {
        String::from("<MediaFormat unavailable on this platform>")
    }
}

impl fmt::Debug for Format {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<MediaFormat unavailable on this platform>")
    }
}

impl Drop for Format {
    fn drop(&mut self) {}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferInfo {
    offset: i32,
    size: i32,
    presentation_time_us: i64,
    flags: u32,
}

impl BufferInfo {
    pub const fn offset(&self) -> i32 {
        self.offset
    }
    pub const fn size(&self) -> i32 {
        self.size
    }
    pub const fn presentation_time_us(&self) -> i64 {
        self.presentation_time_us
    }
    pub const fn flags(&self) -> u32 {
        self.flags
    }
    pub const fn is_codec_config(&self) -> bool {
        self.flags & BUFFER_FLAG_CODEC_CONFIG != 0
    }
    pub const fn is_end_of_stream(&self) -> bool {
        self.flags & BUFFER_FLAG_END_OF_STREAM != 0
    }
    pub const fn is_key_frame(&self) -> bool {
        self.flags & BUFFER_FLAG_KEY_FRAME != 0
    }
    pub const fn is_partial_frame(&self) -> bool {
        self.flags & BUFFER_FLAG_PARTIAL_FRAME != 0
    }
}

/// Inert host stand-in. Creating a codec always returns `NotImplemented`.
pub struct Codec {
    _private: (),
}

impl Codec {
    pub fn create_decoder(_mime: &str) -> Result<Self> {
        Err(unavailable("createDecoderByType"))
    }
    pub fn configure(&mut self, _format: &Format) -> Result<()> {
        Err(unavailable("configure"))
    }
    pub fn start(&mut self) -> Result<()> {
        Err(unavailable("start"))
    }
    pub fn flush(&mut self) -> Result<()> {
        Err(unavailable("flush"))
    }
    pub fn stop(&mut self) -> Result<()> {
        Err(unavailable("stop"))
    }
    pub fn output_format(&mut self) -> Result<Format> {
        Err(unavailable("getOutputFormat"))
    }
    pub fn component_name(&self) -> Option<String> {
        None
    }
    pub fn dequeue_input_buffer(&mut self, _timeout_us: i64) -> Result<Option<InputBuffer<'_>>> {
        Err(unavailable("dequeueInputBuffer"))
    }
    pub fn dequeue_output_buffer(&mut self, _timeout_us: i64) -> Result<OutputEvent<'_>> {
        Err(unavailable("dequeueOutputBuffer"))
    }
}

impl Drop for Codec {
    fn drop(&mut self) {}
}

/// Inert host stand-in for an NDK input buffer guard.
pub struct InputBuffer<'a> {
    _codec_borrow: PhantomData<&'a mut Codec>,
}

impl InputBuffer<'_> {
    pub const fn index(&self) -> usize {
        0
    }
    pub const fn capacity(&self) -> usize {
        0
    }
    pub fn copy_from_slice(&mut self, _offset: usize, _source: &[u8]) -> Result<()> {
        Err(unavailable("InputBuffer::copy_from_slice"))
    }
    pub fn queue(self, _size: usize, _presentation_time_us: u64, _flags: u32) -> Result<()> {
        Err(unavailable("queueInputBuffer"))
    }
    pub fn queue_data(self, _data: &[u8], _presentation_time_us: u64, _flags: u32) -> Result<()> {
        Err(unavailable("queueInputBuffer"))
    }
    pub fn cancel(self) -> Result<()> {
        Err(unavailable("queueInputBuffer"))
    }
}

impl Drop for InputBuffer<'_> {
    fn drop(&mut self) {}
}

pub enum OutputEvent<'a> {
    TryAgain,
    OutputFormatChanged,
    OutputBuffersChanged,
    Buffer(OutputBuffer<'a>),
}

/// Inert host stand-in for an NDK output buffer guard.
pub struct OutputBuffer<'a> {
    info: BufferInfo,
    _codec_borrow: PhantomData<&'a mut Codec>,
}

impl OutputBuffer<'_> {
    pub const fn index(&self) -> usize {
        0
    }
    pub const fn info(&self) -> BufferInfo {
        self.info
    }
    pub const fn presentation_time_us(&self) -> i64 {
        self.info.presentation_time_us()
    }
    pub const fn flags(&self) -> u32 {
        self.info.flags()
    }
    pub fn data(&self) -> &[u8] {
        &[]
    }
    pub fn release(self, _render: bool) -> Result<()> {
        Err(unavailable("releaseOutputBuffer"))
    }
}

impl Drop for OutputBuffer<'_> {
    fn drop(&mut self) {}
}
