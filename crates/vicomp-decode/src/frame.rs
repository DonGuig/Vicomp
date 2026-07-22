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

/// Color primaries / matrix, selecting the YUV→RGB coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    /// SD (BT.601).
    Bt601,
    /// HD (BT.709) — the common default for modern content.
    #[default]
    Bt709,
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
}
