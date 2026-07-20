//! Metadata probing, separate from decoding.
//!
//! Reading a file's metadata (dimensions, fps, codec, colour, timecode…) does not
//! require the machinery that *decodes* its frames, so it gets its own abstraction.
//! [`Prober`] backends are interchangeable:
//!
//! * [`MediaInfoProber`] — shells out to a bundled `mediainfo` binary and parses its
//!   JSON. This is the primary path: MediaInfo is permissively licensed (so we can
//!   ship it), needs no decode, and covers broad/pro formats (MXF, ProRes-in-MOV)
//!   plus full colour characteristics.
//! * [`FfmpegProber`] — a fallback that reuses the `ffmpeg -i` parse, used only when
//!   `mediainfo` is unavailable but the user has supplied `ffmpeg`.
//!
//! [`default_prober`] resolves the tier at runtime: MediaInfo first, ffmpeg second.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;
use vicomp_core::{ScanType, VideoInfo};

use crate::ffmpeg_cli::FfmpegTools;
use crate::DecodeError;

/// Reads a media file's metadata without decoding it. Implementations shell out to
/// (or link) a metadata tool and normalize its output into [`VideoInfo`].
pub trait Prober: Send {
    fn probe(&self, media: &Path) -> Result<VideoInfo, DecodeError>;
}

/// Resolve the best available prober: MediaInfo if present (preferred), otherwise an
/// ffmpeg-based fallback when `ffmpeg` tools were located. Returns `None` when neither
/// is available.
pub fn default_prober(ffmpeg: Option<&FfmpegTools>) -> Option<Box<dyn Prober>> {
    if let Some(mi) = MediaInfoProber::locate() {
        return Some(Box::new(mi));
    }
    ffmpeg.map(|t| Box::new(FfmpegProber::new(t.clone())) as Box<dyn Prober>)
}

/// Probes metadata via the `mediainfo` CLI (`--Output=JSON`).
#[derive(Debug, Clone)]
pub struct MediaInfoProber {
    /// Path to the `mediainfo` executable (bundled alongside the app in a release,
    /// or found on `PATH` during development).
    pub bin: PathBuf,
}

impl MediaInfoProber {
    /// Find `mediainfo` on `PATH`.
    pub fn locate() -> Option<Self> {
        Some(Self { bin: crate::which("mediainfo")? })
    }

    /// Use an explicit `mediainfo` path (e.g. the copy bundled in the app package).
    pub fn from_path(bin: impl Into<PathBuf>) -> Self {
        Self { bin: bin.into() }
    }
}

impl Prober for MediaInfoProber {
    fn probe(&self, media: &Path) -> Result<VideoInfo, DecodeError> {
        let output = Command::new(&self.bin)
            .arg("--Output=JSON")
            .arg(media)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| DecodeError::ToolNotFound(format!("{}: {e}", self.bin.display())))?;

        let json = String::from_utf8_lossy(&output.stdout);
        parse_mediainfo_json(&json).ok_or_else(|| {
            DecodeError::Open(format!("no video track in mediainfo output for {}", media.display()))
        })
    }
}

/// Probes metadata by reusing the `ffmpeg -i` diagnostics parser. Fallback for when
/// `mediainfo` is unavailable; yields only the fields ffmpeg's text output exposes.
#[derive(Debug, Clone)]
pub struct FfmpegProber {
    tools: FfmpegTools,
}

impl FfmpegProber {
    pub fn new(tools: FfmpegTools) -> Self {
        Self { tools }
    }
}

impl Prober for FfmpegProber {
    fn probe(&self, media: &Path) -> Result<VideoInfo, DecodeError> {
        crate::ffmpeg_cli::probe(&self.tools, media)
    }
}

// --- MediaInfo JSON parsing -------------------------------------------------
//
// `mediainfo --Output=JSON` emits `{ "media": { "track": [ {...}, ... ] } }` where
// every track is an object tagged by `@type` ("General", "Video", "Audio", "Other")
// and *all* values are strings. We pull the first Video track for the stream fields
// and the General track for container/timecode, tolerating missing keys throughout.

