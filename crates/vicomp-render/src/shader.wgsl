// YUV → RGB conversion (or a straight GBR passthrough for RGB sources) + aspect-fit
// quad. Chroma subsampling (4:2:0/4:2:2/4:4:4) is invisible here — it only changes
// the U/V texture dimensions the Rust side binds, not this shader's math.
//
// The quad is generated from the vertex index (no vertex buffer). `quad_scale`
// letterboxes the video inside its egui rect; the area outside the picture is left
// as whatever egui already painted (a dark panel background), except where the
// loupe disc spills over it.

struct Uniforms {
    quad_scale     : vec2<f32>,
    // Cursor loupe: a magnified disc over the picture, the rest left at fit.
    // `loupe_center` is in picture-uv; `loupe_radius` is in uv-Y units and <= 0
    // means the loupe is off. `loupe_aspect` (picture width/height on screen)
    // corrects the distance test so the disc is round on screen — uv runs 0..1 on
    // both axes, but the picture almost never does.
    loupe_center   : vec2<f32>,
    depth_scale    : f32,   // undoes R16Unorm's /65535 down to the source's real bit depth
    // Sample-range normalization, precomputed per source on the CPU (see
    // `range_constants` in compositor.rs) because the correct values depend on the
    // source's bit depth as well as its range — hardcoding 8-bit fractions here
    // silently skewed 10/12-bit sources.
    luma_black     : f32,   // black level to subtract from Y (0.0 for full range)
    luma_gain      : f32,   // scales Y up to 0..1 after luma_black (1.0 for full range)
    chroma_neutral : f32,   // the neutral chroma code, 2^(bits-1) over the peak code
    chroma_gain    : f32,   // scales Cb/Cr to ±0.5 after chroma_neutral (1.0 for full)
    loupe_radius   : f32,
    loupe_zoom     : f32,
    loupe_aspect   : f32,
    yuv_matrix     : u32,   // 0 = BT.601, 1 = BT.709, 2 = BT.2020 non-constant
    is_rgb         : u32,   // 1 = planes are G,B,R (ffmpeg gbrp*) — skip the YUV matrix
};

@group(0) @binding(0) var<uniform> u : Uniforms;

@group(1) @binding(0) var tex_y : texture_2d<f32>;
@group(1) @binding(1) var tex_u : texture_2d<f32>;
@group(1) @binding(2) var tex_v : texture_2d<f32>;
@group(1) @binding(3) var samp  : sampler;

struct VsOut {
    @builtin(position) pos : vec4<f32>,
    @location(0) uv : vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid : u32) -> VsOut {
    // Triangle-strip quad: BL, BR, TL, TR.
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
    );
    let c = corners[vid];
    // While the loupe is up the quad covers the whole viewport, not just the
    // letterboxed picture, so the disc can spill over the letterbox: a quad sized to
    // the picture never produces a fragment there at all. uv is extrapolated to
    // match — still 0..1 across the picture, beyond it over the letterbox — and the
    // fragment shader discards what shouldn't be drawn. With the loupe off the quad
    // stays picture-sized, so the plain path's edges are exactly as before.
    let extent = select(u.quad_scale, vec2<f32>(1.0), u.loupe_radius > 0.0);
    let p = c * extent / u.quad_scale;
    var out : VsOut;
    out.pos = vec4<f32>(c * extent, 0.0, 1.0);
    // Flip V so texture row 0 maps to the top of the screen.
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

// Snap a uv to the centre of the texel containing it. Sampling a linear-filtered
// texture exactly at a texel centre returns that texel unblended, which gives
// nearest-neighbour magnification without binding a second sampler. The loupe is an
// inspection tool, so inside the disc we want to see real pixel structure rather
// than a smooth interpolation of it.
fn snap_to_texel(uv : vec2<f32>, dims : vec2<u32>) -> vec2<f32> {
    let size = vec2<f32>(dims);
    return (floor(uv * size) + vec2<f32>(0.5)) / size;
}

