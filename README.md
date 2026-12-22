# tenlux-mediacodec

Engine-agnostic Rust bindings and helpers for **synchronous Android MediaCodec decoding** over the NDK ByteBuffer API.

> **Status: alpha.** The pure Rust core is covered by host tests (94) and the Android target compiles.
> `0.5.0-alpha.1` was exercised on a Moto G60s (Android 12; M8 device run, 2026-12-21): 10 of the 11 requested
> codecs decoded real streams through the public API (AAC, Opus, VP8, H.263, MPEG-4 Part 2, FLAC, MP3, AMR-NB/WB,
> Vorbis, plus H.264 as a video control); high-level AV1 was the one failure (0x0 configure). `0.5.0-alpha.2`
> fixes AV1 and was re-run on the same Moto: `VideoDecoder::new(Av1, av1C)` and
> `VideoDecoder::new_with_dimensions(Av1, av1C, 320, 240)` each decoded all 10/10 frames at 320x240 from
> `c2.android.av1-dav1d.decoder` (10 × 115200 bytes, PTS 0..900000). `0.5.0-alpha.3` is a QA follow-up: the MP3
> header accessors are clarified (`Mp3FrameHeader::samples_per_frame()` primary, `total_samples_per_frame()`
> added, `samples_per_channel()` kept as a deprecated alias) and the MP3 host-contract docs/tests are explicit;
> no decoder behavior changed. Pin an exact version and expect API changes.

