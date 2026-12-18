//! Decode via the `ffmpeg` binary bundled with the app by piping raw frames (in a
//! [`PipeFormat`] chosen by the caller — see [`FfmpegCliDecoder::open`]) from its
//! stdout. A subprocess rather than linked libav*: it keeps the native build free
//! of FFmpeg's headers and libraries on both platforms, and the per-source decode
//! thread already hides the pipe's cost. Opening a stream first parses `ffmpeg -i`'s
//! diagnostics (below) to learn the frame geometry needed to size the raw pipe;
//! this is unrelated to [`crate::probe`], which uses MediaInfo for the metadata
//! shown in the UI *and* for the colour characteristics in `PipeFormat` (the
//! geometry probe here reports none).
//!
//! Frame addressing: sequential reads advance one frame at a time; a jump forward
//! within a short window is served by reading forward, while a backward jump or a
//! large forward jump respawns `ffmpeg` with an accurate `-ss` seek.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use vicomp_core::{frame_index_at, frame_start_pts, Seconds, VideoInfo};

use crate::{DecodeError, Frame, PipeFormat};

/// Reading forward more than this many frames to reach a target triggers a reseek
/// (respawn) instead, since decoding-and-discarding that many frames is slower.
const FORWARD_SEEK_THRESHOLD: i64 = 48;

/// How long to wait before running `ffmpeg` again after it failed, unless the user
/// seeks. Without a pause, playback would launch a doomed process for every frame;
/// without a retry, a file that comes back (a remounted drive) would stay broken.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1);

/// Location of the `ffmpeg` executable that decodes video (here) and audio
/// (`vicomp-audio`).
#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
}

impl FfmpegTools {
    /// Find `ffmpeg`: the bundled copy, else `PATH` (see [`crate::locate_bundled`]).
    pub fn locate() -> Option<Self> {
        Some(Self { ffmpeg: crate::locate_bundled("ffmpeg")? })
    }

    /// Use an explicit `ffmpeg` path.
    pub fn from_ffmpeg(ffmpeg: impl Into<PathBuf>) -> Self {
        Self { ffmpeg: ffmpeg.into() }
    }
}

