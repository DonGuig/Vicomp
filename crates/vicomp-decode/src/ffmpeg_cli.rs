//! Decode via a **user-supplied** `ffmpeg` binary by piping raw `yuv420p` frames
//! from its stdout. This backend links no FFmpeg code and ships no FFmpeg binary —
//! it just executes whatever `ffmpeg`/`ffprobe` the user has installed, which is
//! the core of Vicomp's licensing posture.
//!
//! Frame addressing: sequential reads advance one frame at a time; a jump forward
//! within a short window is served by reading forward, while a backward jump or a
//! large forward jump respawns `ffmpeg` with an accurate `-ss` seek.

use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use vicomp_core::{frame_index_at, frame_start_pts, Seconds, VideoInfo};

use crate::{DecodeError, Frame};

/// Reading forward more than this many frames to reach a target triggers a reseek
/// (respawn) instead, since decoding-and-discarding that many frames is slower.
const FORWARD_SEEK_THRESHOLD: i64 = 48;

/// Locations of the user's FFmpeg executables. Only `ffmpeg` is required;
/// `ffprobe` is used for probing when present, otherwise we parse `ffmpeg -i`
/// output (some distributions, including the user's, ship `ffmpeg` alone).
#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: Option<PathBuf>,
}

impl FfmpegTools {
    /// Find `ffmpeg` on `PATH` (required); pick up `ffprobe` too if it's there.
    pub fn locate() -> Option<Self> {
        Some(Self {
            ffmpeg: which("ffmpeg")?,
            ffprobe: which("ffprobe"),
        })
    }

    /// Use an explicit `ffmpeg` path (e.g. one the user set in preferences),
    /// discovering `ffprobe` alongside it or on `PATH`.
    pub fn from_ffmpeg(ffmpeg: impl Into<PathBuf>) -> Self {
        let ffmpeg = ffmpeg.into();
        let sibling = ffmpeg.parent().map(|d| d.join(if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        }));
        let ffprobe = sibling
            .filter(|p| p.is_file())
            .or_else(|| which("ffprobe"));
        Self { ffmpeg, ffprobe }
    }

    /// Use explicit paths for both executables.
    pub fn new(ffmpeg: impl Into<PathBuf>, ffprobe: Option<PathBuf>) -> Self {
        Self { ffmpeg: ffmpeg.into(), ffprobe }
    }
}

/// Locate an executable on `PATH` (cross-platform, honoring `PATHEXT` on Windows).
fn which(name: &str) -> Option<PathBuf> {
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

/// Probe a media file's first video stream. Uses `ffprobe` when available,
/// otherwise falls back to parsing `ffmpeg -i` diagnostics.
pub fn probe(tools: &FfmpegTools, media: &Path) -> Result<VideoInfo, DecodeError> {
    match &tools.ffprobe {
        Some(ffprobe) => probe_with_ffprobe(ffprobe, media),
        None => probe_with_ffmpeg(&tools.ffmpeg, media),
    }
}

/// Structured probe via `ffprobe` (preferred).
fn probe_with_ffprobe(ffprobe: &Path, media: &Path) -> Result<VideoInfo, DecodeError> {
    let output = Command::new(ffprobe)
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height,r_frame_rate,codec_name",
            "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1",
        ])
        .arg(media)
        .output()
        .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", ffprobe.display())))?;

    if !output.status.success() {
        return Err(DecodeError::Open(String::from_utf8_lossy(&output.stderr).into_owned()));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = 0.0f64;
    let mut duration = 0.0f64;
    let mut codec = String::new();
    for line in text.lines() {
        let Some((key, val)) = line.split_once('=') else { continue };
        match key.trim() {
            "width" => width = val.trim().parse().unwrap_or(0),
            "height" => height = val.trim().parse().unwrap_or(0),
            "codec_name" => codec = val.trim().to_string(),
            "r_frame_rate" => fps = parse_rational(val.trim()),
            "duration" => duration = val.trim().parse().unwrap_or(0.0),
            _ => {}
        }
    }

    if width == 0 || height == 0 || fps <= 0.0 {
        return Err(DecodeError::Open(format!(
            "incomplete probe (w={width} h={height} fps={fps}) for {}",
            media.display()
        )));
    }

    Ok(VideoInfo { width, height, fps, duration, codec })
}

