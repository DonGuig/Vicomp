# Vicomp

Native side-by-side video **comparison** tool: open up to two videos, play them
synchronized on a master clock with per-source time offsets, and compare frame-accurately.
Built in Rust on **egui + wgpu** (via `eframe`).

## Workspace layout

Cargo workspace (`edition = 2021`, no pinned toolchain). Crates, in dependency order:

- **`crates/vicomp-core`** — Pure playback model: master clock, timeline, session/source
  data, and `VideoInfo` metadata. **Deliberately dependency-free** and exhaustively
  unit-tested; keep it that way (no third-party crates here).
- **`crates/vicomp-decode`** — Frame decoding and metadata probing, behind two traits:
  - `Decoder` — produces CPU-side `Frame`s. Backend: `FfmpegCliDecoder` pipes raw
    frames from a **user-supplied** `ffmpeg` (no bundled FFmpeg, for licensing), in a
    `PipeFormat` chosen per source from the prober's metadata — the pixel format
    (8/10/12-bit × 4:2:0/4:2:2/4:4:4, or native RGB) *plus* the colour range and
    matrix, bundled so they can't drift apart. Each source decodes on its own
    background thread (`FrameWorker`), never blocking the UI.
    `SyntheticDecoder` is a dependency-free test pattern.
  - `Prober` (`probe.rs`) — reads metadata without decoding. `MediaInfoProber` is the
    sole backend, shelling out to `mediainfo --Output=JSON`; there is no second
    `Prober` implementation.

  **Two probes exist — don't conflate them.** Besides the `Prober` above,
  `FfmpegCliDecoder::open` *always* runs its own private `ffmpeg -i` stderr scrape
  (`parse_ffmpeg_info`) for width/height/fps/duration/codec. It has to: it needs the
  exact bytes-per-frame before it can read the pipe, and it can't assume a prober
  exists. That probe reports **no colour metadata at all** (`ColorInfo` comes back
  all-`None`), which is exactly why colour range/matrix must be passed *in* via
  `PipeFormat` rather than derived inside the decoder. ffmpeg's stderr does print
  colour tags; Vicomp deliberately ignores them.

  So "MediaInfo is the sole metadata backend" is a statement about *probers*. The app
  still merges the two (`load_path`): MediaInfo wins, the decoder's geometry patches
  any decode-critical field MediaInfo left unknown (VFR with no fps, say), and with no
  prober at all the displayed metadata is the decoder's — geometry and codec only,
  every colour and format field blank.
- **`crates/vicomp-render`** — GPU compositor (wgpu): uploads YUV (or native RGB)
  planes at the source's own bit depth (`R8Unorm`/`R16Unorm`), converts to RGB in a
  fragment shader, composites per view mode via an egui paint callback. The same
  shader also applies the cursor loupe (a magnified disc, nearest-neighbour inside).
- **`crates/vicomp-audio`** — Audio output (cpal), slaved to the master clock.
  Single-source solo, stereo, and per-source volume.
- **`app/vicomp`** — The `eframe` desktop app tying it together (`default-run = "vicomp"`).

## Commands

```bash
cargo build                 # build everything
cargo test                  # run all unit + integration tests
cargo clippy                # lint (keep it warning-clean for new code)
cargo run                   # launch the app (default-run = vicomp)
```

The decode integration test needs real inputs and **skips (passes) when unset**:

```bash
VICOMP_TEST_CLIP=/path/to/clip.mp4 cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
```

External tools: `ffmpeg` (decode) is **user-supplied**, resolved at startup (managed
copy → `PATH` → well-known dirs), never bundled. `mediainfo` (metadata) **is bundled**
with the app (next to the executable in a release; `app/vicomp/vendor/mediainfo/` in
dev builds), falling back to `PATH` only if the bundled copy is missing. There is no
ffmpeg-based *`Prober`*, though the decoder's own geometry probe does backfill
decode-critical fields when MediaInfo can't supply them — see the two-probes note
above.

## Working style

- **Check in frequently before acting.** Before implementing something non-trivial —
  a new approach, an architectural choice, a change touching multiple files, anything
  with more than one reasonable option — briefly describe how I intend to do it and ask
  whether that's okay, rather than just proceeding. When in doubt, ask.
- **Don't drive the GUI yourself** (no `osascript`/`System Events` clicks, no synthetic
  mouse/keyboard automation against the running app). I'll do interactive testing of the
  app myself. It's fine to launch the app to confirm it starts and to build/test/lint —
  just don't simulate clicks, hovers, or drags on the window.

## Conventions & settled decisions

- **`vicomp-core` has zero third-party dependencies.** Don't add any.
- **No bundled/linked FFmpeg** — Vicomp executes the user's own `ffmpeg`. This is the
  core licensing posture; don't introduce an FFmpeg dependency.
- Rendering pipeline (source-adaptive pixel format over the pipe → shader YUV→RGB
  → custom wgpu compositor) and the MediaInfo-CLI metadata backend are **settled**
  — don't reopen without cause. The pipe format is deliberately *not* fixed to one
  format — `PipeFormat::from_video_info` picks it per source (8/10/12-bit ×
  4:2:0/4:2:2/4:4:4, or RGB) so grading-precision sources aren't collapsed to 8-bit
  4:2:0; don't "simplify" that back to a single hardcoded format. The same value
  carries the source's colour range and matrix, which the shader needs and the raw
  pipe doesn't tag — keep the three together rather than passing them separately.
- Colour: the shader's range/matrix constants are derived per bit depth
  (`range_constants`), clipping overshoots is **deliberate** (Vicomp shows what a
  media player shows), and there is no log→display transform. HDR/wide-gamut is
  deferred, not rejected. The `Uniforms` struct here and in `shader.wgsl` must match
  field-for-field in order — a mismatch compiles and silently mis-renders; see
  `uniform_layout_matches_the_shader_struct`.
- Timeline stretches with per-source offsets, which is **incompatible with honoring a
  file's own timecode**; `VideoInfo.timecode_start` is captured but not shown in the GUI.
- Target platforms: **macOS + Windows** only. **There will be no Linux support** — a
  settled decision, not a postponement; don't add Linux-specific code paths or CI.
- Match surrounding code style: dense explanatory comments on the *why*, not the *what*.
