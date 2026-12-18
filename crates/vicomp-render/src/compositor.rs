//! wgpu compositor: uploads decoded YUV frames as textures, converts them to RGB
//! in a shader, and paints them into egui via a paint callback.

use std::sync::Arc;

use vicomp_decode::{ColorRange, ColorSpace, Frame, PixelFormat, PixelLayout};

/// Where this pane's loupe disc sits, in that pane's picture-uv space. `radius <= 0`
/// (the default) means no loupe — every field is ignored by the shader.
///
/// Placement is per-pane rather than global because side-by-side panes are separate
/// rects: the *same* normalized `center` in both is exactly what makes them show the
/// same detail of each source.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LoupeView {
    /// Cursor position in picture-uv (0..1 across the letterboxed picture).
    pub center: [f32; 2],
    /// Disc radius in uv-Y units. Zero or negative disables the loupe.
    pub radius: f32,
    /// Magnification inside the disc.
    pub zoom: f32,
    /// Picture width/height as drawn, so the disc is round on screen rather than
    /// stretched into an ellipse by the uv space's own aspect.
    pub aspect: f32,
}

/// Uniform block matching `Uniforms` in `shader.wgsl` (std140-compatible, 64 bytes —
/// std140 rounds struct size up to a multiple of 16). Both `vec2`s sit at 8-byte
/// aligned offsets (0 and 8), which std140 requires.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    quad_scale: [f32; 2],
    loupe_center: [f32; 2],
    /// Multiplies each plane's normalized sample so 8/10/12-bit sources land in the
    /// same `code / (2^bits - 1)` domain the range constants below assume: `1.0`
    /// for `R8Unorm` planes (already /255), `65535.0 / (2^bits - 1)` for `R16Unorm`
    /// planes (raw value is right-justified in the 16-bit word, so `R16Unorm`'s
    /// implicit /65535 needs undoing up to the source's real bit depth).
    depth_scale: f32,
    /// Sample-range normalization — see [`range_constants`], which computes all four
    /// from the source's bit depth *and* range. They are precomputed here rather than
    /// written as literals in the shader because the correct values differ per depth.
    luma_black: f32,
    luma_gain: f32,
    chroma_neutral: f32,
    chroma_gain: f32,
    loupe_radius: f32,
    loupe_zoom: f32,
    loupe_aspect: f32,
    /// Which YUV→RGB matrix the shader should use: 0 = BT.601, 1 = BT.709,
    /// 2 = BT.2020. Derived from [`ColorSpace`] by an exhaustive match in
    /// [`Uniforms::new`], so a new variant is a compile error rather than a silent
    /// mis-render.
    yuv_matrix: u32,
    /// 1 = planes are G,B,R (ffmpeg `gbrp*`) — shader skips the YUV matrix.
    is_rgb: u32,
    _pad: [u32; 2],
}

/// GPU textures, bind group, and uniforms for one source, sized to that source's
/// frame. Uniforms are per-slot: every pane's `prepare` runs before any `paint`,
/// so a shared uniform buffer would be clobbered by whichever pane wrote last.
struct VideoSlot {
    width: u32,
    height: u32,
    /// Plane layout/bit-depth of the resident textures — a change here (not just a
    /// size change) forces reallocation, since it picks the texture format.
    format: PixelFormat,
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    /// Color interpretation of the resident frame, captured at upload. Kept as the
    /// source's own range/matrix rather than as finished uniform values, since the
    /// range constants also depend on `format.bits`.
    full_range: bool,
    space: ColorSpace,
    last_pts: Option<f64>,
}

/// Long-lived GPU resources, stored in egui's `CallbackResources` type map.
pub struct CompositorResources {
    pipeline: wgpu::RenderPipeline,
    uniform_bgl: wgpu::BindGroupLayout,
    tex_bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    slots: Vec<Option<VideoSlot>>,
}

impl CompositorResources {
    /// Build the pipeline and shared resources. Call once at app startup and insert
    /// the result into `render_state.renderer.write().callback_resources`.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vicomp-yuv-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });

        let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vicomp-uniform-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let tex_entry = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let tex_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vicomp-tex-bgl"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vicomp-pipeline-layout"),
            bind_group_layouts: &[Some(&uniform_bgl), Some(&tex_bgl)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vicomp-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("vicomp-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            pipeline,
            uniform_bgl,
            tex_bgl,
            sampler,
            slots: Vec::new(),
        }
    }

    fn ensure_slot(&mut self, device: &wgpu::Device, slot: usize, width: u32, height: u32, format: PixelFormat) {
        if self.slots.len() <= slot {
            self.slots.resize_with(slot + 1, || None);
        }
        let needs_new = match &self.slots[slot] {
            // A format change (not just a size change) picks a different texture
            // format (R8Unorm vs R16Unorm) and plane geometry, so it also forces
            // reallocation.
            Some(s) => s.width != width || s.height != height || s.format != format,
            None => true,
        };
        if needs_new {
            self.slots[slot] = Some(VideoSlot::new(
                device,
                &self.uniform_bgl,
                &self.tex_bgl,
                &self.sampler,
                width,
                height,
                format,
            ));
        }
    }

    /// Upload a frame's planes into `slot`, (re)allocating textures on size or
    /// format change. Skips the copy if the same pts is already resident.
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, slot: usize, frame: &Frame) {
        self.ensure_slot(device, slot, frame.width, frame.height, frame.format);
        let s = self.slots[slot].as_mut().expect("slot ensured above");
        if s.last_pts == Some(frame.pts) {
            return;
        }
        let dims = frame.format.plane_dims(frame.width, frame.height);
        write_plane(queue, &s.y, &frame.planes[0], frame.strides[0], dims[0].0, dims[0].1);
        write_plane(queue, &s.u, &frame.planes[1], frame.strides[1], dims[1].0, dims[1].1);
        write_plane(queue, &s.v, &frame.planes[2], frame.strides[2], dims[2].0, dims[2].1);
        s.full_range = matches!(frame.range, ColorRange::Full);
        s.space = frame.space;
        s.last_pts = Some(frame.pts);
    }
}