/// Fallback probe that parses `ffmpeg -i <file>` diagnostics from stderr.
/// Used when `ffprobe` is not installed alongside `ffmpeg`.
fn probe_with_ffmpeg(ffmpeg: &Path, media: &Path) -> Result<VideoInfo, DecodeError> {
    // `-i` with no output makes ffmpeg print stream info then exit non-zero;
    // that non-zero status is expected, so we parse stderr regardless.
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(media)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", ffmpeg.display())))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_ffmpeg_info(&stderr).ok_or_else(|| {
        DecodeError::Open(format!("could not parse ffmpeg output for {}", media.display()))
    })
}

/// Extract [`VideoInfo`] from the human-readable `ffmpeg -i` stderr text.
fn parse_ffmpeg_info(stderr: &str) -> Option<VideoInfo> {
    let mut duration = 0.0f64;
    let mut video_line: Option<&str> = None;
    for line in stderr.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Duration:") {
            // "00:00:04.00, start: ..., bitrate: ..."
            if let Some(hms) = rest.split(',').next() {
                duration = parse_hms(hms.trim());
            }
        }
        if video_line.is_none() && t.contains(": Video:") {
            video_line = Some(line);
        }
    }
    let vline = video_line?;

    // Codec: token right after "Video:".
    let after = vline.split(": Video:").nth(1)?.trim_start();
    let codec = after
        .split(|c: char| c == ' ' || c == ',' || c == '(')
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    // Resolution: first "WxH" token (SAR/DAR use ':' so they won't match).
    let (mut width, mut height) = (0u32, 0u32);
    for tok in vline.split(|c: char| c == ' ' || c == ',') {
        if let Some((w, h)) = tok.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.trim_end_matches(|c: char| !c.is_ascii_digit()).parse::<u32>()) {
                if w >= 16 && h >= 16 {
                    width = w;
                    height = h;
                    break;
                }
            }
        }
    }

    // fps: the number immediately preceding the "fps" token. Tokens can carry
    // trailing punctuation (e.g. "fps,"), so strip non-alphabetic edges first.
    let mut fps = 0.0f64;
    let toks: Vec<&str> = vline.split_whitespace().collect();
    for (i, tok) in toks.iter().enumerate() {
        if tok.trim_matches(|c: char| !c.is_ascii_alphabetic()) == "fps" && i > 0 {
            let num = toks[i - 1].trim_matches(|c: char| !(c.is_ascii_digit() || c == '.'));
            fps = num.parse().unwrap_or(0.0);
            break;
        }
    }

    if width == 0 || height == 0 || fps <= 0.0 {
        return None;
    }
    Some(VideoInfo { width, height, fps, duration, codec })
}

/// Parse "HH:MM:SS.ss" into seconds.
fn parse_hms(s: &str) -> f64 {
    let mut total = 0.0f64;
    for part in s.split(':') {
        total = total * 60.0 + part.parse::<f64>().unwrap_or(0.0);
    }
    total
}

/// Parse an `ffprobe` rational like `"30000/1001"` or `"25/1"` into fps.
fn parse_rational(s: &str) -> f64 {
    match s.split_once('/') {
        Some((n, d)) => {
            let n: f64 = n.parse().unwrap_or(0.0);
            let d: f64 = d.parse().unwrap_or(1.0);
            if d != 0.0 { n / d } else { 0.0 }
        }
        None => s.parse().unwrap_or(0.0),
    }
}

/// A [`Decoder`](crate::Decoder) backed by a piped `ffmpeg` subprocess.
pub struct FfmpegCliDecoder {
    tools: FfmpegTools,
    media: PathBuf,
    info: VideoInfo,
    /// Bytes per decoded `yuv420p` frame.
    frame_bytes: usize,
    child: Option<Child>,
    reader: Option<BufReader<std::process::ChildStdout>>,
    /// Index of the frame the next `read_next` call will produce.
    next_index: i64,
    /// The most recently produced frame and its index (serves repeat requests).
    current: Option<(i64, Frame)>,
}

impl FfmpegCliDecoder {
    /// Probe and prepare a decoder. `ffmpeg` is not spawned until the first frame
    /// is requested.
    pub fn open(tools: FfmpegTools, media: impl Into<PathBuf>) -> Result<Self, DecodeError> {
        let media = media.into();
        let info = probe(&tools, &media)?;
        let (w, h) = (info.width as usize, info.height as usize);
        let frame_bytes = w * h + 2 * (w.div_ceil(2) * h.div_ceil(2));
        Ok(Self {
            tools,
            media,
            info,
            frame_bytes,
            child: None,
            reader: None,
            next_index: 0,
            current: None,
        })
    }

