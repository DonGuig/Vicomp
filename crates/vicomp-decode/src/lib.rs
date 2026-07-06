//! Decoding for Vicomp.
//!
//! Everything the rest of the app sees is the [`Decoder`] trait producing CPU-side
//! [`Frame`]s. Backends are interchangeable behind it:
//!
//! * [`ffmpeg_cli::FfmpegCliDecoder`] — pipes raw frames from a **user-supplied**
//!   `ffmpeg` binary. This is the workhorse for broad/pro codecs and keeps FFmpeg
//!   out of our distribution (the "bring your own FFmpeg" licensing posture).
//! * [`SyntheticDecoder`] — a dependency-free test-pattern generator used to
//!   exercise the render/clock pipeline without any media or external tools.
//!
//! Later: OS decoders (VideoToolbox / Media Foundation) and optionally linked
//! `libav*`, added as further `Decoder` implementations with no downstream changes.

mod frame;
pub mod ffmpeg_cli;

pub use frame::{ColorRange, ColorSpace, Frame, PixelFormat};

use vicomp_core::{Seconds, VideoInfo};

/// A source of decoded video frames, addressed by presentation time.
///
/// Implementations own whatever decode state they need (subprocess, libav context,
/// OS session) and are single-threaded from the caller's perspective; the app runs
/// each decoder on its own worker thread.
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
    /// The `ffmpeg`/`ffprobe` binary could not be found or launched.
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
            info: VideoInfo {
                width,
                height,
                fps,
                duration,
                codec: "synthetic".into(),
            },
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
        let cw = wu.div_ceil(2);
        let ch = hu.div_ceil(2);
        let mut y = vec![0u8; wu * hu];
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];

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
            format: PixelFormat::Yuv420p,
            range: ColorRange::default(),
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
