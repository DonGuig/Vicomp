//! CPU-side decoded frames — the hand-off boundary between decoders and the GPU.
//!
//! Every decoder backend (ffmpeg subprocess today; OS decoders / linked libav*
//! later) produces this same representation, so the renderer never needs to know
//! how a frame was decoded.

use vicomp_core::{Seconds, VideoInfo};

/// Chroma subsampling of a planar YUV format. Also used to describe the
/// (full-resolution, no subsampling) plane geometry shared with [`PixelLayout::Gbr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromaSubsampling {
    /// Chroma quarter-resolution: half width, half height (I420 / yuv420p).
    C420,
    /// Chroma half-width, full-height (yuv422p).
    C422,
    /// Chroma full-resolution, i.e. no subsampling (yuv444p).
    C444,
}

/// Plane arrangement of a decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    /// Planar Y, U, V at the given chroma subsampling.
    Yuv(ChromaSubsampling),
    /// Planar G, B, R — ffmpeg's `gbrp*` plane order — each full-resolution. No
    /// YUV→RGB matrix is needed on the GPU side for this layout.
    Gbr,
}

/// Pixel format of a decoded frame: plane arrangement plus bits per sample, matched
/// per-source to the source's own precision (via [`PixelFormat::from_video_info`])
/// so an 8-bit 4:2:0 clip stays cheap while a 10/12-bit 4:2:2/4:4:4 or RGB source is
/// preserved. Every variant maps 1:1 to a raw `ffmpeg -pix_fmt` this crate can both
/// request from ffmpeg and parse from its pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub layout: PixelLayout,
    /// Bits per sample: 8, 10, or 12. 8-bit packs 1 byte/sample; 10/12-bit pack a
    /// little-endian 16-bit word per sample with the value unshifted in the low
    /// bits — ffmpeg's `*p10le`/`*p12le`/`gbrp10le`/`gbrp12le` convention.
    pub bits: u8,
}

impl Default for PixelFormat {
    /// 8-bit planar YUV 4:2:0 — the universally-safe fallback when a source's real
    /// format can't be determined (no prober, or the probe left the fields unset).
    fn default() -> Self {
        Self { layout: PixelLayout::Yuv(ChromaSubsampling::C420), bits: 8 }
    }
}

impl PixelFormat {
    /// Choose the raw pipe format matching a source's own precision, from prober
    /// metadata (typically MediaInfo). Unrecognized/missing fields fall back to the
    /// corresponding axis of [`PixelFormat::default`], since a wrong choice here
    /// only costs precision or bandwidth — the decode pipe's byte layout is fixed by
    /// whatever format *we* end up requesting, not by parsing the source's own
    /// description of itself.
    pub fn from_video_info(info: &VideoInfo) -> Self {
        let bits = match info.bit_depth {
            Some(b) if b >= 12 => 12,
            Some(b) if b >= 10 => 10,
            Some(_) => 8,
            // MediaInfo frequently omits `BitDepth` for ffmpeg-muxed ProRes (observed
            // directly: a real `prores_ks`-encoded 422 HQ file has no BitDepth field
            // at all in its JSON), even though ProRes is unconditionally 10-bit at the
            // sample level regardless of profile — ffmpeg's own encoder only ever
            // emits `yuv422p10le`/`yuv444p10le`/`yuva444p10le`. Falling back to 8-bit
            // here would silently discard real precision on a common real-world
            // source, so ProRes gets a codec-specific default instead of the generic
            // "unknown → 8-bit" fallback.
            None if info.codec.eq_ignore_ascii_case("ProRes") => 10,
            None => 8,
        };
        let layout = if info.color_space.as_deref() == Some("RGB") {
            PixelLayout::Gbr
        } else {
            let sub = match info.chroma_subsampling.as_deref() {
                Some("4:2:2") => ChromaSubsampling::C422,
                Some("4:4:4") => ChromaSubsampling::C444,
                _ => ChromaSubsampling::C420,
            };
            PixelLayout::Yuv(sub)
        };
        Self { layout, bits }
    }

    pub fn bytes_per_sample(self) -> usize {
        if self.bits <= 8 {
            1
        } else {
            2
        }
    }

