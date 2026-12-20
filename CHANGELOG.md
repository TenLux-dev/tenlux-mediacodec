# Changelog

## [0.5.0-alpha.3] — 2026-12-21

> Prepared as `0.5.0-alpha.3` (2026-12-21) as the M7 QA follow-up (see `M7-QA-REVIEW-050.md`). Host-tested
> (94 tests) and Android-compiled; **released as `0.5.0-alpha.3` (2026-12-21)** after lead verification. No decoder
> behavior changed; only the MP3 header accessor names/docs/tests and the MP3 host-contract wording.

### Changed / Deprecated
- **`Mp3FrameHeader` accessors clarified.** `samples_per_frame()` is now the primary accessor (returns the
  `samples_per_frame` field: PCM samples per channel per frame — 384 for Layer I, 1152 for Layer II and MPEG-1
  Layer III, 576 for MPEG-2/2.5 Layer III). Added `total_samples_per_frame()` =
  `samples_per_frame * channel_count` (2304 for MPEG-1 Layer III stereo, 1152 for mono).
  `samples_per_channel()` is kept for backward compatibility, still returns the same per-channel value, and is
  now `#[deprecated(since = "0.5.0-alpha.3")]` pointing to `samples_per_frame()`. It is not
  `samples_per_frame / channel_count`: both channels carry the full 1152 samples (the M7 QA note expected 576 for
  stereo; that would be wrong — 576 is one MPEG-1 Layer III granule, two granules make the 1152-sample frame).
  The public `samples_per_frame` field is unchanged.
- **MP3 host contract docs clarified (no code change).** `Mp3Decoder::new` validates exactly one whole frame and
  then returns `NotImplemented` on non-Android hosts for a valid frame, like `FlacDecoder::new`,
  `OpusDecoder::new`, `AmrDecoder::new` and `VorbisDecoder::new`; malformed/truncated input and trailing bytes
  are `Corrupted` before the NDK boundary on every target. M7 QA item 4.1 used a 627-byte buffer with header
  `FF FB B0 00`: that header has padding = 0 and declares 626 bytes (confirmed by QA's own
  `assert_eq!(frame_length, 626)`), so the 627-byte buffer has one trailing byte and is correctly `Corrupted`.
  A valid 627-byte frame sets the padding bit: `FF FB B2 00`; a 626-byte buffer with `FF FB B0 00` is also a
  whole frame. Both valid vectors return `NotImplemented` on a host; the QA test vector needs that one-byte/
  padding fix. A regression test now covers the QA vector and both corrected vectors.

### Added
- Host test
  `audio_formats::tests::mp3_decoder_host_contract_is_not_implemented_for_a_whole_frame_and_corrupted_for_a_trailing_byte`
  (93 -> **94 passed, 0 failed**): QA's 627-byte `FF FB B0 00` buffer is `Corrupted` (both `parse_mp3_frame` and
  `Mp3Decoder::new`), 626-byte `FF FB B0 00` and 627-byte `FF FB B2 00` are whole frames -> `NotImplemented` on
  host; checks `samples_per_frame()` / `total_samples_per_frame()` values (1152 / 2304 for stereo).
- `mp3_frame_header_parses_mpeg1_layer3_128k_44100_stereo` now asserts `samples_per_frame()`,
  `total_samples_per_frame()` and the deprecated `samples_per_channel()` alias.
- README: MP3 decoding/limits sections document the accessor semantics and the host/whole-frame contract; test
  count 94; status notes alpha.3 is a QA follow-up with no decoder behavior change.

### Limits / not claimed
- No device run for `0.5.0-alpha.3`: it changes only MP3 accessor APIs/docs/tests (a `#[deprecated]` alias plus
  two const methods) and README/CHANGELOG; `Mp3Decoder` behavior and parsing are unchanged, so M8/M10 device
  results stand. Moto was not touched.
- The `samples_per_channel()` deprecation is a warning only; existing code keeps compiling. Removing it would be
  a breaking change for later.
- `0.5.0-alpha.3` was published to crates.io by the lead after merge to main.

## [0.5.0-alpha.2] — 2026-12-21

> Prepared as `0.5.0-alpha.2` (2026-12-21) after the M8 device run of `0.5.0-alpha.1` on a Moto G60s
> (`M8-DEVICE-TEST-050.md`). Host-tested, Android-compiled and the AV1 fix was re-run on the same Moto G60s in
> M10: both high-level AV1 constructors decoded 10/10 frames at 320x240 through `c2.android.av1-dav1d.decoder`
> (see "Device verification" below). Released as `0.5.0-alpha.2` (2026-12-21). No API was removed; existing signatures are unchanged and
> six host tests were added (87 -> 93).

### Fixed
- **AV1 high-level configure sent `width=0, height=0`.** On the Moto G60s, `VideoDecoder::new(Av1, av1C)` produced
  a `MediaFormat` with 0x0 dimensions and `c2.android.av1-dav1d.decoder` answered `configure: err(-22)` (EINVAL,
  0 frames), while the same 10-sample 320x240 stream decoded 10/10 through `ffi` with explicit dimensions. AV1
  now gets real dimensions before any NDK call:
  - `parse_av1_sequence_header` parses an AV1 Sequence Header OBU payload up to
    `max_frame_width_minus_1`/`max_frame_height_minus_1` (also `profile`, `still_picture`,
    `reduced_still_picture_header`); `Av1SequenceHeader` holds the result. It walks timing-info, decoder-model and
    operating-point fields structurally and returns `Corrupted` for truncated/overlong headers.
  - `av1_sequence_header_from_obus(data)` walks an OBU sequence (`av1C` `configOBUs` or a temporal unit / first
    frame) with sized/unsized, extension-byte and non-sequence OBUs handled, and returns the first Sequence
    Header OBU (`Ok(None)` if there is none). `av1_configuration_from_codec_configuration` uses it on
    `configOBUs`: the real M8 `av1C` now yields `coded_size = display_size = 320x240`; a record without a sequence
    header keeps 0x0 and is not silently given bogus dimensions.
  - `VideoConfig::with_dimensions(width, height)` returns a config with explicit positive coded/display
    dimensions (`Invalid` for zero or values beyond `i32::MAX`). `VideoDecoder::new_with_dimensions(codec,
    init_data, width, height)` and `VideoDecoder::reconfigure_with_dimensions(init_data, width, height)` build or
    rebuild with explicit dimensions (AV1 track size from the container, or an H.264/H.265/MPEG-4 override).
    They return `Invalid` for lazily configured VP8/VP9/H.263 and before NDK for bad dimensions.
  - `video_configure_plan(&VideoConfig) -> Result<FormatPlan>` is the pure, host-testable `MediaFormat` plan the
    decoder writes. `VideoDecoder::create_codec` now builds exactly this plan through `VideoFormatSpec` and
    rejects an AV1 config with unknown/0x0 dimensions with `Invalid` and an actionable message (mentions
    `new_with_dimensions`, `VideoConfig::with_dimensions` and the Sequence Header OBU) **before** creating or
    configuring a codec. `VideoDecoder::new(Av1, av1C)` with a sequence header in `configOBUs` works unchanged;
    with no sequence header it now returns that `Invalid` hint instead of EINVAL from MediaCodec. A 0x0 format is
    never sent to MediaCodec for AV1. MPEG-4 VOS-only 0x0 configs keep their previous behaviour (not changed).