    /// (Re)spawn `ffmpeg`, accurately seeking so its first output frame is `from_index`.
    fn spawn(&mut self, from_index: i64) -> Result<(), DecodeError> {
        self.kill_child();
        let ss = frame_start_pts(from_index.max(0), self.info.fps);
        let mut child = Command::new(&self.tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error"])
            // `-ss` before `-i`: fast and, in modern ffmpeg, accurate (decode-and-discard).
            .args(["-ss", &format!("{ss:.6}")])
            .arg("-i")
            .arg(&self.media)
            .args([
                "-an",
                "-f", "rawvideo",
                "-pix_fmt", "yuv420p",
                "-vsync", "passthrough",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", self.tools.ffmpeg.display())))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DecodeError::Decode("ffmpeg produced no stdout pipe".into()))?;
        self.reader = Some(BufReader::with_capacity(self.frame_bytes.max(1), stdout));
        self.child = Some(child);
        self.next_index = from_index.max(0);
        Ok(())
    }

    fn kill_child(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.reader = None;
    }

    /// Read exactly one raw frame from the pipe, advancing `next_index`.
    /// Returns `Ok(None)` at end of stream.
    fn read_next(&mut self) -> Result<Option<Frame>, DecodeError> {
        let Some(reader) = self.reader.as_mut() else {
            return Ok(None);
        };
        let mut buf = vec![0u8; self.frame_bytes];
        match reader.read_exact(&mut buf) {
            Ok(()) => {
                let pts = frame_start_pts(self.next_index, self.info.fps);
                let frame = Frame::from_yuv420p(pts, self.info.width, self.info.height, &buf)
                    .ok_or_else(|| DecodeError::Decode("short frame from ffmpeg".into()))?;
                self.current = Some((self.next_index, frame.clone()));
                self.next_index += 1;
                Ok(Some(frame))
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(DecodeError::Io(e)),
        }
    }
}

impl Drop for FfmpegCliDecoder {
    fn drop(&mut self) {
        self.kill_child();
    }
}

impl crate::Decoder for FfmpegCliDecoder {
    fn info(&self) -> &VideoInfo {
        &self.info
    }

    fn frame_at(&mut self, target: Seconds) -> Result<Option<Frame>, DecodeError> {
        let target_index = frame_index_at(target, self.info.fps);

        // Already have exactly this frame.
        if let Some((idx, frame)) = &self.current {
            if *idx == target_index {
                return Ok(Some(frame.clone()));
            }
        }

        // Decide whether to reseek or read forward.
        let need_spawn = self.reader.is_none()
            || target_index < self.next_index
            || target_index - self.next_index > FORWARD_SEEK_THRESHOLD;
        if need_spawn {
            self.spawn(target_index)?;
        }

        // Read forward until we've produced the target frame (or hit EOF).
        while self.next_index <= target_index {
            if self.read_next()?.is_none() {
                break;
            }
        }
        Ok(self.current.as_ref().map(|(_, f)| f.clone()))
    }

    fn seek(&mut self, target: Seconds) -> Result<(), DecodeError> {
        let idx = frame_index_at(target, self.info.fps);
        self.spawn(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rational_handles_common_forms() {
        assert!((parse_rational("25/1") - 25.0).abs() < 1e-9);
        assert!((parse_rational("30000/1001") - 29.970029).abs() < 1e-4);
        assert!((parse_rational("24") - 24.0).abs() < 1e-9);
        assert_eq!(parse_rational("1/0"), 0.0);
    }

    #[test]
    fn parse_hms_seconds() {
        assert!((parse_hms("00:00:04.00") - 4.0).abs() < 1e-9);
        assert!((parse_hms("01:02:03.5") - 3723.5).abs() < 1e-9);
    }

    #[test]
    fn parse_ffmpeg_info_from_real_stderr() {
        let stderr = "\
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'x.mp4':
  Duration: 00:00:04.00, start: 0.000000, bitrate: 291 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(progressive), 320x240 [SAR 1:1 DAR 4:3], 285 kb/s, 25 fps, 25 tbr, 12800 tbn (default)
";
        let info = parse_ffmpeg_info(stderr).expect("should parse");
        assert_eq!((info.width, info.height), (320, 240));
        assert!((info.fps - 25.0).abs() < 1e-9);
        assert!((info.duration - 4.0).abs() < 1e-9);
        assert_eq!(info.codec, "h264");
    }
}