impl Uniforms {
    /// Build the full uniform block for one source. Everything except `quad_scale`
    /// follows from the source's own pixel format and colour interpretation, so
    /// routing all construction through here keeps the render path and the tests
    /// deriving the colour constants identically.
    fn new(
        quad_scale: [f32; 2],
        format: PixelFormat,
        full_range: bool,
        space: ColorSpace,
        loupe: LoupeView,
    ) -> Self {
        let (luma_black, luma_gain, chroma_neutral, chroma_gain) =
            range_constants(format.bits, full_range);
        // Exhaustive on purpose: adding a `ColorSpace` variant must not silently fall
        // through to some other matrix (a `matches!(.., Bt709)` here once meant a new
        // variant would have rendered as BT.601).
        let yuv_matrix = match space {
            ColorSpace::Bt601 => 0,
            ColorSpace::Bt709 => 1,
            ColorSpace::Bt2020 => 2,
        };
        Self {
            quad_scale,
            loupe_center: loupe.center,
            loupe_radius: loupe.radius,
            loupe_zoom: loupe.zoom,
            loupe_aspect: loupe.aspect,
            depth_scale: depth_scale(format.bits),
            luma_black,
            luma_gain,
            chroma_neutral,
            chroma_gain,
            yuv_matrix,
            is_rgb: matches!(format.layout, PixelLayout::Gbr) as u32,
            _pad: [0; 2],
        }
    }
}

/// Sample-range normalization constants as `(luma_black, luma_gain, chroma_neutral,
/// chroma_gain)`, for samples already normalized to `code / (2^bits - 1)`.
///
/// These are derived rather than hardcoded because the familiar 8-bit fractions do
/// **not** carry to other depths: the limited-range endpoints scale as `16 << (bits-8)`
/// while the peak code is `2^bits - 1`, and that `- 1` makes the ratios diverge (the
/// 8-bit `255/219` gain is 0.29% off at 10-bit and 0.37% off at 12-bit).
///
/// `chroma_neutral` is the subtle one. Neutral chroma is the code `2^(bits-1)` — 128
/// at 8-bit, i.e. `128/255 = 0.501961`, *not* `0.5`. Centring on a flat `0.5` leaves
/// half a code value of chroma on every neutral pixel, which the BT.709 matrix turns
/// into roughly +1 on R and B: pure black rendered as `RGB(1, 0, 1)` and mid-grey as
/// `(129, 128, 129)`. Both ranges share the same neutral; only the gain differs.
///
/// Reference: ITU-T H.273 — narrow range is `219·2^(bits-8)·E + 16·2^(bits-8)` for
/// luma and `224·2^(bits-8)·E + 2^(bits-1)` for chroma; full range is `(2^bits - 1)·E`
/// for luma and `(2^bits - 1)·E + 2^(bits-1)` for chroma.
fn range_constants(bits: u8, full_range: bool) -> (f32, f32, f32, f32) {
    let bits = bits.clamp(8, 16) as u32;
    let peak = ((1u32 << bits) - 1) as f32;
    let neutral = (1u32 << (bits - 1)) as f32 / peak;
    if full_range {
        // Full range already spans 0..peak, so only the chroma centring applies.
        (0.0, 1.0, neutral, 1.0)
    } else {
        let step = (1u32 << (bits - 8)) as f32;
        (16.0 * step / peak, peak / (219.0 * step), neutral, peak / (224.0 * step))
    }
}

/// Scale that undoes `R16Unorm`'s implicit `/65535` normalization down to the
/// source's real bit depth, so an `R16Unorm` sample and an `R8Unorm` sample (which
/// is already /255) land in the same 0..1 domain before the shader's range/matrix
/// math runs. Raw 10/12-bit samples from ffmpeg (`*p10le`/`*p12le`/`gbrp*le`) are
/// right-justified in the 16-bit word, i.e. in `0..2^bits-1`, not left-shifted.
fn depth_scale(bits: u8) -> f32 {
    if bits <= 8 {
        1.0
    } else {
        65535.0 / ((1u32 << bits) - 1) as f32
    }
}

impl VideoSlot {
    fn new(
        device: &wgpu::Device,
        uniform_bgl: &wgpu::BindGroupLayout,
        tex_bgl: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Self {
        let dims = format.plane_dims(width, height);
        let tex_format =
            if format.bits <= 8 { wgpu::TextureFormat::R8Unorm } else { wgpu::TextureFormat::R16Unorm };
        let make = |w: u32, h: u32, label: &str| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: tex_format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = make(dims[0].0, dims[0].1, "vicomp-y");
        let u = make(dims[1].0, dims[1].1, "vicomp-u");
        let v = make(dims[2].0, dims[2].1, "vicomp-v");
        let view = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vicomp-tex-bg"),
            layout: tex_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view(&y)) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&view(&u)) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&view(&v)) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(sampler) },
            ],
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vicomp-uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vicomp-uniform-bg"),
            layout: uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });
        Self {
            width,
            height,
            format,
            y,
            u,
            v,
            bind_group,
            uniform_buffer,
            uniform_bind_group,
            full_range: false,
            space: ColorSpace::Bt709,
            last_pts: None,
        }
    }
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    stride: usize,
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride as u32),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
}

/// egui paint callback that draws one source slot for a single frame.
pub struct VideoCallback {
    slot: usize,
    upload: Option<Arc<Frame>>,
    quad_scale: [f32; 2],
    loupe: LoupeView,
}

