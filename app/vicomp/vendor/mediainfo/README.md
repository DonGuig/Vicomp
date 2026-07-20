# Bundled `mediainfo`

Drop the **CLI** build of MediaInfo here (not the Dylib/DLL build): Vicomp
shells out to it as a subprocess and parses `--Output=JSON`, it doesn't link
against it (see `crates/vicomp-decode/src/probe.rs`).

- `macos/mediainfo` — the CLI download for macOS, renamed to drop any version
  suffix.
- `windows/mediainfo.exe` — the CLI download for Windows. MediaInfo ships this
  as `MediaInfo.exe` (capital M); rename to lowercase to match.

Not committed to git — each platform's binary is downloaded manually per
[mediaarea.net/en/MediaInfo/Download](https://mediaarea.net/en/MediaInfo/Download).