    /// Pixel dimensions of each of the 3 planes, in the order stored in `planes`/
    /// `strides` on [`Frame`]. For `Yuv`, plane 0 is Y (full-resolution) and planes
    /// 1/2 are chroma at `subsampling`'s resolution. For `Gbr`, all three planes
    /// (G, B, R) are full-resolution.
    pub fn plane_dims(self, width: u32, height: u32) -> [(u32, u32); 3] {
        match self.layout {
            PixelLayout::Gbr => [(width, height); 3],
            PixelLayout::Yuv(sub) => {
                let (cw, ch) = match sub {
                    ChromaSubsampling::C420 => (width.div_ceil(2), height.div_ceil(2)),
                    ChromaSubsampling::C422 => (width.div_ceil(2), height),
                    ChromaSubsampling::C444 => (width, height),
                };
                [(width, height), (cw, ch), (cw, ch)]
            }
        }
    }

    /// Total bytes for one frame at `width`×`height` — the exact size of one
    /// `ffmpeg -f rawvideo -pix_fmt <ffmpeg_pix_fmt()>` frame, used to size the
    /// decode pipe's read buffer.
    pub fn frame_bytes(self, width: u32, height: u32) -> usize {
        let bps = self.bytes_per_sample();
        self.plane_dims(width, height)
            .iter()
            .map(|&(w, h)| w as usize * h as usize * bps)
            .sum()
    }

    /// The `-pix_fmt` value to request from ffmpeg for this format.
    pub fn ffmpeg_pix_fmt(self) -> &'static str {
        match (self.layout, self.bits) {
            (PixelLayout::Yuv(ChromaSubsampling::C420), 8) => "yuv420p",
            (PixelLayout::Yuv(ChromaSubsampling::C420), 10) => "yuv420p10le",
            (PixelLayout::Yuv(ChromaSubsampling::C420), _) => "yuv420p12le",
            (PixelLayout::Yuv(ChromaSubsampling::C422), 8) => "yuv422p",
            (PixelLayout::Yuv(ChromaSubsampling::C422), 10) => "yuv422p10le",
            (PixelLayout::Yuv(ChromaSubsampling::C422), _) => "yuv422p12le",
            (PixelLayout::Yuv(ChromaSubsampling::C444), 8) => "yuv444p",
            (PixelLayout::Yuv(ChromaSubsampling::C444), 10) => "yuv444p10le",
            (PixelLayout::Yuv(ChromaSubsampling::C444), _) => "yuv444p12le",
            (PixelLayout::Gbr, 8) => "gbrp",
            (PixelLayout::Gbr, 10) => "gbrp10le",
            (PixelLayout::Gbr, _) => "gbrp12le",
        }
    }
}

/// Color range of the luma/chroma samples, needed for a correct YUV→RGB matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorRange {
    /// 16..235 luma / 16..240 chroma (a.k.a. TV / limited range).
    #[default]
    Limited,
    /// 0..255 (a.k.a. PC / full range).
    Full,
}

impl ColorRange {
    /// Map a prober's verbatim range string (MediaInfo's `colour_range`) onto the
    /// enum. Missing or unrecognized → [`ColorRange::Limited`], which is what the
    /// overwhelming majority of YUV delivery formats actually are; guessing `Full`
    /// on an untagged limited-range source would crush blacks and clip whites.
    ///
    /// Note this describes the *source*, which is also what comes out of our pipe:
    /// asking ffmpeg for the same `-pix_fmt` family the source already uses is not
    /// a range conversion, so the tag carries through to the raw frames verbatim.
    pub fn from_video_info(info: &VideoInfo) -> Self {
        match info.color.range.as_deref() {
            Some(s) if s.eq_ignore_ascii_case("Full") => Self::Full,
            _ => Self::Limited,
        }
    }
}

/// Color matrix, selecting the YUV→RGB coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    /// SD (BT.601).
    Bt601,
    /// HD (BT.709) — the common default for modern content.
    #[default]
    Bt709,
    /// UHD (BT.2020), non-constant luminance.
    ///
    /// This selects the *matrix* only. BT.2020 material is usually also wide-gamut
    /// and HDR (PQ/HLG), and Vicomp handles neither primaries nor transfer today, so
    /// a real HDR clip still won't look right — it is simply wrong for one fewer
    /// reason. BT.2020 constant-luminance is a different derivation, not just other
    /// coefficients; it is rare, and maps here too rather than getting its own
    /// variant.
    Bt2020,
}

