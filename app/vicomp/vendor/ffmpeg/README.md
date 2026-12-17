# Bundled `ffmpeg`

Drop a **static** build of the ffmpeg CLI here. Vicomp runs it as a subprocess
for both video (`crates/vicomp-decode/src/ffmpeg_cli.rs`) and audio
(`crates/vicomp-audio`); it doesn't link against libav*. A release places the
same binary next to the Vicomp executable (`Contents/MacOS/` in the `.app`,
beside `vicomp.exe` on Windows).

- `macos/ffmpeg`: a static macOS build for the architecture you're building
  for, e.g. from [osxexperts.net](https://osxexperts.net/) or
  [ffmpeg.martin-riedl.de](https://ffmpeg.martin-riedl.de/). Rename it to drop
  any version suffix.
- `windows/ffmpeg.exe`: `bin\ffmpeg.exe` from a win64 release build, e.g.
  [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) or
  [BtbN/FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds/releases).

It must be a *static* build: a Homebrew or other shared-library ffmpeg won't
run once copied away from its libraries.

Not committed to git. Without it, a debug build falls back to the `ffmpeg` on
`PATH`.

## Licensing, when shipping a release

These builds are typically GPL (they enable x264/x265 and similar). That's
compatible with Vicomp's own GPL-3.0-or-later license, and because ffmpeg runs
as a separate program the two don't have to share a license anyway. What
distributing the binary *does* require: ship ffmpeg's license text with it, and
make the corresponding source for that exact build available (link the build's
source archive, or host a copy alongside the release).
