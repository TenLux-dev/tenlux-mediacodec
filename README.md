# tenlux-mediacodec

Engine-agnostic Rust bindings and helpers for **synchronous Android MediaCodec decoding** over the NDK ByteBuffer API.

> **Status: alpha.** The pure Rust core is covered by host tests (46) and the Android target compiles, but this
> release has not yet been validated on a physical device. Pin an exact version and expect API changes.

> AV1 (`video/av01`, `av1C` CSD), Opus (`audio/opus`, `csd-0` = full `OpusHead`, `csd-1` = codec delay/pre-skip
> in ns, `csd-2` = seek pre-roll in ns) and VP8 (`video/x-vnd.on2.vp8`, lazy from the first keyframe like VP9) work
> through MediaCodec when the platform has a decoder;
> `decoder_is_available` is the availability gate and host stubs return clear `NotImplemented` errors (the FFmpeg
> fallback stays engine-side, not in this crate).

The crate is self-contained: it does not depend on Ladybird, `libmedia_rust`, `libgfx_rust`, `ak`, or any other media
engine. On Android its only external dependency is [`ndk-sys`](https://crates.io/crates/ndk-sys) with the `media`
feature. On other targets the same public API compiles, codec constructors return
`ErrorCategory::NotImplemented`, and all parsers/converters remain usable and tested.

## What it does

- **Video decoding** — H.264 (Baseline/Main/Extended/High, 8-bit 4:2:0), H.265 (Main, 8-bit 4:2:0), VP8 (8-bit
  4:2:0, no CSD, configured lazily from the first keyframe header including its coded width/height), VP9 (profile 0,
  8-bit 4:2:0, configured lazily from the first keyframe), and AV1 (8-bit 4:2:0 via an `av1C` configuration record;
  the first frame's output format supplies the picture size).
- **Video configuration** — parses AVCDecoderConfigurationRecord / HEVCDecoderConfigurationRecord (and Annex-B
  parameter-set fallbacks), builds Annex-B CSD buffers for `MediaFormat`, reads VP8 keyframe dimensions and VP9
  keyframe headers including superframes, parses `av1C`, and splits access units into NAL units for decoders that
  require it (such as some MediaTek parts).
- **Video output** — normalizes planar I420 and semi-planar NV12-like output (including Qualcomm, MediaTek and TI
  vendor color-format aliases) into owned packed planar I420, honoring stride, slice height and crop. Every returned
  frame owns its bytes; no NDK buffer guard can escape the decoder.
- **AAC decoding** — `audio/mp4a-latm` with an AudioSpecificConfig, covering AAC-LC, HE-AAC (SBR) and HE-AAC v2
  (PS) to the extent the platform codec supports them. Requests float PCM first and retries with a fresh 16-bit
  codec if the request is refused. The actual output encoding is always read back from the codec (some MediaTek
  decoders silently emit 16-bit and omit `pcm-encoding`).
- **Opus decoding** — `OpusDecoder` drives `audio/opus` with raw Opus packets and all three codec-specific buffers
  required by Android's MediaCodec "Codec-specific Data" table for Opus:
  `csd-0` = the complete raw `OpusHead` packet;
  `csd-1` = pre-skip/codec delay in nanoseconds, unsigned 64-bit native-order, computed as
  `pre_skip * 1_000_000_000 / 48000` (the same formula as AOSP `MyOpusExtractor::verifyOpusHeader`; it overrides the
  pre-skip in the identification header);
  `csd-2` = seek pre-roll in nanoseconds, unsigned 64-bit native-order (80 ms = 80,000,000 ns, matching AOSP
  `OggExtractor.cpp`'s `kOpusSeekPreRollUs = 80000` and RFC 7845).
  AOSP's `C2SoftOpusDec` consumes these three buffers as codec-config input, converts `csd-1` to `mCodecDelay` and
  sets `mSamplesToDiscard = mCodecDelay`, so it discards the codec delay/pre-skip itself: do **not** drop `pre_skip`
  samples a second time after `drain`. This crate performs no additional pre-skip trimming. (With only `csd-0`, the
  same decoder misreads the first two real packets as delay/pre-roll values.) The header parser handles mapping
  family 0 (mono/stereo, no table) and mapping family 1 (stream count, coupled count and channel mapping table,
  including silent `255` entries); the same bytes are kept verbatim in `csd-0`. `sample-rate` is always 48000 (the
  OpusHead input rate is informational), `channel-count` comes from the header. Mapping families above 1 and
  OpusHead versions other than 1 return `NotImplemented`. The decoder shares AAC's owned planar-f32 PCM pipeline and
  float-to-16-bit fallback.
- **PCM output** — converts interleaved 16-bit or float PCM to owned planar `f32` blocks with presentation
  timestamps. Partial sample frames are preserved across buffers. The buffer is a front-consumed `VecDeque<u8>`,
  not a `Vec` shifted with `Vec::drain(..offset)` in the hot path.
- **RAII and status handling** — `Format`, `Codec`, input/output buffer guards and high-level decoders release their
  NDK resources on drop. Explicit `queue`, `release`, `flush`, `stop` and `release()` calls return the NDK status
  instead of silently discarding it.
- **Mid-stream reconfiguration** — `VideoDecoder::reconfigure` accepts a new H.264/H.265 configuration record;
  `queue_frame` also detects a complete in-band SPS/PPS (VPS/SPS/PPS for H.265) whose decoding-relevant
  configuration changed and transparently rebuilds the codec before queueing that keyframe. `AacDecoder::reconfigure`
  rebuilds the AAC codec for a new AudioSpecificConfig; `OpusDecoder::reconfigure` does the same for a new OpusHead.
  Old frames/PCM/timestamps from the old configuration are discarded, and the old codec is stopped/deleted by RAII.
  The in-band video path and AAC/Opus reconfiguration are no-ops for an identical configuration; an explicit
  `VideoDecoder::reconfigure` always rebuilds, like the original backend.

## What it does not do

- No encoders, no Surface/`ImageReader`/zero-copy rendering, no async callback mode.
- No DRM, `MediaDrm`, CryptoInfo or secure buffers.
- No MP3, Vorbis, FLAC or other audio codecs beyond AAC and Opus. AAC input is a raw access unit plus an
  AudioSpecificConfig (ADTS framing is not parsed here). Opus input is raw Opus packets plus the raw `OpusHead`
  packet: Ogg/WebM demuxing is not part of this crate, ISOBMFF `dOps` (a different layout) must be converted to
  `OpusHead` by the caller, and mapping families above 1 are rejected with `NotImplemented`. The codec delay is
  signalled through `csd-1` as the Android table requires; decoders that ignore `csd-1` (or use a different pre-skip
  convention) are not compensated by this crate.
- No 10-bit, 4:2:2 or 4:4:4 video, and no RGB output. AV1 support is the 8-bit 4:2:0 `av1C` parser/CSD builder plus
  the lazy-size decode path only; 10-bit AV1 is rejected with `NotImplemented`. H.265 Main 10 and other unsupported
  profiles are rejected with `NotImplemented`.
- No H.265 enhancement layers / Dolby Vision, and no HDR mastering/display metadata or HDR10+ extraction.
- H.264, H.265 and VP9 CICP is extracted from the bitstream (for H.265 the VUI colour description is parsed past
  scaling lists, PCM, short-term reference picture sets and long-term reference pictures). HDR mastering/CTA/SEI
  metadata is still not extracted by this crate; container colour metadata stays the caller's responsibility.
- VP8 support is the CSD-less lazy path (keyframe header gives width/height); no VP8-specific extensions beyond what
  MediaCodec decodes from the bitstream are handled here.
- Alpha simplifications: video output has no reference-only intent tracking and no frame pool (each frame allocates
  its own I420 `Vec`). Missing platform decoders are probed on each call, while successful probes are cached.
- Not tested on a device in this change (host tests and the aarch64 Android compile check only). Vendor decoder
  quirks beyond those inherited from Ladybird's reviewed implementation may still surface; in particular the
  VP8/AV1 lazy paths and Opus `OpusHead`/three-buffer CSD/decode loop have no physical-device validation yet.

## Supported platform

- Android, NDK MediaCodec synchronous ByteBuffer API. The original backend targets Android API 30+; this crate uses
  the same NDK surface (`pcm-encoding` from API 28, `AMediaCodec_getName` from API 28). Other targets build but
  cannot construct a codec.
- Rust 1.88 or newer (edition 2024; the parsers use `is_multiple_of` and `as_chunks`).
- On Android the dependency is `ndk-sys = { version = "0.5.0", features = ["media"] }`, which links `libmediandk`.

## Build and test

From this directory:

```sh
# Host: 46 tests (32 from 0.1.0 + 6 av1C/OpusHead + 7 VP8/Opus alpha.2 tests + 1 Opus CSD test), clippy clean.
cargo check --all-targets
cargo test --lib
cargo clippy --lib -- -D warnings

# Android cross-check (no device needed; set NDK paths for your machine).
export ANDROID_HOME=/root/android-sdk
export ANDROID_NDK_HOME=/root/android-sdk/ndk/29.0.13599879
cargo check --lib --target aarch64-linux-android
```

The crate version is defined in `Cargo.toml`.

The browser workspace excludes this directory, so Cargo treats it as a standalone package even though it lives inside
the Ladybird source tree. Ladybird depends on it through a path dependency; the exclude is what prevents Cargo from
seeing two workspace roots.

## Example

A complete compilable example is in [`examples/android_sync_decode.rs`](examples/android_sync_decode.rs). It feeds
demuxer-provided bytes (the placeholders must be replaced with real avcC/AudioSpecificConfig and access units):

```rust
use tenlux_mediacodec::{AacDecoder, OpusDecoder, Result, VideoCodec, VideoDecoder};

fn decode_h264(avcc: &[u8], access_units: &[(i64, bool, Vec<u8>)]) -> Result<()> {
    // `avcc` is the AVCDecoderConfigurationRecord (the contents of the mp4 `avcC` box).
    let mut decoder = VideoDecoder::new(VideoCodec::H264, avcc)?;
    for (pts_us, keyframe, data) in access_units {
        decoder.queue_frame(data, *pts_us, *keyframe)?;
        // collect ready pictures; copying happens before drain returns
        for frame in decoder.drain()? {
            let _i420 = (frame.width(), frame.height(), frame.y_plane(), frame.u_plane(), frame.v_plane());
        }
    }
    decoder.signal_end_of_stream();
    let _tail = decoder.drain()?;
    decoder.flush()?; // NDK status is returned, not swallowed
    decoder.release()
}

fn decode_aac(asc: &[u8], access_units: &[(i64, Vec<u8>)]) -> Result<()> {
    let mut decoder = AacDecoder::new(48_000, 2, asc)?;
    for (pts_us, data) in access_units {
        decoder.queue(data, *pts_us)?;
        for block in decoder.drain()? {
            let _planar: &[Vec<f32>] = block.channels();
        }
    }
    decoder.signal_end_of_stream();
    let _last = decoder.drain()?;
    decoder.release()
}

fn decode_opus(opus_head: &[u8], packets: &[(i64, Vec<u8>)]) -> Result<()> {
    // `opus_head` is the raw OpusHead packet (Ogg `OpusHead` / Matroska CodecPrivate), not the ISOBMFF `dOps` box.
    let mut decoder = OpusDecoder::new(opus_head)?;
    for (pts_us, packet) in packets {
        decoder.queue(packet, *pts_us)?;
        for block in decoder.drain()? {
            let _planar: &[Vec<f32>] = block.channels();
        }
    }
    decoder.signal_end_of_stream();
    let _last = decoder.drain()?;
    decoder.release()
}
```

Opaque guards also implement cancel-on-drop: if a dequeued input buffer is dropped without queueing it (including when
the input does not fit its capacity), the slot is returned to MediaCodec empty.

## Design notes from the review

1. **Small input buffer.** `InputBuffer::queue_data` checks capacity before copying and returns `NotImplemented` if
   the access unit is too large. The guard is then dropped and its `Drop` queues the slot back empty, matching the
   audio path and fixing the video path's leaked/recycled-too-late slot.
2. **Flush status.** `VideoDecoder::flush`, `AacDecoder::flush`, `OpusDecoder::flush` and the raw `Codec::flush`
   return `Result<(), _>`. No `let _ = codec.flush()` remains.
3. **Availability cache.** Only successful `createDecoderByType` probes are cached. A `false` answer is never stored,
   so a codec installed or enabled later in the process can be discovered. `clear_decoder_availability_cache()`
   drops positive entries too.
4. **Synchronous decode invariant.** The high-level decoders never expose an NDK buffer borrow. `drain` and
   `take_frame` return owned `DecodedVideoFrame`/`PcmBlock` values only after the output buffer has been copied and
   released. `Codec` checks lifecycle states (`Created -> Configured -> Running -> Stopped`) on lifecycle calls.
5. **PCM hot path.** `PcmBuffer` consumes from the front of a `VecDeque<u8>`; it never calls `Vec::drain(..offset)`.
   The regression test feeds thousands of one-frame blocks and checks FIFO values and that consumed bytes do not
   accumulate.

## Architecture and integration

The publishable core in this crate is the single implementation used by Ladybird. The browser workspace excludes
this directory and `Libraries/LibMediaCodecs/Rust/Cargo.toml` depends on it through a path dependency (the exclude
is what prevents Cargo from seeing two workspace roots). In `libmediadecoders_rust`:

- `mediacodec/{video_decoder,audio_decoder}.rs` are thin adapters over `tenlux_mediacodec::{VideoDecoder,AacDecoder}`;
- `mediacodec/{audio_pcm,video_config,video_pixels,ffi}.rs` were removed and are re-exported from this crate;
- the adapters keep Ladybird's `VideoFramePool`, `VideoBitstreamMetadataTracker`, codec capability checks,
  `DecodeIntent::Reference`, channel-map/`AudioBlock` bridging, blacklist/fallback and lifecycle policies;
- `fault_injection.rs` stays in the adapter so debug-only fallback tests keep their hooks.

The crate's `DecodedVideoFrame` owns packed I420 bytes and `PcmBlock` owns planar f32 samples; the Ladybird adapter
copies them into the existing frame pool and `AudioBlock`. Device-level validation of the integrated backends is still
needed before a stable release.

## Name, authorship and license

The crate is named **`tenlux-mediacodec`** — the TenLux brand, with `mediacodec` stating the platform API rather than
claiming to be a general-purpose decoder framework. It is not affiliated with Google or the Android Open Source
Project. It is an independent TenLux project that grew out of TenLux's Android port of the Ladybird engine: it is
not an official Ladybird project and is not affiliated with or endorsed by the Ladybird Browser Initiative.

Copyright (c) 2026 TenLux. Portions are derived from the Ladybird MediaCodec backend and its codec parsers; the
original Ladybird copyright notices are retained in those files. Licensed under **BSD-2-Clause**; see [LICENSE](LICENSE).
