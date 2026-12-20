# Changelog

## [0.2.0-alpha.1] — 2026-12-21

### Added
- **AV1 video decode path** —  / ;  parses an  box
  (AV1CodecConfigurationRecord: marker/version, profile/level/tier, bit depth, monochrome/chroma, initial presentation
  delay, version-1  leb128).  builds a  (width/height
  unknown until the first frame, like VP9) with the whole box as  and configOBUs as . Host tests cover a
  valid 8-bit 4:2:0 profile-0/level-31 box, truncated/unmarked/version>1 rejections, the leb128 roundtrip and the 10-bit
   case.
- **Opus audio decode path** — ;  parses an  packet (magic, version, channels,
  pre-skip, input rate, output gain, mapping family) and  builds the  ( = the raw
  , / from the header, optional float ). Host tests cover a valid
  48 kHz stereo packet and truncated/bad-magic/family-2/version-0 rejections. Mapping family 1 is accepted, family >1 is
   (no channel table wired into the CSD yet); the gate is  plus a
   error message in  on host stubs.
- **VP8** —  / : CSD-less lazy configuration like VP9, single-unit access-unit
  splitting, and the same enum/mime/ coverage in host tests.
- Host  now runs **38** tests (was 32);  is clean;
   compiles (the  test harness still does not link on this
  host tree, exactly like the pre-change baseline — the NDK stubs are not in the host test dependency graph; not a
  regression).

### Changed
-  re-exports , , ,
  , and /;  exports ,
  ,  and .

### Not promised / unchanged
- H.264/H.265/VP9/AAC API and their host tests are untouched (38/38 pass; 6 new tests are additive).
- No MP3/FLAC/Vorbis/Theora  paths: AOSP does not ship those decoders, and the FFmpeg fallback stays out of
  this crate.
- Still alpha, still not validated on a physical device; still engine-agnostic with no Ladybird dependency.

## [0.1.0-alpha.1] — 2026-12-20

- Initial release: H.264/H.265/VP9 video () and AAC audio () over the synchronous NDK
  ByteBuffer API; Annex-B CSD builders; VP9 keyframe-lazy config; vendor color-format I420 conversion; PCM timeline;
  positive-only decoder-availability cache; host-testable pure core.