#[derive(Deserialize)]
struct MiRoot {
    media: Option<MiMedia>,
}

#[derive(Deserialize)]
struct MiMedia {
    #[serde(default)]
    track: Vec<MiTrack>,
}

#[derive(Deserialize)]
struct MiTrack {
    #[serde(rename = "@type")]
    type_: String,
    /// Sub-type on "Other" tracks, e.g. "Time code".
    #[serde(rename = "Type")]
    sub_type: Option<String>,
    #[serde(rename = "Format")]
    format: Option<String>,
    #[serde(rename = "Duration")]
    duration: Option<String>,
    #[serde(rename = "Width")]
    width: Option<String>,
    #[serde(rename = "Height")]
    height: Option<String>,
    #[serde(rename = "FrameRate")]
    frame_rate: Option<String>,
    #[serde(rename = "BitDepth")]
    bit_depth: Option<String>,
    #[serde(rename = "ChromaSubsampling")]
    chroma_subsampling: Option<String>,
    #[serde(rename = "ScanType")]
    scan_type: Option<String>,
    #[serde(rename = "colour_primaries")]
    colour_primaries: Option<String>,
    #[serde(rename = "transfer_characteristics")]
    transfer_characteristics: Option<String>,
    #[serde(rename = "matrix_coefficients")]
    matrix_coefficients: Option<String>,
    #[serde(rename = "colour_range")]
    colour_range: Option<String>,
    #[serde(rename = "TimeCode_FirstFrame")]
    timecode_first_frame: Option<String>,
}

fn parse_mediainfo_json(json: &str) -> Option<VideoInfo> {
    let root: MiRoot = serde_json::from_str(json).ok()?;
    let tracks = root.media?.track;

    let video = tracks.iter().find(|t| t.type_ == "Video")?;
    let general = tracks.iter().find(|t| t.type_ == "General");

    let width = parse_u32(video.width.as_deref())?;
    let height = parse_u32(video.height.as_deref())?;
    if width == 0 || height == 0 {
        return None;
    }
    let fps = parse_f64(video.frame_rate.as_deref()).unwrap_or(0.0);

    // Duration: the video track's own is most accurate; fall back to the container's.
    let duration = parse_f64(video.duration.as_deref())
        .or_else(|| parse_f64(general.and_then(|g| g.duration.as_deref())))
        .unwrap_or(0.0);

    let codec = video.format.clone().unwrap_or_default();

    let container = general.and_then(|g| non_empty(g.format.clone()));
    let bit_depth = parse_u32(video.bit_depth.as_deref());
    let chroma_subsampling = non_empty(video.chroma_subsampling.clone());
    let scan_type = video.scan_type.as_deref().and_then(parse_scan_type);
    let color = vicomp_core::ColorInfo {
        primaries: non_empty(video.colour_primaries.clone()),
        transfer: non_empty(video.transfer_characteristics.clone()),
        matrix: non_empty(video.matrix_coefficients.clone()),
        range: non_empty(video.colour_range.clone()),
    };

    // Timecode may sit on the General track or on a dedicated "Other" time-code track.
    let timecode_start = general
        .and_then(|g| non_empty(g.timecode_first_frame.clone()))
        .or_else(|| {
            tracks
                .iter()
                .find(|t| t.sub_type.as_deref() == Some("Time code"))
                .and_then(|t| non_empty(t.timecode_first_frame.clone()))
        });

    Some(VideoInfo {
        width,
        height,
        fps,
        duration,
        codec,
        container,
        bit_depth,
        chroma_subsampling,
        scan_type,
        color,
        timecode_start,
    })
}

/// Parse a MediaInfo integer string (tolerating stray whitespace grouping).
fn parse_u32(s: Option<&str>) -> Option<u32> {
    let s = s?;
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Parse a MediaInfo decimal string such as "23.976" or "25.000".
fn parse_f64(s: Option<&str>) -> Option<f64> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse().ok()
}

fn parse_scan_type(s: &str) -> Option<ScanType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "progressive" => Some(ScanType::Progressive),
        "interlaced" | "mbaff" | "paff" => Some(ScanType::Interlaced),
        _ => None,
    }
}

