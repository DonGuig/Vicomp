# Vicomp

Native side-by-side video **comparison** tool: open up to two videos, play them
synchronized on a master clock with per-source time offsets, and compare
frame-accurately — built in Rust with egui + wgpu.

> Proprietary / commercial. No bundled FFmpeg (licensing) — Vicomp resolves the
> user's own `ffmpeg` at startup. MediaInfo is bundled for metadata.

## Workspace layout

| Crate | Role |
|-------|------|
| `crates/vicomp-core` | Master clock, timeline, session/source model (pure logic, no deps) |
| `crates/vicomp-decode` | `Decoder` trait (ffmpeg-CLI backend + synthetic test source) and `Prober` trait (MediaInfo-CLI backend) |
| `crates/vicomp-render` | wgpu compositor: YUV→RGB shader, per-source textures, egui paint callback |
| `crates/vicomp-audio` | Audio output via cpal, slaved to the master clock |
| `app/vicomp` | eframe/egui application wiring it all together |

## Develop

```sh
cargo build                  # build everything
cargo test                   # run all unit + integration tests
cargo clippy                 # lint (keep it warning-clean for new code)
cargo run                    # launch the app (default-run = vicomp)
cargo deny check licenses    # commercial license gate (needs: cargo install cargo-deny)
```

The app needs an `ffmpeg` binary to open real media — the user supplies it;
Vicomp resolves a managed copy, then `PATH`, then well-known install dirs, and
shows an install dialog if none is found. Without ffmpeg, use the
**Test pattern** button to exercise the pipeline. Metadata (dimensions, fps,
codec, colour, timecode) is read by a bundled `mediainfo` binary — there's no
ffmpeg fallback for probing.

## Status

Playback, per-source offsets, side-by-side / draggable-split view modes,
frame-accurate stepping, source-adaptive pixel formats (8/10/12-bit ×
4:2:0/4:2:2/4:4:4, or native RGB), and audio (single-source solo, stereo,
per-source volume) are all in place. Vicomp targets macOS and Windows
only; Linux is not supported.

See `CLAUDE.md` for full architecture notes and settled decisions.