impl ColorSpace {
    /// Map a prober's verbatim matrix string (MediaInfo's `matrix_coefficients`)
    /// onto the enum. Matched on the leading standard name because MediaInfo
    /// qualifies several of them ("BT.601 PAL", "BT.2020 non-constant").
    ///
    /// Both BT.2020 qualifiers ("non-constant"/"constant") map to
    /// [`ColorSpace::Bt2020`]. Missing or unrecognized → the BT.709 default, which is
    /// the right guess for untagged modern content.
    pub fn from_video_info(info: &VideoInfo) -> Self {
        let Some(matrix) = info.color.matrix.as_deref() else {
            return Self::default();
        };
        let starts_with = |name: &str| {
            matrix.get(..name.len()).is_some_and(|head| head.eq_ignore_ascii_case(name))
        };
        // The SD-era matrices all share BT.601's luma coefficients.
        const BT601_ALIASES: [&str; 5] = ["BT.601", "BT.470", "SMPTE 170", "SMPTE 240", "FCC"];
        if BT601_ALIASES.iter().any(|a| starts_with(a)) {
            Self::Bt601
        } else if starts_with("BT.2020") {
            Self::Bt2020
        } else {
            Self::Bt709
        }
    }
}

/// How to interpret the samples coming over the raw decode pipe: the plane layout and
/// depth we ask ffmpeg for, plus the sample range and YUV matrix those samples carry.
///
/// These three travel together deliberately. The raw pipe is untagged — it's bare
/// planes with no colour metadata — so everything needed to turn it back into RGB has
/// to be decided *before* the decoder opens and then follow the frames downstream.
/// Keeping them in one value derived by a single [`PipeFormat::from_video_info`] call
/// is what stops them drifting apart: `format` was once passed in from the prober
/// while `range`/`space` were quietly left at their defaults, so every full-range or
/// BT.601 source rendered with the wrong YUV→RGB math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PipeFormat {
    pub format: PixelFormat,
    pub range: ColorRange,
    pub space: ColorSpace,
}

impl PipeFormat {
    /// Derive the whole pipe description from prober metadata (typically MediaInfo).
    /// Each field falls back independently — see [`PixelFormat::from_video_info`],
    /// [`ColorRange::from_video_info`] and [`ColorSpace::from_video_info`] — so a
    /// partial probe still yields a usable (if less precise) pipe.
    pub fn from_video_info(info: &VideoInfo) -> Self {
        let format = PixelFormat::from_video_info(info);
        let range = match format.layout {
            // ffmpeg's `gbrp*` output is full-range RGB whatever the container said,
            // so the source's range tag doesn't describe these samples. The shader
            // skips the range/matrix math for RGB, but the frame should still
            // describe itself truthfully.
            PixelLayout::Gbr => ColorRange::Full,
            PixelLayout::Yuv(_) => ColorRange::from_video_info(info),
        };
        Self { format, range, space: ColorSpace::from_video_info(info) }
    }
}

/// One decoded frame in CPU memory, ready to upload to GPU textures.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Presentation timestamp on the source's own timeline, in seconds.
    pub pts: Seconds,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub range: ColorRange,
    pub space: ColorSpace,
    /// Tightly-packed planes, byte-based even at 10/12-bit (each sample is a
    /// little-endian 16-bit word — see [`PixelFormat::bytes_per_sample`]). Order and
    /// sizes come from `format.plane_dims`; each plane's row stride is `strides[i]`.
    pub planes: Vec<Vec<u8>>,
    /// Row stride (bytes) of each corresponding plane in `planes`.
    pub strides: Vec<usize>,
}

impl Frame {
    /// Slice a tightly-packed raw frame (stride == plane width × bytes/sample) into
    /// `Frame` planes, exactly as `ffmpeg -f rawvideo -pix_fmt <format.ffmpeg_pix_fmt()>`
    /// emits it: `format.plane_dims()`, in order, contiguous.
    pub fn from_planar(
        pts: Seconds,
        width: u32,
        height: u32,
        format: PixelFormat,
        range: ColorRange,
        space: ColorSpace,
        data: &[u8],
    ) -> Option<Self> {
        let bps = format.bytes_per_sample();
        let dims = format.plane_dims(width, height);
        let sizes = dims.map(|(w, h)| w as usize * h as usize * bps);
        if data.len() < sizes.iter().sum() {
            return None;
        }
        let mut planes = Vec::with_capacity(3);
        let mut offset = 0;
        for size in sizes {
            planes.push(data[offset..offset + size].to_vec());
            offset += size;
        }
        let strides = dims.map(|(w, _)| w as usize * bps).to_vec();
        Some(Self { pts, width, height, format, range, space, planes, strides })
    }

