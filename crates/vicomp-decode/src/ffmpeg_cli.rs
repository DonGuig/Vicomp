//! Decode via a **user-supplied** `ffmpeg` binary by piping raw frames (in a
//! [`PipeFormat`] chosen by the caller — see [`FfmpegCliDecoder::open`]) from its
//! stdout. This backend links no FFmpeg code and ships no FFmpeg binary —
//! it just executes whatever `ffmpeg` the user has installed, which is the core
//! of Vicomp's licensing posture. Opening a stream first parses `ffmpeg -i`'s
//! diagnostics (below) to learn the frame geometry needed to size the raw pipe;
//! this is unrelated to [`crate::probe`], which uses MediaInfo for the metadata
//! shown in the UI *and* for the colour characteristics in `PipeFormat` (the
//! geometry probe here reports none).
//!
//! Frame addressing: sequential reads advance one frame at a time; a jump forward
//! within a short window is served by reading forward, while a backward jump or a
//! large forward jump respawns `ffmpeg` with an accurate `-ss` seek.

use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use vicomp_core::{frame_index_at, frame_start_pts, Seconds, VideoInfo};

use crate::{DecodeError, Frame, PipeFormat};

/// Reading forward more than this many frames to reach a target triggers a reseek
/// (respawn) instead, since decoding-and-discarding that many frames is slower.
const FORWARD_SEEK_THRESHOLD: i64 = 48;

/// Location of the user's `ffmpeg` executable — the only external tool Vicomp
/// requires (decoding and probing both go through it).
#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
}

impl FfmpegTools {
    /// Find `ffmpeg` on `PATH`.
    pub fn locate() -> Option<Self> {
        Some(Self { ffmpeg: crate::which("ffmpeg")? })
    }

    /// Use an explicit `ffmpeg` path (e.g. one the user set in preferences).
    pub fn from_ffmpeg(ffmpeg: impl Into<PathBuf>) -> Self {
        Self { ffmpeg: ffmpeg.into() }
    }

    /// Run `<ffmpeg> -version` and report what it says. Doubles as a liveness
    /// check: a binary that isn't a working ffmpeg fails to launch or prints
    /// nothing parseable, so `None` means "don't trust this path". The app uses
    /// this both to show the active version and to validate a freshly-imported
    /// binary before adopting it.
    pub fn version(&self) -> Option<FfmpegVersion> {
        let output = Command::new(&self.ffmpeg)
            .arg("-version")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let raw = String::from_utf8_lossy(&output.stdout).into_owned();
        FfmpegVersion::parse(raw)
    }
}

/// What `ffmpeg -version` reported: `short` is the bare version token for compact
/// display (status bar), `raw` is the full multi-line output (build configuration
/// and library versions) shown verbatim in the ffmpeg manager window.
#[derive(Debug, Clone)]
pub struct FfmpegVersion {
    pub short: String,
    pub raw: String,
}

impl FfmpegVersion {
    /// Parse `ffmpeg -version` stdout. The first line looks like
    /// `ffmpeg version 6.1.1 Copyright (c) ...` (or `n6.1.1-...`, or a git-date
    /// build string); `short` is the third whitespace token with any leading `n`
    /// trimmed. Returns `None` if the output doesn't look like ffmpeg at all.
    fn parse(raw: String) -> Option<Self> {
        let first = raw.lines().next()?;
        if !first.starts_with("ffmpeg version") {
            return None;
        }
        let short = first
            .split_whitespace()
            .nth(2)
            .unwrap_or("unknown")
            .trim_start_matches('n')
            .to_string();
        Some(Self { short, raw })
    }
}

/// Probe a media file's first video stream by parsing `ffmpeg -i` diagnostics.
/// Used internally by [`FfmpegCliDecoder::open`] to size the raw decode pipe —
/// not part of the app-facing metadata path (see [`crate::probe`]).
fn probe(tools: &FfmpegTools, media: &Path) -> Result<VideoInfo, DecodeError> {
    // `-i` with no output makes ffmpeg print stream info then exit non-zero;
    // that non-zero status is expected, so we parse stderr regardless.
    let output = Command::new(&tools.ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(media)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", tools.ffmpeg.display())))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_ffmpeg_info(&stderr).ok_or_else(|| {
        DecodeError::Open(format!("could not parse ffmpeg output for {}", media.display()))
    })
}

