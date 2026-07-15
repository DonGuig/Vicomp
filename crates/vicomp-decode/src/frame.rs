//! CPU-side decoded frames — the hand-off boundary between decoders and the GPU.
//!
//! Every decoder backend (ffmpeg subprocess today; OS decoders / linked libav*
//! later) produces this same representation, so the renderer never needs to know
//! how a frame was decoded.

use vicomp_core::Seconds;

/// Pixel layout of a decoded frame. v1 standardizes on planar YUV 4:2:0 (8-bit),
/// which every backend can emit and which the renderer converts to RGB on the GPU.
/// More formats (4:2:2, 10-bit, RGBA) will be added as pro-codec support lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Planar Y, U, V; U and V are half-width and half-height (I420 / yuv420p).
    Yuv420p,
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
    /// Tightly-packed planes. For [`PixelFormat::Yuv420p`]: `[Y, U, V]`, with the
    /// stride of each plane given by `strides`.
    pub planes: Vec<Vec<u8>>,
    /// Row stride (bytes) of each corresponding plane in `planes`.
    pub strides: Vec<usize>,
}

impl Frame {
    /// Allocate a tightly-packed (stride == width) YUV420p frame from raw plane data.
    /// Expects `data` to hold Y (w*h) then U (w/2*h/2) then V (w/2*h/2) contiguously,
    /// exactly as `ffmpeg -f rawvideo -pix_fmt yuv420p` emits it.
    pub fn from_yuv420p(pts: Seconds, width: u32, height: u32, data: &[u8]) -> Option<Self> {
        let (w, h) = (width as usize, height as usize);
        let cw: usize = w.div_ceil(2);
        let ch: usize = h.div_ceil(2);
        let y_size = w * h;
        let c_size: usize = cw * ch;
        if data.len() < y_size + 2 * c_size {
            return None;
        }
        let y = data[..y_size].to_vec();
        let u = data[y_size..y_size + c_size].to_vec();
        let v = data[y_size + c_size..y_size + 2 * c_size].to_vec();
        Some(Self {
            pts,
            width,
            height,
            format: PixelFormat::Yuv420p,
            range: ColorRange::default(),
            space: ColorSpace::default(),
            planes: vec![y, u, v],
            strides: vec![w, cw, cw],
        })
    }

    /// Total bytes across all planes (for diagnostics / buffer sizing).
    pub fn byte_size(&self) -> usize {
        self.planes.iter().map(|p| p.len()).sum()
    }
}