    /// Convenience for the common case: 8-bit planar YUV 4:2:0 at the default range
    /// (limited) and space (BT.709), exactly as `ffmpeg -f rawvideo -pix_fmt
    /// yuv420p` emits it. Used by the synthetic decoder and existing tests.
    pub fn from_yuv420p(pts: Seconds, width: u32, height: u32, data: &[u8]) -> Option<Self> {
        Self::from_planar(
            pts,
            width,
            height,
            PixelFormat::default(),
            ColorRange::default(),
            ColorSpace::default(),
            data,
        )
    }

    /// Total bytes across all planes (for diagnostics / buffer sizing).
    pub fn byte_size(&self) -> usize {
        self.planes.iter().map(|p| p.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_dims_and_frame_bytes_per_subsampling() {
        let f = |layout, bits| PixelFormat { layout, bits };

        // 4:2:0: chroma quarter-res; 8-bit yuv420p @ 64x48 = 64*48 + 2*(32*24) = 4608.
        let fmt = f(PixelLayout::Yuv(ChromaSubsampling::C420), 8);
        assert_eq!(fmt.plane_dims(64, 48), [(64, 48), (32, 24), (32, 24)]);
        assert_eq!(fmt.frame_bytes(64, 48), 64 * 48 + 2 * 32 * 24);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "yuv420p");

        // 4:2:2 10-bit: chroma half-width/full-height, 2 bytes/sample.
        let fmt = f(PixelLayout::Yuv(ChromaSubsampling::C422), 10);
        assert_eq!(fmt.plane_dims(64, 48), [(64, 48), (32, 48), (32, 48)]);
        assert_eq!(fmt.frame_bytes(64, 48), (64 * 48 + 2 * 32 * 48) * 2);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "yuv422p10le");

        // 4:4:4 12-bit: chroma full-res, 2 bytes/sample.
        let fmt = f(PixelLayout::Yuv(ChromaSubsampling::C444), 12);
        assert_eq!(fmt.plane_dims(64, 48), [(64, 48), (64, 48), (64, 48)]);
        assert_eq!(fmt.frame_bytes(64, 48), 64 * 48 * 3 * 2);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "yuv444p12le");