- **`av1C` `configOBUs` were parsed as leb128 length + data.** `AV1CodecConfigurationRecord.configOBUs` is simply
  the remaining bytes of the record (a sequence of OBUs, no outer length prefix). `parse_av1_codec_configuration`
  now sets `config_obus = data[cursor..].to_vec()` for version 1 (after the 4-byte fixed header and optional
  `initial_presentation_delay` byte). On the real 17-byte M8 `av1C` (`81 00 0c 00 0a 0b 000000043cffbcdaf90040`)
  `csd-1` is now the exact 13 bytes `0a 0b 00 00 00 04 3c ff bc da f9 00 40` (OBU header 0x0a + size 0x0b +
  11-byte sequence header) instead of the garbage 10 bytes `0b 00 00 00 04 3c ff bc da f9`; `csd-0` stays the
  full `av1C` and `csd-1` is omitted when there are no `configOBUs`. Records shorter than 4 bytes, without the
  marker bit, with version > 1 or with the delay flag set but no delay byte are rejected; malformed/truncated OBUs
  in `configOBUs` are `Corrupted` when building the `VideoConfig`.
- **Docs corrected to the M8 device facts** (README + rustdoc):
  - **Vorbis on AOSP C2**: `VorbisBufferPolicy::AospNumPageFramesMinusOne` (`int32 -1`) is the only policy
    verified to decode fully on the Moto G60s `c2.android.vorbis.decoder` (48704 samples, 24 blocks). `None` and
    `Value(1)` truncate without an NDK error (18766 samples / 10 blocks and 48 samples / 1 block, premature EOS)
    and are documented as not for AOSP C2 — only for vendor/other environments whose decoder does not require the
    trailer. The default is unchanged.
  - **Opus `csd-1`**: it is `pre_skip * 1_000_000_000 / 48000`, not a constant `8_000_000`. `8_000_000` is only
    what `pre_skip = 384` yields; the real libopus stream (`pre_skip = 312`) gets `6_500_000`. Both were decoded
    correctly on the Moto (48576 = 51×960 − 384 and 48648 = 51×960 − 312 samples); `csd-2` stays `80_000_000`.
    README/CHANGELOG/rustdoc no longer imply `csd-1` is always 8_000_000.
  - **MP3 gapless is per decoder**: on the Moto the platform selected vendor `OMX.MTK.AUDIO.DECODER.MP3`
    (rank 6), which compensated the 529-sample delay itself: 49007 = 49536 − 529 samples from a 43-frame MPEG-1
    Layer III 48 kHz stream. AOSP's soft decoder subtracts 529 from the first output and appends 529 zeros at EOS
    itself. The crate does no extra trim; do not subtract 529 again on top, and expect decoder-specific counts.
  - README status now records the M8 device run of `0.5.0-alpha.1` (10 of 11 requested codecs decoded real
    streams through the public API plus an H.264 control; AV1 high-level was the one failure) and the M10 repeat
    of `0.5.0-alpha.2` on the same Moto where both AV1 high-level constructors passed 10/10 frames.

### Added (tests, API re-exports)
- Re-exported from the crate root: `Av1SequenceHeader`, `parse_av1_sequence_header`,
  `av1_sequence_header_from_obus`, `video_configure_plan`; `VideoConfig::with_dimensions`,
  `VideoDecoder::new_with_dimensions`, `VideoDecoder::reconfigure_with_dimensions`.
- 6 new host tests (87 -> **93 passed, 0 failed**):
  - `video_config`: real 17-byte `av1C` gives the exact 13-byte `configOBUs`/`csd-1` and 320x240 from the
    sequence header; empty vs metadata-only `configOBUs` keep csd-1/unknown size and `with_dimensions` validation;
    truncated/unmarked/version-2/delay-truncated records and malformed OBUs in `configOBUs` (missing size,
    truncated payload, cut sequence header, forbidden bit, overlong leb128) are rejected as `Corrupted`;
    sequence-header parser covers the real 320x240 header, temporal-delimiter skipping, no-sequence `None`, the
    `reduced_still_picture_header` branch (128x96 synthetic) and no-panic/Corrupted prefixes. The old test that
    enshrined the wrong leb128-prefixed `configOBUs` format was replaced.
  - `video_decoder`: `av1_configure_plan_carries_parsed_dimensions_and_config_obus_as_csd` asserts the plan's
    `width=320`, `height=240`, `csd-0` = 17-byte `av1C`, `csd-1` = 13-byte `configOBUs` and the same fields in a
    `FormatRecorder` via the `FormatSink` path `create_codec` uses;
    `av1_unknown_size_is_rejected_before_ndk_and_explicit_dimensions_fill_the_plan` checks `Invalid` + hint for
    0x0, that explicit dimensions give the 320x240 plan and reach only the host NDK boundary (`NotImplemented`),
    and that invalid dimensions are rejected; `new_with_dimensions_overrides_parsed_size_and_rejects_lazy_codecs`
    checks the override on H.264 (1920x1088 -> 1280x720) and `Invalid` for VP8/VP9/H.263.
- No other public signatures changed; all 87 prior tests remain green.

