// YUV → RGB conversion (or a straight GBR passthrough for RGB sources) + aspect-fit
// quad. Chroma subsampling (4:2:0/4:2:2/4:4:4) is invisible here — it only changes
// the U/V texture dimensions the Rust side binds, not this shader's math.
//
// The quad is generated from the vertex index (no vertex buffer). `quad_scale`
// letterboxes the video inside its egui rect; the area outside the quad is left
// as whatever egui already painted (a dark panel background).

struct Uniforms {
    quad_scale     : vec2<f32>,
    depth_scale    : f32,   // undoes R16Unorm's /65535 down to the source's real bit depth
    // Sample-range normalization, precomputed per source on the CPU (see
    // `range_constants` in compositor.rs) because the correct values depend on the
    // source's bit depth as well as its range — hardcoding 8-bit fractions here
    // silently skewed 10/12-bit sources.
    luma_black     : f32,   // black level to subtract from Y (0.0 for full range)
    luma_gain      : f32,   // scales Y up to 0..1 after luma_black (1.0 for full range)
    chroma_neutral : f32,   // the neutral chroma code, 2^(bits-1) over the peak code
    chroma_gain    : f32,   // scales Cb/Cr to ±0.5 after chroma_neutral (1.0 for full)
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
    var out : VsOut;
    out.pos = vec4<f32>(c * u.quad_scale, 0.0, 1.0);
    // Flip V so texture row 0 maps to the top of the screen.
    out.uv = vec2<f32>(c.x * 0.5 + 0.5, 0.5 - c.y * 0.5);
    return out;
}

@fragment
fn fs_main(in : VsOut) -> @location(0) vec4<f32> {
    // depth_scale undoes R16Unorm's /65535 down to the source's real bit depth, so a
    // sample of either texture format lands as `code / (2^bits - 1)` — the domain the
    // range constants below are computed against.
    let p0 = textureSample(tex_y, samp, in.uv).r * u.depth_scale;
    let p1 = textureSample(tex_u, samp, in.uv).r * u.depth_scale;
    let p2 = textureSample(tex_v, samp, in.uv).r * u.depth_scale;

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
