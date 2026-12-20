/*
 * Copyright (c) 2026-present, TenLux.
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

// The browser's ancestor clippy.toml dislikes std::slice::from_raw_parts, but this crate must not depend on AK.
// Both uses below are guarded by an explicit zero-length early return and a non-null pointer check.
#![allow(clippy::disallowed_methods)]

use crate::error::{ErrorCategory, MediaCodecError, Result};
use ndk_sys::{
    AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG, AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM, AMEDIACODEC_BUFFER_FLAG_PARTIAL_FRAME,
    AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED, AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED, AMEDIACODEC_INFO_TRY_AGAIN_LATER,
    AMediaCodec, AMediaCodecBufferInfo, AMediaFormat,
};
use std::ffi::{CStr, CString, c_char, c_void};
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::{NonNull, null, null_mut};

pub const BUFFER_FLAG_KEY_FRAME: u32 = 1;
pub const BUFFER_FLAG_CODEC_CONFIG: u32 = AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG as u32;
pub const BUFFER_FLAG_END_OF_STREAM: u32 = AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM as u32;
pub const BUFFER_FLAG_PARTIAL_FRAME: u32 = AMEDIACODEC_BUFFER_FLAG_PARTIAL_FRAME as u32;

const MEDIA_FORMAT_KEY_MIME: &str = "mime";

fn category_for_status(operation: &'static str, status: i32) -> ErrorCategory {
    if operation == "configure" {
        return ErrorCategory::Invalid;
    }
    if matches!(operation, "start" | "queueInputBuffer" | "flush" | "stop") {
        return ErrorCategory::Unknown;
    }
    if status == ndk_sys::media_status_t::AMEDIA_ERROR_END_OF_STREAM.0 {
        return ErrorCategory::EndOfStream;
    }
    if status == ndk_sys::media_status_t::AMEDIA_ERROR_WOULD_BLOCK.0 {
        return ErrorCategory::TryAgain;
    }
    if status == ndk_sys::media_status_t::AMEDIA_ERROR_UNSUPPORTED.0 {
        return ErrorCategory::NotImplemented;
    }
    if status == ndk_sys::media_status_t::AMEDIA_ERROR_MALFORMED.0 {
        return ErrorCategory::Corrupted;
    }
    if status == ndk_sys::media_status_t::AMEDIA_ERROR_INVALID_PARAMETER.0 {
        return ErrorCategory::Invalid;
    }
    if status == ndk_sys::media_status_t::AMEDIACODEC_ERROR_INSUFFICIENT_RESOURCE.0 {
        return ErrorCategory::Memory;
    }
    ErrorCategory::Unknown
}

fn from_status(operation: &'static str, status: i32) -> MediaCodecError {
    MediaCodecError::new(category_for_status(operation, status), operation, status)
}

fn check_status(operation: &'static str, status: ndk_sys::media_status_t) -> Result<()> {
    if status.0 == ndk_sys::media_status_t::AMEDIA_OK.0 {
        Ok(())
    } else {
        Err(from_status(operation, status.0))
    }
}

fn cstring(value: &str) -> Result<CString> {
    CString::new(value).map_err(|_| MediaCodecError::new(ErrorCategory::Invalid, "format", 0))
}

/// An owned `AMediaFormat`, deleted on drop.
pub struct Format {
    ptr: NonNull<AMediaFormat>,
}

impl Format {
    pub fn new() -> Result<Self> {
        // SAFETY: AMediaFormat_new returns a new reference or null on allocation failure.
        let ptr = unsafe { ndk_sys::AMediaFormat_new() };
        NonNull::new(ptr)
            .map(|ptr| Self { ptr })
            .ok_or_else(|| MediaCodecError::new(ErrorCategory::Memory, "AMediaFormat_new", 0))
    }

    fn from_owned(ptr: NonNull<AMediaFormat>) -> Self {
        Self { ptr }
    }

    pub fn set_i32(&mut self, key: &str, value: i32) {
        if let Ok(key) = cstring(key) {
            // SAFETY: The format is alive and the key is NUL-terminated.
            unsafe { ndk_sys::AMediaFormat_setInt32(self.ptr.as_ptr(), key.as_ptr(), value) };
        }
    }

    pub fn set_i64(&mut self, key: &str, value: i64) {
        if let Ok(key) = cstring(key) {
            // SAFETY: The format is alive and the key is NUL-terminated.
            unsafe { ndk_sys::AMediaFormat_setInt64(self.ptr.as_ptr(), key.as_ptr(), value) };
        }
    }

    pub fn get_i32(&self, key: &str) -> Option<i32> {
        let key = cstring(key).ok()?;
        let mut value = 0i32;
        // SAFETY: The format is alive, key is valid, and value is a local out pointer.
        let found = unsafe { ndk_sys::AMediaFormat_getInt32(self.ptr.as_ptr(), key.as_ptr(), &raw mut value) };
        found.then_some(value)
    }

    pub fn get_i64(&self, key: &str) -> Option<i64> {
        let key = cstring(key).ok()?;
        let mut value = 0i64;
        // SAFETY: The format is alive, key is valid, and value is a local out pointer.
        let found = unsafe { ndk_sys::AMediaFormat_getInt64(self.ptr.as_ptr(), key.as_ptr(), &raw mut value) };
        found.then_some(value)
    }

    pub fn set_string(&mut self, key: &str, value: &str) -> Result<()> {
        let key = cstring(key)?;
        let value = cstring(value)?;
        // SAFETY: The format is alive and both strings are NUL-terminated.
        unsafe { ndk_sys::AMediaFormat_setString(self.ptr.as_ptr(), key.as_ptr(), value.as_ptr()) };
        Ok(())
    }

    pub fn get_string(&self, key: &str) -> Option<String> {
        let key = cstring(key).ok()?;
        let mut value: *const c_char = null();
        // SAFETY: The format is alive, key is valid, and value is a local out pointer.
        let found = unsafe { ndk_sys::AMediaFormat_getString(self.ptr.as_ptr(), key.as_ptr(), &raw mut value) };
        if !found || value.is_null() {
            return None;
        }
        // SAFETY: NDK returned a NUL-terminated string borrowed from the format for the duration of this call.
        Some(unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned())
    }

    /// Copies a byte buffer out of the format, because the NDK's pointer is valid only until the format changes.
    pub fn get_buffer(&self, key: &str) -> Option<Vec<u8>> {
        let key = cstring(key).ok()?;
        let mut data: *mut c_void = null_mut();
        let mut size = 0usize;
        // SAFETY: The format is alive, key is valid, and both out pointers are local.
        let found =
            unsafe { ndk_sys::AMediaFormat_getBuffer(self.ptr.as_ptr(), key.as_ptr(), &raw mut data, &raw mut size) };
        if !found {
            return None;
        }
        if size == 0 {
            return Some(Vec::new());
        }
        if data.is_null() {
            return None;
        }
        // SAFETY: NDK reported `size` readable bytes at `data`, valid for this call.
        Some(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) }.to_vec())
    }

    /// Sets a byte buffer value; NDK copies the bytes into the format.
    pub fn set_buffer(&mut self, key: &str, data: &[u8]) {
        if let Ok(key) = cstring(key) {
            // SAFETY: The format is alive and NDK copies `data.len()` bytes from the non-null slice pointer.
            unsafe {
                ndk_sys::AMediaFormat_setBuffer(
                    self.ptr.as_ptr(),
                    key.as_ptr(),
                    data.as_ptr().cast::<c_void>(),
                    data.len(),
                );
            }
        }
    }

    pub fn set_mime(&mut self, mime: &str) -> Result<()> {
        self.set_string(MEDIA_FORMAT_KEY_MIME, mime)
    }

    pub fn mime(&self) -> Option<String> {
        self.get_string(MEDIA_FORMAT_KEY_MIME)
    }

    pub fn set_csd(&mut self, index: usize, data: &[u8]) -> Result<()> {
        let key = match index {
            0 => "csd-0",
            1 => "csd-1",
            2 => "csd-2",
            _ => return Err(MediaCodecError::new(ErrorCategory::Invalid, "set_csd", 0)),
        };
        self.set_buffer(key, data);
        Ok(())
    }

    pub fn csd(&self, index: usize) -> Option<Vec<u8>> {
        match index {
            0 => self.get_buffer("csd-0"),
            1 => self.get_buffer("csd-1"),
            2 => self.get_buffer("csd-2"),
            _ => None,
        }
    }

    pub fn to_string_lossy(&self) -> String {
        // SAFETY: The format is alive; AMediaFormat_toString borrows a string owned by it.
        let value = unsafe { ndk_sys::AMediaFormat_toString(self.ptr.as_ptr()) };
        if value.is_null() {
            return String::new();
        }
        // SAFETY: NDK returned a NUL-terminated string.
        unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned()
    }
}

impl fmt::Debug for Format {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_string_lossy())
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: This owns the only reference to the format.
        let status = unsafe { ndk_sys::AMediaFormat_delete(self.ptr.as_ptr()) };
        if status.0 != ndk_sys::media_status_t::AMEDIA_OK.0 {
            eprintln!("tenlux-mediacodec: AMediaFormat_delete failed with status {}", status.0);
        }
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodecState {
    Created,
    Configured,
    Running,
    Stopped,
}

/// Owns an `AMediaCodec` and deletes it on drop, stopping it first when needed.
///
/// The state changes are checked on every lifecycle call. The high-level decoders in this crate only expose a
/// configured, running session, so no caller can observe a half-configured codec.
pub struct Codec {
    ptr: NonNull<AMediaCodec>,
    state: CodecState,
}

// SAFETY: NDK allows one thread at a time to use the opaque codec handle. Moving its single owner to the decoder
// thread is sound; sharing between threads is not, so Codec deliberately does not implement Sync.
unsafe impl Send for Codec {}

impl Codec {
    pub fn create_decoder(mime: &str) -> Result<Self> {
        let mime =
            CString::new(mime).map_err(|_| MediaCodecError::new(ErrorCategory::Invalid, "createDecoderByType", 0))?;
        // SAFETY: The MIME string is NUL-terminated.
        let ptr = unsafe { ndk_sys::AMediaCodec_createDecoderByType(mime.as_ptr()) };
        NonNull::new(ptr)
            .map(|ptr| Self {
                ptr,
                state: CodecState::Created,
            })
            .ok_or_else(|| MediaCodecError::new(ErrorCategory::NotImplemented, "createDecoderByType", 0))
    }

    fn require_state(&self, expected: CodecState, operation: &'static str) -> Result<()> {
        if self.state == expected {
            Ok(())
        } else {
            Err(MediaCodecError::new(ErrorCategory::Invalid, operation, 0))
        }
    }

    pub fn configure(&mut self, format: &Format) -> Result<()> {
        self.require_state(CodecState::Created, "configure")?;
        // SAFETY: Both handles are alive; this synchronous ByteBuffer path has no Surface or crypto.
        let status = unsafe {
            ndk_sys::AMediaCodec_configure(self.ptr.as_ptr(), format.ptr.as_ptr(), null_mut(), null_mut(), 0)
        };
        check_status("configure", status)?;
        self.state = CodecState::Configured;
        Ok(())
    }

    pub fn start(&mut self) -> Result<()> {
        self.require_state(CodecState::Configured, "start")?;
        // SAFETY: The codec is alive and configured.
        let status = unsafe { ndk_sys::AMediaCodec_start(self.ptr.as_ptr()) };
        check_status("start", status)?;
        self.state = CodecState::Running;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.require_state(CodecState::Running, "flush")?;
        // SAFETY: The codec is alive and running.
        let status = unsafe { ndk_sys::AMediaCodec_flush(self.ptr.as_ptr()) };
        check_status("flush", status)
    }

    pub fn stop(&mut self) -> Result<()> {
        if self.state == CodecState::Stopped {
            return Ok(());
        }
        self.require_state(CodecState::Running, "stop")?;
        // SAFETY: The codec is alive and running.
        let status = unsafe { ndk_sys::AMediaCodec_stop(self.ptr.as_ptr()) };
        check_status("stop", status)?;
        self.state = CodecState::Stopped;
        Ok(())
    }

    /// Returns the codec's current output format as a newly owned `Format`.
    pub fn output_format(&mut self) -> Result<Format> {
        // SAFETY: The codec is alive. NDK returns a new owned AMediaFormat reference or null.
        let ptr = unsafe { ndk_sys::AMediaCodec_getOutputFormat(self.ptr.as_ptr()) };
        NonNull::new(ptr)
            .map(Format::from_owned)
            .ok_or_else(|| MediaCodecError::new(ErrorCategory::Unknown, "getOutputFormat", 0))
    }

    /// The selected vendor component name when the platform exposes it (API 28+).
    pub fn component_name(&self) -> Option<String> {
        let mut name: *mut c_char = null_mut();
        // SAFETY: The codec is alive and name is a local out pointer.
        let status = unsafe { ndk_sys::AMediaCodec_getName(self.ptr.as_ptr(), &raw mut name) };
        if status.0 != ndk_sys::media_status_t::AMEDIA_OK.0 || name.is_null() {
            return None;
        }
        // SAFETY: NDK returned a NUL-terminated name owned by us until releaseName.
        let result = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
        // SAFETY: The pointer came from AMediaCodec_getName and is released exactly once.
        unsafe { ndk_sys::AMediaCodec_releaseName(self.ptr.as_ptr(), name) };
        Some(result)
    }

    /// Dequeues an input buffer index, waiting up to `timeout_us` (`-1` waits forever).
    pub fn dequeue_input_buffer(&mut self, timeout_us: i64) -> Result<Option<InputBuffer<'_>>> {
        self.require_state(CodecState::Running, "dequeueInputBuffer")?;
        // SAFETY: The codec is alive and running.
        let index = unsafe { ndk_sys::AMediaCodec_dequeueInputBuffer(self.ptr.as_ptr(), timeout_us) };
        if index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
            return Ok(None);
        }
        if index < 0 {
            return Err(from_status("dequeueInputBuffer", index as i32));
        }
        let index = index as usize;
        let mut capacity = 0usize;
        // SAFETY: The index came from the codec and capacity is a local out pointer.
        let data = unsafe { ndk_sys::AMediaCodec_getInputBuffer(self.ptr.as_ptr(), index, &raw mut capacity) };
        if data.is_null() {
            // Return the slot as an empty buffer so the codec does not lose track of it.
            // SAFETY: The index is owned by us and releasing it empty returns the slot.
            let _ = unsafe { ndk_sys::AMediaCodec_queueInputBuffer(self.ptr.as_ptr(), index, 0, 0, 0, 0) };
            return Err(MediaCodecError::new(ErrorCategory::Unknown, "getInputBuffer", 0));
        }
        Ok(Some(InputBuffer {
            codec: self.ptr.as_ptr(),
            index,
            data,
            capacity,
            queued: false,
            codec_borrow: PhantomData,
        }))
    }

    fn release_output_buffer(&mut self, index: usize, render: bool) -> Result<()> {
        // SAFETY: The index came from dequeueOutputBuffer on this codec and has not been released yet.
        let status = unsafe { ndk_sys::AMediaCodec_releaseOutputBuffer(self.ptr.as_ptr(), index, render) };
        check_status("releaseOutputBuffer", status)
    }

    /// Dequeues the next output event, waiting up to `timeout_us` (`-1` waits forever).
    pub fn dequeue_output_buffer(&mut self, timeout_us: i64) -> Result<OutputEvent<'_>> {
        self.require_state(CodecState::Running, "dequeueOutputBuffer")?;
        let mut raw_info = MaybeUninit::<AMediaCodecBufferInfo>::uninit();
        // SAFETY: The codec is alive and raw_info is a valid out pointer.
        let index =
            unsafe { ndk_sys::AMediaCodec_dequeueOutputBuffer(self.ptr.as_ptr(), raw_info.as_mut_ptr(), timeout_us) };
        if index == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
            return Ok(OutputEvent::TryAgain);
        }
        if index == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
            return Ok(OutputEvent::OutputFormatChanged);
        }
        if index == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize {
            return Ok(OutputEvent::OutputBuffersChanged);
        }
        if index < 0 {
            return Err(from_status("dequeueOutputBuffer", index as i32));
        }
        let index = index as usize;
        // SAFETY: NDK initialized raw_info because it returned a buffer index.
        let info = unsafe { raw_info.assume_init() };
        let mut data_capacity = 0usize;
        // SAFETY: The index came from dequeueOutputBuffer and data_capacity is a local out pointer.
        let data = unsafe { ndk_sys::AMediaCodec_getOutputBuffer(self.ptr.as_ptr(), index, &raw mut data_capacity) };
        let offset = usize::try_from(info.offset);
        let size = usize::try_from(info.size);
        let valid_bounds = match (offset, size) {
            (Ok(offset), Ok(size)) => {
                offset <= data_capacity && offset.checked_add(size).is_some_and(|end| end <= data_capacity)
            }
            _ => false,
        };
        if !valid_bounds || (data.is_null() && info.size != 0) {
            // Always return the slot before reporting unusable metadata.
            let _ = self.release_output_buffer(index, false);
            eprintln!(
                "tenlux-mediacodec: getOutputBuffer returned an invalid buffer (capacity {data_capacity}, offset {}, size {})",
                info.offset, info.size
            );
            return Err(MediaCodecError::new(ErrorCategory::Corrupted, "getOutputBuffer", 0));
        }
        let (Ok(offset), Ok(size)) = (offset, size) else {
            unreachable!("validated above");
        };
        let data = if size == 0 {
            null()
        } else {
            // SAFETY: offset + size was checked against the buffer capacity.
            unsafe { data.add(offset) }
        };
        Ok(OutputEvent::Buffer(OutputBuffer {
            codec: self,
            index,
            info: BufferInfo {
                offset: info.offset,
                size: info.size,
                presentation_time_us: info.presentationTimeUs,
                flags: info.flags,
            },
            data,
            data_size: size,
            released: false,
        }))
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        if self.state == CodecState::Running {
            // SAFETY: The codec is alive and running; stop is required before delete.
            let status = unsafe { ndk_sys::AMediaCodec_stop(self.ptr.as_ptr()) };
            if status.0 != ndk_sys::media_status_t::AMEDIA_OK.0 {
                eprintln!(
                    "tenlux-mediacodec: AMediaCodec_stop during drop failed with status {}",
                    status.0
                );
            }
        }
        // SAFETY: This owns the only reference to the codec.
        let status = unsafe { ndk_sys::AMediaCodec_delete(self.ptr.as_ptr()) };
        if status.0 != ndk_sys::media_status_t::AMEDIA_OK.0 {
            eprintln!("tenlux-mediacodec: AMediaCodec_delete failed with status {}", status.0);
        }
    }
}

/// A dequeued input buffer. Dropping it without queueing returns the empty slot to the codec, so an early error
/// (including "input does not fit the buffer") never leaks the slot.
pub struct InputBuffer<'a> {
    codec: *mut AMediaCodec,
    index: usize,
    data: *mut u8,
    capacity: usize,
    queued: bool,
    codec_borrow: PhantomData<&'a mut Codec>,
}

impl InputBuffer<'_> {
    pub const fn index(&self) -> usize {
        self.index
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn copy_from_slice(&mut self, offset: usize, source: &[u8]) -> Result<()> {
        let Some(end) = offset.checked_add(source.len()) else {
            return Err(MediaCodecError::new(
                ErrorCategory::Corrupted,
                "InputBuffer::copy_from_slice",
                0,
            ));
        };
        if end > self.capacity {
            return Err(MediaCodecError::new(
                ErrorCategory::Corrupted,
                "InputBuffer::copy_from_slice",
                0,
            ));
        }
        if source.is_empty() {
            return Ok(());
        }
        // SAFETY: [offset, end) lies inside the codec's input buffer and source is a valid distinct slice.
        unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), self.data.add(offset), source.len()) };
        Ok(())
    }

    /// Queues `size` bytes from offset 0 and reports the NDK status.
    pub fn queue(mut self, size: usize, presentation_time_us: u64, flags: u32) -> Result<()> {
        if size > self.capacity {
            // `self` drops without `queued` set, so Drop returns the slot empty.
            return Err(MediaCodecError::new(ErrorCategory::Corrupted, "queueInputBuffer", 0));
        }
        // SAFETY: The index is valid and owned by us, and size was checked against capacity.
        let status = unsafe {
            ndk_sys::AMediaCodec_queueInputBuffer(self.codec, self.index, 0, size, presentation_time_us, flags)
        };
        let result = check_status("queueInputBuffer", status);
        if result.is_ok() {
            self.queued = true;
        }
        result
    }

    /// Copies `data` to the start of the buffer and queues it. If `data` is larger than the buffer, returns
    /// `NotImplemented` and the guard's Drop returns the empty slot (the input-leak fix from the review).
    pub fn queue_data(self, data: &[u8], presentation_time_us: u64, flags: u32) -> Result<()> {
        let mut buffer = self;
        if data.len() > buffer.capacity {
            return Err(MediaCodecError::new(
                ErrorCategory::NotImplemented,
                "queueInputBuffer",
                0,
            ));
        }
        buffer.copy_from_slice(0, data)?;
        buffer.queue(data.len(), presentation_time_us, flags)
    }

    /// Returns the buffer with zero length instead of queueing written bytes.
    pub fn cancel(mut self) -> Result<()> {
        self.queued = true;
        // SAFETY: The index is ours and an empty buffer releases the slot.
        let status = unsafe { ndk_sys::AMediaCodec_queueInputBuffer(self.codec, self.index, 0, 0, 0, 0) };
        check_status("queueInputBuffer", status)
    }
}

impl Drop for InputBuffer<'_> {
    fn drop(&mut self) {
        if !self.queued {
            // SAFETY: The index is still ours; returning an empty buffer prevents leaking an input slot.
            let _ = unsafe { ndk_sys::AMediaCodec_queueInputBuffer(self.codec, self.index, 0, 0, 0, 0) };
        }
    }
}

/// Result of dequeuing an output buffer.
pub enum OutputEvent<'a> {
    TryAgain,
    OutputFormatChanged,
    OutputBuffersChanged,
    Buffer(OutputBuffer<'a>),
}

/// A dequeued output buffer. Its bytes are valid only while this guard holds the codec and is unreleased.
pub struct OutputBuffer<'a> {
    codec: &'a mut Codec,
    index: usize,
    info: BufferInfo,
    data: *const u8,
    data_size: usize,
    released: bool,
}

impl OutputBuffer<'_> {
    pub const fn index(&self) -> usize {
        self.index
    }

    pub const fn info(&self) -> BufferInfo {
        self.info
    }

    pub const fn presentation_time_us(&self) -> i64 {
        self.info.presentation_time_us
    }

    pub const fn flags(&self) -> u32 {
        self.info.flags
    }

    /// Bytes with `offset` already applied. The slice borrows self, so no codec call can invalidate it meanwhile.
    pub fn data(&self) -> &[u8] {
        if self.data_size == 0 {
            return &[];
        }
        // SAFETY: dequeue validated offset + size against capacity, and data is non-null for nonzero size. The codec
        // cannot be called while self is borrowed.
        unsafe { std::slice::from_raw_parts(self.data, self.data_size) }
    }

    /// Explicit release; returns the NDK status. Drop releases with `render = false` as a fallback.
    pub fn release(mut self, render: bool) -> Result<()> {
        self.released = true;
        self.codec.release_output_buffer(self.index, render)
    }
}

impl Drop for OutputBuffer<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            if let Err(error) = self.codec.release_output_buffer(self.index, false) {
                eprintln!("tenlux-mediacodec: failed to release an output buffer: {error}");
            }
        }
    }
}