### Device verification (M10 repeat, Moto G60s `ZY22DZVLMC`, Android 12 / SDK 31)
- The M8 harness was copied to `_work/release-032/devicetest-m10-av1/harness`, switched to a path dependency on
  this branch (`tenlux-mediacodec 0.5.0-alpha.2`), rebuilt for `aarch64-linux-android` (NDK r29, API 31), pushed
  to `/data/local/tmp/m8` and run on the same Moto G60s:
  - `av1` — `VideoDecoder::new(VideoCodec::Av1, av1C)` with the real 17-byte record
    (`81000c000a0b000000043cffbcdaf90040`): **PASS**, 10/10 frames, dims `{(320, 240)}`, 10 × 115200 = 1152000
    bytes, `bad_layout=0`, PTS 0..900000, `c2.android.av1-dav1d.decoder` (`dav1d 1.5.0-120-gc83cabaf`), ~295 ms.
    This is the same call that failed in M8 with `configure: err(-22)` / 0 frames. Logcat: 0 FATAL/ANR/tombstone,
    no `configure: err` / MediaCodec errors.
  - `av1_explicit_dimensions` — header-only 4-byte `av1C` (`81000c00`, no `configOBUs`/sequence header): plain
    `VideoDecoder::new(Av1, ...)` returned `Invalid` with the `new_with_dimensions` hint on-device (not EINVAL
    from MediaCodec); `VideoDecoder::new_with_dimensions(Av1, &header_only, 320, 240)` then **PASSED** 10/10
    frames, same dims/bytes/PTS/component as above.
  - `probe` — PASS, all 12 MIMEs available.
- Artifacts: `_work/release-032/devicetest-m10-av1/` (`harness/`, `bin/tenlux-m8-harness`, `logs/*.out|*.logcat`,
  `scripts/run.sh`). Moto restored afterwards: `am force-stop tech.tenlux.ladybird`, HOME, `rm -rf
  /data/local/tmp/m8`, `adb reverse/forward` empty, launcher on top, official Limes 0.4.3 (vc33) still installed
  and not running.

### Limits / not claimed
- Verification for this change: `cargo test --lib` (93), `cargo clippy --all-targets -- -D warnings`, `cargo check
  --lib --target aarch64-linux-android`, plus the AV1-only M10 device repeat above. The other codec device facts
  belong to the `0.5.0-alpha.1` M8 run; this `0.5.0-alpha.2` build was not run across AAC/Opus/FLAC/MP3/AMR/Vorbis
  /VP8/H.263/MPEG-4/H.264 again (only AV1 code and docs changed since alpha.1).
- AV1 stays 8-bit 4:2:0 only; the sequence-header parser stops after the dimensions and does not validate the
  rest of the header, and it is only used to fill the configure size (in-band sequence-header changes are not
  detected; use `reconfigure_with_dimensions`). `new_with_dimensions` applies to H.264/H.265/AV1/MPEG-4 only.
  The M10 repeat used the same 320x240 FFmpeg/libaom stream on one device (`c2.android.av1-dav1d.decoder`);
  other resolutions/encoders and the second AV1 decoder (`c2.android.av1.decoder`, GAV1) were not tested.
- `0.5.0-alpha.2` was published to crates.io by the lead after merge to main.

## [0.5.0-alpha.1] — 2026-12-21

> Released as `0.5.0-alpha.1` (2026-12-21). Host-tested at release; no device run then. **Later M8 device run
> (Moto G60s):** 10 of 11 requested codecs decoded real streams through the public API (plus H.264 control);
> high-level AV1 failed on the `width=0,height=0` configure and the `av1C` `configOBUs` parser was wrong — both
> fixed in `0.5.0-alpha.2`. The Vorbis/Opus/MP3 device findings from that run are recorded there and in
> `M8-DEVICE-TEST-050.md`; "No physical-device testing" notes below describe the state at the alpha.1 release.

