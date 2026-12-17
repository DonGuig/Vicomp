# Vicomp

Native side-by-side video **comparison** tool: open up to two videos, play them
synchronized on a master clock with per-source time offsets, and compare
frame-accurately — built in Rust with egui + wgpu.

> Open source under GPL-3.0-or-later (see `LICENSE`). Ships with `ffmpeg`
> (decode) and `mediainfo` (metadata) as bundled command-line tools.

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
cargo deny check licenses    # GPL-compatibility gate (needs: cargo install cargo-deny)
```

Both external tools are bundled rather than installed: a release ships them
next to the executable, and a debug build reads them from
`app/vicomp/vendor/{ffmpeg,mediainfo}/<platform>/` (download instructions in
each folder's README), falling back to `PATH` when absent. `ffmpeg` decodes
video and audio; `mediainfo` reads the metadata (dimensions, fps, codec,
colour, timecode). There is no ffmpeg fallback for probing.

## Status

Playback, per-source offsets, side-by-side / draggable-split view modes,
frame-accurate stepping, source-adaptive pixel formats (8/10/12-bit ×
4:2:0/4:2:2/4:4:4, or native RGB), and audio (single-source solo, stereo,
per-source volume) are all in place. Vicomp targets macOS and Windows
only; Linux is not supported.

See `CLAUDE.md` for full architecture notes and settled decisions.
