# Bundled `ffmpeg`

Vicomp runs the ffmpeg CLI as a subprocess for both video
(`crates/vicomp-decode/src/ffmpeg_cli.rs`) and audio (`crates/vicomp-audio`); it
doesn't link against libav*. `cargo packager` copies the binary for the target
being packaged into the app (`Contents/MacOS/` in the `.app`, beside
`vicomp.exe` on Windows), and debug builds run it straight from this folder.

One **static** build per target, named with its target triple:

| File | What to download |
|------|------------------|
| `ffmpeg-aarch64-apple-darwin` | Apple Silicon build, e.g. [osxexperts.net](https://osxexperts.net/) or [ffmpeg.martin-riedl.de](https://ffmpeg.martin-riedl.de/) |
| `ffmpeg-x86_64-apple-darwin` | Intel build, same sources |
| `ffmpeg-x86_64-pc-windows-msvc.exe` | `bin\ffmpeg.exe` from a win64 release build, e.g. [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) or [BtbN/FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds/releases) |

It must be a *static* build: a Homebrew or other shared-library ffmpeg won't
run once copied away from its libraries. On macOS, `chmod +x` the file and
clear the download quarantine (`xattr -d com.apple.quarantine <file>`).

Not committed to git. Without the file for the current target, a debug build
falls back to the `ffmpeg` on `PATH`, and `cargo packager` fails.

## Licensing, when shipping a release

These builds are typically GPL (they enable x264/x265 and similar). That's
compatible with Vicomp's own GPL-3.0-or-later license, and because ffmpeg runs
as a separate program the two don't have to share a license anyway. What
distributing the binary *does* require: ship the license texts with it, and make
the corresponding source for that exact build available. `licenses/ffmpeg.txt`
does both, linking to the sources, so it has to describe the builds in this folder.
After replacing one, update the versions in `scripts/ffmpeg-notices.py` and run it.

It currently describes these files (SHA-256):

```
bc18dd239c4e699e080f0d92d3707004a160da54e12f8d4946e4145080143d40  ffmpeg-aarch64-apple-darwin
1d6e304464619a50c36dfc9a6a2f08bc124cef7f7901fa66158b9d5df1da9be2  ffmpeg-x86_64-apple-darwin
ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07  ffmpeg-x86_64-pc-windows-msvc.exe
```