### Added
- **Vorbis (`audio/vorbis`)** — `AudioCodec::Vorbis` and `MIME_VORBIS`, availability through
  `decoder_is_available("audio/vorbis")` (or `AudioCodec::Vorbis.is_available()`), and a new `vorbis` module
  re-exported from the crate root:
  - `parse_vorbis_identification_header` parses the 30-byte `0x01 "vorbis"` packet: `version == 0`,
    `channel_count > 0`, `sample_rate > 0` (must fit `MediaFormat`'s signed 32-bit field), the three signed bitrate
    fields (`bitrate_maximum`/`nominal`/`minimum`, `nominal_bitrate()` returns the positive nominal value),
    blocksize nibbles (exponents 6..=13, i.e. 64..=8192 samples, with `blocksize_0 <= blocksize_1`; exposed as
    actual `block_size_0`/`block_size_1`) and the framing bit. Bad magic/packet type, version != 0, zero
    channels/rate, out-of-range blocksizes, framing bit 0 and every truncation below 30 bytes are `Corrupted`.
    Trailing bytes after the 30-byte header are ignored; `csd_0()` returns exactly those 30 bytes.
  - `parse_vorbis_setup_header` validates the `0x05 "vorbis"` packet type/magic and a non-empty body (minimum 8
    bytes) and keeps the packet verbatim as `csd_1()`. **Full setup parsing is deliberately not implemented**:
    codebooks, floors, residues, mappings, modes and the trailing setup framing bit are passed through opaquely
    and validated by libvorbis in the platform decoder.
  - `parse_vorbis_comment_header` parses `0x03 "vorbis"` vendor/comments (UTF-8, bounds-checked, framing bit) so a
    demuxer can skip it; the comment header is never codec-specific data and is not included in the CSD.
  - `VorbisConfiguration`/`parse_vorbis_headers`, `VorbisMediaFormatSpec`/`vorbis_media_format_description` and
    `vorbis_media_format`: MIME `audio/vorbis`, `sample-rate`/`channel-count` from the identification header,
    `csd-0` = identification header, `csd-1` = setup header, no `pcm-encoding`. AOSP `C2SoftVorbisDec` emits native
    signed 16-bit PCM only (no float `pcm-encoding`), so the decoder never requests float and uses the shared
    planar-f32 conversion.
  - `VorbisDecoder` (`new`, `from_headers`, `from_headers_with_policy`, `from_configuration`, `queue`,
    `queue_with_suffix`, `queue_with_transform`, `signal_end_of_stream`, `drain`, `flush`, `release`,
    `reconfigure`, `policy`, `set_policy`, `configuration`, `identification_header`, `setup_header`,
    `output_sample_spec`, ...) reuses the shared synchronous audio engine with two CSD buffers and PCM16 only.
    Each `queue` takes one raw Vorbis audio packet (no Ogg page framing; Ogg pages, header packets, empty input
    are rejected) and appends the configured trailer.
  - `VorbisBufferPolicy` — `AospNumPageFramesMinusOne` (default), `None`, `Value(i32)`. AOSP's `C2SoftVorbisDec`
    reads the last 4 bytes of every audio input buffer as a native-endian `int32_t numPageFrames` (`-1` = do not
    limit); the default appends `0xFFFFFFFF` on little-endian ABIs. `None` queues raw packets for vendor decoders,
    `Value(n)` appends `n.to_ne_bytes()`. Pure helpers `trailer_frame_count()`, `suffix()`, `suffix_bytes()`,
    `transform()`, `apply(payload)`, `transformed_len(len)`; `From<VorbisBufferPolicy> for FrameTransform`.
    `set_policy` switches it, and `queue_with_suffix`/`queue_with_transform` supply a per-call custom trailer.
    Constants `VORBIS_IDENTIFICATION_HEADER_LENGTH = 30`, `VORBIS_SETUP_HEADER_MIN_LENGTH = 8`,
    `VORBIS_AOSP_TRAILER_LENGTH = 4`, `VORBIS_IDENTIFICATION/COMMENT/SETUP_PACKET_TYPE`.
- **Extensible low-level API (`format_spec` module, re-exported)** — caller-supplied data the crate cannot infer:
  - `AudioFormatSpec` (`mime: String`, `sample_rate`, `channel_count`, `pcm_encoding: Option<i32>`,
    `csd: Vec<Vec<u8>>` with **no upper bound** — 0..N buffers of arbitrary length/content, `extra:
    Vec<(String, FormatValue)>`) and `VideoFormatSpec` (`mime`, `width`, `height`, `csd`, `extra`). Builder methods
    `new`, `with_csd`, `with_pcm_encoding`, `with_extra`.
  - `FormatValue` (`Int32`/`Int64`/`String`/`Bytes`), pure `FormatPlan` (`mime`, ordered `fields`, `get(key)`,
    `csd(index)`, `write_to(&mut sink)`), `FormatSink` (implemented for the real NDK `Format` and for the host
    `FormatRecorder`), `FormatRecorder` (in-memory sink for host tests/previews), `csd_key(index)`.
    `AudioFormatSpec::plan()`/`VideoFormatSpec::plan()` return the exact `MediaFormat` fields (`sample-rate`,
    `channel-count`, optional `pcm-encoding`, `width`, `height`, `csd-0`..`csd-N`, then extra fields);
    `write_to`, `apply_to_format(&mut Format)` and `to_media_format() -> Format` apply them through the same code
    path. On a host `to_media_format()` fails only at the NDK boundary with `NotImplemented`; the pure plan and
    recorder work everywhere. Validation: non-empty MIME, positive audio rate/channels, non-negative video
    dimensions, extra keys non-empty/no NUL/no duplicates and not colliding with spec-owned fields (`mime`,
    `sample-rate`, `channel-count`, `pcm-encoding`, `width`, `height`, `csd-*`) -> `Invalid`.
  - Conversions from the existing descriptions: `AudioFormatSpec::from(&OpusMediaFormatSpec)`,
    `from(&FlacMediaFormatSpec)`, `from(&Mp3MediaFormatSpec)`, `from(&AmrMediaFormatSpec)`,
    `from(&VorbisMediaFormatSpec)` (and owned variants), and `VideoFormatSpec::try_from(&VideoConfig)`.
  - `BufferSuffix` (arbitrary trailer bytes, `none`, `new`, `as_bytes`, `append_to(payload)`, `appended_len`)
    and `FrameTransform` (`none` = identity, `with_suffix`, `apply(payload)`, `apply_checked(payload)`,
    `transformed_len`, `From<BufferSuffix>`). The decoders apply a transform to payload buffers only — never to
    CSD, `BUFFER_FLAG_CODEC_CONFIG` resubmission or the empty EOS buffer.
  - Per-call APIs: `queue_with_suffix(data, pts_us, suffix)` and `queue_with_transform(..., &FrameTransform)` on
    `AacDecoder` and `OpusDecoder`; `queue_with_suffix` on `FlacDecoder`, `Mp3Decoder`, `AmrDecoder` and
    `VorbisDecoder`; `set_frame_transform`/`frame_transform` on all of them; `VideoDecoder::queue_frame_with_suffix`,
    `queue_frame_with_transform` and `set_frame_transform`/`frame_transform`. An explicit suffix **replaces** the
    configured transform for that call (`&[]` queues raw); for H.264/H.265 each submitted NAL unit payload gets the
    suffix. Existing `queue`, `queue_frame`, `queue_frame_with_outcome` and every existing public signature are
    unchanged (identity transform by default).
- **`ffi::Format::set_csd`/`csd`** now accept any `csd-{index}` (`csd-0`..`csd-N`) instead of only indices 0..=2,
  so more than three CSD buffers can actually reach the NDK format (host stub unchanged, still `NotImplemented`).
- **Host tests** — 14 new tests (73 -> **87 passed, 0 failed**): `format_spec` (5): arbitrary CSD counts/lengths
  (including empty CSD, 6 buffers of lengths 0..256, `csd-6` absent), audio/video plan + `FormatRecorder` exact
  fields/extra values, validation rejections, existing spec conversions, suffix transforms (arbitrary suffix
  length, empty/identity, overflow/limit helpers, payload untouched, suffix never in CSD). `vorbis` (9):
  identification fields/canonical 30-byte `csd-0`, boundaries (64/8192, 8..192 kHz, channels), rejection of every
  truncation/bad type/magic/version/framing/channels/rate/blocksizes, setup magic/minimum length/opaque body,
  comment parsing/errors/never CSD, `csd-0`/`csd-1` + `VorbisMediaFormatSpec` + generic spec override
  (3 custom CSD buffers), buffer policy bytes for AOSP default/`None`/`Value` (positive, zero, negative, min/max,
  native order), decoder validation before the host NDK boundary, `AudioCodec::Vorbis` MIME round-trip and host
  availability (false, negative probes not cached). The pre-existing `AudioCodec::ALL` test was extended for the
  seventh codec; all 73 prior tests remain green.
- **Docs** — README has Vorbis rows/sections and a new **Extending / custom data** section (format specs, pure
  plans/recorder, raw `ffi` path, suffixes, Vorbis policy, responsibility boundaries); test count updated to 87.
  `Cargo.toml` description mentions Vorbis; the version is **not** bumped.

### Changed
- `AudioCodec` gained `Vorbis` (`ALL` is now 7 entries; `mime()` -> `audio/vorbis`; `from_mime("audio/vorbis")`
  -> `Some(AudioCodec::Vorbis)`). Existing MIME mappings are unchanged.
- Shared audio engine (`AacDecoder`): new `pub(crate)` PCM16-only constructor with codec-specific buffers
  (`new_with_codec_specific_data_buffers_pcm16`) used by Vorbis; new stored/default-identity `FrameTransform`,
  applied in `queue`.

### Limits / not claimed
- **No physical-device testing.** Only host tests, `cargo clippy --all-targets -- -D warnings`, `cargo check
  --all-targets` and `cargo check --lib --target aarch64-linux-android`. Moto was not touched; `dumpsys` codec
  availability is not a decode test.
- **Vorbis** — containers are out of scope: Ogg demuxing (page headers, lacing, CRC, granule positions),
  Matroska `XiphExtradata` and MP4 `esds` unpacking are the caller's job; input must already be raw packets.
  Setup header validation is minimal only (type/magic/non-empty body): the codebook/floor/residue/mapping/mode
  syntax and setup framing bit are not parsed here, so a corrupt setup payload is accepted by the parser and
  rejected later by the platform decoder. Identification fields are syntax-checked; platform limits on rate,
  channels, bitrate or profile are not enforced. The comment header is never sent as CSD. Output is PCM16 only
  (AOSP C2 Vorbis has no float `pcm-encoding`). The default 4-byte `numPageFrames = -1` trailer is the AOSP
  `C2SoftVorbisDec` contract, not a documented MediaCodec CSD-table requirement; vendor decoders may want raw
  packets (`VorbisBufferPolicy::None`) or a different value (`Value(i32)`) or custom suffix, and non-negative
  `numPageFrames` values require Ogg page-framing knowledge that this crate does not have. No gapless/timing
  handling; no device test.
- **Extensible API** — descriptions are written verbatim: no vendor-specific validation, no demuxing, no guessing
  of vendor semantics; the caller is responsible for valid payload/CSD ordering and values. Extra fields are
  limited to `MediaFormat` `Int32`/`Int64`/`String`/`Bytes` values (no floats/arrays); CSD count is not capped by
  the crate/NDK wrapper, but a particular decoder may still reject unexpected buffers. Suffix transforms are a
  single appended trailer only (no prefix/rewrite), applied per submitted payload buffer (per NAL for H.264/H.265);
  they are never applied to CSD, codec-config resubmission or EOS. No device test of any vendor path.
- Existing 0.4.0-alpha.1 limits for AAC/Opus/FLAC/MP3/AMR-NB/AMR-WB and H.264/H.265/VP8/VP9/AV1/H.263/MPEG-4 are unchanged.

## [0.4.0-alpha.1] — 2026-12-21

### Added
- **H.263 (`video/3gpp`)** — `VideoCodec::H263` and `MIME_H263 = "video/3gpp"`, re-exported from the crate root
  together with the new helpers. **No codec-specific data**: `VideoConfig.csd` is empty and
  `nal_unit_length_size` is 0. The decoder is configured **lazily from the first intra picture**, like VP8/VP9:
  `VideoDecoder::new(VideoCodec::H263, &[])` succeeds without creating a codec; the first
  `queue_frame` call parses the picture header and installs the configuration, then queues the access unit
  unchanged (H.263 is a byte stream, not NAL units; `frame_nal_units(H263, ..)` returns one buffer).
  `h263_starts_with_picture_start_code` checks the byte-aligned 22-bit PSC (value `0x20`, bytes `00 00 80..83`;
  the 32-bit mask test is `word & 0xFFFFFC00 == 0x00008000`). `h263_picture_header` /
  `h263_configuration_from_picture_header` parse:
  - baseline `PTYPE` (marker bit, H.263 id, 3-bit source format): SQCIF 128x96, QCIF 176x144, CIF 352x288,
    4CIF 704x576, 16CIF 1408x1152; picture coding type 0 = intra, 1 = inter;
  - H.263+ `PLUSPTYPE` (`PTYPE` format 6/7) with `UFEP=1`: 18-bit `OPPTYPE`, 9-bit `MPPTYPE`, fixed source formats
    and the custom picture format `CPFMT` (`width = (field+1)*4`, `height = field*4`, optional extended pixel
    aspect ratio 8+8 bits);
  - errors: bad/truncated PSC or header, bad marker bits, forbidden format 0 and reserved format/UFEP values are
    `Corrupted`; an inter picture returns `NeedsResubmission` when used for lazy configuration; PB-frames,
    improved PB-frames, B-pictures, EI/EP enhancement layers return `NotImplemented`; a `UFEP=0` intra header
    (no `OPPTYPE`, so no size on the first picture) returns `NotImplemented`.
  `coded_size == display_size` from the parsed source format/CPFMT, `reorder_frames = 0`. `parse_video_configuration`
  for H.263 returns `NotImplemented` (there is no configuration record); `reconfigure` returns `Invalid` for the
  lazy H.263 decoder. The keyframe flag passed to `queue_frame` comes from the container. Availability is
  `decoder_is_available("video/3gpp")` (the shared positive-only cache).
- **MPEG-4 Part 2 (`video/mp4v-es`)** — `VideoCodec::Mpeg4` and `MIME_MPEG4 = "video/mp4v-es"`, re-exported from the
  crate root. `parse_esds_decoder_specific_info` extracts the `DecoderSpecificInfo` (tag `0x05`) from a complete
  `esds` box, from an `esds` FullBox payload (4-byte version/flags, version 0, followed by an `ES_Descriptor` tag
  `0x03`) or from a bare `ES_Descriptor`: ES optional fields (`streamDependenceFlag`, `URL_Flag`, `OCRstreamFlag`),
  sibling descriptors and
  multiple tags are skipped, descriptor lengths of 1–4 bytes are accepted, and the returned bytes are **only** the
  DSI content (not the `esds` box or descriptor headers). Truncated lengths/descriptors, missing
  `DecoderConfigDescriptor` (0x04) or `DecoderSpecificInfo` (0x05), empty DSI and >4-byte lengths are `Corrupted`.
  `parse_mpeg4_vol` reads a rectangular VOL (`00 00 01 20..2F`): `video_object_type_indication`, `verid`,
  `aspect_ratio_info`, `vop_time_increment_resolution`, `fixed_vop_rate`, width/height (13 bits each) and marker
  bits, including `vol_control_parameters`/VBV and fixed-VOP-rate bit skipping. `mpeg4_configuration_from_codec_private`
  / `parse_mpeg4_configuration` build a `VideoConfig` whose `csd-0` is the DSI bytes verbatim and whose
  `coded_size`/`display_size` come from the VOL when present; a VOS-only (`00 00 01 B0`) DSI is accepted with 0x0
  sizes (like the AV1 path). Input without a VOS/VOL start code, truncated or bad-marker VOLs and zero dimensions are
  `Corrupted`; non-rectangular VOL shapes return `NotImplemented`. `mpeg4_configuration_from_esds` combines both
  steps. `VideoDecoder::new(Mpeg4, dsi)` uses the CSD path (DSI queued as `csd-0` before the first frame); VOP
  access units are queued whole (`frame_nal_units` passthrough, `nal_unit_is_parameter_set` false) with the
  container's keyframe flag; `reconfigure` accepts new DSI bytes. Availability is `decoder_is_available("video/mp4v-es")`.
- **Host tests** — 16 new tests (57 → **73 passed, 0 failed**): H.263 baseline SQCIF/QCIF/CIF/4CIF/16CIF, PSC
  bytes/mask, bad PSC, truncation of baseline and custom/CPFMT headers, inter → `NeedsResubmission`, PB/improved
  PB/B-pictures, reserved UFEP/format, zero custom height, H.263+ fixed format + custom 640x480 + extended aspect
  ratio, passthrough/no-CSD; ESDS FullBox and bare ES descriptor, optional ES fields, unknown/multiple tags, 1/2/3/4-byte
  lengths, payloads longer than 127 bytes, every truncated prefix, missing DSInfo/DecoderConfig, short
  DecoderConfig, five-byte length, empty DSI; VOL 640x480/720x576 with VBV+fixed VOP rate, DSI-only-VOL, VOS-only
  0x0, bad start codes, truncated VOL, bad marker, zero width/height, non-rectangular shape, VOP passthrough,
  `csd-0` = DSI not the `esds` box, MIME/root re-exports and host availability gates (false, negatives not cached);
  lazy `H263` host construction (valid intra → `NotImplemented` only at NDK creation, inter → `NeedsResubmission`,
  bad PSC → `Corrupted`, `reconfigure` → `Invalid`) and `Mpeg4` valid DSI → `NotImplemented` at NDK creation with
  invalid/empty DSI rejected first. Existing 57 AAC/Opus/FLAC/MP3/AMR/H264/H265/VP8/VP9/AV1 tests remain green.

### Changed
- **Docs / video tables** — module docs and README updated with a video codec table, H.263 and MPEG-4 Part 2
  sections, honest limits and test count (73). `Cargo.toml` description mentions H.263/MPEG-4 Part 2; the version
  Released as **0.4.0-alpha.1** (2026-12-21).

### Limits / not claimed
- **No physical-device testing** of H.263 or MPEG-4 Part 2: only host tests plus
  `cargo check --lib --target aarch64-linux-android`. Moto was not touched. `dumpsys` availability is not a decode
  test: on Moto G60s `video/3gpp` has AOSP `c2.android.h263.decoder` (soft, up to 352x288) and vendor
  `c2.mtk.h263.decoder` (up to 1408x1152), but which one is chosen and whether it decodes these streams is unknown.
- **H.263**: no CSD is ever sent; only the first intra picture's header configures the decoder (baseline short
  header or H.263+ `PLUSPTYPE` with `UFEP=1`, including custom `CPFMT`). PB-frames, improved PB/B/EI/EP pictures
  return `NotImplemented`; optional H.263+ modes are not interpreted. In-band picture-size changes and
  `UFEP=0` first headers are not handled; `reconfigure` is `Invalid` — create a new decoder for another size.
  Keyframe flags come from the container. The parser stops after the size fields; it does not validate or decode
  macroblock data.