/// Turn `Some("")` into `None` so empty MediaInfo fields don't masquerade as data.
fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Abridged real `mediainfo --Output=JSON` shape for a 10-bit ProRes MOV with a
    // timecode track. Values are strings, as MediaInfo emits them.
    const PRORES_JSON: &str = r#"{
      "creatingLibrary": { "name": "MediaInfoLib", "version": "24.01" },
      "media": {
        "@ref": "clip.mov",
        "track": [
          {
            "@type": "General",
            "VideoCount": "1",
            "Format": "MPEG-4",
            "Duration": "4.000",
            "TimeCode_FirstFrame": "01:00:00:00"
          },
          {
            "@type": "Video",
            "Format": "ProRes",
            "Width": "1920",
            "Height": "1080",
            "FrameRate": "25.000",
            "Duration": "4.000",
            "BitDepth": "10",
            "ChromaSubsampling": "4:2:2",
            "ScanType": "Progressive",
            "colour_primaries": "BT.709",
            "transfer_characteristics": "BT.709",
            "matrix_coefficients": "BT.709",
            "colour_range": "Limited"
          },
          { "@type": "Audio", "Format": "PCM" }
        ]
      }
    }"#;

    #[test]
    fn parses_prores_with_color_and_timecode() {
        let info = parse_mediainfo_json(PRORES_JSON).expect("should parse");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!((info.fps - 25.0).abs() < 1e-9);
        assert!((info.duration - 4.0).abs() < 1e-9);
        assert_eq!(info.codec, "ProRes");
        assert_eq!(info.container.as_deref(), Some("MPEG-4"));
        assert_eq!(info.bit_depth, Some(10));
        assert_eq!(info.chroma_subsampling.as_deref(), Some("4:2:2"));
        assert_eq!(info.scan_type, Some(ScanType::Progressive));
        assert_eq!(info.color.primaries.as_deref(), Some("BT.709"));
        assert_eq!(info.color.transfer.as_deref(), Some("BT.709"));
        assert_eq!(info.color.matrix.as_deref(), Some("BT.709"));
        assert_eq!(info.color.range.as_deref(), Some("Limited"));
        assert_eq!(info.timecode_start.as_deref(), Some("01:00:00:00"));
    }

    #[test]
    fn timecode_falls_back_to_dedicated_track() {
        let json = r#"{ "media": { "track": [
          { "@type": "General", "Format": "MXF", "Duration": "2.000" },
          { "@type": "Video", "Format": "AVC", "Width": "1280", "Height": "720", "FrameRate": "23.976" },
          { "@type": "Other", "Type": "Time code", "TimeCode_FirstFrame": "10:00:00:00" }
        ] } }"#;
        let info = parse_mediainfo_json(json).expect("should parse");
        assert_eq!(info.container.as_deref(), Some("MXF"));
        assert!((info.fps - 23.976).abs() < 1e-6);
        // Duration comes from the container when the video track omits it.
        assert!((info.duration - 2.0).abs() < 1e-9);
        assert_eq!(info.timecode_start.as_deref(), Some("10:00:00:00"));
        // Colour fields are genuinely absent here — not empty strings.
        assert_eq!(info.color.primaries, None);
    }

    #[test]
    fn empty_color_strings_become_none() {
        let json = r#"{ "media": { "track": [
          { "@type": "Video", "Format": "VP9", "Width": "640", "Height": "480",
            "FrameRate": "30.000", "colour_primaries": "" }
        ] } }"#;
        let info = parse_mediainfo_json(json).expect("should parse");
        assert_eq!(info.color.primaries, None);
        assert_eq!(info.timecode_start, None);
    }

    #[test]
    fn no_video_track_is_none() {
        let json = r#"{ "media": { "track": [ { "@type": "Audio", "Format": "AAC" } ] } }"#;
        assert!(parse_mediainfo_json(json).is_none());
    }

    #[test]
    fn garbage_json_is_none() {
        assert!(parse_mediainfo_json("not json").is_none());
        assert!(parse_mediainfo_json("{}").is_none());
    }
}
