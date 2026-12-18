//! Core playback model for Vicomp: the master clock, timeline, and the
//! session/source data structures that the UI, decoders, and renderer share.
//!
//! This crate has no third-party dependencies on purpose — it is pure logic and
//! is exhaustively unit-tested, so the synchronization math can be trusted.

mod clock;
mod drops;

pub use clock::{frame_index_at, frame_start_pts, PlaybackClock, Seconds};
pub use drops::DropMeter;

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

/// Cursor-following circular magnifier over the video view.
///
/// The loupe is an *inspection* tool layered on top of the normal fit view: the
/// picture keeps its letterbox geometry, and only the disc under the cursor shows
/// magnified content. One loupe is shared by every pane at the same normalized
/// position, so side-by-side panes magnify the *same* detail of each source — which
/// is the whole point in a comparison tool. In Split mode the single disc sits on the
/// shared canvas, so the divider bisects it and each half shows its own source.
///
/// This type is only the settings and the zoom ladder; where the disc sits is a
/// per-frame function of the cursor, not state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loupe {
    pub enabled: bool,
    /// Magnification inside the disc, clamped to [`Loupe::MIN_ZOOM`]..=[`Loupe::MAX_ZOOM`].
    pub zoom: f32,
    /// Base disc radius as a fraction of the pane's height, so it stays a consistent
    /// on-screen size regardless of the source's resolution or aspect. The view mode
    /// scales it — see [`Loupe::radius_frac_for`].
    pub radius_frac: f32,
}

impl Default for Loupe {
    fn default() -> Self {
        Self { enabled: false, zoom: 4.0, radius_frac: Self::DEFAULT_RADIUS_FRAC }
    }
}

impl Loupe {
    pub const MIN_ZOOM: f32 = 2.0;
    pub const MAX_ZOOM: f32 = 32.0;
    /// Levels offered by the toolbar menu. The wheel still moves continuously
    /// between them — these are shortcuts, not the only reachable values.
    pub const PRESETS: [f32; 5] = [2.0, 4.0, 8.0, 16.0, 32.0];
    const DEFAULT_RADIUS_FRAC: f32 = 0.15;
    /// Per-mode size multipliers. Split needs a markedly larger disc because the
    /// divider cuts it in half: each source only gets one semicircle, so matching
    /// side-by-side's *usable area per source* takes a much wider circle.
    const SIDE_BY_SIDE_SCALE: f32 = 1.2;
    const SPLIT_SCALE: f32 = 2.0;