/// Probe a media file's first video stream by parsing `ffmpeg -i` diagnostics.
/// Used internally by [`FfmpegCliDecoder::open`] to size the raw decode pipe —
/// not part of the app-facing metadata path (see [`crate::probe`]).
fn probe(tools: &FfmpegTools, media: &Path) -> Result<VideoInfo, DecodeError> {
    // `-i` with no output makes ffmpeg print stream info then exit non-zero;
    // that non-zero status is expected, so we parse stderr regardless.
    let output = crate::tool_command(&tools.ffmpeg)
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
        .split([' ', ',', '('])
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    // Resolution: first "WxH" token (SAR/DAR use ':' so they won't match).
    let (mut width, mut height) = (0u32, 0u32);
    for tok in vline.split([' ', ',']) {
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
    /// Collects the end of `child`'s stderr, for when it fails. A thread of its own
    /// because a full, unread stderr pipe would block ffmpeg forever.
    stderr: Option<JoinHandle<String>>,
    /// Set while the last run of `ffmpeg` ended in failure.
    failed_at: Option<Instant>,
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
            stderr: None,
            failed_at: None,
            next_index: 0,
            current: None,
        })
    }

    /// (Re)spawn `ffmpeg`, accurately seeking so its first output frame is `from_index`.
    fn spawn(&mut self, from_index: i64) -> Result<(), DecodeError> {
        self.kill_child();
        self.failed_at = None;
        self.next_index = from_index.max(0);
        let ss = frame_start_pts(from_index.max(0), self.info.fps);
        let mut child = crate::tool_command(&self.tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error"])
            // `-ss` before `-i`: fast and, in modern ffmpeg, accurate (decode-and-discard).
            .args(["-ss", &format!("{ss:.6}")])
            .arg("-i")
            .arg(&self.media)
            // `-fps_mode`, not its old spelling `-vsync`: recent ffmpeg (seen with 9.1)
            // has dropped the latter and exits on it without emitting a single frame.
            // Needs ffmpeg 5.1+, which only matters for the dev-build `PATH` fallback.
            .args([
                "-an",
                "-f", "rawvideo",
                "-pix_fmt", self.pipe.format.ffmpeg_pix_fmt(),
                "-fps_mode", "passthrough",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", self.tools.ffmpeg.display())))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DecodeError::Decode("ffmpeg produced no stdout pipe".into()))?;
        self.reader = Some(BufReader::with_capacity(self.frame_bytes.max(1), stdout));
        self.stderr = child.stderr.take().map(|err| std::thread::spawn(move || last_lines(err)));
        self.child = Some(child);
        Ok(())
    }

    fn kill_child(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.reader = None;
        self.stderr = None;
    }

    /// Once the pipe has run dry: a plain end of stream if `ffmpeg` exited cleanly,
    /// otherwise the reason it gave. Both look the same from the pipe alone, and
    /// taking a failure for the end of the video leaves a frozen or empty pane with
    /// no explanation.
    fn finish_child(&mut self) -> Result<(), DecodeError> {
        let Some(mut child) = self.child.take() else {
            return Ok(()); // already accounted for; the target is simply past the end
        };
        let status = child.wait()?;
        let said = self.stderr.take().and_then(|t| t.join().ok()).unwrap_or_default();
        if status.success() {
            return Ok(());
        }
        // `failed_at` comes from the caller, `frame_at`. The old picture goes too:
        // holding it would look like a paused video.
        self.reader = None;
        self.current = None;
        // By far the likeliest failure on a video that did open, and worth better
        // words than ffmpeg's: it keeps playing from its open handle after the file
        // is moved, then dies on the next seek, long after the cause.
        if !self.media.exists() {
            return Err(DecodeError::Open(format!(
                "{} is no longer there. Was it moved, renamed or deleted?",
                self.media.display()
            )));
        }
        Err(DecodeError::Decode(if said.is_empty() { format!("ffmpeg stopped ({status})") } else { said }))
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
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => self.finish_child().map(|()| None),
            Err(e) => Err(DecodeError::Io(e)),
        }
    }

    /// Produce the frame at `target_index`, reseeking if reading on isn't an option.
    fn advance_to(&mut self, target_index: i64) -> Result<Option<Frame>, DecodeError> {
        let jump = target_index < self.next_index || target_index - self.next_index > FORWARD_SEEK_THRESHOLD;
        let need_spawn = jump
            || match self.failed_at {
                Some(at) => at.elapsed() >= RETRY_AFTER_FAILURE,
                None => self.reader.is_none(),
            };
        if need_spawn {
            self.spawn(target_index)?;
        } else if self.failed_at.is_some() {
            return Ok(None); // already reported
        }

        // Read forward until we've produced the target frame (or hit EOF).
        while self.next_index <= target_index {
            if self.read_next()?.is_none() {
                break;
            }
        }
        Ok(self.current.as_ref().map(|(_, f)| f.clone()))
    }
}

/// Drain ffmpeg's stderr, keeping the last two lines: it states the cause, then a
/// summary. The `[in#0 @ 0x…]` prefix naming the component means nothing to a user.
fn last_lines(stderr: impl Read) -> String {
    let mut tail = [String::new(), String::new()];
    for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
        let line = String::from_utf8_lossy(&line);
        let line = line.trim();
        let line = if line.starts_with('[') { line.split_once("] ").map_or(line, |(_, rest)| rest) } else { line };
        if !line.is_empty() {
            tail.rotate_left(1);
            tail[1] = line.to_string();
        }
    }
    tail.join(" ").trim().to_string()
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

        let result = self.advance_to(target_index);
        if result.is_err() {
            self.failed_at = Some(Instant::now());
        }
        result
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
    fn last_lines_keeps_the_cause_without_the_component_prefix() {
        let old_option = "Unrecognized option 'vsync'.\nError splitting the argument list: Option not found\n";
        assert_eq!(
            last_lines(old_option.as_bytes()),
            "Unrecognized option 'vsync'. Error splitting the argument list: Option not found"
        );
        let prefixed = "noise\r\n[a @ 0x1] first\r\n\r\n[in#0 @ 0x2] Invalid data\r\n";
        assert_eq!(last_lines(prefixed.as_bytes()), "first Invalid data");
        assert_eq!(last_lines(&b""[..]), "");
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
