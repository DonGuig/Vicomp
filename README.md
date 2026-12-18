# Vicomp

Native side-by-side video **comparison** tool: open up to two videos, play them
synchronized on a master clock with per-source time offsets, and compare
frame-accurately — built in Rust with egui + wgpu.

> © 2026 Guillaume Couturier. Open source under GPL-3.0-or-later (see `LICENSE`). Ships with `ffmpeg`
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

Both external tools are bundled rather than installed: a package ships them
next to the executable, and a debug build reads them from
`app/vicomp/vendor/{ffmpeg,mediainfo}/<tool>-<target-triple>` (download
instructions in each folder's README), falling back to `PATH` when absent. `ffmpeg` decodes
video and audio; `mediainfo` reads the metadata (dimensions, fps, codec,
colour, timecode). There is no ffmpeg fallback for probing.

## Package

Packages are built with [cargo-packager](https://github.com/crabnebula-dev/cargo-packager)
(`cargo install cargo-packager --locked`), configured under
`[package.metadata.packager]` in `app/vicomp/Cargo.toml`, one per
architecture. Put the target's `ffmpeg` and `mediainfo` in `app/vicomp/vendor/`
first (see the READMEs there). cargo-packager doesn't build the binary, so build
it first with the same `--target`:

```sh
# macOS: a .dmg holding Vicomp.app, ffmpeg + mediainfo in Contents/MacOS/
T=aarch64-apple-darwin        # or x86_64-apple-darwin
cargo build --release -p vicomp --target $T
CI=true cargo packager -p vicomp --release --target $T -f dmg

# Windows: an NSIS installer, ffmpeg.exe + mediainfo.exe beside vicomp.exe
scripts\package-windows.cmd        # on Windows
./scripts/package-windows-vm.sh    # from a Mac, through a Parallels "Windows 11" VM
```

VS Code has all of these under Run & Debug and Run Task.

Output lands in `target/<triple>/release/`. `CI=true` skips create-dmg's
AppleScript pass that arranges the DMG's Finder window, which macOS blocks
unless the terminal has Automation permission for Finder. Without it the DMG
works the same, just without the arranged icon layout.

`licenses/` holds the notices that ship in every package. Refresh them when what
they describe changes:

```sh
cargo about generate about.hbs -o licenses/rust-crates.txt   # dependencies (cargo install cargo-about --features cli)
python3 scripts/ffmpeg-notices.py                            # bundled ffmpeg: update the versions in it first
```

`licenses/mediainfo.txt` is kept by hand.

Packages are **unsigned** for now: macOS users have to allow the app once in
System Settings → Privacy & Security, and Windows shows a SmartScreen
"unknown publisher" prompt.

## Status

Playback, per-source offsets, side-by-side / draggable-split view modes,
frame-accurate stepping, source-adaptive pixel formats (8/10/12-bit ×
4:2:0/4:2:2/4:4:4, or native RGB), and audio (single-source solo, stereo,
per-source volume) are all in place. Vicomp targets macOS and Windows
only; Linux is not supported.

See `CLAUDE.md` for full architecture notes and settled decisions.
