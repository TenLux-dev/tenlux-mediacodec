# Changelog

## [0.2.0-alpha.2] — 2026-12-21

### Fixed
- **VP8 lazy decode path** — `VideoDecoder::new(VideoCodec::Vp8, ..)` now takes the same lazy path as VP9: no
  configuration record is parsed during construction; the first keyframe is parsed by
  `vp8_configuration_from_keyframe` (keyframe bit, `9d 01 2a` start code, 14-bit little-endian width/height) and only
  then creates the MediaCodec decoder. `queue_frame` submits VP8 access units whole with the keyframe flag,
  `reconfigure` rejects VP8/VP9 as not having an explicit configuration record, and `frame_nal_units`/
  `nal_unit_is_parameter_set` keep VP8 single-unit/no-parameter-set. Host tests cover the keyframe config,
  interframe/truncated/bad-start-code/zero-size/scaled rejections, and host lazy construction for both VP8 and VP9
  (`new` succeeds, valid keyframe fails only at NDK creation with `NotImplemented`, interframe gives
  `NeedsResubmission`, `reconfigure` gives `Invalid`).
- **Opus `csd-0`** — `opus_media_format` now writes the complete raw `OpusHead` packet into `csd-0` (19 bytes for
  mapping family 0, 21 + channel count for family 1, including the channel mapping table) as its documentation
  promised, instead of only the two `pre_skip` bytes. `sample-rate` is always 48000 (the `OpusHead` input rate is
  informational), `channel-count` comes from the header, and float `pcm-encoding` is optional.
  `opus_media_format_description` exposes the exact NDK-independent fields for host tests.
- **Opus mapping family 1** — `parse_opus_head` now parses the stream count, coupled count and channel mapping
  table, validates non-zero streams, coupled <= streams, streams + coupled == channel count, and mapping entries
  below streams + coupled or `255` (silent). Family 0 enforces mono/stereo; truncated tables are rejected; families
  above 1 still return `NotImplemented`. `OpusHead::csd()` returns the complete raw bytes used as `csd-0`.
- **High-level Opus decoder** — `OpusDecoder` (`new`, `from_head`, `queue`, `drain`, `signal_end_of_stream`,
  `flush`, `release`, `reconfigure`, `head`) reuses `AacDecoder`'s codec lifecycle, float-first PCM pipeline and
  reconfiguration semantics with `audio/opus` and the full `OpusHead` as `csd-0`. Host tests check the header is
  validated first and construction then fails only at the NDK boundary with `NotImplemented`.
- **Docs** — README no longer contradicts itself about Opus (only MP3/Vorbis/FLAC remain out of scope);
  supported codecs, test count and limitations match the code. CHANGELOG inline-code names lost in the
  `0.2.0-alpha.1` entry were restored from the code.

### Limits / not claimed
- No physical-device validation of VP8/Opus in this change: host tests and the `aarch64-linux-android` compile
  check only. Moto was not touched.
- Opus: raw `OpusHead` packet input only (Ogg `OpusHead` / Matroska-WebM `CodecPrivate`); ISOBMFF `dOps` has a
  different layout and is not parsed. Mapping families 0 and 1 only (version 1 only, 1..8 channels); family >1 is
  `NotImplemented`. No Ogg/WebM demuxing. Decoding is always 48 kHz. `pre_skip` samples are not trimmed by the
  crate; the caller discards the first `head.pre_skip` 48 kHz sample frames after the first drain.
- VP8: lazy keyframe-header path only (width/height are read from the first keyframe); no CSD; expects the
  8-bit 4:2:0 output that MediaCodec exposes as I420/NV12-like; device not tested.
- AV1: 8-bit 4:2:0 `av1C` parser/CSD builder and decode path only; width/height are unknown until the codec
  reports its output format; 10-bit AV1 is `NotImplemented`; device not tested.
- Host `cargo test --lib`: **45 passed** (was 38); `cargo clippy --lib -- -D warnings` clean;
  `cargo check --lib --target aarch64-linux-android` compiles. No test on a physical device.

## [0.2.0-alpha.1] — 2026-12-21

> Known issues in this published alpha: VP8 was declared lazy, but `VideoDecoder::new(VideoCodec::Vp8, ..)` fell
> through to `parse_video_configuration` and failed; `opus_media_format` wrote only `pre_skip` into `csd-0`; Opus
> had no high-level decoder and the family-1 channel table was ignored. Fixed in Unreleased above.

### Added
- **AV1 video decode path** — `MIME_AV1` / `VideoCodec::Av1`; `parse_av1_codec_configuration` parses an `av1C` box
  (AV1CodecConfigurationRecord: marker/version, profile/level/tier, bit depth, monochrome/chroma, initial
  presentation delay, version-1 `configOBUs` leb128). `av1_configuration_from_codec_configuration` builds a
  `VideoConfig` (width/height unknown until the first frame, like VP9) with the whole box as `csd-0` and
  configOBUs as `csd-1`. Host tests cover a valid 8-bit 4:2:0 profile-0/level-31 box, truncated/unmarked/version>1
  rejections, the leb128 roundtrip and the 10-bit `NotImplemented` case.
- **Opus audio decode path** — `MIME_OPUS`; `parse_opus_head` parses an `OpusHead` packet (magic, version,
  channels, pre-skip, input rate, output gain, mapping family) and `opus_media_format` builds the `MediaFormat`
  (`sample-rate`/`channel-count` from the header, optional float `pcm-encoding`; `csd-0` was supposed to be the raw
  `OpusHead`, but only the two `pre_skip` bytes were written — fixed in Unreleased). Host tests cover a valid 48 kHz
  stereo packet and truncated/bad-magic/family-2/version-0 rejections. Mapping family 1 was accepted, but its
  channel table was not parsed or wired into the CSD; family >1 returned `NotImplemented`; the gate was
  `decoder_is_available(MIME_OPUS)` plus a `NotImplemented` error message in `Codec::create_decoder` on host stubs.
- **VP8** — `VideoCodec::Vp8` / `MIME_VP8`: declared CSD-less lazy configuration like VP9, single-unit access-unit
  splitting, and the same enum/mime/`frame_nal_units` coverage in host tests. The lazy `VideoDecoder` path was not
  actually wired in this published alpha (fixed in Unreleased).
- Host `cargo test --lib` ran **38** tests (was 32); `cargo clippy --lib -- -D warnings` was clean;
  `cargo check --lib --target aarch64-linux-android` compiled.

### Changed
- `lib.rs` re-exports `OpusHead`, `parse_opus_head`, `opus_media_format`, `MIME_OPUS`, `MIME_VP8`, `MIME_AV1`,
  `MIME_AAC`; `video_config` exports `parse_av1_configuration`, `av1_configuration_from_codec_configuration`,
  `parse_av1_codec_configuration`, `Av1CodecConfiguration`.

### Not promised / unchanged
- H.264/H.265/VP9/AAC API and their host tests were untouched (38/38 pass; 6 new tests additive).
- No MP3/FLAC/Vorbis/Theora paths: AOSP does not ship those decoders, and the FFmpeg fallback stays out of this
  crate.
- Still alpha, still not validated on a physical device; still engine-agnostic with no Ladybird dependency.

## [0.1.0-alpha.1] — 2026-12-20

- Initial release: H.264/H.265/VP9 video (`VideoDecoder`) and AAC audio (`AacDecoder`) over the synchronous NDK
  ByteBuffer API; Annex-B CSD builders; VP9 keyframe-lazy config; vendor color-format I420 conversion; PCM timeline;
  positive-only decoder-availability cache; host-testable pure core.
