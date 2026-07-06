# Vicomp

Cross-platform desktop app for visually comparing 2–4 videos side by side, with
synchronized playback, a draggable split line, and zoom — built in Rust with
egui + wgpu and a user-supplied FFmpeg for broad codec support.

> Proprietary / commercial. See the implementation plan for the licensing posture
> (no bundled FFmpeg; OS decoders + user-supplied FFmpeg).

## Workspace layout

| Crate | Role |
|-------|------|
| `crates/vicomp-core` | Master clock, timeline, session/source model (pure logic, no deps) |
| `crates/vicomp-decode` | `Decoder` trait; ffmpeg-CLI backend + synthetic test source |
| `crates/vicomp-render` | wgpu compositor: YUV→RGB shader, per-source textures, egui paint callback |
| `crates/vicomp-audio` | (Phase 1) one-stream audio output via cpal, slaved to the clock |
| `app/vicomp` | eframe/egui application wiring it all together |

## Develop

```sh
cargo run -p vicomp          # launch the app (requires the wgpu backend)
cargo test --workspace       # run all unit + integration tests
cargo deny check licenses    # commercial license gate (needs: cargo install cargo-deny)
```

The app needs an `ffmpeg` binary on `PATH` to open real media (the user supplies
it). `ffprobe` is used if present, otherwise probing falls back to `ffmpeg -i`.
Without ffmpeg, use the **Test pattern** button to exercise the pipeline.

## Status

**Phase 0 (vertical slice) complete:** decode one source via ffmpeg → CPU frame →
GPU YUV textures → RGB shader → composited in egui, driven by the master clock.
Validated by a headless offscreen render test and a real-clip decode test.

Next: Phase 1 — two sources, per-source offset, side-by-side + draggable split,
frame stepping, one-stream audio. See the plan for full phasing.
