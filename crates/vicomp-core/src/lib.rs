//! Core playback model for Vicomp: the master clock, timeline, and the
//! session/source data structures that the UI, decoders, and renderer share.
//!
//! This crate has no third-party dependencies on purpose — it is pure logic and
//! is exhaustively unit-tested, so the synchronization math can be trusted.

mod clock;

pub use clock::{frame_index_at, frame_start_pts, PlaybackClock, Seconds};

use std::path::PathBuf;

/// Stable identifier for a source within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(pub u32);

/// Metadata describing a source's video stream, discovered on load.
///
/// The first five fields are decode-critical and always populated. The rest are
/// richer reference metadata that a metadata prober (e.g. MediaInfo) fills in;
/// they are `Option`al because coverage varies by source and by prober backend.
#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: Seconds,
    /// Human-readable codec name (e.g. "prores", "h264"), for UI + backend choice.
    pub codec: String,
    /// Whether the source carries at least one audio stream. Drives whether the
    /// UI lets you route this source's audio to output (the speaker toggle is
    /// disabled for sources with none). Defaults to `false` when unknown.
    pub has_audio: bool,
    /// Container/wrapper format (e.g. "MPEG-4", "Matroska", "MXF").
    pub container: Option<String>,
    /// Codec profile as reported, e.g. "High", "422 Profile". MediaInfo reports
    /// the level (e.g. "4.1") as a separate field; combine as "{profile}@L{level}"
    /// for display, the conventional H.264/HEVC notation.
    pub format_profile: Option<String>,
    /// Codec level as reported, e.g. "4.1", "5.1".
    pub format_level: Option<String>,
    /// Bits per component (e.g. 8, 10, 12).
    pub bit_depth: Option<u32>,
    /// Peak bitrate in bits per second, when the source declares one (VBR).
    pub max_bitrate: Option<u64>,
    /// Colour model, e.g. "YUV", "RGB".
    pub color_space: Option<String>,
    /// Chroma subsampling as reported, e.g. "4:2:0", "4:2:2", "4:4:4".
    pub chroma_subsampling: Option<String>,
    /// Progressive vs. interlaced scan, when known.
    pub scan_type: Option<ScanType>,
    /// Colour characteristics (primaries / transfer / matrix / range).
    pub color: ColorInfo,
    /// The file's starting timecode, e.g. "01:00:00:00", when it carries one.
    ///
    /// Parsed and stored, but deliberately **not** surfaced in the GUI: Vicomp's
    /// timeline stretches with the per-source offsets the user applies, which is
    /// fundamentally incompatible with honoring each file's own timecode origin.
    /// Kept here so the data is available if that ever changes.
    pub timecode_start: Option<String>,
}

impl VideoInfo {
    /// Construct with only the decode-critical fields; reference metadata unset.
    /// Used by decoders and tests that don't run a full metadata prober.
    pub fn basic(width: u32, height: u32, fps: f64, duration: Seconds, codec: impl Into<String>) -> Self {
        Self {
            width,
            height,
            fps,
            duration,
            codec: codec.into(),
            has_audio: false,
            container: None,
            format_profile: None,
            format_level: None,
            bit_depth: None,
            max_bitrate: None,
            color_space: None,
            chroma_subsampling: None,
            scan_type: None,
            color: ColorInfo::default(),
            timecode_start: None,
        }
    }
}

/// Progressive vs. interlaced scan type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanType {
    Progressive,
    Interlaced,
}

/// Colour characteristics as reported by the source, stored verbatim (e.g.
/// "BT.709", "SMPTE 170M", "Limited") so nothing is lost to enum mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColorInfo {
    pub primaries: Option<String>,
    pub transfer: Option<String>,
    pub matrix: Option<String>,
    /// Signal range, typically "Limited" or "Full".
    pub range: Option<String>,
}

/// One video loaded into the comparison, plus its per-source alignment controls.
#[derive(Debug, Clone)]
pub struct Source {
    pub id: SourceId,
    pub path: PathBuf,
    pub info: Option<VideoInfo>,
    /// Seconds added to master time to get this source's own timeline position.
    /// See [`PlaybackClock::source_pts`] for exact semantics.
    pub offset: Seconds,
    /// Whether this source is the one whose audio is currently routed to output.
    pub audio_active: bool,
}

impl Source {
    pub fn new(id: SourceId, path: impl Into<PathBuf>) -> Self {
        Self {
            id,
            path: path.into(),
            info: None,
            offset: 0.0,
            audio_active: false,
        }
    }
}

/// How the loaded sources are laid out in the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// Panes placed next to each other, each showing its full frame.
    #[default]
    SideBySide,
    /// Two sources overlaid, revealed by a draggable vertical split line.
    Split,
}

/// The whole comparison session: the sources, how they're laid out, and the clock.
#[derive(Debug, Clone)]
pub struct Session {
    pub sources: Vec<Source>,
    pub view_mode: ViewMode,
    /// Split position in `0.0..=1.0` across the viewport width (Split mode).
    pub split: f32,
    pub clock: PlaybackClock,
    next_id: u32,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            view_mode: ViewMode::default(),
            split: 0.5,
            clock: PlaybackClock::new(0.0),
            next_id: 0,
        }
    }
}

impl Session {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a source by path, returning its freshly-allocated id.
    pub fn add_source(&mut self, path: impl Into<PathBuf>) -> SourceId {
        let id = SourceId(self.next_id);
        self.next_id += 1;
        let mut source = Source::new(id, path);
        // First source added drives audio by default.
        source.audio_active = self.sources.is_empty();
        self.sources.push(source);
        id
    }

    pub fn source(&self, id: SourceId) -> Option<&Source> {
        self.sources.iter().find(|s| s.id == id)
    }

    pub fn source_mut(&mut self, id: SourceId) -> Option<&mut Source> {
        self.sources.iter_mut().find(|s| s.id == id)
    }

    /// Route audio to exactly one source (solo), muting the rest.
    pub fn set_audio_active(&mut self, id: SourceId) {
        for s in &mut self.sources {
            s.audio_active = s.id == id;
        }
    }

    /// Recompute the timeline length from the loaded sources and their offsets.
    /// The timeline spans from the earliest source start to the latest source end.
    pub fn recompute_duration(&mut self) {
        let mut end: Seconds = 0.0;
        for s in &self.sources {
            if let Some(info) = &s.info {
                // A source occupies master time `[-offset, duration - offset]`.
                end = end.max(info.duration - s.offset);
            }
        }
        self.clock.set_duration(end.max(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_source_is_audio_active() {
        let mut s = Session::new();
        let a = s.add_source("/a.mov");
        let b = s.add_source("/b.mov");
        assert!(s.source(a).unwrap().audio_active);
        assert!(!s.source(b).unwrap().audio_active);
        s.set_audio_active(b);
        assert!(!s.source(a).unwrap().audio_active);
        assert!(s.source(b).unwrap().audio_active);
    }

    #[test]
    fn duration_accounts_for_offsets() {
        let mut s = Session::new();
        let a = s.add_source("/a.mov");
        s.source_mut(a).unwrap().info = Some(VideoInfo::basic(1920, 1080, 25.0, 10.0, "h264"));
        // Offsetting the source earlier by 2s extends the timeline end to 12s.
        s.source_mut(a).unwrap().offset = -2.0;
        s.recompute_duration();
        assert!((s.clock.duration() - 12.0).abs() < 1e-9);
    }
}