impl VideoCallback {
    /// Build a callback for `slot`. Pass `upload = Some(frame)` when the on-screen
    /// frame changed (triggering a texture upload), or `None` to repaint the
    /// resident frame. `quad_scale` letterboxes the video within its rect, and
    /// `loupe` places this pane's magnifier ([`LoupeView::default`] for none).
    pub fn new(
        slot: usize,
        upload: Option<Arc<Frame>>,
        quad_scale: [f32; 2],
        loupe: LoupeView,
    ) -> Self {
        Self { slot, upload, quad_scale, loupe }
    }
}

impl egui_wgpu::CallbackTrait for VideoCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(res) = resources.get_mut::<CompositorResources>() {
            if let Some(frame) = &self.upload {
                res.upload(device, queue, self.slot, frame);
            }
            if let Some(Some(slot)) = res.slots.get(self.slot) {
                let uniforms = Uniforms::new(
                    self.quad_scale,
                    slot.format,
                    slot.full_range,
                    slot.space,
                    self.loupe,
                );
                queue.write_buffer(&slot.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
            }
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = resources.get::<CompositorResources>() else { return };
        let Some(Some(slot)) = res.slots.get(self.slot) else { return };
        render_pass.set_pipeline(&res.pipeline);
        render_pass.set_bind_group(0, &slot.uniform_bind_group, &[]);
        render_pass.set_bind_group(1, &slot.bind_group, &[]);
        render_pass.draw(0..4, 0..1);
    }
}