> AV1 (`video/av01`, `av1C` CSD), Opus (`audio/opus`, `csd-0` = full `OpusHead`, `csd-1` = codec delay/pre-skip
> in ns, `csd-2` = seek pre-roll in ns) and VP8 (`video/x-vnd.on2.vp8`, lazy from the first keyframe like VP9) work
> through MediaCodec when the platform has a decoder;
> `decoder_is_available` is the availability gate and host stubs return clear `NotImplemented` errors (the FFmpeg
> fallback stays engine-side, not in this crate).
>
> AV1 dimensions: `VideoDecoder::new(Av1, av1C)` reads the coded width/height from a Sequence Header OBU in the
> `av1C` `configOBUs` (the usual FFmpeg/libaom MP4 layout; the M8 sample's `av1C` yields 320x240). When the record
> has no sequence header, `VideoDecoder::new_with_dimensions(Av1, av1C, width, height)` takes the container's
> track size. A 0x0 AV1 `MediaFormat` is never sent to MediaCodec: `c2.android.av1-dav1d.decoder` on the Moto
> rejected `width=0,height=0` with EINVAL in M8, while the same 10-sample 320x240 stream decoded 10/10 through the
> public `ffi` path with explicit dimensions. In the M10 repeat of `0.5.0-alpha.2`, both high-level paths above
> decoded 10/10 frames (320x240, 1152000 bytes, PTS 0..900000) through `c2.android.av1-dav1d.decoder`, and `new`
> with a header-only `av1C` (no `configOBUs`/sequence header) was rejected on-device with `Invalid` and the hint
> instead of reaching MediaCodec.
>
> FLAC (`audio/flac`, canonical 42-byte `fLaC` + STREAMINFO `csd-0`), MP3 (`audio/mpeg`, CSD-less MPEG audio
> frames) and AMR-NB/AMR-WB (`audio/3gpp`, `audio/amr-wb`, CSD-less storage-format ToC frames) have parsers,
> `MediaFormat` descriptions and high-level decoders too. They share the AAC/Opus PCM pipeline and the same
> `decoder_is_available(mime)` gate. On the Moto G60s (M8) FLAC, MP3, AMR-NB/WB and Vorbis decoded real streams
> through the public decoders: FLAC/AMR/Vorbis via `c2.android.*`, MP3 via vendor `OMX.MTK.AUDIO.DECODER.MP3`.
>
> H.263 (`video/3gpp`, no CSD; configured lazily from the first intra picture header, including the baseline
> SQCIF/QCIF/CIF/4CIF/16CIF source formats and the H.263+ custom picture format) and MPEG-4 Part 2
> (`video/mp4v-es`, `csd-0` = the ESDS `DecoderSpecificInfo` VOS/VOL bytes, width/height parsed from a rectangular
> VOL) have parsers and `VideoDecoder` paths too. Both decoded on the Moto G60s in M8 through vendor MTK
> decoders (`c2.mtk.h263.decoder`; `video/mp4v-es` is served only by `c2.mtk.mpeg4.decoder`, AOSP
> `c2.android.mpeg4.decoder` is disabled there).
>
> Vorbis (`audio/vorbis`, `csd-0` = 30-byte identification header, `csd-1` = setup header, comment header never
> sent) has parsers, a `MediaFormat` description and `VorbisDecoder` with a configurable AOSP C2 `numPageFrames`
> buffer trailer (`VorbisBufferPolicy`, default `-1`, or `None`/`Value(i32)`/custom suffix). Device-verified on
> the Moto G60s (M8) with AOSP `c2.android.vorbis.decoder`: the default `AospNumPageFramesMinusOne` decoded the
> full stream (48704 samples). `None` and `Value(1)` must **not** be used on AOSP C2: they gave truncated output
> (18766 and 48 samples) with a premature EOS and no NDK error; they are for vendor/other environments whose
> decoder does not require the trailer. AOSP's trailer is an undocumented C2 contract and vendor decoders may
> differ.
>
> For data the crate cannot infer, the public extensible API (`AudioFormatSpec`, `VideoFormatSpec`, `BufferSuffix`,
> `FrameTransform`) lets a caller supply its own MIME, dimensions, PCM encoding, zero-to-N CSD buffers, extra
> `MediaFormat` fields and a per-buffer trailer for any audio or video decoder. See
> [Extending / custom data](#extending--custom-data).

The crate is self-contained: it does not depend on Ladybird, `libmedia_rust`, `libgfx_rust`, `ak`, or any other media
engine. On Android its only external dependency is [`ndk-sys`](https://crates.io/crates/ndk-sys) with the `media`
feature. On other targets the same public API compiles, codec constructors return
`ErrorCategory::NotImplemented`, and all parsers/converters remain usable and tested.

## What it does

- **Video decoding** — H.264 (Baseline/Main/Extended/High, 8-bit 4:2:0), H.265 (Main, 8-bit 4:2:0), VP8 (8-bit
  4:2:0, no CSD, configured lazily from the first keyframe header including its coded width/height), VP9 (profile 0,
  8-bit 4:2:0, configured lazily from the first keyframe), AV1 (8-bit 4:2:0 via an `av1C` configuration record;
  width/height come from a Sequence Header OBU in `configOBUs` or from explicit `new_with_dimensions` — 0x0 is
  rejected before MediaCodec), H.263 (`video/3gpp`: no CSD, configured lazily from
  the first intra picture's header; baseline SQCIF/QCIF/CIF/4CIF/16CIF and H.263+ `UFEP=1` fixed/custom `CPFMT`
  sizes) and MPEG-4 Part 2 (`video/mp4v-es`: `csd-0` = ESDS `DecoderSpecificInfo`, rectangular VOL width/height
  when present, VOP access units submitted whole).
- **Video configuration** — parses AVCDecoderConfigurationRecord / HEVCDecoderConfigurationRecord (and Annex-B
  parameter-set fallbacks), builds Annex-B CSD buffers for `MediaFormat`, reads VP8 keyframe dimensions and VP9
  keyframe headers including superframes, parses `av1C`, reads H.263 picture headers (baseline `PTYPE` and
  H.263+ `PLUSPTYPE`/`CPFMT`), extracts the ESDS `DecoderSpecificInfo` (`0x03`/`0x04`/`0x05` descriptors, 1–4-byte
  lengths) and MPEG-4 rectangular VOL dimensions, and splits access units into NAL units for decoders that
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
  pre-skip in the identification header). `csd-1` is derived from the header, **not always 8,000,000**: that value
  is only for `pre_skip = 384`; a typical libopus stream with `pre_skip = 312` gets `6_500_000`. The M8 Moto run
  decoded both correctly (48576 = 51×960 − 384 and 48648 = 51×960 − 312 samples);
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
- **FLAC decoding** — `FlacDecoder` drives `audio/flac`. `FlacStreamInfo`/`parse_flac_stream_info` parse a 34-byte
  STREAMINFO payload; `parse_flac_configuration` accepts a `fLaC` metadata stream (the first block must be
  STREAMINFO; further metadata blocks are allowed) and `parse_flac_codec_private` also accepts a bare 34-byte
  STREAMINFO (`dfLa` in MP4, or `CodecPrivate` without the `fLaC` marker). `FlacStreamInfo::csd_0` always builds
  the canonical **42-byte** `csd-0`: ASCII `fLaC`, the metadata block header `80 00 00 22` (last block, type 0,
  length 34) and the 34-byte STREAMINFO — never the bare STREAMINFO. STREAMINFO fields are validated (maximum
  block size non-zero, sample rate 1..=655350 Hz, 1..=8 channels, bits per sample 8/16/24/32). `FlacDecoder`
  sets `sample-rate`/`channel-count` from STREAMINFO, requests float PCM first and falls back to 16-bit PCM if
  the platform refuses; AOSP's `C2SoftFlacDec` supports PCM16 and float. Each queued buffer is one raw FLAC
  audio frame (frame sync, no `fLaC` metadata and no Ogg pages).
- **MP3 decoding** — `Mp3Decoder` drives `audio/mpeg` with no codec-specific data (`mp3_media_format` never calls
  `set_csd`). `mp3_frame_header` parses the 4-byte MPEG audio header (sync word, MPEG-1/2/2.5, Layer I/II/III,
  bitrate table, sample rate, padding, channel mode, CRC flag) and computes the frame length and samples per
  frame. `Mp3FrameHeader::samples_per_frame()` (the primary accessor, same value as the `samples_per_frame`
  field) is the number of PCM samples **per channel** produced by one frame — 384 for Layer I, 1152 for Layer II
  and MPEG-1 Layer III, 576 for MPEG-2/2.5 Layer III. It is not divided by the channel count: MPEG-1 Layer III
  stereo yields 1152 samples on each of the two channels, and `total_samples_per_frame()` returns the total across
  channels (2304 there, 1152 for mono). `samples_per_channel()` is kept as a deprecated alias for
  `samples_per_frame()` with the same value and clarified docs. `parse_mp3_frame` additionally requires exactly
  one whole frame. `sample-rate` and `channel-count` are
  taken from the first frame header; AOSP's soft decoder can update them from the first frame and reports
  `OutputFormatChanged`. The input is whole MPEG audio frames with their headers; ID3v1/v2, APE tags, junk before
  the sync word and container framing are not handled or skipped. On non-Android hosts `Mp3Decoder::new`
  validates the whole frame first and then returns `NotImplemented` for a valid frame, the same as
  `FlacDecoder::new`/`OpusDecoder::new`/`AmrDecoder::new`/`VorbisDecoder::new`; a malformed or truncated frame, or
  a buffer with trailing bytes, returns `Corrupted` before the NDK boundary on every target. MP3 is decoded as
  16-bit PCM only (float is never requested from AOSP's soft decoder). Gapless/decoder-delay handling is **per decoder** and the crate
  applies no extra trim: on the Moto G60s the platform selected vendor `OMX.MTK.AUDIO.DECODER.MP3`, which
  compensated its 529-sample delay itself (M8: 49007 = 49536 − 529 samples from a 43-frame 48 kHz stream). AOSP's
  soft decoder also subtracts its 529-sample delay from the first output and appends 529 zero samples at EOS
  itself. Do not subtract 529 samples again on top, and expect different counts from a different MP3 decoder.
- **AMR-NB / AMR-WB decoding** — `AmrDecoder` drives `audio/3gpp` (8000 Hz mono) and `audio/amr-wb` (16000 Hz
  mono) with no codec-specific data. The input is one storage-format AMR frame per call: the one-byte ToC
  (`FM = (toc >> 3) & 0x0F`) followed by the packed speech bits. `amr_frame_size` returns the table-derived
  total frame size (AOSP `C2SoftAmrDec.cpp` sizes + 1 for the ToC), `parse_amr_frame` requires exactly one whole
  frame and exposes the ToC fields. The `#!AMR\n` / `#!AMR-WB\n` file magic and 3GP/ISOBMFF length framing must
  be stripped by the demuxer and are rejected. Each frame is 20 ms: 160 PCM samples for NB, 320 for WB. AMR is
  decoded as 16-bit PCM only (float is never requested).
- **Vorbis decoding** — `VorbisDecoder` drives `audio/vorbis` with `csd-0` = the raw 30-byte identification header
  (`0x01 "vorbis"`) and `csd-1` = the raw setup header (`0x05 "vorbis"`); the comment header (`0x03 "vorbis"`) is
  parsed only so a demuxer can skip it and is never CSD. `parse_vorbis_identification_header` validates version 0,
  channels > 0, sample rate > 0, the three bitrate fields, blocksize exponent nibbles 6..=13 with
  blocksize_0 <= blocksize_1 and the framing bit. `parse_vorbis_setup_header` checks only the packet type, the
  `"vorbis"` magic and a non-empty body — the setup bitstream (codebooks/floors/residues/mappings/modes and its
  trailing framing bit) is passed through opaquely and validated by libvorbis inside the platform decoder.
  `VorbisMediaFormatSpec`/`vorbis_media_format` set `sample-rate`, `channel-count`, `csd-0`, `csd-1` and no
  `pcm-encoding`: AOSP `C2SoftVorbisDec` emits native signed 16-bit PCM only, so float is never requested and the
  shared pipeline converts to planar f32. Each `queue` takes one raw Vorbis audio packet (the Ogg packet payload, no
  Ogg page framing) and appends the `VorbisBufferPolicy` trailer: the default `AospNumPageFramesMinusOne` appends a
  native-endian `int32_t -1`, which AOSP C2 reads from the last four bytes of every audio buffer; `None` disables
  the trailer and `Value(i32)`, `queue_with_suffix` or `queue_with_transform` supply custom bytes. `set_policy`
  changes it at any time; `reconfigure`, `flush`, `drain` and `release` follow the shared engine.
  **AOSP C2 needs the default:** on the Moto G60s (M8, `c2.android.vorbis.decoder`) the default policy decoded the
  stream fully (48704 samples, 24 blocks), while `None` gave only 18766 samples (10 blocks) and `Value(1)` gave
  48 samples (1 block), both with a premature EOS and no NDK error. `None`/`Value`/custom trailers are for
  vendor or other environments whose decoder does not require the AOSP C2 trailer; do not use them on AOSP C2.
- **Audio codec helpers** — `AudioCodec` enumerates AAC, Opus, FLAC, MP3, AMR-NB, AMR-WB and Vorbis with `mime()`,
  `from_mime()` and `is_available()` (a thin wrapper over `decoder_is_available`). `FlacMediaFormatSpec`,
  `Mp3MediaFormatSpec`, `AmrMediaFormatSpec` and `VorbisMediaFormatSpec` expose the exact NDK-independent
  `MediaFormat` values (MIME, sample rate, channel count, CSD/`pcm-encoding` where applicable) for host tests.
- **Extensible format data** — `AudioFormatSpec`/`VideoFormatSpec` carry a caller-supplied MIME, dimensions/PCM
  encoding, `csd: Vec<Vec<u8>>` (any count, 0..N, arbitrary length/content) and extra typed `MediaFormat` fields;
  `BufferSuffix`/`FrameTransform` and the `*_with_suffix` methods append an arbitrary trailer to queued audio or
  video payload buffers. See [Extending / custom data](#extending--custom-data).
- **PCM output** — converts interleaved 16-bit or float PCM to owned planar `f32` blocks with presentation
  timestamps. Partial sample frames are preserved across buffers. The buffer is a front-consumed `VecDeque<u8>`,
  not a `Vec` shifted with `Vec::drain(..offset)` in the hot path.
- **RAII and status handling** — `Format`, `Codec`, input/output buffer guards and high-level decoders release their
  NDK resources on drop. Explicit `queue`, `release`, `flush`, `stop` and `release()` calls return the NDK status
  instead of silently discarding it.
- **Mid-stream reconfiguration** — `VideoDecoder::reconfigure` accepts a new H.264/H.265 configuration record or
  new MPEG-4 Part 2 `DecoderSpecificInfo`; `queue_frame` also detects a complete in-band SPS/PPS (VPS/SPS/PPS for
  H.265) whose decoding-relevant configuration changed and transparently rebuilds the codec before queueing that
  keyframe. H.263 has no explicit configuration record: `new(H263, ..)` is lazy from the first intra picture and
  `reconfigure` returns `Invalid`. H.263 picture-size changes and MPEG-4 in-band VOL headers in later access units
  are not detected; create a new H.263 decoder for a different size. `AacDecoder::reconfigure`
  rebuilds the AAC codec for a new AudioSpecificConfig; `OpusDecoder::reconfigure` does the same for a new OpusHead.
  Old frames/PCM/timestamps from the old configuration are discarded, and the old codec is stopped/deleted by RAII.
  The in-band video path and AAC/Opus reconfiguration are no-ops for an identical configuration; an explicit
  `FlacDecoder::reconfigure` accepts new FLAC metadata, and `Mp3Decoder::reconfigure` accepts a first frame
  header with the new sample rate/channel count (AMR has no CSD and a fixed format). `VideoDecoder::reconfigure`
  always rebuilds, like the original backend.

## Video codecs

| Codec | Android MIME | Configuration / API | Codec-specific data | Input per `queue_frame` call | Notes / limits |
|---|---|---|---|---|---|
| H.264 | `video/avc` | `VideoDecoder::new(H264, avcC)`; in-band SPS/PPS reconfigure | `csd-0`/`csd-1` = Annex-B SPS/PPS | length-prefixed or Annex-B access unit (split into NAL units) | 8-bit 4:2:0, Baseline/Main/Extended/High |
| H.265 | `video/hevc` | `VideoDecoder::new(H265, hvcC)`; in-band VPS/SPS/PPS reconfigure | `csd-0` = Annex-B VPS/SPS/PPS | as above | 8-bit Main 4:2:0 only |
| VP8 | `video/x-vnd.on2.vp8` | lazy from first keyframe (`vp8_configuration_from_keyframe`) | none | whole access unit | 8-bit 4:2:0; keyframe header gives width/height |
| VP9 | `video/x-vnd.on2.vp9` | lazy from first keyframe (`vp9_configuration_from_keyframe`) | none | whole access unit | 8-bit 4:2:0 profile 0 |
| AV1 | `video/av01` | `VideoDecoder::new(Av1, av1C)` (width/height from a Sequence Header OBU in `configOBUs`), or `VideoDecoder::new_with_dimensions(Av1, av1C, width, height)`; `reconfigure_with_dimensions` for a new record/track size | `csd-0` = `av1C`; `csd-1` = `configOBUs` verbatim (all bytes after the record header, no length prefix) if version 1 | whole access unit | 8-bit 4:2:0; 0x0 dimensions are rejected with `Invalid` before MediaCodec, so the no-dimensions constructor needs a sequence header in `configOBUs` |
| H.263 | `video/3gpp` | lazy from first intra picture (`h263_configuration_from_picture_header`); `VideoDecoder::new(H263, &[])` | none (`csd` empty) | whole H.263 byte-stream access unit starting with PSC | baseline short header + H.263+ `UFEP=1` fixed/custom `CPFMT`; first picture must be intra; PB/B/EI/EP rejected; no in-band size changes; keyframe flag from container |
| MPEG-4 Part 2 | `video/mp4v-es` | `VideoDecoder::new(Mpeg4, dsi)` where `dsi` is the ESDS `DecoderSpecificInfo` from `parse_esds_decoder_specific_info`; `mpeg4_configuration_from_esds` combines extraction and config building | `csd-0` = decoder-specific info (VOS/VOL bytes), never the whole `esds` | whole VOP byte-stream access unit | width/height parsed from a rectangular VOL if present, else 0x0; VOS-only DSI accepted with 0x0; non-rectangular VOL `NotImplemented`; in-band VOL/size change not handled; keyframe from container; on Moto vendor MTK only |

Availability for every row is `decoder_is_available(mime)`; only positive probe results are cached. The M0
inventory (`dumpsys media.player` on Moto G60s, SDK 31) found AOSP `c2.android.h263.decoder` and vendor
`c2.mtk.h263.decoder` advertised for `video/3gpp`. For `video/mp4v-es`, only vendor `c2.mtk.mpeg4.decoder` is in
the effective list: `c2.android.mpeg4.decoder` exists in the XML but is `enabled="false"`. Being advertised in
`dumpsys` is not a decode test.

## Audio codecs

| Codec | Android MIME | High-level API | Codec-specific data | Input per `queue` call | Output |
|---|---|---|---|---|---|
| AAC | `audio/mp4a-latm` | `AacDecoder` | `csd-0` = AudioSpecificConfig | raw AAC access unit (no ADTS) | float requested, 16-bit PCM fallback; planar f32 |
| Opus | `audio/opus` | `OpusDecoder` | `csd-0` = full `OpusHead`; `csd-1` = codec delay in ns; `csd-2` = seek pre-roll in ns | raw Opus packet (no Ogg) | always 48 kHz; float requested, 16-bit PCM fallback; planar f32 |
| FLAC | `audio/flac` | `FlacDecoder` | `csd-0` = canonical 42-byte `fLaC` + STREAMINFO block | one raw FLAC frame (frame sync; no `fLaC` metadata, no Ogg) | STREAMINFO sample rate/channels; float requested, 16-bit PCM fallback; planar f32 |
| MP3 | `audio/mpeg` | `Mp3Decoder` | none | exactly one whole MPEG audio frame including its header (no ID3/APE tags) | PCM16 only (float never requested); planar f32 |
| AMR-NB | `audio/3gpp` | `AmrDecoder::new(AmrVariant::Narrowband)` | none | one storage-format frame: 1-byte ToC + speech bits (no `#!AMR`, no 3GP framing) | 8000 Hz mono, 160 samples per frame; PCM16 only; planar f32 |
| AMR-WB | `audio/amr-wb` | `AmrDecoder::new(AmrVariant::Wideband)` | none | one storage-format frame: 1-byte ToC + speech bits (no `#!AMR-WB`, no 3GP framing) | 16000 Hz mono, 320 samples per frame; PCM16 only; planar f32 |
| Vorbis | `audio/vorbis` | `VorbisDecoder::new(id_header, setup_header)` / `from_headers_with_policy` | `csd-0` = 30-byte identification header; `csd-1` = setup header; comment header never sent | one raw Vorbis audio packet (no Ogg page framing); default `VorbisBufferPolicy::AospNumPageFramesMinusOne` appends native-endian `int32_t -1` | identification sample rate/channels; PCM16 only (float never requested); planar f32 |

`Vorbis` (`audio/vorbis`) is implemented with the AOSP C2 trailer made configurable: the default
`VorbisBufferPolicy::AospNumPageFramesMinusOne` appends native-endian `int32_t -1` to every queued audio packet
because AOSP `C2SoftVorbisDec` reads the last four input bytes as `numPageFrames` (`-1` = do not limit).
**AOSP C2 needs that default:** the M8 Moto G60s run with `c2.android.vorbis.decoder` decoded 48704 samples with
`AospNumPageFramesMinusOne`, while `None` gave only 18766 samples and `Value(1)` gave 48 samples, both truncated
with a premature EOS and no NDK error. `VorbisBufferPolicy::None`, `Value(i32)`, `queue_with_suffix` and
`FrameTransform` are therefore for vendor/other decoders that expect raw packets or a different trailer, not for
AOSP C2. This trailer is an AOSP implementation detail, not part of the documented MediaCodec CSD table.
Availability for every row is `decoder_is_available(mime)` (or `AudioCodec::is_available()`); only positive probe
results are cached. The M0 inventory (`dumpsys media.player` on Moto G60s, SDK 31) found AOSP `c2.android.*`
decoders advertised for all seven MIME types above (including `c2.android.vorbis.decoder`); MP3 is also advertised
by vendor `OMX.MTK.AUDIO.DECODER.MP3` with a better rank (6 vs 8), so on that device the platform may pick the
vendor MP3 decoder. The M8 device run then decoded real streams through the public API on the Moto G60s: AAC
(`c2.android.aac`), Opus (`c2.android.opus`), FLAC (`c2.android.flac`), MP3 (vendor `OMX.MTK.AUDIO.DECODER.MP3`,
which compensated the 529-sample delay itself: 49007 = 49536 − 529), AMR-NB/WB (`c2.android.amrnb`/`amrwb`),
Vorbis (`c2.android.vorbis.decoder`, default policy), VP8 (MTK), H.263 (MTK), MPEG-4 Part 2 (vendor MTK), H.264
(vendor MTK control). AV1 was the one high-level failure in that run (0x0 configure); it is what 0.5.0-alpha.2
fixes. See `M8-DEVICE-TEST-050.md` for the full evidence.

## Extending / custom data

The built-in specs cover the AOSP formats, but a vendor decoder may need fields the crate cannot infer, an unusual
number of CSD buffers, or a trailer on every input buffer. Two public low-level layers cover those cases without
touching the codec wrappers.

**Format descriptions.** `AudioFormatSpec` and `VideoFormatSpec` are plain descriptions with `mime`, audio
`sample_rate`/`channel_count`/`pcm_encoding` or video `width`/`height`, `csd: Vec<Vec<u8>>` (zero to any number of
buffers, written as `csd-0`, `csd-1`, ...) and `extra: Vec<(String, FormatValue)>` for additional `MediaFormat` keys
(`FormatValue::Int32`, `Int64`, `String`, `Bytes`). `plan()` is pure and host-testable: it returns the exact
`(key, value)` list (`FormatPlan`, with `plan.get(key)`, `plan.csd(n)`, `plan.fields`). `write_to(&mut sink)` runs
that same plan through a `FormatSink`: `FormatRecorder` on a host (for tests and previews) or the real NDK `Format`
on Android. `to_media_format()` creates the NDK `MediaFormat` directly. Existing descriptions convert in:
`AudioFormatSpec::from(&OpusMediaFormatSpec)`, `from(&FlacMediaFormatSpec)`, `from(&Mp3MediaFormatSpec)`,
`from(&AmrMediaFormatSpec)`, `from(&VorbisMediaFormatSpec)` and `VideoFormatSpec::try_from(&VideoConfig)`.

```rust
use tenlux_mediacodec::{AudioFormatSpec, ENCODING_PCM_FLOAT, FormatValue, VideoFormatSpec};

// A vendor audio decoder with its own MIME, two arbitrary CSD blobs and extra keys.
let audio = AudioFormatSpec::new("audio/x-vendor-codec", 48_000, 2)
    .with_csd(vendor_id_header)       // csd-0
    .with_csd(vendor_setup_blob)      // csd-1; add as many as needed (or none)
    .with_pcm_encoding(ENCODING_PCM_FLOAT)
    .with_extra("bitrate", FormatValue::Int32(128_000));
let plan = audio.plan()?;              // pure; works on any host
let format = audio.to_media_format()?; // Android: real AMediaFormat (host: NotImplemented)

// Override video dimensions / CSD for a vendor decoder.
let video = VideoFormatSpec::new("video/x-vendor-h264", 1920, 1080)
    .with_csd(annex_b_sps_pps)
    .with_csd(extra_vendor_blob);
```

The raw escape hatch is the public `ffi` module: a `Format` from `to_media_format()` can be passed to
`ffi::Codec::create_decoder(&audio.mime)` -> `configure(&format)` -> `start()`, and the caller drives
`dequeue_input_buffer`/`queue_data` and `dequeue_output_buffer` itself. That path also works for formats this crate
has no parser for at all. On a host, `FormatSink` + `FormatRecorder` is the testable equivalent of writing the same
fields into the NDK format.

**Payload suffixes (trailers).** `BufferSuffix` holds arbitrary bytes; `FrameTransform::with_suffix(suffix)` returns a
policy that appends them to every queued payload buffer. `FrameTransform::none()` (the default) adds nothing and
existing behaviour is unchanged. `apply` and `apply_checked` are the pure helpers (the checked form rejects buffers
beyond the `i32` MediaCodec limit and allocation failures). Per-call methods accept an explicit trailer or
transform, replacing the configured one for that call: `queue_with_suffix(payload, pts_us, suffix)` on `AacDecoder`,
`OpusDecoder`, `FlacDecoder`, `Mp3Decoder`, `AmrDecoder` and `VorbisDecoder`; `queue_frame_with_suffix(data,
pts_us, keyframe, suffix)` on `VideoDecoder`. `set_frame_transform(...)` stores a transform for all subsequent
payloads. Suffixes are appended only to payload buffers: never to CSD / codec-config submission or the empty EOS
buffer. For H.264/H.265, where one access unit is split into NAL units, each submitted NAL payload gets the suffix.

```rust
use tenlux_mediacodec::{BufferSuffix, FrameTransform, VorbisBufferPolicy, VorbisDecoder};

// Per-call custom trailer (replaces the configured transform for this call):
decoder.queue_with_suffix(packet, pts_us, &[0x00, 0x00, 0x00, 0x01])?;
// Persistent custom transform (audio or video):
decoder.set_frame_transform(FrameTransform::with_suffix(BufferSuffix::new(vec![0xAA, 0xBB])));
video.set_frame_transform(FrameTransform::from(BufferSuffix::new(vec![0x00])));
video.queue_frame_with_suffix(access_unit, pts_us, keyframe, &[0x00])?;

// Vorbis: the AOSP C2 numPageFrames policy is a built-in transform.
let mut vorbis = VorbisDecoder::from_headers_with_policy(&id_header, &setup_header, VorbisBufferPolicy::None)?;
vorbis.set_policy(VorbisBufferPolicy::Value(1));
```

**Boundaries.** The crate writes the given fields and trailers verbatim. It does not know whether a particular
vendor decoder wants them, does not parse vendor CSD layouts and does not demux containers. Building a valid vendor
payload (buffer ordering, `numPageFrames` values, vendor field endianness) is the caller's responsibility; the crate
guarantees only that the supplied bytes arrive unchanged with the configured suffix last, and that the CSD count is
not capped at three. Extra keys that collide with fields the spec already sets (`mime`, dimensions,
`pcm-encoding`, `csd-*`) or are duplicated/empty/contain NUL are rejected with `Invalid`, as are non-positive audio
rates/channels and negative video dimensions.

## What it does not do

- No encoders, no Surface/`ImageReader`/zero-copy rendering, no async callback mode.
- No DRM, `MediaDrm`, CryptoInfo or secure buffers.
- AAC input is a raw access unit plus an AudioSpecificConfig (ADTS framing is not parsed here). Opus input is raw
  Opus packets plus the raw `OpusHead` packet: Ogg/WebM demuxing is not part of this crate, ISOBMFF `dOps` (a
  different layout) must be converted to `OpusHead` by the caller, and mapping families above 1 are rejected with
  `NotImplemented`. The codec delay is signalled through `csd-1` as `pre_skip * 1e9 / 48000` (so `6_500_000` for
  the typical `pre_skip = 312`, `8_000_000` only for `384`); decoders that ignore `csd-1` (or use a different
  pre-skip convention) are not compensated by this crate. Vorbis input is the raw identification/setup/comment
  packets and raw audio packets: Ogg page demuxing, lacing, CRC and granule positions, as well as Matroska
  `XiphExtradata` or MP4 `esds` unpacking, belong to the caller. On AOSP C2 Vorbis needs the default
  `numPageFrames = -1` trailer; `None`/`Value` are for vendor decoders only (see the Vorbis limits below).
- No container demuxers or tag parsers: MP3 input must already be clean, whole MPEG audio frames (ID3v1/v2, APE
  tags, junk before the sync word and container framing are not stripped; ID3v2 input returns `NotImplemented`,
  other non-frame input `Corrupted`). FLAC input is the `fLaC` metadata stream or a bare STREAMINFO for
  `csd-0`, plus raw FLAC frames; Ogg pages and other FLAC metadata blocks are not forwarded or decoded by this
  crate. AMR input is storage-format frames without the `#!AMR`/`#!AMR-WB` file magic or 3GP/ISOBMFF framing.
  Demuxing belongs to the caller/engine.
- No 10-bit, 4:2:2 or 4:4:4 video, and no RGB output. AV1 support is 8-bit 4:2:0 `av1C` parsing/CSD building plus
  dimensions from a Sequence Header OBU in `configOBUs` (or explicit `new_with_dimensions`/`VideoConfig::with_dimensions`);
  the sequence-header parser reads only up to the coded width/height and skips timing/decoder-model/operating-point
  fields structurally. 10-bit AV1 is rejected with `NotImplemented`. An `av1C` without a sequence header in
  `configOBUs` has unknown (0x0) size and `VideoDecoder::new` rejects it with `Invalid` and a hint; the decoder is
  not configured lazily from the first frame, so pass the track size or extract it from the first temporal unit
  with `av1_sequence_header_from_obus`. In-band AV1 size changes are not detected (rebuild with
  `reconfigure_with_dimensions`). H.265 Main 10 and other unsupported profiles are rejected with `NotImplemented`.
- No H.265 enhancement layers / Dolby Vision, and no HDR mastering/display metadata or HDR10+ extraction.
- H.264, H.265 and VP9 CICP is extracted from the bitstream (for H.265 the VUI colour description is parsed past
  scaling lists, PCM, short-term reference picture sets and long-term reference pictures). HDR mastering/CTA/SEI
  metadata is still not extracted by this crate; container colour metadata stays the caller's responsibility.
- VP8 support is the CSD-less lazy path (keyframe header gives width/height); no VP8-specific extensions beyond what
  MediaCodec decodes from the bitstream are handled here.
- H.263 limits: only the baseline short header and H.263+ `PLUSPTYPE` with `UFEP=1` are parsed; PB-frames,
  improved PB-frames, B/EI/EP pictures return `NotImplemented`, and a `UFEP=0` intra header cannot supply the size
  on the first picture. Optional H.263+ coding modes are not interpreted. Width/height are taken once from the first
  intra picture; later picture-size changes are not detected and no CSD is ever sent. `reconfigure` is `Invalid`
  for H.263 (create a new decoder). The keyframe flag is the container's. Decoded on the Moto G60s in M8 through
  the vendor MTK H.263 decoder (176x144 intra stream); PB/B/EI/EP modes remain untested on a device.
- MPEG-4 Part 2 limits: `parse_esds_decoder_specific_info` extracts only the first `DecoderSpecificInfo` (tag
  `0x05`) under `DecoderConfigDescriptor` (tag `0x04`) inside `ES_Descriptor` (tag `0x03`), accepting an `esds`
  box, a FullBox payload (version 0) or a bare `ES_Descriptor`; `objectTypeIndication` is not validated there. `csd-0` is
  the DSI verbatim. Only rectangular VOLs are parsed, and only through their width/height (and timing fields); a
  VOS-only DSI gives 0x0 sizes. In-band VOL headers and mid-stream size changes are not detected; B-frame/reorder
  handling is not implemented (`reorder_frames = 0`, keyframe flag from the container). On the Moto G60s only
  vendor `c2.mtk.mpeg4.decoder` serves `video/mp4v-es` (AOSP `c2.android.mpeg4.decoder` is disabled; AOSP's soft
  decoder covers Simple profile), and Advanced Simple tools/B-frames depend on that vendor decoder. Simple-profile
  VOS/VOL DSI (csd-0) decoded a 320x240 stream on the Moto G60s in M8 through that vendor decoder; VOS-only 0x0
  sizing and Advanced Simple tools remain untested.
- Alpha simplifications: video output has no reference-only intent tracking and no frame pool (each frame allocates
  its own I420 `Vec`). Missing platform decoders are probed on each call, while successful probes are cached.
- FLAC limits: STREAMINFO sample rate 1..655350 Hz, 1..8 channels, bits per sample 8/16/24/32 (other values are
  `Corrupted`). Only the canonical `fLaC` + STREAMINFO `csd-0` is emitted; VORBIS_COMMENT/PADDING/PICTURE blocks
  in an input `fLaC` stream are not copied. The crate does not verify FLAC MD5 signatures (AOSP disables MD5
  checking too). PCM16 or float only, per AOSP `C2SoftFlacDec`; 8/24/32-bit streams are converted by the
  platform decoder to the requested output encoding, which was not measured on a device (M8 used a standard
  16-bit 48 kHz stereo FLAC, decoded 48000/2 through `c2.android.flac` with the canonical 42-byte `csd-0`). One
  raw frame per input buffer (AOSP soft does not support several FLAC frames in one buffer).
- MP3 limits: header parsing covers MPEG-1, MPEG-2 and MPEG-2.5 Layer I/II/III; free-format bitrate frames
  (bitrate index 0) return `NotImplemented`; reserved fields return `Corrupted`. One whole frame per input
  buffer (a buffer with two frames or trailing bytes is rejected). The whole-frame length comes from the header
  including the padding bit: `FF FB B0 00` (padding 0) declares 626 bytes, so a 627-byte buffer with that header
  has one trailing byte and is `Corrupted`; a 627-byte frame needs the padding bit set (`FF FB B2 00`). On
  non-Android hosts a valid whole frame returns `NotImplemented`; malformed/trailing-byte input is still
  `Corrupted` before that NDK boundary. **Gapless is per decoder:** AOSP's soft MP3
  decoder subtracts its 529-sample output delay from the first decoded output and appends 529 zero samples at end
  of stream itself. On the Moto G60s the platform picked vendor `OMX.MTK.AUDIO.DECODER.MP3`, and M8 showed it
  compensated the 529-sample delay itself: 49007 = 49536 − 529 samples from a 43-frame MPEG-1 Layer III 48 kHz
  stream. This crate does no extra gapless trimming and does not compensate vendor decoders; do not subtract 529
  again on top. Layer I/II decoding was not device-tested; ordinary Layer III frames are the target.
- AMR limits: one storage-format frame per input buffer; no file magic, no 3GP/ISOBMFF framing. NB accepts frame
  types 0..=11 and 15 (no data); WB accepts 0..=9, 14 (speech lost) and 15 (no data); reserved types (NB 12..=14,
  WB 10..=13) return `Corrupted`, as do truncated frames, trailing bytes after a frame and the file magic. On
  AOSP, SID/speech-lost/no-data frames produce silence, and WB output has its two least-significant bits
  cleared (14-bit output); neither was specifically verified on a device. M8 decoded real AMR-NB and AMR-WB
  streams on the Moto G60s through `c2.android.amrnb` / `c2.android.amrwb` (160/320 samples per 20 ms frame, mono).
- Vorbis limits: raw packets only (no Ogg page/lacing/CRC/granule handling, no Matroska `XiphExtradata` or MP4
  `esds` unpacking). Setup-header validation is minimal (packet type, `"vorbis"` magic, non-empty body only): a
  corrupt setup payload passes the parser and fails later when the platform decoder parses `csd-1` at configure or
  first-buffer time. Identification-header fields are syntax-checked only; the platform decoder's own rate, channel,
  bitrate and profile limits still apply. Output is PCM16 only (float is never requested; a vendor decoder that
  wants float must be driven through `AudioFormatSpec`/the `ffi` raw path). The default `csd-0` is the canonical
  first 30 bytes of the identification packet (trailing bytes are dropped); the comment header is never placed in
  CSD. The default buffer trailer is the AOSP C2 `numPageFrames = -1` contract, which is not part of the documented
  MediaCodec CSD table. **AOSP C2 requires it and only it:** on the Moto G60s (M8, `c2.android.vorbis.decoder`)
  `AospNumPageFramesMinusOne` decoded 48704 samples (24 blocks), while `VorbisBufferPolicy::None` produced 18766
  samples (10 blocks) and `Value(1)` produced 48 samples (1 block), both truncated with a premature EOS and no NDK
  error. `None`, `Value(i32)`, `queue_with_suffix` and `FrameTransform` are for vendor/other decoders that do not
  require the AOSP C2 trailer or expect a different one; do not use them on AOSP C2. Non-negative `numPageFrames`
  values need knowledge of Ogg page framing, which this crate does not parse. No gapless/comment/granule timing
  handling.
- Device status: `0.5.0-alpha.2` was checked with host tests (93), `cargo clippy --all-targets -- -D warnings`, the
  aarch64 Android compile check, plus an AV1-only repeat on the Moto G60s (M10, 2026-12-21). `0.5.0-alpha.3`
  only clarifies the MP3 header accessors/docs and adds host tests (94); it has no decoder behavior change and was
  not run on a device. The M8 run covered
  `0.5.0-alpha.1` on that Moto (AAC, Opus, VP8, H.263, MPEG-4 Part 2, FLAC, MP3, AMR-NB/WB, Vorbis and an H.264
  control decoded; high-level AV1 failed on the 0x0 configure). The M10 repeat built the same harness against
  `0.5.0-alpha.2` and ran only AV1: `av1` (17-byte `av1C` with the sequence header in `configOBUs`) and
  `av1_explicit_dimensions` (4-byte header-only `av1C` + `new_with_dimensions(320, 240)`) both PASSED 10/10
  frames at 320x240 through `c2.android.av1-dav1d.decoder` (115200 bytes per frame, PTS 0..900000, no FATAL/ANR/
  MediaCodec errors); the header-only record with plain `new` was rejected on-device with `Invalid` and the hint.
  The other `0.5.0-alpha.2` changes are documentation, tests and the AV1 code path only, so the M8 results for
  the other codecs still stand, but they were not re-run with this build. Vendor quirks outside the M8/M10 streams
  (other profiles, layer I/II MP3, H.263 optional modes, MPEG-4 Advanced Simple, 8/24/32-bit FLAC, AMR SID/lost
  frames) remain unverified. MPEG-4 Part 2 on the Moto G60s is vendor MTK-only.

## Supported platform

- Android, NDK MediaCodec synchronous ByteBuffer API. The original backend targets Android API 30+; this crate uses
  the same NDK surface (`pcm-encoding` from API 28, `AMediaCodec_getName` from API 28). Other targets build but
  cannot construct a codec.
- Rust 1.88 or newer (edition 2024; the parsers use `is_multiple_of` and `as_chunks`).
- On Android the dependency is `ndk-sys = { version = "0.5.0", features = ["media"] }`, which links `libmediandk`.

## Build and test

From this directory:

```sh
# Host: 94 tests (73 from 0.4.0-alpha.1 + 14 Vorbis/extensible-API + 6 AV1/M10 + 1 MP3/M9), clippy clean.
cargo check --all-targets
cargo test --lib
cargo clippy --all-targets -- -D warnings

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
use tenlux_mediacodec::{
    AacDecoder, AmrDecoder, AmrVariant, FlacDecoder, Mp3Decoder, OpusDecoder, Result, VideoCodec, VideoDecoder,
};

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

fn decode_flac(flac_metadata: &[u8], frames: &[(i64, Vec<u8>)]) -> Result<()> {
    // `flac_metadata`: "fLaC" + STREAMINFO (further metadata allowed), or a bare 34-byte STREAMINFO (MP4 dfLa).
    let mut decoder = FlacDecoder::from_codec_private(flac_metadata)?;
    for (pts_us, frame) in frames {
        // One raw FLAC audio frame per call: no fLaC metadata, no Ogg page.
        decoder.queue(frame, *pts_us)?;
        for block in decoder.drain()? {
            let _planar: &[Vec<f32>] = block.channels();
        }
    }
    decoder.signal_end_of_stream();
    let _last = decoder.drain()?;
    decoder.release()
}

fn decode_mp3(first_frame: &[u8], frames: &[(i64, Vec<u8>)]) -> Result<()> {
    // Sample rate and channel count come from the first frame header; every item is one whole MPEG audio frame,
    // with tags/junk already stripped by the demuxer.
    let mut decoder = Mp3Decoder::new(first_frame)?;
    for (pts_us, frame) in frames {
        decoder.queue(frame, *pts_us)?;
        for block in decoder.drain()? {
            let _planar: &[Vec<f32>] = block.channels();
        }
    }
    decoder.signal_end_of_stream();
    let _last = decoder.drain()?;
    decoder.release()
}

fn decode_amr(variant: AmrVariant, frames: &[(i64, Vec<u8>)]) -> Result<()> {
    // `frames`: one storage-format AMR frame (ToC + speech bits) each; no "#!AMR\n"/"#!AMR-WB\n" file magic.
    let mut decoder = AmrDecoder::new(variant)?;
    for (pts_us, frame) in frames {
        decoder.queue(frame, *pts_us)?;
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

## Support the project

`tenlux-mediacodec` is free and open source. If it is useful to you, you can support TenLux development via Lava: [Support the project (English)](https://tenlux.tech/limes/support/en/) · [Поддержать проект (русский)](https://tenlux.tech/limes/support/).
