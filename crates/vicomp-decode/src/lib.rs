//! Decoding for Vicomp.
//!
//! Everything the rest of the app sees is the [`Decoder`] trait producing CPU-side
//! [`Frame`]s. Backends are interchangeable behind it:
//!
//! * [`ffmpeg_cli::FfmpegCliDecoder`] — pipes raw frames from an `ffmpeg` binary
//!   bundled with the app. This is the workhorse for broad/pro codecs.
//! * [`SyntheticDecoder`] — a dependency-free test-pattern generator used to
//!   exercise the render/clock pipeline without any media or external tools.
//!
//! Later: OS decoders (VideoToolbox / Media Foundation), added as further
//! `Decoder` implementations with no downstream changes.

mod frame;
mod threaded;
pub mod ffmpeg_cli;
pub mod probe;

pub use frame::{ChromaSubsampling, ColorRange, ColorSpace, Frame, PipeFormat, PixelFormat, PixelLayout};
pub use probe::{default_prober, MediaInfoProber, Prober};
pub use threaded::FrameWorker;

use std::path::PathBuf;

use vicomp_core::{Seconds, VideoInfo};

/// Find one of the CLI tools Vicomp ships with (`ffmpeg`, `mediainfo`), preferring
/// the bundled copy over whatever is on `PATH`: first next to the running
/// executable (where cargo-packager places it — `Contents/MacOS/` in a macOS
/// `.app`, beside the `.exe` in the Windows install dir), then, in debug builds
/// only, the repo's `app/vicomp/vendor/<tool>/` folder so `cargo run` works with no
/// packaging step, and only then `PATH`. A packaged build should always hit the
/// first tier; the `PATH` fallback exists for a dev checkout without the vendor
/// binaries dropped in, and is why the result is still an `Option`.
pub(crate) fn locate_bundled(tool: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) { format!("{tool}.exe") } else { tool.to_string() };

    let exe = std::env::current_exe().ok();
    if let Some(candidate) = exe.as_deref().and_then(|e| e.parent()).map(|d| d.join(&file)) {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    #[cfg(debug_assertions)]
    {
        // Vendor files carry the target triple (`ffmpeg-aarch64-apple-darwin`,
        // `ffmpeg-x86_64-pc-windows-msvc.exe`) because that's the naming
        // cargo-packager's `external-binaries` requires, and it lets one folder
        // hold every architecture we package for. `VICOMP_TARGET` is the triple
        // this crate is being compiled for, exported by build.rs.
        let ext = if cfg!(windows) { ".exe" } else { "" };
        let vendored = format!("{tool}-{}{ext}", env!("VICOMP_TARGET"));
        // CARGO_MANIFEST_DIR is .../crates/vicomp-decode; the vendor folder lives
        // under app/vicomp at the workspace root, two levels up.
        let candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../app/vicomp/vendor")
            .join(tool)
            .join(vendored);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    which(tool)
}

/// A [`Command`](std::process::Command) for one of the CLI tools, set up so that
/// running it never shows a window. Use this rather than `Command::new` for every
/// tool spawn: they are console programs, and a packaged Vicomp is a windowed one
/// with no console to lend them, so Windows would otherwise pop up a fresh terminal
/// per spawn (each open and each reseek). A dev build has a console and hides the
/// mistake. `vicomp-audio`, which doesn't depend on this crate, does the same.
pub(crate) fn tool_command(bin: &std::path::Path) -> std::process::Command {
    #[allow(unused_mut)] // only Windows has anything to set
    let mut cmd = std::process::Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Locate an executable on `PATH` (cross-platform, honoring `PATHEXT` on Windows).
/// Shared by the decode and probe backends, which each shell out to a CLI tool.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .map(|s| s.to_string())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// A source of decoded video frames, addressed by presentation time.
///
/// Implementations own whatever decode state they need (subprocess, OS session)
/// and are single-threaded from the caller's perspective; the app runs each
/// decoder on its own worker thread.
pub trait Decoder: Send {
    /// Stream metadata discovered when the decoder was opened.
    fn info(&self) -> &VideoInfo;

    /// Return the frame that should be on screen at `target` — the last frame whose
    /// pts is `<= target`. May decode forward or seek internally as needed. Returns
    /// `None` only at end-of-stream or on a decode error.
    fn frame_at(&mut self, target: Seconds) -> Result<Option<Frame>, DecodeError>;

    /// Hint that playback is about to jump to `target`, so the backend can reset its
    /// internal position. `frame_at` handles seeking on its own, so this is optional.
    fn seek(&mut self, target: Seconds) -> Result<(), DecodeError> {
        let _ = target;
        Ok(())
    }
}

/// Errors surfaced by a decoder backend.
#[derive(Debug)]
pub enum DecodeError {
    /// The `ffmpeg` binary could not be found or launched.
    ToolNotFound(String),
    /// The media could not be probed or opened.
    Open(String),
    /// A failure while reading/decoding frames.
    Decode(String),
    /// Underlying I/O error.
    Io(std::io::Error),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::ToolNotFound(s) => write!(f, "ffmpeg tool not found: {s}"),
            DecodeError::Open(s) => write!(f, "could not open media: {s}"),
            DecodeError::Decode(s) => write!(f, "decode error: {s}"),
            DecodeError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<std::io::Error> for DecodeError {
    fn from(e: std::io::Error) -> Self {
        DecodeError::Io(e)
    }
}

/// A dependency-free animated test pattern: a smooth moving color gradient whose
/// phase advances with time, plus a bright marker bar that sweeps once per second
/// so frame-accurate sync is visually obvious. Useful before any media is loaded
/// and in tests.
pub struct SyntheticDecoder {
    info: VideoInfo,
}

impl SyntheticDecoder {
    pub fn new(width: u32, height: u32, fps: f64, duration: Seconds) -> Self {
        Self {
            info: VideoInfo::basic(width, height, fps, duration, "synthetic"),
        }
    }
}

impl Decoder for SyntheticDecoder {
    fn info(&self) -> &VideoInfo {
        &self.info
    }

    fn frame_at(&mut self, target: Seconds) -> Result<Option<Frame>, DecodeError> {
        let (w, h) = (self.info.width, self.info.height);
        // Snap to the frame grid so stepping shows discrete frames.
        let idx = vicomp_core::frame_index_at(target, self.info.fps);
        let t = vicomp_core::frame_start_pts(idx, self.info.fps);

        let (wu, hu) = (w as usize, h as usize);
        let cw: usize = wu.div_ceil(2);
        let ch = hu.div_ceil(2);
        let mut y = vec![0u8; wu * hu];
        let mut u = vec![128u8; cw * ch];
        let mut v: Vec<u8> = vec![128u8; cw * ch];

        let phase = (t * 40.0) as i64;
        for row in 0..hu {
            for col in 0..wu {
                let val = ((col as i64 + phase) & 0xff) as u8;
                y[row * wu + col] = val;
            }
        }
        // A one-pixel-tall marker sweeping top→bottom once per second.
        let marker = ((t.fract()) * hu as f64) as usize;
        if marker < hu {
            for col in 0..wu {
                y[marker * wu + col] = 255;
            }
        }
        for row in 0..ch {
            for col in 0..cw {
                u[row * cw + col] = ((col * 255) / cw.max(1)) as u8;
                v[row * cw + col] = ((row * 255) / ch.max(1)) as u8;
            }
        }

        Ok(Some(Frame {
            pts: t,
            width: w,
            height: h,
            format: PixelFormat::default(),
            // The pattern is generated across the full 0..255 code range (the luma
            // ramp wraps the whole byte, the markers are 255, and the chroma
            // gradients span 0..255), so it is genuinely full-range data. Tagging it
            // limited would make the renderer expand it again and clip both ends of
            // the ramp — the opposite of what a test pattern should show.
            range: ColorRange::Full,
            space: ColorSpace::default(),
            planes: vec![y, u, v],
            strides: vec![wu, cw, cw],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_frame_has_expected_shape() {
        let mut d = SyntheticDecoder::new(64, 48, 25.0, 10.0);
        let f = d.frame_at(1.0).unwrap().unwrap();
        assert_eq!((f.width, f.height), (64, 48));
        assert_eq!(f.planes.len(), 3);
        assert_eq!(f.planes[0].len(), 64 * 48);
        assert_eq!(f.planes[1].len(), 32 * 24);
        // pts snapped to the 25fps grid.
        assert!((f.pts - 1.0).abs() < 1e-9);
    }
}
