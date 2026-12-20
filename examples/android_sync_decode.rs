// Copyright (c) 2026-present, TenLux.
// SPDX-License-Identifier: BSD-2-Clause

//! Skeleton of a synchronous MediaCodec decode loop.
//!
//! Run on an Android host (or cross-check with `cargo check --target aarch64-linux-android --examples`). The byte
//! arrays below are placeholders: feed a real AVCDecoderConfigurationRecord/AudioSpecificConfig and real coded access
//! units obtained from your demuxer. On a desktop this example only prints an explanation.

#[cfg(target_os = "android")]
fn main() -> tenlux_mediacodec::Result<()> {
    use tenlux_mediacodec::{AacDecoder, VideoCodec, VideoDecoder};

    // Replace with the contents of the mp4 `avcC` box (AVCDecoderConfigurationRecord).
    let avcc = sample_avcc();
    let mut video = VideoDecoder::new(VideoCodec::H264, avcc)?;

    // A demuxer would yield (presentation timestamp in microseconds, keyframe flag, AVCC-format access unit).
    // Here we use a tiny placeholder access unit; it is not meant to decode as a real picture.
    let placeholder_access_unit = [0u8; 4];
    video.queue_frame(&placeholder_access_unit, 0, true)?;
    for frame in video.drain()? {
        println!(
            "video frame {}x{} pts={} us, {} I420 bytes",
            frame.width(),
            frame.height(),
            frame.pts_us(),
            frame.data().len()
        );
    }

    video.signal_end_of_stream();
    let _tail_frames = video.drain()?;
    video.flush()?; // returns the NDK status
    video.release()?;

    // AudioSpecificConfig: AAC-LC, 48 kHz, stereo (replace with the stream's real ASC).
    let asc = [0x11, 0x90];
    let mut aac = AacDecoder::new(48_000, 2, &asc)?;
    aac.queue(&placeholder_access_unit, 0)?;
    for block in aac.drain()? {
        println!(
            "audio block {} frames at {} Hz, pts={} us, channels={:?}",
            block.frame_count(),
            block.sample_rate(),
            block.timestamp_us(),
            block.channels().iter().map(Vec::len).collect::<Vec<_>>()
        );
    }
    aac.signal_end_of_stream();
    let _tail_blocks = aac.drain()?;
    aac.release()?;
    Ok(())
}

#[cfg(target_os = "android")]
fn sample_avcc() -> &'static [u8] {
    // A real baseline-profile 1920x1080 AVCDecoderConfigurationRecord, useful only for configuring the decoder.
    // A real application must supply the record from the stream's container instead.
    &[
        0x01, 0x42, 0xc0, 0x28, 0xff, 0xe1, 0x00, 0x1a, 0x67, 0x42, 0xc0, 0x28, 0xd9, 0x00, 0x78, 0x02, 0x27, 0xe5,
        0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x60, 0xc9, 0x20, 0x01, 0x00,
        0x05, 0x68, 0xcb, 0x83, 0xcb, 0x20,
    ]
}

#[cfg(not(target_os = "android"))]
fn main() {
    eprintln!(
        "tenlux-mediacodec is Android-only at runtime; build this example for aarch64-linux-android and run it on a device"
    );
}
