# Bundled `mediainfo`

The **CLI** build of MediaInfo (not the Dylib/DLL build): Vicomp shells out to
it as a subprocess and parses `--Output=JSON` (see
`crates/vicomp-decode/src/probe.rs`). Packaged and looked up exactly like
`../ffmpeg/` — one file per target, named with its target triple:

| File | Source |
|------|--------|
| `mediainfo-aarch64-apple-darwin` | macOS CLI download, thinned: `lipo mediainfo -thin arm64 -output mediainfo-aarch64-apple-darwin` |
| `mediainfo-x86_64-apple-darwin` | same download: `lipo mediainfo -thin x86_64 -output mediainfo-x86_64-apple-darwin` |
| `mediainfo-x86_64-pc-windows-msvc.exe` | Windows CLI download (ships as `MediaInfo.exe`) |

The macOS download is a universal binary; thinning it gives each
per-architecture package only the half it can run.

`licenses/mediainfo.txt` ships with it and names the version (26.05): update it
along with the binaries.

Not committed to git — downloaded manually from
[mediaarea.net/en/MediaInfo/Download](https://mediaarea.net/en/MediaInfo/Download).