    /// Multiply the zoom (wheel/pinch), clamped to the supported range.
    pub fn zoom_by(&mut self, factor: f32) {
        if factor.is_finite() && factor > 0.0 {
            self.zoom = (self.zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        }
    }

    /// Jump to an exact level (menu selection), clamped the same way.
    pub fn set_zoom(&mut self, zoom: f32) {
        if zoom.is_finite() {
            self.zoom = zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
        }
    }

    /// The preset to tick in the menu: the nearest one in *ratio* terms, since the
    /// ladder is geometric — 6× sits nearer 8× than 4× by ratio (1.33 vs 1.5) even
    /// though it is closer to 4× on a linear scale.
    pub fn nearest_preset(&self) -> f32 {
        Self::PRESETS
            .iter()
            .copied()
            .min_by(|a, b| {
                let d = |p: f32| (self.zoom / p).max(p / self.zoom);
                d(*a).partial_cmp(&d(*b)).unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(Self::MIN_ZOOM)
    }

    /// Effective radius fraction for a view mode. Also the on-screen radius in
    /// pane-height units, so the rim drawn over the video and the disc drawn by the
    /// shader are sized from one place and cannot disagree.
    pub fn radius_frac_for(&self, mode: ViewMode) -> f32 {
        self.radius_frac
            * match mode {
                ViewMode::SideBySide => Self::SIDE_BY_SIDE_SCALE,
                ViewMode::Split => Self::SPLIT_SCALE,
            }
    }

    /// Disc radius in **picture-uv Y units** for a pane: the radius is defined
    /// against the pane's height, but the shader works in the picture's own uv
    /// space, and the letterboxed picture is usually shorter than the pane.
    pub fn radius_uv(&self, mode: ViewMode, pane_height: f32, picture_height: f32) -> f32 {
        if picture_height <= 0.0 {
            return 0.0;
        }
        self.radius_frac_for(mode) * pane_height / picture_height
    }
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
    #[test]
    fn loupe_zoom_clamps_and_steps() {
        let mut l = Loupe::default();
        assert!(!l.enabled, "loupe starts off");
        assert_eq!(l.zoom, 4.0);

        l.zoom_by(2.0);
        assert_eq!(l.zoom, 8.0);
        // Clamped at both ends rather than running away.
        l.zoom_by(1000.0);
        assert_eq!(l.zoom, Loupe::MAX_ZOOM);
        l.zoom_by(0.0001);
        assert_eq!(l.zoom, Loupe::MIN_ZOOM);

        // Nonsense factors are ignored rather than poisoning the state with NaN.
        let before = l.zoom;
        l.zoom_by(f32::NAN);
        l.zoom_by(0.0);
        l.zoom_by(-2.0);
        assert_eq!(l.zoom, before);

        l.set_zoom(100.0);
        assert_eq!(l.zoom, Loupe::MAX_ZOOM);
        l.set_zoom(3.0);
        assert_eq!(l.zoom, 3.0);
    }

    #[test]
    fn loupe_nearest_preset_is_geometric() {
        let mut l = Loupe::default();
        for p in Loupe::PRESETS {
            l.set_zoom(p);
            assert_eq!(l.nearest_preset(), p, "a preset is its own nearest");
        }
        // The ladder is geometric, so 6x belongs to 8x (ratio 1.33) not 4x (1.5),
        // even though 6 is linearly closer to 4.
        l.set_zoom(6.0);
        assert_eq!(l.nearest_preset(), 8.0);
        l.set_zoom(5.0);
        assert_eq!(l.nearest_preset(), 4.0);
    }

    #[test]
    fn loupe_radius_uv_scales_against_the_picture_not_the_pane() {
        let l = Loupe::default();
        let sbs = ViewMode::SideBySide;
        // A letterboxed picture is shorter than its pane, so the same on-screen disc
        // covers a *larger* fraction of the picture's uv height.
        let full = l.radius_uv(sbs, 1000.0, 1000.0);
        let letterboxed = l.radius_uv(sbs, 1000.0, 500.0);
        assert!((full - l.radius_frac_for(sbs)).abs() < 1e-6);
        assert!((letterboxed - l.radius_frac_for(sbs) * 2.0).abs() < 1e-6);
        // Degenerate geometry must not produce NaN/inf.
        assert_eq!(l.radius_uv(sbs, 1000.0, 0.0), 0.0);
    }

    #[test]
    fn loupe_disc_is_larger_in_split_than_side_by_side() {
        let l = Loupe::default();
        let sbs = l.radius_frac_for(ViewMode::SideBySide);
        let split = l.radius_frac_for(ViewMode::Split);

        // Both panes are full canvas height in either mode, so these fractions are
        // directly comparable as on-screen sizes.
        assert!((sbs - l.radius_frac * 1.2).abs() < 1e-6, "side-by-side is 20% over base");
        assert!((split - l.radius_frac * 2.0).abs() < 1e-6, "split is double the base");
        assert!(split > sbs, "the bisected split disc must be the larger of the two");

        // The mode multiplier must survive the conversion into uv space, not just
        // exist on its own.
        let uv = |m| l.radius_uv(m, 800.0, 600.0);
        assert!((uv(ViewMode::Split) / uv(ViewMode::SideBySide) - 2.0 / 1.2).abs() < 1e-5);
    }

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