fn on_picture(uv : vec2<f32>) -> bool {
    return all(uv >= vec2<f32>(0.0)) && all(uv <= vec2<f32>(1.0));
}

@fragment
fn fs_main(in : VsOut) -> @location(0) vec4<f32> {
    // Inside the disc, sample a magnified window centred on the cursor; outside, the
    // picture is untouched. Chroma planes are snapped with their own dimensions,
    // which differ from luma under 4:2:0/4:2:2.
    var uv_y = in.uv;
    var uv_c = in.uv;
    if (u.loupe_radius > 0.0) {
        let d = length((in.uv - u.loupe_center) * vec2<f32>(u.loupe_aspect, 1.0));
        if (d <= u.loupe_radius) {
            // Magnification contracts toward the cursor, so `mag` lies between
            // `loupe_center` (on the picture) and `in.uv` — which, now that the quad
            // spans the letterbox, may not be. Where `mag` itself falls off the
            // picture the disc is showing magnified letterbox: discard, so the panel
            // background shows through there just as it does unmagnified, rather
            // than smearing the clamped edge texels across it.
            let mag = u.loupe_center + (in.uv - u.loupe_center) / u.loupe_zoom;
            if (!on_picture(mag)) {
                discard;
            }
            uv_y = snap_to_texel(mag, textureDimensions(tex_y));
            uv_c = snap_to_texel(mag, textureDimensions(tex_u));
        } else if (!on_picture(in.uv)) {
            // Letterbox outside the disc: leave egui's background alone.
            discard;
        }
    }

    // depth_scale undoes R16Unorm's /65535 down to the source's real bit depth, so a
    // sample of either texture format lands as `code / (2^bits - 1)` — the domain the
    // range constants below are computed against.
    let p0 = textureSample(tex_y, samp, uv_y).r * u.depth_scale;
    let p1 = textureSample(tex_u, samp, uv_c).r * u.depth_scale;
    let p2 = textureSample(tex_v, samp, uv_c).r * u.depth_scale;

    if (u.is_rgb == 1u) {
        // ffmpeg's gbrp* plane order is G, B, R (planes 0/1/2), and full-range —
        // no YUV matrix needed.
        return vec4<f32>(clamp(vec3<f32>(p2, p0, p1), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }

    // Both ranges take the same shape, differing only in the constants, so there is
    // no branch here. Note chroma is centred on `chroma_neutral`, NOT on 0.5: the
    // neutral code is exactly 2^(bits-1), which is 128/255 at 8 bits — subtracting a
    // flat 0.5 left half a code value of chroma on every neutral pixel, tinting
    // greys and blacks magenta.
    let y = (p0 - u.luma_black) * u.luma_gain;
    let cb = (p1 - u.chroma_neutral) * u.chroma_gain;
    let cr = (p2 - u.chroma_neutral) * u.chroma_gain;

    // Coefficients are the standard inverses of each spec's luma weights (Kr, Kb):
    // BT.601 (0.299, 0.114), BT.709 (0.2126, 0.0722), BT.2020 (0.2627, 0.0593).
    var rgb : vec3<f32>;
    if (u.yuv_matrix == 2u) {
        // BT.2020 non-constant luminance. Matrix only — Vicomp does not convert
        // BT.2020's wider primaries or its PQ/HLG transfer, so HDR material still
        // won't look right; this just stops it also using the wrong matrix.
        rgb = vec3<f32>(
            y + 1.4746 * cr,
            y - 0.16455 * cb - 0.57135 * cr,
            y + 1.8814 * cb,
        );
    } else if (u.yuv_matrix == 1u) {
        rgb = vec3<f32>(
            y + 1.5748 * cr,
            y - 0.1873 * cb - 0.4681 * cr,
            y + 1.8556 * cb,
        );
    } else {
        rgb = vec3<f32>(
            y + 1.402 * cr,
            y - 0.344136 * cb - 0.714136 * cr,
            y + 1.772 * cb,
        );
    }

    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
