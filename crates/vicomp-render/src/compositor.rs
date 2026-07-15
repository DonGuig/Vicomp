//! wgpu compositor: uploads decoded YUV frames as textures, converts them to RGB
//! in a shader, and paints them into egui via a paint callback.
//!
//! Phase 0 renders a single source per callback. The design keeps a vec of source
//! "slots" so multi-source split/side-by-side compositing slots in later without a
//! rewrite.

use std::sync::Arc;

use vicomp_decode::{ColorRange, ColorSpace, Frame, PixelFormat};

/// Uniform block matching `Uniforms` in `shader.wgsl` (std140-compatible, 16 bytes).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    quad_scale: [f32; 2],
    range_full: u32,
    space_709: u32,
}

/// GPU textures, bind group, and uniforms for one source, sized to that source's
/// frame. Uniforms are per-slot: every pane's `prepare` runs before any `paint`,
/// so a shared uniform buffer would be clobbered by whichever pane wrote last.
struct VideoSlot {
    width: u32,
    height: u32,
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    uniform_bind_group: wgpu::BindGroup,
    /// Color interpretation of the resident frame, captured at upload.
    range_full: u32,
    space_709: u32,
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

    fn ensure_slot(&mut self, device: &wgpu::Device, slot: usize, width: u32, height: u32) {
        if self.slots.len() <= slot {
            self.slots.resize_with(slot + 1, || None);
        }
        let needs_new = match &self.slots[slot] {
            Some(s) => s.width != width || s.height != height,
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
            ));
        }
    }

    /// Upload a frame's planes into `slot`, (re)allocating textures on size change.
    /// Skips the copy if the same pts is already resident.
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, slot: usize, frame: &Frame) {
        debug_assert_eq!(frame.format, PixelFormat::Yuv420p);
        self.ensure_slot(device, slot, frame.width, frame.height);
        let s = self.slots[slot].as_mut().expect("slot ensured above");
        if s.last_pts == Some(frame.pts) {
            return;
        }
        let cw = frame.width.div_ceil(2);
        let ch = frame.height.div_ceil(2);
        write_plane(queue, &s.y, &frame.planes[0], frame.strides[0], frame.width, frame.height);
        write_plane(queue, &s.u, &frame.planes[1], frame.strides[1], cw, ch);
        write_plane(queue, &s.v, &frame.planes[2], frame.strides[2], cw, ch);
        s.range_full = matches!(frame.range, ColorRange::Full) as u32;
        s.space_709 = matches!(frame.space, ColorSpace::Bt709) as u32;
        s.last_pts = Some(frame.pts);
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
    ) -> Self {
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let make = |w: u32, h: u32, label: &str| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = make(width, height, "vicomp-y");
        let u = make(cw, ch, "vicomp-u");
        let v = make(cw, ch, "vicomp-v");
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
            y,
            u,
            v,
            bind_group,
            uniform_buffer,
            uniform_bind_group,
            range_full: 0,
            space_709: 1,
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
}

impl VideoCallback {
    /// Build a callback for `slot`. Pass `upload = Some(frame)` when the on-screen
    /// frame changed (triggering a texture upload), or `None` to repaint the
    /// resident frame. `quad_scale` letterboxes the video within its rect.
    pub fn new(slot: usize, upload: Option<Arc<Frame>>, quad_scale: [f32; 2]) -> Self {
        Self { slot, upload, quad_scale }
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
                let uniforms = Uniforms {
                    quad_scale: self.quad_scale,
                    range_full: slot.range_full,
                    space_709: slot.space_709,
                };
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
    use vicomp_decode::Decoder;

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

        let instance = wgpu::Instance::default();
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            eprintln!("no wgpu adapter — skipping headless render test");
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .expect("request_device");

        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut res = CompositorResources::new(&device, format);

        let mut dec = vicomp_decode::SyntheticDecoder::new(W, H, 25.0, 1.0);
        let frame = dec.frame_at(0.0).unwrap().unwrap();
        res.upload(&device, &queue, 0, &frame);

        let uniforms = Uniforms { quad_scale: [1.0, 1.0], range_full: 0, space_709: 1 };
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
}