        // RGB (gbrp): three full-res planes, same cost as 4:4:4 at equal depth.
        let fmt = f(PixelLayout::Gbr, 12);
        assert_eq!(fmt.plane_dims(64, 48), [(64, 48), (64, 48), (64, 48)]);
        assert_eq!(fmt.frame_bytes(64, 48), 64 * 48 * 3 * 2);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "gbrp12le");

        let fmt = f(PixelLayout::Yuv(ChromaSubsampling::C420), 10);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "yuv420p10le");
        let fmt = f(PixelLayout::Gbr, 8);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "gbrp");
        let fmt = f(PixelLayout::Gbr, 10);
        assert_eq!(fmt.ffmpeg_pix_fmt(), "gbrp10le");
    }

    #[test]
    fn from_planar_slices_10bit_422() {
        let fmt = PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C422), bits: 10 };
        let (w, h) = (4u32, 2u32);
        let data = vec![0xABu8; fmt.frame_bytes(w, h)];
        let frame = Frame::from_planar(0.0, w, h, fmt, ColorRange::default(), ColorSpace::default(), &data)
            .expect("valid 10-bit 4:2:2 buffer should slice");
        // Y: 4x2 * 2 bytes = 16; U/V: 2x2 * 2 bytes = 8 each.
        assert_eq!(frame.planes[0].len(), 16);
        assert_eq!(frame.planes[1].len(), 8);
        assert_eq!(frame.planes[2].len(), 8);
        assert_eq!(frame.strides, vec![8, 4, 4]);

        // Too-short buffer is rejected rather than panicking on an out-of-range slice.
        assert!(Frame::from_planar(0.0, w, h, fmt, ColorRange::default(), ColorSpace::default(), &data[..data.len() - 1])
            .is_none());
    }

    #[test]
    fn from_planar_slices_12bit_444() {
        let fmt = PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C444), bits: 12 };
        let (w, h) = (4u32, 2u32);
        let data = vec![0x11u8; fmt.frame_bytes(w, h)];
        let frame = Frame::from_planar(0.0, w, h, fmt, ColorRange::default(), ColorSpace::default(), &data)
            .expect("valid 12-bit 4:4:4 buffer should slice");
        // All three planes full-res at 2 bytes/sample: 4x2*2 = 16 each.
        assert_eq!(frame.planes[0].len(), 16);
        assert_eq!(frame.planes[1].len(), 16);
        assert_eq!(frame.planes[2].len(), 16);
        assert_eq!(frame.strides, vec![8, 8, 8]);
    }

    #[test]
    fn from_video_info_maps_bit_depth_and_layout() {
        let mk = |codec: &str, bit_depth: Option<u32>, color_space: Option<&str>, chroma: Option<&str>| {
            let mut info = VideoInfo::basic(64, 48, 25.0, 1.0, codec);
            info.bit_depth = bit_depth;
            info.color_space = color_space.map(String::from);
            info.chroma_subsampling = chroma.map(String::from);
            info
        };

        // No prober data at all, non-ProRes codec → default (8-bit 4:2:0).
        assert_eq!(PixelFormat::from_video_info(&mk("h264", None, None, None)), PixelFormat::default());

        // 10-bit 4:2:2 (e.g. ProRes 422 HQ) with an explicit BitDepth.
        let fmt = PixelFormat::from_video_info(&mk("ProRes", Some(10), Some("YUV"), Some("4:2:2")));
        assert_eq!(fmt, PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C422), bits: 10 });

        // 12-bit 4:4:4 (e.g. FFV1, or any prober that does report BitDepth for 4:4:4).
        let fmt = PixelFormat::from_video_info(&mk("FFV1", Some(12), Some("YUV"), Some("4:4:4")));
        assert_eq!(fmt, PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C444), bits: 12 });

        // 11-bit (unusual, but seen in the wild) rounds down to the nearest supported depth.
        let fmt = PixelFormat::from_video_info(&mk("h264", Some(11), None, None));
        assert_eq!(fmt.bits, 10);

        // RGB source (e.g. ProRes 4444 tagged RGB) takes the Gbr layout regardless
        // of any reported chroma-subsampling string.
        let fmt = PixelFormat::from_video_info(&mk("h264", Some(12), Some("RGB"), Some("4:4:4")));
        assert_eq!(fmt.layout, PixelLayout::Gbr);
        assert_eq!(fmt.bits, 12);

        // Unrecognized chroma-subsampling string falls back to 4:2:0.
        let fmt = PixelFormat::from_video_info(&mk("h264", Some(8), Some("YUV"), Some("4:1:1")));
        assert_eq!(fmt.layout, PixelLayout::Yuv(ChromaSubsampling::C420));

        // Real-world gap: MediaInfo omits BitDepth entirely for ffmpeg-muxed ProRes
        // (confirmed against an actual `prores_ks`-encoded file — see assets/README.md)
        // even though ProRes is unconditionally 10-bit. Falling back to the generic
        // 8-bit default here would silently discard real precision, so this needs its
        // own codec-specific inference rather than the plain `None => 8` case above.
        let fmt = PixelFormat::from_video_info(&mk("ProRes", None, Some("YUV"), Some("4:2:2")));
        assert_eq!(fmt, PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C422), bits: 10 });
        // Case-insensitive, since MediaInfo's `Format` casing isn't a documented contract.
        let fmt = PixelFormat::from_video_info(&mk("prores", None, Some("YUV"), Some("4:4:4")));
        assert_eq!(fmt.bits, 10);
    }

    /// `VideoInfo` carrying only the colour fields the mappings below read.
    fn info_with_color(range: Option<&str>, matrix: Option<&str>) -> VideoInfo {
        let mut info = VideoInfo::basic(64, 48, 25.0, 1.0, "h264");
        info.color.range = range.map(String::from);
        info.color.matrix = matrix.map(String::from);
        info
    }

    #[test]
    fn color_range_from_video_info_defaults_to_limited() {
        // Untagged (very common — the ALEXA 35 ProRes MXF that prompted this has no
        // `colour_range` at all) must stay Limited, not silently become Full.
        assert_eq!(ColorRange::from_video_info(&info_with_color(None, None)), ColorRange::Limited);
        assert_eq!(ColorRange::from_video_info(&info_with_color(Some("Limited"), None)), ColorRange::Limited);
        assert_eq!(ColorRange::from_video_info(&info_with_color(Some("Full"), None)), ColorRange::Full);
        // MediaInfo's casing isn't a documented contract.
        assert_eq!(ColorRange::from_video_info(&info_with_color(Some("full"), None)), ColorRange::Full);
        // Anything unrecognized keeps the safe default rather than guessing Full.
        assert_eq!(ColorRange::from_video_info(&info_with_color(Some("Whatever"), None)), ColorRange::Limited);
    }

    #[test]
    fn color_space_from_video_info_maps_matrix_families() {
        let space = |matrix| ColorSpace::from_video_info(&info_with_color(None, matrix));

        // Untagged → the BT.709 default.
        assert_eq!(space(None), ColorSpace::Bt709);
        assert_eq!(space(Some("BT.709")), ColorSpace::Bt709);

        // MediaInfo qualifies the SD matrices, so matching must be on the leading
        // standard name rather than the whole string.
        assert_eq!(space(Some("BT.601")), ColorSpace::Bt601);
        assert_eq!(space(Some("BT.601 PAL")), ColorSpace::Bt601);
        assert_eq!(space(Some("BT.601 NTSC")), ColorSpace::Bt601);
        assert_eq!(space(Some("BT.470 System B/G")), ColorSpace::Bt601);
        assert_eq!(space(Some("SMPTE 170M")), ColorSpace::Bt601);
        assert_eq!(space(Some("SMPTE 240M")), ColorSpace::Bt601);
        assert_eq!(space(Some("FCC")), ColorSpace::Bt601);
        assert_eq!(space(Some("bt.601 pal")), ColorSpace::Bt601);

        // Both BT.2020 qualifiers select the 2020 matrix.
        assert_eq!(space(Some("BT.2020 non-constant")), ColorSpace::Bt2020);
        assert_eq!(space(Some("BT.2020 constant")), ColorSpace::Bt2020);
        assert_eq!(space(Some("bt.2020 NON-CONSTANT")), ColorSpace::Bt2020);
        // BT.2020 must not be caught by the BT.601 prefix list.
        assert_ne!(space(Some("BT.2020")), ColorSpace::Bt601);

        // A prefix shorter than an alias must not panic on the slice.
        assert_eq!(space(Some("BT")), ColorSpace::Bt709);
        assert_eq!(space(Some("")), ColorSpace::Bt709);
    }

    #[test]
    fn pipe_format_composes_all_three_fields() {
        // The safe fallback used when there's no prober at all.
        assert_eq!(
            PipeFormat::default(),
            PipeFormat {
                format: PixelFormat::default(),
                range: ColorRange::Limited,
                space: ColorSpace::Bt709,
            }
        );

        // A full-range BT.601 8-bit 4:2:0 source carries all three through together.
        let mut info = VideoInfo::basic(64, 48, 25.0, 1.0, "h264");
        info.bit_depth = Some(8);
        info.color_space = Some("YUV".into());
        info.chroma_subsampling = Some("4:2:0".into());
        info.color.range = Some("Full".into());
        info.color.matrix = Some("BT.601 PAL".into());
        assert_eq!(
            PipeFormat::from_video_info(&info),
            PipeFormat {
                format: PixelFormat::default(),
                range: ColorRange::Full,
                space: ColorSpace::Bt601,
            }
        );

        // RGB sources come off ffmpeg's `gbrp*` output full-range regardless of what
        // the container claimed, so the container's range tag must not win here.
        let mut rgb = VideoInfo::basic(64, 48, 25.0, 1.0, "ProRes");
        rgb.bit_depth = Some(12);
        rgb.color_space = Some("RGB".into());
        rgb.color.range = Some("Limited".into());
        let pipe = PipeFormat::from_video_info(&rgb);
        assert_eq!(pipe.format.layout, PixelLayout::Gbr);
        assert_eq!(pipe.range, ColorRange::Full);

        // The ALEXA 35 ProRes 4444 XQ MXF that prompted this: 12-bit 4:4:4 YUV,
        // matrix BT.709, no `colour_range` at all. Must resolve to limited/709 —
        // i.e. this file's rendering is unchanged by the propagation fix, and its
        // washed-out look is the LogC4 transfer curve, not the matrix.
        let mut mxf = VideoInfo::basic(4608, 3164, 24.0, 13.125, "ProRes");
        mxf.bit_depth = Some(12);
        mxf.color_space = Some("YUV".into());
        mxf.chroma_subsampling = Some("4:4:4".into());
        mxf.color.matrix = Some("BT.709".into());
        assert_eq!(
            PipeFormat::from_video_info(&mxf),
            PipeFormat {
                format: PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C444), bits: 12 },
                range: ColorRange::Limited,
                space: ColorSpace::Bt709,
            }
        );
    }
}