/// Extract [`VideoInfo`] from the human-readable `ffmpeg -i` stderr text.
fn parse_ffmpeg_info(stderr: &str) -> Option<VideoInfo> {
    let mut duration = 0.0f64;
    let mut video_line: Option<&str> = None;
    let mut has_audio = false;
    for line in stderr.lines() {
        let t = line.trim();
        if t.contains(": Audio:") {
            has_audio = true;
        }
        if let Some(rest) = t.strip_prefix("Duration:") {
            // "00:00:04.00, start: ..., bitrate: ..." (or "N/A" when unknown,
            // which `parse_hms` turns into 0.0 — callers already treat a 0.0
            // duration as "unknown" and clamp to at least one frame).
            if let Some(hms) = rest.split(',').next() {
                duration = parse_hms(hms.trim());
            }
        }
        // Skip attached-picture streams (e.g. embedded cover art in an audio
        // file): ffmpeg tags these "(attached pic)" and they aren't playable
        // video, so take the first *real* video stream instead.
        if video_line.is_none() && t.contains(": Video:") && !t.contains("(attached pic)") {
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

    // fps: the number immediately preceding the "fps" token. Some variable
    // frame rate or raw streams omit "fps" entirely and only print "tbr"
    // (the container's time base), so fall back to that.
    let toks: Vec<&str> = vline.split_whitespace().collect();
    let fps = rate_before_token(&toks, "fps")
        .or_else(|| rate_before_token(&toks, "tbr"))
        .unwrap_or(0.0);

    if width == 0 || height == 0 || fps <= 0.0 {
        return None;
    }
    let mut info = VideoInfo::basic(width, height, fps, duration, codec);
    info.has_audio = has_audio;
    Some(info)
}

/// Find the number immediately preceding a labeled token such as "fps" or
/// "tbr" (e.g. "25 fps," or "30000/1001 tbr,"), stripping trailing punctuation.
fn rate_before_token(toks: &[&str], label: &str) -> Option<f64> {
    toks.iter().enumerate().find_map(|(i, tok)| {
        if i == 0 || tok.trim_matches(|c: char| !c.is_ascii_alphabetic()) != label {
            return None;
        }
        let num = toks[i - 1].trim_matches(|c: char| !(c.is_ascii_digit() || c == '.'));
        num.parse().ok()
    })
}

/// Parse "HH:MM:SS.ss" into seconds.
fn parse_hms(s: &str) -> f64 {
    let mut total = 0.0f64;
    for part in s.split(':') {
        total = total * 60.0 + part.parse::<f64>().unwrap_or(0.0);
    }
    total
}

/// A [`Decoder`](crate::Decoder) backed by a piped `ffmpeg` subprocess.
pub struct FfmpegCliDecoder {
    tools: FfmpegTools,
    media: PathBuf,
    info: VideoInfo,
    /// How to request and interpret the raw pipe — chosen by the caller (typically
    /// from MediaInfo via [`PipeFormat::from_video_info`]) before the decoder is
    /// opened. `pipe.format` picks the `-pix_fmt`; `pipe.range`/`pipe.space` are
    /// stamped onto every frame, since the raw pipe carries no colour tags itself
    /// and the renderer reads them off the [`Frame`] to pick its YUV→RGB math.
    pipe: PipeFormat,
    /// Bytes per decoded frame at `pipe.format`.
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
    /// is requested. `pipe` describes the raw stream to request and how to interpret
    /// it — pass [`PipeFormat::default`] for 8-bit limited-range BT.709 yuv420p.
    ///
    /// Note the internal [`probe`] here is only the lightweight ffmpeg-stderr read
    /// used to size the pipe; it reports no colour metadata, which is exactly why
    /// `pipe` has to come from the caller's prober rather than be derived in here.
    pub fn open(tools: FfmpegTools, media: impl Into<PathBuf>, pipe: PipeFormat) -> Result<Self, DecodeError> {
        let media = media.into();
        let info = probe(&tools, &media)?;
        let frame_bytes = pipe.format.frame_bytes(info.width, info.height);
        Ok(Self {
            tools,
            media,
            info,
            pipe,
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
                "-pix_fmt", self.pipe.format.ffmpeg_pix_fmt(),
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
                let frame = Frame::from_planar(
                    pts,
                    self.info.width,
                    self.info.height,
                    self.pipe.format,
                    self.pipe.range,
                    self.pipe.space,
                    &buf,
                )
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
    fn parse_hms_seconds() {
        assert!((parse_hms("00:00:04.00") - 4.0).abs() < 1e-9);
        assert!((parse_hms("01:02:03.5") - 3723.5).abs() < 1e-9);
    }

    #[test]
    fn ffmpeg_version_parses_short_token() {
        let raw = "ffmpeg version 6.1.1 Copyright (c) 2000-2023 the FFmpeg developers\n\
                   built with Apple clang version 15.0.0\n"
            .to_string();
        let v = FfmpegVersion::parse(raw.clone()).expect("should parse");
        assert_eq!(v.short, "6.1.1");
        assert_eq!(v.raw, raw); // full output is preserved verbatim for the manager window

        // A git/date build string prefixed with `n` still yields a clean token.
        let v = FfmpegVersion::parse("ffmpeg version n7.0-latest tarball\n".into()).unwrap();
        assert_eq!(v.short, "7.0-latest");

        // Not ffmpeg → rejected (this is also how a bogus import is caught).
        assert!(FfmpegVersion::parse("some other tool v1.2\n".into()).is_none());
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
        assert!(!info.has_audio); // video-only input
    }

    #[test]
    fn parse_ffmpeg_info_detects_audio_stream() {
        let stderr = "\
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'x.mp4':
  Duration: 00:00:04.00, start: 0.000000, bitrate: 1291 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p, 320x240, 25 fps, 25 tbr, 12800 tbn (default)
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706d), 48000 Hz, stereo, fltp, 128 kb/s (default)
";
        let info = parse_ffmpeg_info(stderr).expect("should parse");
        assert!(info.has_audio);
    }

    #[test]
    fn parse_ffmpeg_info_skips_attached_pic_cover_art() {
        // An audio file with an embedded cover-art "video" stream ahead of it
        // in stream order should not be mistaken for the playable video.
        let stderr = "\
Input #0, mp3, from 'song.mp3':
  Duration: 00:03:30.00, start: 0.000000, bitrate: 128 kb/s
  Stream #0:0: Audio: mp3, 44100 Hz, stereo, fltp, 128 kb/s
  Stream #0:1: Video: mjpeg (Baseline), yuvj420p(pc), 600x600 [SAR 1:1 DAR 1:1], 90k tbr, 90k tbn (attached pic)
";
        assert!(parse_ffmpeg_info(stderr).is_none());
    }

    #[test]
    fn parse_ffmpeg_info_falls_back_to_tbr_when_fps_absent() {
        // Some VFR/raw streams omit the "fps" figure entirely and only print
        // the container's "tbr" time base.
        let stderr = "\
Input #0, matroska,webm, from 'x.mkv':
  Duration: 00:00:10.00, start: 0.000000, bitrate: 500 kb/s
  Stream #0:0: Video: vp9, yuv420p(progressive), 640x480 [SAR 1:1 DAR 4:3], 30 tbr, 1k tbn\n";
        let info = parse_ffmpeg_info(stderr).expect("should parse via tbr fallback");
        assert!((info.fps - 30.0).abs() < 1e-9);
    }

    #[test]
    fn parse_ffmpeg_info_handles_unknown_duration() {
        let stderr = "\
Input #0, mpegts, from 'stream.ts':
  Duration: N/A, start: 0.000000, bitrate: N/A
  Stream #0:0: Video: h264 (High), yuv420p(progressive), 1280x720 [SAR 1:1 DAR 16:9], 25 fps, 25 tbr, 50 tbn\n";
        let info = parse_ffmpeg_info(stderr).expect("should parse despite unknown duration");
        assert_eq!(info.duration, 0.0);
    }
}