- **MPEG-4 Part 2**: `csd-0` is the ESDS `DecoderSpecificInfo` (VOS/VOL), not the whole `esds` box; the caller must
  extract it with `parse_esds_decoder_specific_info`/`mpeg4_configuration_from_esds` or pass the DSI bytes directly.
  VOL parsing handles only rectangular shape and width/height/timing fields (no profile/level/general VOL
  validation); a VOS-only DSI configures 0x0 dimensions, and non-rectangular shapes return `NotImplemented`.
  In-band VOL headers, mid-stream size changes, B-frame/reorder handling and I-VOP detection are not implemented
  (`reorder_frames = 0`; keyframe flag from the container). On Moto G60s AOSP `c2.android.mpeg4.decoder` is
  disabled and only vendor `c2.mtk.mpeg4.decoder` serves `video/mp4v-es` (advertised Simple and AdvancedSimple;
  AOSP's soft decoder covers only Simple), so ASP tools and B-frames depend on that vendor decoder and were not
  device-tested.
- Existing alpha.3 limits for AAC/Opus/VP8/VP9/AV1/H.264/H.265 and FLAC/MP3/AMR are unchanged.

## [0.3.0-alpha.1] — 2026-12-21

### Added
- **FLAC (`audio/flac`)** — `FlacStreamInfo`/`parse_flac_stream_info` parse a 34-byte STREAMINFO payload;
  `parse_flac_configuration` parses a `fLaC` metadata stream (first block must be STREAMINFO type 0 with length
  34; further metadata blocks are allowed) and `parse_flac_codec_private` also accepts a bare 34-byte STREAMINFO
  (MP4 `dfLa` / `CodecPrivate` without the `fLaC` marker). `FlacStreamInfo::csd_0`/`FlacConfiguration::csd_0`
  always build the canonical **42-byte** `csd-0`: `66 4C 61 43` (`fLaC`) + `80 00 00 22` (last block, type 0,
  length 34) + the 34-byte STREAMINFO — not the bare 34 bytes. Validation: non-zero maximum block size, sample
  rate 1..=655350 Hz (20-bit field), channels 1..=8, bits per sample in {8, 16, 24, 32}; malformed/truncated
  input is `Corrupted`. `flac_media_format_description`/`flac_media_format` expose `sample-rate`,
  `channel-count`, `csd-0` and optional float `pcm-encoding` (AOSP `C2SoftFlacDec` supports PCM16 default and
  float). `flac_frame_has_sync` checks raw frame sync; `FlacDecoder` (`new`, `from_codec_private`,
  `from_configuration`, `queue`, `drain`, `signal_end_of_stream`, `flush`, `release`, `reconfigure`,
  `configuration`, `output_sample_spec`, …) reuses the shared audio engine, requests float first with a 16-bit
  fallback, and queues one raw FLAC frame per call.
- **MP3 (`audio/mpeg`)** — `MpegAudioVersion` (MPEG-1/2/2.5), `MpegAudioLayer` (I/II/III), `Mp3FrameHeader` and
  `mp3_frame_header` parse sync, version, layer, protection/CRC bit, bitrate (all five MPEG bitrate tables),
  sample rate, padding and channel mode, and compute the frame length and samples per frame (384/1152/576).
  `parse_mp3_frame` requires exactly one whole frame (truncated frames, trailing bytes and two frames in one
  buffer are `Corrupted`; free-format bitrate index 0 is `NotImplemented`; reserved version/layer/bitrate-index
  15/sample-rate-index 3 are `Corrupted`; ID3v2 input is `NotImplemented`). `mp3_media_format_description`/
  `mp3_media_format` set only `mime`, `sample-rate` and `channel-count` from the first frame header — **no CSD**
  and no `pcm-encoding`. `Mp3Decoder` (`new`, `queue`, `drain`, `signal_end_of_stream`, `flush`, `release`,
  `reconfigure`, `output_sample_spec`, …) configures without codec-specific data and never requests float
  (AOSP's soft MP3 decoder is PCM16-only). Input is whole MPEG audio frames with headers; ID3v1/v2, APE tags,
  junk before sync and container framing are not handled. AOSP's 529-sample soft-decoder delay is handled by
  the platform decoder itself; this crate adds no gapless trimming.
- **AMR-NB (`audio/3gpp`) and AMR-WB (`audio/amr-wb`)** — `AmrVariant` (Narrowband: 8000 Hz mono, 160
  samples/frame; Wideband: 16000 Hz mono, 320 samples/frame; both 20 ms, MIME `audio/3gpp`/`audio/amr-wb`,
  file magic `#!AMR\n`/`#!AMR-WB\n`). `amr_frame_size` returns the storage-format total frame size from the ToC
  byte (`FM = (toc >> 3) & 0x0F`) using the AOSP `C2SoftAmrDec.cpp` tables + 1: NB 13, 14, 16, 18, 20, 21, 27,
  32 for speech modes 0..=7, SID-type modes 8..=11 = 6, 7, 6, 6 and no-data mode 15 = 1 (12..=14 reserved);
  WB 18, 24, 33, 37, 41, 47, 51, 59, 61 for modes 0..=8, SID mode 9 = 6, speech-lost mode 14 = 1, no-data mode
  15 = 1 (10..=13 reserved). `parse_amr_frame` exposes `frame_type`, `quality_bit`, `frame_size`,
  `samples_per_frame` and `duration_us`, requires exactly one whole frame, rejects reserved modes, truncated
  frames, trailing bytes and the file magic as `Corrupted`. `amr_media_format_description`/`amr_media_format`
  set only `mime`, `sample-rate` and `channel-count` — **no CSD**, no `pcm-encoding`. `AmrDecoder` (`new`,
  `variant`, `queue`, `drain`, `signal_end_of_stream`, `flush`, `release`, …) never requests float and queues
  one storage-format frame (one-byte ToC + speech bits, without file magic or 3GP/ISOBMFF framing) per call.
- **`AudioCodec`** — enum `Aac`, `Opus`, `Flac`, `Mp3`, `AmrNb`, `AmrWb` with `ALL`, `mime()`, `from_mime()` and
  `is_available()` (delegates to the existing `decoder_is_available(mime)` gate; positive-only cache unchanged).
  New public MIME constants `MIME_FLAC`, `MIME_MP3`, `MIME_AMR_NB`, `MIME_AMR_WB`; `FlacMediaFormatSpec`,
  `Mp3MediaFormatSpec`, `AmrMediaFormatSpec` are NDK-independent and host-testable. All new helpers and decoders
  are re-exported from the crate root.
- **Host tests** — 11 new tests (46 → **57 passed, 0 failed**): canonical 42-byte FLAC CSD and exact bytes,
  `fLaC` stream with extra metadata vs bare STREAMINFO, boundary rates/channels/bits, bad magic/truncation/block
  headers/invalid fields; FLAC frame-sync helper; MP3 header vectors for MPEG-1 Layer I/II/III, MPEG-2 Layer
  I/II/III and MPEG-2.5 Layer III (padding, CRC, mono/stereo), rejection of bad sync/reserved/free-format/ID3/
  truncation/trailing/multi-frame input; every AMR-NB and AMR-WB mode size, reserved modes, SID/no-data/
  speech-lost one-byte frames, quality bit, file-magic/truncation/trailing rejection; `AudioCodec` MIME
  round-trip and host availability gates (`false`, and negatives are not cached). `FlacDecoder::new`/
  `from_codec_private`, `Mp3Decoder::new` and `AmrDecoder::new` validate input first and then fail on a host
  only at the NDK boundary with `NotImplemented`. Existing 46 AAC/Opus/video/PCM tests unchanged and green.

### Changed
- **Shared audio engine** — `AacDecoder` (still exported; `AudioDecoder` remains its alias) now also backs
  `FlacDecoder`, `Mp3Decoder` and `AmrDecoder`: there are `pub(crate)` constructors for CSD-less PCM16-only
  codecs (zero `csd-*`, no `pcm-encoding`, no float attempt) and the prepared-reconfigure path is shared. AAC
  still sends only `csd-0` = AudioSpecificConfig; Opus still sends `csd-0` = full `OpusHead`, `csd-1` = codec
  delay ns, `csd-2` = seek pre-roll ns; both keep the float-first/16-bit-fallback behaviour. No existing public
  signature changed.
- **Docs** — README gained an audio-codec table (MIME, API, CSD, input per `queue` call, output), FLAC/MP3/AMR
  sections, examples and honest limits; header/test count updated to 57. Cargo description mentions the new
  audio codecs. Released as `0.3.0-alpha.1` (2026-12-21).

### Limits / not claimed
- **No physical-device testing** of FLAC, MP3, AMR-NB or AMR-WB: host tests and `cargo check --lib --target
  aarch64-linux-android` only. Moto was not touched; `dumpsys` availability from the M0 inventory is not a
  decode test. On Moto G60s, MP3 may be served by vendor `OMX.MTK.AUDIO.DECODER.MP3` (rank 6) rather than AOSP
  `c2.android.mp3.decoder` (rank 8), whose gapless/529-sample behaviour may differ.
- **FLAC**: only canonical `csd-0` = `fLaC` + STREAMINFO is emitted (other metadata blocks in an input `fLaC`
  stream are not copied); raw FLAC frames only (no Ogg pages, no demuxer); one frame per buffer; PCM16/float
  per AOSP (`pcm-encoding` float only when requested; no other encodings); MD5 is not verified.
- **MP3**: no ID3v1/v2 or APE tag handling, no junk skipping, no container demuxing; one whole MPEG audio frame
  per buffer; free-format bitrate unsupported (`NotImplemented`); PCM16 only; Layer I/II headers are parsed
  and unit-tested but device decoding was not tested (Layer III is the intended path). AOSP soft handles the
  529-sample delay itself; the crate does no extra gapless trimming and does not compensate vendor decoders.
- **AMR**: frames only (ToC + speech bits; no `#!AMR`/`#!AMR-WB` file magic, no 3GP/ISOBMFF framing); one frame
  per buffer; reserved frame types rejected; PCM16 only; WB output on AOSP is 14-bit (2 LSB cleared) and
  SID/speech-lost/no-data produce silence on AOSP, neither verified on a device.
- **Vorbis (`audio/vorbis`) is not implemented** in this change (AOSP Codec2 expects an undocumented 4-byte
  `numPageFrames` trailer in every buffer; out of scope here). Existing alpha.3 limits for AAC/Opus/VP8/AV1/H.264/
  H.265/VP9 are unchanged.

## [0.2.0-alpha.3] — 2026-12-21

### Fixed
- **Opus MediaCodec codec-specific data (`csd-0`, `csd-1`, `csd-2`)** — `opus_media_format` and
  `OpusDecoder::from_head`/`new`/`reconfigure` now configure all three buffers required by Android's MediaCodec
  "Codec-specific Data" table for Opus (and by AOSP `MyOpusExtractor::verifyOpusHeader` / `C2SoftOpusDec`):
  - `csd-0` = the complete raw `OpusHead` packet (19 bytes for family 0; 21 + channel count for family 1);
  - `csd-1` = pre-skip/codec delay in nanoseconds, unsigned 64-bit native-order, computed as
    `pre_skip * 1_000_000_000 / 48000` (the AOSP `OggExtractor.cpp` expression, integer division; it overrides the
    pre-skip in the identification header);
  - `csd-2` = seek pre-roll in nanoseconds, unsigned 64-bit native-order, 80,000,000 ns (80 ms; AOSP
    `MyOpusExtractor::kOpusSeekPreRollUs = 80000` × 1000, matching RFC 7845).
  `OpusMediaFormatSpec`/`opus_media_format_description` now carry `csd_1: [u8; 8]` and `csd_2: [u8; 8]`; new public
  `OPUS_SEEK_PREROLL_NS` and `opus_codec_delay_ns` expose the constants/formula. `AacDecoder`'s internal
  codec-specific-data storage was generalized from one buffer to `Vec<Vec<u8>>` (AAC still sets only `csd-0`), so
  the shared codec lifecycle resubmits all three buffers after `flush` and recreates the codec with them on
  `reconfigure`.
- **Host tests for all three CSD buffers** — pre-skip 312 → `csd-1 = 6_500_000 ns`, pre-skip 384 →
  `csd-1 = 8_000_000 ns`, `csd-2 = 80_000_000 ns`, each exactly 8 bytes, native-order `u64` (asserted as
  little-endian on aarch64/x86-64), 80 ms seek pre-roll, boundary/truncation of the delay formula, and the
  family-1 4-channel header keeping its full mapping table in `csd-0` while producing the same `csd-1`/`csd-2`.
  `OpusDecoder::new` is exercised for both 312 and 384 pre-skip headers and still fails on a host only at the NDK
  boundary (`NotImplemented`). Host `cargo test --lib` is now **46 passed** (was 45).

### Docs / corrected claims
- README and rustdoc no longer say "the decoder does not drop `pre_skip`; the caller discards it". With the three
  CSD buffers AOSP `C2SoftOpusDec` computes `mSamplesToDiscard = mCodecDelay` from `csd-1` and discards the codec
  delay itself; callers must **not** trim `pre_skip` a second time. The crate does no extra trimming. The old
  caller-discard instruction only existed because alpha.2 sent `csd-0` alone: `C2SoftOpusDec` then enters its
  legacy delay/pre-roll branch and consumes the first two real Opus packets as `int64` nanoseconds (and only
  starts decoding afterwards with garbage `mSamplesToDiscard`) — this is the bug fixed above. Note the table
  contract is the AOSP C2 behaviour; OEM/vendor decoders that ignore `csd-1` were not tested here.
- `0.2.0-alpha.2` entry annotated with the missing `csd-1`/`csd-2` known issue; its incorrect "caller discards
  `pre_skip`" limit is superseded by the 0.3.0-alpha.1 fix.
- Historical `0.2.0-alpha.1` entry: the false claim that "AOSP does not ship those decoders" for MP3/FLAC/Vorbis
  was removed. AOSP does ship Codec2 software decoders for MP3, FLAC, Vorbis, Opus and others; only this crate
  did not implement them at that time (Theora video is still out of scope).

### Limits / not claimed
- No physical-device validation of the corrected Opus CSD ordering/values (host tests + `aarch64-linux-android`
  compile check only); Moto was not touched. The exact bytes follow the AOSP `android12-release` sources.
- Opus: raw `OpusHead` packet input only; ISOBMFF `dOps` has a different layout and is not parsed; mapping
  families 0 and 1 only (version 1, 1..8 channels), family >1 `NotImplemented`; no Ogg/WebM demuxer; always
  48 kHz output; no extra `pre_skip` trimming (AOSP C2 does it from `csd-1`).
- VP8, AV1 and all other alpha.2 limitations are unchanged (AV1 8-bit 4:2:0 parser/CSD only; no device tests).

## [0.2.0-alpha.2] — 2026-12-21

> Known issue in this published alpha: Opus set only `csd-0`; `csd-1` (codec delay/pre-skip in ns) and `csd-2`
> (seek pre-roll in ns) were missing, so AOSP `C2SoftOpusDec` misread the first two real packets and the
> "caller discards pre_skip" note below was wrong for AOSP C2. Fixed in Unreleased above.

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
  `opus_media_format_description` exposes the exact NDK-independent fields for host tests. (`csd-1`/`csd-2` were
  still missing in this alpha — see the known issue and Unreleased above.)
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
  `NotImplemented`. No Ogg/WebM demuxing. Decoding is always 48 kHz. Alpha.2 set only `csd-0`; the
  caller-discard-`pre_skip` instruction in this historical entry was a consequence of that missing CSD and is not
  valid for AOSP C2 once `csd-1`/`csd-2` are supplied (see Unreleased).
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
- No MP3/FLAC/Vorbis/Theora paths in this crate (the FFmpeg fallback stays out of this crate). AOSP's Codec2 does
  ship software decoders for MP3, FLAC, Vorbis and Opus; those codecs were simply not implemented here in this
  alpha. Theora video is not part of the AOSP codec2 soft-decoder set.
- Still alpha, still not validated on a physical device; still engine-agnostic with no Ladybird dependency.

## [0.1.0-alpha.1] — 2026-12-20

- Initial release: H.264/H.265/VP9 video (`VideoDecoder`) and AAC audio (`AacDecoder`) over the synchronous NDK
  ByteBuffer API; Annex-B CSD builders; VP9 keyframe-lazy config; vendor color-format I420 conversion; PCM timeline;
  positive-only decoder-availability cache; host-testable pure core.
