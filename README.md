# Vicomp

Compare two videos side by side, in sync and frame by frame. Vicomp is a native app for
macOS and Windows, made for checking encodes, grades and versions against each other.

![Two encodes of the same shot, side by side](docs/side-by-side.png)

![The loupe over the split view, with one encode on each side of the divider](docs/split-loupe.png)

- **Two views:** side by side, or one picture split by a divider you can drag.
- **Always in sync:** both videos follow one clock. Each can be offset, in seconds or in
  frames, to line up versions that don't start at the same point.
- **Frame accurate:** step one frame at a time, or play from 0.1× to 2×.
- **Loupe:** magnify the same detail of both videos, from 2× to 32×, pixel for pixel.
- **Faithful picture:** 8, 10 and 12-bit video in 4:2:0, 4:2:2, 4:4:4 or RGB is shown
  with its own colour range and matrix. HDR is not supported yet.
- **Audio:** listen to either video, each with its own volume.
- **Honest playback:** a notice under a video tells you when it drops frames.

It opens MP4, MOV, MKV, M4V, AVI, WebM and MXF files.

## Install

Download the file for your computer from the
[latest release](https://github.com/DonGuig/Vicomp/releases/latest). Nothing else is needed.

| Computer | File |
|----------|------|
| Mac with Apple Silicon (M1 or later), macOS 12 or later | `Vicomp_…_aarch64.dmg` |
| Mac with an Intel processor, macOS 12 or later | `Vicomp_…_x64.dmg` |
| Windows (x64) | `vicomp_…_x64-setup.exe` |

Vicomp isn't signed with a paid developer certificate, so the system warns you the
first time.

**macOS:** open the `.dmg` and drag Vicomp to Applications. Open it once and dismiss the
warning. Then go to System Settings → Privacy & Security, scroll down, and click
**Open Anyway** next to the message about Vicomp.

**Windows:** run the installer. If SmartScreen says it protected your PC, click
**More info**, then **Run anyway**.

## Use

Drop a video on each half of the window, or click **Open Video…**. Move the mouse over a
video to see its details, replace it, hear it, or open its settings for the offset.

| Key | Action |
|-----|--------|
| Space | Play / pause |
| ← → | Previous / next frame |
| Enter | Back to the start |
| Z | Loupe on / off (scroll or pinch to change its zoom) |
| Esc | Loupe off |
| ⌘F / Ctrl+F | Full screen |

## License

© 2026 Guillaume Couturier. Vicomp is free software under the GNU General Public
License, version 3 or later (see [LICENSE](LICENSE)). It ships with
[FFmpeg](https://ffmpeg.org) and [MediaInfo](https://mediaarea.net/en/MediaInfo) as
separate programs; their notices and those of the other libraries are in
[licenses/](licenses/).

The screenshots show *Big Buck Bunny*, © 2008 Blender Foundation
([peach.blender.org](https://peach.blender.org)), 2013 version by Janus Bager Kristensen,
[CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).

# Development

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

There is no developer certificate for now. The Windows installer is unsigned, and the
macOS app only has an ad hoc signature, without which macOS would call a downloaded
copy "damaged".

Vicomp targets macOS and Windows only; Linux is not supported.

See `CLAUDE.md` for full architecture notes and settled decisions.
