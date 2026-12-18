# Test assets

Media files here are **git-ignored** (see `/.gitignore`) — don't commit clips.

For sync QA, generate timecode/counter burn-in clips locally with the user's
ffmpeg, e.g.:

```sh
# 10s, 25fps, with a frame counter + timecode burned in
ffmpeg -f lavfi -i "testsrc2=size=1280x720:rate=25:duration=10" \
  -vf "drawtext=text='%{n}':fontsize=72:x=20:y=20:fontcolor=white, \
       drawtext=text='%{pts\\:hms}':fontsize=48:x=20:y=110:fontcolor=yellow" \
  -pix_fmt yuv420p -c:v libx264 assets/counter_25fps.mp4
```

Point the decode integration test at any clip:

```sh
VICOMP_TEST_CLIP="$(pwd)/assets/counter_25fps.mp4" \
  cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
```

**`cargo test` runs test binaries with the crate directory as their working
directory** (`crates/vicomp-decode`, not the workspace root), so a bare
`assets/...` path for these env vars silently resolves to a nonexistent file —
confirmed the hard way on the Windows VM, where it made MediaInfo report "no
video track" instead of erroring on a missing file. That's why the examples
above use `$(pwd)/assets/...`: run `cargo test` itself from the workspace root
as shown, but give these specific env vars an absolute path (or
`../../assets/...` if invoking from the crate dir).

## Format-specific verification clips

The pixel-format pipeline (`PixelFormat::from_video_info` choosing the raw ffmpeg
`-pix_fmt` per source — see `crates/vicomp-decode/src/frame.rs`) has dedicated,
tests in `crates/vicomp-decode/tests/ffmpeg_decode.rs`. They make their own FFV1 clips
by default; set these to run them on real ones instead, same as `VICOMP_TEST_CLIP`:

```sh
VICOMP_TEST_CLIP_420_10B="$(pwd)/assets/clip_420_10bits.mp4" \
VICOMP_TEST_CLIP_422_10B="$(pwd)/assets/clip_422_10bits.mov" \
VICOMP_TEST_CLIP_444_12B="$(pwd)/assets/clip_444_12bits.mkv" \
  cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
```

**Picking an encoder for these matters.** A standard `libx264` build is 8-bit-only —
it silently *clamps* `-pix_fmt yuv420p10le`/`yuv422p10le`/etc. down to plain 8-bit
4:2:0 instead of erroring, so a clip "encoded" that way looks fine by filename but
carries none of the precision it claims (caught this the hard way: MediaInfo and
`ffmpeg -i` both reported the first attempt at these four clips as identical 8-bit
4:2:0 H.264, regardless of the requested pix_fmt). Verify with
`mediainfo --Output=JSON clip.ext | grep -E "BitDepth|ChromaSubsampling"` before
trusting a generated clip. Known-good encoders for each target (this repo's own
`assets/clip_*` files were made this way):

```sh
# 4:2:0, 10-bit — HEVC Main10.
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=1:duration=1" \
  -pix_fmt yuv420p10le -c:v libx265 -tag:v hvc1 assets/clip_420_10bits.mp4

# 4:2:2, 10-bit — ProRes 422 HQ (needs a .mov container).
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=1:duration=1" \
  -pix_fmt yuv422p10le -c:v prores_ks -profile:v 3 assets/clip_422_10bits.mov

# 4:4:4, 12-bit — FFV1 lossless. No common shipping codec is honestly 4:4:4/12-bit:
# ffmpeg's own ProRes 4444 encoder only ever emits yuv444p10le (confirmed via
# `ffmpeg -h encoder=prores_ks`), never a 12-bit pix_fmt. FFV1 is exact and
# pix_fmt-flexible, so it's the only way to get genuine 12-bit test content.
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=1:duration=1" \
  -pix_fmt yuv444p12le -c:v ffv1 assets/clip_444_12bits.mkv
```

- `VICOMP_TEST_CLIP_420_10B` — 4:2:0, 10-bit.
- `VICOMP_TEST_CLIP_422_10B` — 4:2:2, 10-bit (e.g. ProRes 422 HQ). Note: MediaInfo
  doesn't populate `BitDepth` at all for ffmpeg-muxed ProRes (confirmed against a
  real file — no `BitDepth` key anywhere in its JSON), even though ProRes is
  unconditionally 10-bit. `PixelFormat::from_video_info` has a ProRes-specific
  fallback for exactly this; see the comment there and
  `from_video_info_maps_bit_depth_and_layout` in `frame.rs`.
- `VICOMP_TEST_CLIP_444_12B` — 4:4:4, 12-bit. If the file is RGB-tagged rather than
  YUV, `PixelFormat::from_video_info` picks the `Gbr` layout instead — that's a
  different code path (see `format_pipeline_respects_444_12bit_source`'s sibling
  tests for the RGB case in `frame.rs`'s unit tests, since a genuinely RGB-tagged
  real clip isn't part of this set).