/// Letterbox scale (fraction of the rect the video fills on each axis) that fits a
/// `video_aspect` picture inside a `rect_aspect` rect without distortion.
pub fn fit_quad_scale(rect_aspect: f32, video_aspect: f32) -> [f32; 2] {
    if rect_aspect <= 0.0 || video_aspect <= 0.0 {
        return [1.0, 1.0];
    }
    if video_aspect > rect_aspect {
        // Video is wider than the rect → fill width, shrink height.
        [1.0, rect_aspect / video_aspect]
    } else {
        [video_aspect / rect_aspect, 1.0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use vicomp_decode::{ChromaSubsampling, Decoder};

    /// Guards every GPU test below so at most one runs at a time. Some
    /// environments — observed on a Parallels-virtualized Windows VM — crash the
    /// whole test *process* with an access violation if multiple wgpu
    /// adapters/devices are created concurrently from `cargo test`'s default
    /// parallel test threads, instead of failing any individual test cleanly.
    /// Poison-tolerant (`test_device` recovers via `unwrap_or_else`): there's no
    /// actual shared state to protect here, just mutual exclusion of GPU work, so
    /// one test panicking while holding this shouldn't cascade into spurious
    /// failures for every GPU test that runs after it.
    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Acquires a wgpu adapter/device for the headless GPU tests below, skipping
    /// cleanly (`None`) when no adapter is available, or when `require_16bit` is set
    /// and the adapter lacks `TEXTURE_FORMAT_16BIT_NORM` (needed by any test that
    /// uploads a 10/12-bit `R16Unorm` plane). Also returns the `GPU_TEST_LOCK` guard
    /// — callers must hold it for their *entire* test body, not just this setup
    /// call, so no two GPU tests' device usage ever overlaps in time.
    fn test_device(require_16bit: bool) -> Option<(MutexGuard<'static, ()>, wgpu::Device, wgpu::Queue)> {
        let guard = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let instance = wgpu::Instance::default();
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            eprintln!("no wgpu adapter — skipping");
            return None;
        };
        let mut desc = wgpu::DeviceDescriptor::default();
        if require_16bit {
            if !adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) {
                eprintln!("adapter lacks TEXTURE_FORMAT_16BIT_NORM — skipping");
                return None;
            }
            desc.required_features = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
        }
        let (device, queue) = pollster::block_on(adapter.request_device(&desc)).expect("request_device");
        Some((guard, device, queue))
    }

    /// Renders `frame` (uploaded into slot 0) with the given `uniforms` onto an
    /// `Rgba8Unorm` `width`×`height` offscreen target, and returns the RGBA bytes at
    /// the center pixel. Used by the shader-branch tests below, which only need
    /// coarse 8-bit structural comparisons — unlike `r16_texture_preserves_sub_8bit_precision`,
    /// which needs the higher-precision `Rgba16Float` readback to see its much finer
    /// difference.
    fn render_center_rgba8(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        res: &mut CompositorResources,
        frame: &Frame,
        uniforms: Uniforms,
        width: u32,
        height: u32,
    ) -> [u8; 4] {
        render_pixel_rgba8(device, queue, res, frame, uniforms, width, height, (width / 2, height / 2))
    }

    /// [`render_center_rgba8`], reading back the pixel at `at` (x, y) instead.
    #[allow(clippy::too_many_arguments)]
    fn render_pixel_rgba8(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        res: &mut CompositorResources,
        frame: &Frame,
        uniforms: Uniforms,
        width: u32,
        height: u32,
        at: (u32, u32),
    ) -> [u8; 4] {
        res.upload(device, queue, 0, frame);
        queue.write_buffer(&res.slots[0].as_ref().unwrap().uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

        let bytes_per_row = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("shader-test-target"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shader-test-readback"),
            size: (bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("shader-test-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&res.pipeline);
            let slot = res.slots[0].as_ref().unwrap();
            rp.set_bind_group(0, &slot.uniform_bind_group, &[]);
            rp.set_bind_group(1, &slot.bind_group, &[]);
            rp.draw(0..4, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &target, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bytes_per_row), rows_per_image: Some(height) },
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        queue.submit(std::iter::once(encoder.finish()));

        readback.slice(..).map_async(wgpu::MapMode::Read, |r| r.expect("map"));
        device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");

        let data = readback.slice(..).get_mapped_range();
        let (px, py) = (at.0 as usize, at.1 as usize);
        let idx = py * bytes_per_row as usize + px * 4;
        [data[idx], data[idx + 1], data[idx + 2], data[idx + 3]]
    }

    #[test]
    fn fit_scale_letterboxes_correctly() {
        // 16:9 video in a square rect → full width, 9/16 height.
        let s = fit_quad_scale(1.0, 16.0 / 9.0);
        assert!((s[0] - 1.0).abs() < 1e-6);
        assert!((s[1] - 9.0 / 16.0).abs() < 1e-6);
        // Square video in a 16:9 rect → pillarbox.
        let s = fit_quad_scale(16.0 / 9.0, 1.0);
        assert!((s[1] - 1.0).abs() < 1e-6);
        assert!((s[0] - 9.0 / 16.0).abs() < 1e-6);
    }

    /// End-to-end GPU proof: compile the shader, upload a synthetic YUV frame,
    /// draw it to an offscreen RGBA target, read the pixels back, and confirm the
    /// converted image is non-trivial (not the black clear color). Skips cleanly
    /// where no GPU adapter is available.
    #[test]
    fn headless_yuv_render_produces_image() {
        const W: u32 = 64; // 64*4 = 256-byte rows → satisfies copy alignment.
        const H: u32 = 48;

        let Some((_guard, device, queue)) = test_device(false) else { return };

        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut res = CompositorResources::new(&device, format);

        let mut dec = vicomp_decode::SyntheticDecoder::new(W, H, 25.0, 1.0);
        let frame = dec.frame_at(0.0).unwrap().unwrap();
        res.upload(&device, &queue, 0, &frame);

        let uniforms = Uniforms::new([1.0, 1.0], PixelFormat::default(), false, ColorSpace::Bt709, LoupeView::default());
        queue.write_buffer(
            &res.slots[0].as_ref().unwrap().uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );

        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test-target"),
            size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());

        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test-readback"),
            size: (256 * H) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rp.set_pipeline(&res.pipeline);
            let slot = res.slots[0].as_ref().unwrap();
            rp.set_bind_group(0, &slot.uniform_bind_group, &[]);
            rp.set_bind_group(1, &slot.bind_group, &[]);
            rp.draw(0..4, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(H),
                },
            },
            wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        );
        queue.submit(std::iter::once(encoder.finish()));

        readback.slice(..).map_async(wgpu::MapMode::Read, |r| r.expect("map"));
        device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");

        let data = readback.slice(..).get_mapped_range();
        let mut max_val = 0u8;
        let mut min_val = 255u8;
        let mut sum: u64 = 0;
        for row in 0..H as usize {
            for col in 0..W as usize {
                let r = data[row * 256 + col * 4]; // red channel
                max_val = max_val.max(r);
                min_val = min_val.min(r);
                sum += r as u64;
            }
        }
        let mean = sum / (W * H) as u64;
        eprintln!("headless render: min={min_val} max={max_val} mean={mean}");

        // A real converted image has bright pixels and varies across the frame.
        assert!(max_val > 30, "image too dark — draw likely failed (max={max_val})");
        assert!(max_val != min_val, "image is flat — no gradient rendered");
    }

    /// Proves 10/12-bit precision genuinely survives the whole
    /// decode → `R16Unorm` texture → shader pipeline, rather than being silently
    /// truncated somewhere along the way (e.g. an accidental `R8Unorm` texture, or a
    /// `depth_scale` bug). Two synthetic 12-bit frames whose Y plane differs *only*
    /// in the low 4 bits — the same value when truncated to the top 8 bits, so an
    /// 8-bit pipeline would render them identically — are rendered and must come out
    /// measurably different.
    ///
    /// Reads back through an `Rgba16Float` target rather than the usual
    /// `Rgba8Unorm`: the largest possible low-4-bit gap (15/4095) is *smaller* than
    /// one `Rgba8Unorm` output step (4095/255 ≈ 16), so an 8-bit readback target
    /// could crush the very difference this test exists to detect, independent of
    /// whether the pipeline actually preserved it. (`Rgba16Unorm` would be a more
    /// direct match for the source's own normalization, but isn't a renderable
    /// color-attachment format on this backend; `Rgba16Float` is renderable with no
    /// extra feature request and has more than enough precision here. Shader output
    /// is always clamped to `>= 0`, so comparing the two frames' raw half-float bit
    /// patterns directly — without decoding them — is valid: IEEE-754 bit-pattern
    /// ordering matches value ordering for non-negative floats.)
    ///
    /// Skips cleanly where no adapter is available (matches the test above) or where
    /// the adapter lacks `TEXTURE_FORMAT_16BIT_NORM`, needed for the source frames'
    /// `R16Unorm` YUV planes.
    #[test]
    fn r16_texture_preserves_sub_8bit_precision() {
        const W: u32 = 64;
        const H: u32 = 48;

        let Some((_guard, device, queue)) = test_device(true) else { return };

        let target_format = wgpu::TextureFormat::Rgba16Float;
        let mut res = CompositorResources::new(&device, target_format);

        let fmt = PixelFormat { layout: PixelLayout::Yuv(ChromaSubsampling::C420), bits: 12 };
        let make_frame = |pts: f64, y_val: u16| -> Frame {
            let dims = fmt.plane_dims(W, H);
            let planes: Vec<Vec<u8>> = dims
                .iter()
                .enumerate()
                .map(|(i, &(pw, ph))| {
                    let val: u16 = if i == 0 { y_val } else { 2048 }; // neutral chroma (mid-gray)
                    (0..pw as usize * ph as usize).flat_map(|_| val.to_le_bytes()).collect()
                })
                .collect();
            let strides = dims.map(|(w, _)| w as usize * 2).to_vec();
            Frame { pts, width: W, height: H, format: fmt, range: ColorRange::Full, space: ColorSpace::Bt709, planes, strides }
        };

        // Same top 8 bits (2048 >> 4 == 2063 >> 4 == 128) — only the low 4 bits differ.
        let lo = make_frame(0.0, 2048);
        let hi = make_frame(1.0, 2063);

        // Renders `frame` and returns the red channel at the center pixel — the
        // whole frame is flat, so any interior pixel is representative.
        let render_center_red16 = |res: &mut CompositorResources, frame: &Frame| -> u16 {
            res.upload(&device, &queue, 0, frame);
            let uniforms = Uniforms::new([1.0, 1.0], frame.format, true, ColorSpace::Bt709, LoupeView::default());
            queue.write_buffer(
                &res.slots[0].as_ref().unwrap().uniform_buffer,
                0,
                bytemuck::bytes_of(&uniforms),
            );

            let bytes_per_row = W as usize * 8; // Rgba16Float: 4 channels * 2 bytes.
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("precision-test-target"),
                size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: target_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&Default::default());
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("precision-test-readback"),
                size: (bytes_per_row * H as usize) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });

            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("precision-test-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rp.set_pipeline(&res.pipeline);
                let slot = res.slots[0].as_ref().unwrap();
                rp.set_bind_group(0, &slot.uniform_bind_group, &[]);
                rp.set_bind_group(1, &slot.bind_group, &[]);
                rp.draw(0..4, 0..1);
            }
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row as u32),
                        rows_per_image: Some(H),
                    },
                },
                wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            );
            queue.submit(std::iter::once(encoder.finish()));

            readback.slice(..).map_async(wgpu::MapMode::Read, |r| r.expect("map"));
            device.poll(wgpu::PollType::wait_indefinitely()).expect("poll");

            let data = readback.slice(..).get_mapped_range();
            let (cx, cy) = (W as usize / 2, H as usize / 2);
            let idx = cy * bytes_per_row + cx * 8;
            // Raw f16 bit pattern, deliberately not decoded — see the doc comment
            // above on why comparing bit patterns directly is valid here.
            u16::from_le_bytes([data[idx], data[idx + 1]])
        };

        let red_lo = render_center_red16(&mut res, &lo);
        let red_hi = render_center_red16(&mut res, &hi);
        eprintln!("12-bit precision test: red_lo bits={red_lo:#06x} red_hi bits={red_hi:#06x}");
        assert_ne!(
            red_lo, red_hi,
            "12-bit low-order bits were lost somewhere in decode/upload/shader — a value \
             differing only in the bottom 4 bits rendered identically"
        );
    }

    /// Builds a flat, single-pts `Frame` at 64×48 with one raw byte value per plane
    /// (`plane_vals[i]` fills `planes[i]` entirely) — shared by the two shader-branch
    /// tests below, which only care about coarse per-plane values, not real content.
    fn flat_frame(format: PixelFormat, plane_vals: [u8; 3]) -> Frame {
        const W: u32 = 64;
        const H: u32 = 48;
        let dims = format.plane_dims(W, H);
        let planes: Vec<Vec<u8>> =
            dims.iter().zip(plane_vals).map(|(&(w, h), v)| vec![v; w as usize * h as usize]).collect();
        let strides = dims.map(|(w, _)| w as usize).to_vec();
        Frame { pts: 0.0, width: W, height: H, format, range: ColorRange::Full, space: ColorSpace::Bt709, planes, strides }
    }

    /// Pins the sample-range constants against the ITU-T H.273 definitions at every
    /// depth we decode. The 8-bit limited values are the familiar ones; the 10/12-bit
    /// ones deliberately differ from them, which is the whole point of deriving them.
    #[test]
    fn range_constants_match_the_spec_at_every_depth() {
        // (bits, full_range) -> (luma_black, luma_gain, chroma_neutral, chroma_gain)
        for (bits, full) in [(8u8, false), (10, false), (12, false), (8, true), (10, true), (12, true)] {
            let (black, gain, neutral, cgain) = range_constants(bits, full);
            let peak = ((1u32 << bits) - 1) as f32;
            let step = (1u32 << (bits - 8)) as f32;
            let want_neutral = (1u32 << (bits - 1)) as f32 / peak;

            assert!((neutral - want_neutral).abs() < 1e-6, "{bits}-bit neutral");
            // Neutral is never a flat 0.5 — that is the bug this guards against.
            assert!(neutral > 0.5, "{bits}-bit neutral must sit above 0.5, got {neutral}");

            if full {
                assert_eq!((black, gain, cgain), (0.0, 1.0, 1.0), "{bits}-bit full range");
            } else {
                assert!((black - 16.0 * step / peak).abs() < 1e-6, "{bits}-bit black");
                assert!((gain - peak / (219.0 * step)).abs() < 1e-6, "{bits}-bit luma gain");
                assert!((cgain - peak / (224.0 * step)).abs() < 1e-6, "{bits}-bit chroma gain");
            }
        }

        // The 8-bit limited constants are exactly the classic fractions...
        let (black, gain, neutral, cgain) = range_constants(8, false);
        assert!((black - 16.0 / 255.0).abs() < 1e-6);
        assert!((gain - 255.0 / 219.0).abs() < 1e-6);
        assert!((cgain - 255.0 / 224.0).abs() < 1e-6);
        assert!((neutral - 128.0 / 255.0).abs() < 1e-6);

        // ...and 10/12-bit are measurably *not* those, which is why reusing the 8-bit
        // literals in the shader skewed deeper sources (~0.29% / ~0.37% on the gain).
        for (bits, want_err) in [(10u8, 0.0029f32), (12, 0.0037)] {
            let (_, gain, _, _) = range_constants(bits, false);
            let err = ((255.0 / 219.0) - gain).abs() / gain;
            assert!((err - want_err).abs() < 0.0005, "{bits}-bit gain drift was {err}");
        }
    }

    /// Neutral chroma (`Cb == Cr == 2^(bits-1)`) must render as a true grey — equal R,
    /// G and B. Regression test for centring chroma on a flat `0.5` instead of the
    /// real neutral code, which left half a code value of chroma on every pixel and
    /// tinted greys and blacks magenta: pure black came out `RGB(1, 0, 1)` and
    /// mid-grey `(129, 128, 129)`.
    #[test]
    fn neutral_chroma_renders_neutral_grey() {
        let Some((_guard, device, queue)) = test_device(false) else { return };
        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let fmt = PixelFormat::default();

        // (label, Y code, full_range, expected grey level)
        let cases = [
            ("limited black", 16u8, false, 0u8),
            ("limited white", 235, false, 255),
            ("limited mid-grey", 126, false, 128),
            ("full black", 0, true, 0),
            ("full white", 255, true, 255),
            ("full mid-grey", 128, true, 128),
        ];
        for (label, luma, full, want) in cases {
            let mut frame = flat_frame(fmt, [luma, 128, 128]);
            // Distinct pts so `upload` never short-circuits on the resident frame.
            frame.pts = luma as f64 + if full { 0.5 } else { 0.0 };
            let px = render_center_rgba8(
                &device,
                &queue,
                &mut res,
                &frame,
                Uniforms::new([1.0, 1.0], fmt, full, ColorSpace::Bt709, LoupeView::default()),
                64,
                48,
            );
            eprintln!("{label}: Y={luma} full={full} -> {:?}", &px[..3]);
            assert_eq!(px[0], px[1], "{label}: R != G — chroma is not neutral");
            assert_eq!(px[1], px[2], "{label}: G != B — chroma is not neutral");
            // Rounding through an 8-bit target leaves at most a code of slack.
            assert!(
                (px[0] as i32 - want as i32).abs() <= 1,
                "{label}: expected ~{want}, got {}",
                px[0]
            );
        }
    }

    /// Proves the shader's `is_rgb == 1u` (GBR/RGB) branch is actually reachable and
    /// maps ffmpeg's G,B,R plane order (planes 0/1/2 — see [`PixelLayout::Gbr`]'s doc
    /// comment) onto output R,G,B correctly. This path had no test coverage at all
    /// before: distinct values per plane prove both "the branch executes" (output
    /// isn't the placeholder black clear color) and "the mapping is right" (each
    /// output channel matches its *own* source plane, not some other one — a swapped
    /// mapping would still pass a weaker "isn't black" check).
    #[test]
    fn gbr_layout_maps_planes_to_rgb_correctly() {
        let Some((_guard, device, queue)) = test_device(false) else { return };
        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);

        let fmt = PixelFormat { layout: PixelLayout::Gbr, bits: 8 };
        let frame = flat_frame(fmt, [200, 50, 100]); // G=200, B=50, R=100

        let uniforms = Uniforms::new([1.0, 1.0], fmt, true, ColorSpace::Bt709, LoupeView::default());
        let rgba = render_center_rgba8(&device, &queue, &mut res, &frame, uniforms, 64, 48);
        eprintln!("GBR mapping test: rgba={rgba:?}");

        // +-2 tolerance for 8-bit rounding through sampling/blend.
        let close = |a: u8, b: u8| (a as i16 - b as i16).abs() <= 2;
        assert!(close(rgba[0], 100), "R channel should come from the R plane (100), got {}", rgba[0]);
        assert!(close(rgba[1], 200), "G channel should come from the G plane (200), got {}", rgba[1]);
        assert!(close(rgba[2], 50), "B channel should come from the B plane (50), got {}", rgba[2]);
    }

    /// A frame whose luma ramps left→right, so the rendered centre pixel reveals
    /// *which* part of the picture was sampled — flat frames cannot show that.
    fn ramp_frame() -> Frame {
        const W: u32 = 64;
        const H: u32 = 48;
        let fmt = PixelFormat::default(); // 8-bit yuv420p
        let dims = fmt.plane_dims(W, H);
        let y: Vec<u8> = (0..H).flat_map(|_| (0..W).map(|x| (x * 4) as u8)).collect();
        let chroma = vec![128u8; (dims[1].0 * dims[1].1) as usize];
        Frame {
            pts: 0.0,
            width: W,
            height: H,
            format: fmt,
            range: ColorRange::Full,
            space: ColorSpace::Bt709,
            planes: vec![y, chroma.clone(), chroma],
            strides: vec![W as usize, dims[1].0 as usize, dims[1].0 as usize],
        }
    }

    /// The loupe must magnify *inside* its disc, leave everything outside untouched,
    /// and keep the point under the cursor exactly where it is. All three are read
    /// off the rendered centre pixel of a horizontal luma ramp: the brightness there
    /// says which column was sampled.
    #[test]
    fn loupe_magnifies_only_inside_its_disc() {
        let Some((_guard, device, queue)) = test_device(false) else { return };
        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let fmt = PixelFormat::default();
        let frame = ramp_frame();

        // 64x48 picture, so the aspect correction makes a horizontal uv offset of
        // 0.25 read as a distance of 0.25 * (64/48) = 0.333 from the disc's centre.
        let aspect = 64.0 / 48.0;
        let render = |res: &mut CompositorResources, loupe: LoupeView| {
            render_center_rgba8(
                &device,
                &queue,
                res,
                &frame,
                Uniforms::new([1.0, 1.0], fmt, true, ColorSpace::Bt709, loupe),
                64,
                48,
            )[0]
        };

        let plain = render(&mut res, LoupeView::default());

        // Disc centred left of the picture centre, wide enough (0.5 > 0.333) to cover
        // the centre pixel: that pixel now samples near uv 0.25 instead of 0.5, so it
        // must come out darker along the ramp.
        let off_centre =
            LoupeView { center: [0.25, 0.5], radius: 0.5, zoom: 8.0, aspect };
        let magnified = render(&mut res, off_centre);
        assert!(
            magnified < plain,
            "inside the disc the centre pixel should sample nearer uv 0.25 (darker); \
             got {magnified} vs {plain} unmagnified"
        );

        // Same disc, but too small (0.2 < 0.333) to reach the centre pixel — which
        // must therefore render exactly as it did with no loupe at all.
        let too_small = LoupeView { radius: 0.2, ..off_centre };
        assert_eq!(
            render(&mut res, too_small),
            plain,
            "outside the disc the picture must be untouched"
        );

        // The point under the cursor is the fixed point of the magnification, so a
        // disc centred on the picture centre leaves the centre pixel alone however
        // hard it zooms.
        for zoom in [2.0, 8.0, 32.0] {
            let centred = LoupeView { center: [0.5, 0.5], radius: 0.5, zoom, aspect };
            assert_eq!(
                render(&mut res, centred),
                plain,
                "at {zoom}x the point under the cursor moved"
            );
        }
    }

    /// The magnified disc must spill over the letterbox like the rim egui strokes
    /// around it, rather than being cut off at the picture's edge — while the
    /// letterbox outside the disc, and any part of the disc that magnifies letterbox
    /// rather than picture, stays whatever was already there (the black clear here).
    #[test]
    fn loupe_spills_over_the_letterbox() {
        let Some((_guard, device, queue)) = test_device(false) else { return };
        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let fmt = PixelFormat::default();
        let frame = ramp_frame();

        // The 64x48 picture letterboxed into a 64x96 target: it fills rows 24..72,
        // leaving 24 rows of letterbox above and below. uv-Y units are 48px here.
        let aspect = 64.0 / 48.0;
        let render = |res: &mut CompositorResources, loupe: LoupeView, at: (u32, u32)| {
            render_pixel_rgba8(
                &device,
                &queue,
                res,
                &frame,
                Uniforms::new([1.0, 0.5], fmt, true, ColorSpace::Bt709, loupe),
                64,
                96,
                at,
            )
        };
        const BLACK: [u8; 4] = [0, 0, 0, 255];
        // (16, 20) is 4px above the picture, and within 24px of a cursor just inside
        // its top edge; (0, 2) is far enough from that cursor to be outside the disc.
        let above = (16, 20);
        let far = (0, 2);
        let near_top = LoupeView { center: [0.5, 0.05], radius: 0.5, zoom: 8.0, aspect };

        assert_eq!(render(&mut res, LoupeView::default(), above), BLACK, "letterbox drawn with the loupe off");

        // At 8x the letterbox pixel magnifies a point back on the picture, around
        // column 30 of the ramp — well clear of black.
        let spilled = render(&mut res, near_top, above);
        assert!(spilled[0] > 64, "the disc should show magnified picture over the letterbox, got {spilled:?}");

        assert_eq!(render(&mut res, near_top, far), BLACK, "letterbox outside the disc must be untouched");

        // Cursor right on the top edge: a pixel above it magnifies a point above the
        // picture too, which is letterbox, and must be left alone rather than smeared
        // with the clamped top row.
        let on_edge = LoupeView { center: [0.5, 0.0], ..near_top };
        assert_eq!(render(&mut res, on_edge, (32, 12)), BLACK, "magnified letterbox must stay background");
    }

    /// Pins every `Uniforms` field's byte offset against the WGSL struct in
    /// `shader.wgsl`. A mismatch here does not fail to compile and does not crash —
    /// the shader simply reinterprets neighbouring bytes, which is how adding the
    /// loupe fields once made `yuv_matrix` read `loupe_aspect` (0.0 → `0u`) and
    /// render every source as BT.601. Update both sides together, in this order.
    #[test]
    fn uniform_layout_matches_the_shader_struct() {
        use std::mem::{align_of, offset_of, size_of};

        // (field offset, name as it appears in shader.wgsl)
        let fields = [
            (offset_of!(Uniforms, quad_scale), 0, "quad_scale: vec2<f32>"),
            (offset_of!(Uniforms, loupe_center), 8, "loupe_center: vec2<f32>"),
            (offset_of!(Uniforms, depth_scale), 16, "depth_scale: f32"),
            (offset_of!(Uniforms, luma_black), 20, "luma_black: f32"),
            (offset_of!(Uniforms, luma_gain), 24, "luma_gain: f32"),
            (offset_of!(Uniforms, chroma_neutral), 28, "chroma_neutral: f32"),
            (offset_of!(Uniforms, chroma_gain), 32, "chroma_gain: f32"),
            (offset_of!(Uniforms, loupe_radius), 36, "loupe_radius: f32"),
            (offset_of!(Uniforms, loupe_zoom), 40, "loupe_zoom: f32"),
            (offset_of!(Uniforms, loupe_aspect), 44, "loupe_aspect: f32"),
            (offset_of!(Uniforms, yuv_matrix), 48, "yuv_matrix: u32"),
            (offset_of!(Uniforms, is_rgb), 52, "is_rgb: u32"),
        ];
        for (got, want, name) in fields {
            assert_eq!(got, want, "{name} is at byte {got}, shader expects {want}");
        }

        // std140 rounds a uniform struct up to a multiple of 16; the tail `_pad`
        // exists purely to make the Rust side agree with that.
        assert_eq!(size_of::<Uniforms>(), 64, "uniform block size drifted from the shader's");
        assert_eq!(size_of::<Uniforms>() % 16, 0, "std140 requires a multiple of 16");
        // Both vec2s must land on 8-byte boundaries, which the offsets above encode.
        assert!(align_of::<Uniforms>() <= 8);
    }

    /// Checks all three YUV→RGB matrices against reference values computed
    /// independently from each spec's luma weights — BT.601 (Kr 0.299, Kb 0.114),
    /// BT.709 (0.2126, 0.0722), BT.2020 (0.2627, 0.0593). This catches a transposed
    /// branch, a mistyped coefficient, and a dead branch, which a mere "they differ"
    /// assertion would not.
    ///
    /// The input is deliberately chosen so no channel clips: a clipped channel reads
    /// 255 for every matrix and discriminates nothing.
    #[test]
    fn each_yuv_matrix_matches_its_reference_values() {
        let Some((_guard, device, queue)) = test_device(false) else { return };
        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let fmt = PixelFormat::default();

        // Y mid-grey with Cb/Cr off neutral — every matrix agrees at neutral chroma
        // (cb == cr == 0), so the coefficients only show up off-centre.
        let frame = flat_frame(fmt, [128, 160, 96]); // Y, U(Cb), V(Cr)

        // Full range, so y = Y/255 and cb/cr = (C/255 - 128/255); see `range_constants`.
        let cases = [
            (ColorSpace::Bt601, [83u8, 140, 185]),
            (ColorSpace::Bt709, [78, 137, 187]),
            (ColorSpace::Bt2020, [81, 141, 188]),
        ];
        let mut seen = Vec::new();
        for (space, want) in cases {
            let px = render_center_rgba8(
                &device,
                &queue,
                &mut res,
                &frame,
                Uniforms::new([1.0, 1.0], fmt, true, space, LoupeView::default()),
                64,
                48,
            );
            eprintln!("{space:?}: got {:?} want {want:?}", &px[..3]);
            for (i, ch) in ["R", "G", "B"].iter().enumerate() {
                assert!(
                    (px[i] as i32 - want[i] as i32).abs() <= 1,
                    "{space:?} {ch}: expected ~{}, got {} (whole pixel {:?})",
                    want[i],
                    px[i],
                    &px[..3]
                );
            }
            seen.push([px[0], px[1], px[2]]);
        }

        // Belt and braces: no two matrices may collapse onto the same output, which
        // would mean a branch is unreachable however well the values matched.
        assert_ne!(seen[0], seen[1], "BT.601 and BT.709 rendered identically");
        assert_ne!(seen[1], seen[2], "BT.709 and BT.2020 rendered identically");
        assert_ne!(seen[0], seen[2], "BT.601 and BT.2020 rendered identically");
    }

    /// Renders a real, format-verified clip through the *entire* pipeline — MediaInfo
    /// probe → `PipeFormat::from_video_info` → `FfmpegCliDecoder` → GPU texture
    /// upload → shader — proving the 4:2:2/4:4:4 real-world path (never exercised by
    /// the synthetic tests above, which only cover 4:2:0 and flat single-plane-value
    /// frames) actually renders without error and produces a plausible,
    /// non-degenerate color. Uses the clip named by the env var, else makes one in
    /// `pix_fmt`. Skips cleanly without ffmpeg, mediainfo, or a suitable adapter —
    /// same pattern as `crates/vicomp-decode/tests/ffmpeg_decode.rs`'s format-verification tests,
    /// which this complements (those prove decode; this proves decode *and* render).
    fn render_real_clip(env_var: &str, pix_fmt: &str) {
        let Some(tools) = vicomp_decode::ffmpeg_cli::FfmpegTools::locate() else {
            eprintln!("ffmpeg not found on PATH — skipping real-clip render test");
            return;
        };
        let Some(prober) = vicomp_decode::default_prober() else {
            eprintln!("mediainfo not found on PATH — skipping real-clip render test");
            return;
        };
        let Some((_guard, device, queue)) = test_device(true) else { return };
        let generated = std::env::temp_dir().join(format!("vicomp-render-{}-{pix_fmt}.mkv", std::process::id()));
        let clip = std::env::var_os(env_var).map_or_else(|| generated.clone(), std::path::PathBuf::from);
        if clip == generated {
            // A flat colour, so the centre pixel is certain not to be black. FFV1 is
            // built into every ffmpeg.
            let status = std::process::Command::new(&tools.ffmpeg)
                .args(["-nostdin", "-loglevel", "error", "-y"])
                .args(["-f", "lavfi", "-i", "color=orange:size=160x120:rate=25:duration=1"])
                .args(["-pix_fmt", pix_fmt, "-c:v", "ffv1"])
                .arg(&clip)
                .status()
                .expect("spawn ffmpeg to make the clip");
            assert!(status.success(), "ffmpeg failed to write the test clip");
        }

        let info = prober.probe(&clip).expect("mediainfo probe");
        let pipe = vicomp_decode::PipeFormat::from_video_info(&info);
        let format = pipe.format;
        eprintln!("{env_var}: rendering as {pipe:?}");

        let mut dec = vicomp_decode::ffmpeg_cli::FfmpegCliDecoder::open(tools, &clip, pipe).expect("open+probe");
        let frame = dec.frame_at(0.0).expect("decode t=0").expect("frame at t=0");
        drop(dec);
        let _ = std::fs::remove_file(&generated);

        let mut res = CompositorResources::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        let uniforms =
            Uniforms::new(
            [1.0, 1.0],
            format,
            matches!(frame.range, ColorRange::Full),
            frame.space,
            LoupeView::default(),
        );
        let rgba = render_center_rgba8(&device, &queue, &mut res, &frame, uniforms, frame.width, frame.height);
        eprintln!("{env_var}: center pixel rgba={rgba:?}");
        assert_ne!(rgba, [0, 0, 0, 255], "{env_var}: rendered center pixel is pure black — render likely failed");
    }

    #[test]
    fn renders_real_422_10bit_clip() {
        render_real_clip("VICOMP_TEST_CLIP_422_10B", "yuv422p10le");
    }

    #[test]
    fn renders_real_444_12bit_clip() {
        render_real_clip("VICOMP_TEST_CLIP_444_12B", "yuv444p12le");
    }
}
