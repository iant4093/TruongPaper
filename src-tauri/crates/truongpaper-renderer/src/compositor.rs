//! Per-monitor `wgpu` 23 compositor host pipeline.
//!
//! Deviation from the doc: `wgpu::RenderPassColorAttachment::depth_slice` does not exist in
//! `wgpu` 23 (added in a later release), so those field initialisers were removed.

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct BlurUniforms {
    pub texel_size: [f32; 2],
    pub offset: f32,
    pub _pad: f32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct CompositorUniforms {
    pub progress: f32,
    pub transition_mode: u32,
    pub from_fit_mode: u32,
    pub to_fit_mode: u32,
    pub monitor_aspect: f32,
    pub from_image_aspect: f32,
    pub to_image_aspect: f32,
    pub zoom: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub hue_shift: f32,
    pub time: f32,
    pub _pad: f32,
    /// Span mode: this monitor's sub-rectangle of the shared canvas (`uv = offset + uv * scale`).
    /// Identity (`0,0` / `1,1`) for independent monitors.
    pub span_offset_x: f32,
    pub span_offset_y: f32,
    pub span_scale_x: f32,
    pub span_scale_y: f32,
}

impl Default for CompositorUniforms {
    fn default() -> Self {
        Self {
            progress: 1.0,
            transition_mode: 0,
            from_fit_mode: 0,
            to_fit_mode: 0,
            monitor_aspect: 16.0 / 9.0,
            from_image_aspect: 16.0 / 9.0,
            to_image_aspect: 16.0 / 9.0,
            zoom: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            hue_shift: 0.0,
            time: 0.0,
            _pad: 0.0,
            span_offset_x: 0.0,
            span_offset_y: 0.0,
            span_scale_x: 1.0,
            span_scale_y: 1.0,
        }
    }
}

pub struct CompositorPipeline {
    blur_bgl: wgpu::BindGroupLayout,
    compositor_bgl: wgpu::BindGroupLayout,
    blur_downsample_pipeline: wgpu::RenderPipeline,
    blur_upsample_pipeline: wgpu::RenderPipeline,
    compositor_pipeline: wgpu::RenderPipeline,
    sampler_linear: wgpu::Sampler,
    compositor_uniform_buf: wgpu::Buffer,
    blur_pass_uniform_bufs: [wgpu::Buffer; 4],
    ping_view: wgpu::TextureView,
    pong_view: wgpu::TextureView,
    pub from_blurred_view: wgpu::TextureView,
    pub to_blurred_view: wgpu::TextureView,
    pub blur_width: u32,
    pub blur_height: u32,
    pub surface_format: wgpu::TextureFormat,
    /// Bind groups of blur passes 1..=2 and the final pass into (from, to); they only touch the
    /// fixed ping/pong/blurred targets, so they are built once.
    blur_fixed_bgs: [wgpu::BindGroup; 4],
    /// Source key last blurred into (from, to); the blur is skipped while it matches.
    blur_keys: [Option<u64>; 2],
    /// `(from_id, to_id, shared_blur)` -> compositor bind group for the last keyed draw.
    cached_bg: Option<(u64, u64, bool, wgpu::BindGroup)>,
    /// Uniforms currently in `compositor_uniform_buf` (skip identical uploads).
    written_uniforms: Option<CompositorUniforms>,
}

/// Bind-group layout entries of the Kawase blur passes (production
/// `CompositorPipeline::new`): sampled texture, filtering sampler,
/// pass uniforms — all fragment-visible.
pub fn blur_bind_group_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let tex = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let sampler = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };
    let uniform = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    [tex(0), sampler(1), uniform(2)]
}

/// Bind-group layout entries of the final compositor pass (production
/// `CompositorPipeline::new`): four sampled textures, a filtering
/// sampler, and the compositor uniforms.
pub fn compositor_bind_group_layout_entries() -> [wgpu::BindGroupLayoutEntry; 6] {
    let tex = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let sampler = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    };
    let uniform = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    [tex(0), tex(1), tex(2), tex(3), sampler(4), uniform(5)]
}

/// Returns a process-unique id for a texture view, for the keyed compositor caches. Ids are
/// never reused, so a cache entry can never match a different (new) texture.
pub fn next_view_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl CompositorPipeline {
    pub fn new(
        device: &wgpu::Device,
        surface_format: wgpu::TextureFormat,
        monitor_width: u32,
        monitor_height: u32,
    ) -> Self {
        let blur_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("kawase_blur.wgsl"),
            source: wgpu::ShaderSource::Wgsl(crate::KAWASE_BLUR_WGSL.into()),
        });
        let comp_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor.wgsl"),
            source: wgpu::ShaderSource::Wgsl(crate::COMPOSITOR_WGSL.into()),
        });

        let sampler_linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("compositor_linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let blur_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur_bgl"),
            entries: &blur_bind_group_layout_entries(),
        });

        let compositor_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_bgl"),
            entries: &compositor_bind_group_layout_entries(),
        });

        let blur_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blur_pipeline_layout"),
            bind_group_layouts: &[&blur_bgl],
            push_constant_ranges: &[],
        });

        let comp_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_pipeline_layout"),
            bind_group_layouts: &[&compositor_bgl],
            push_constant_ranges: &[],
        });

        let make_pipeline = |label: &str,
                             layout: &wgpu::PipelineLayout,
                             module: &wgpu::ShaderModule,
                             fs_entry: &str,
                             format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs_entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            })
        };

        let blur_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let blur_downsample_pipeline = make_pipeline(
            "kawase_downsample",
            &blur_layout,
            &blur_shader,
            "fs_downsample",
            blur_format,
        );
        let blur_upsample_pipeline = make_pipeline(
            "kawase_upsample",
            &blur_layout,
            &blur_shader,
            "fs_upsample",
            blur_format,
        );
        let compositor_pipeline = make_pipeline(
            "compositor_main",
            &comp_layout,
            &comp_shader,
            "fs_main",
            surface_format,
        );

        let blur_width = (monitor_width / 4).max(64);
        let blur_height = (monitor_height / 4).max(64);
        let (ping_view, pong_view, from_blurred_view, to_blurred_view) =
            Self::create_blur_targets(device, blur_width, blur_height, blur_format);

        let texel_size = [1.0 / blur_width as f32, 1.0 / blur_height as f32];
        let offsets = [1.5_f32, 2.5_f32, 2.5_f32, 1.5_f32];
        let blur_pass_uniform_bufs = offsets.map(|offset| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("blur_uniform_buf"),
                contents: bytemuck::bytes_of(&BlurUniforms {
                    texel_size,
                    offset,
                    _pad: 0.0,
                }),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            })
        });

        let compositor_uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("compositor_uniform_buf"),
            contents: bytemuck::bytes_of(&CompositorUniforms::default()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let blur_bg = |input: &wgpu::TextureView, buf_idx: usize| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kawase_pass_bg"),
                layout: &blur_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(input),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&sampler_linear),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: blur_pass_uniform_bufs[buf_idx].as_entire_binding(),
                    },
                ],
            })
        };
        let blur_fixed_bgs = [
            blur_bg(&ping_view, 1),
            blur_bg(&pong_view, 2),
            blur_bg(&ping_view, 3),
            blur_bg(&ping_view, 3),
        ];

        Self {
            blur_fixed_bgs,
            blur_keys: [None, None],
            cached_bg: None,
            written_uniforms: None,
            blur_bgl,
            compositor_bgl,
            blur_downsample_pipeline,
            blur_upsample_pipeline,
            compositor_pipeline,
            sampler_linear,
            compositor_uniform_buf,
            blur_pass_uniform_bufs,
            ping_view,
            pong_view,
            from_blurred_view,
            to_blurred_view,
            blur_width,
            blur_height,
            surface_format,
        }
    }

    fn create_blur_targets(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> (
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
    ) {
        let make_tex = |label: &str| {
            device
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                })
                .create_view(&wgpu::TextureViewDescriptor::default())
        };
        (
            make_tex("kawase_ping"),
            make_tex("kawase_pong"),
            make_tex("from_blurred"),
            make_tex("to_blurred"),
        )
    }

    /// Runs a 4-pass Dual-Kawase blur chain (2 downsample + 2 upsample passes) from `src_view`
    /// into either `self.from_blurred_view` (`is_target_to == false`) or `self.to_blurred_view` (`is_target_to == true`).
    pub fn precompute_kawase_blur(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src_view: &wgpu::TextureView,
        is_target_to: bool,
    ) {
        // Only pass 0 depends on the source; the other passes reuse prebuilt bind groups.
        let first_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("kawase_pass_bg"),
            layout: &self.blur_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler_linear),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.blur_pass_uniform_bufs[0].as_entire_binding(),
                },
            ],
        });
        let final_dest = if is_target_to {
            &self.to_blurred_view
        } else {
            &self.from_blurred_view
        };
        let final_bg = &self.blur_fixed_bgs[if is_target_to { 3 } else { 2 }];
        let passes: [(&wgpu::BindGroup, &wgpu::TextureView, bool); 4] = [
            (&first_bg, &self.ping_view, true),
            (&self.blur_fixed_bgs[0], &self.pong_view, true),
            (&self.blur_fixed_bgs[1], &self.ping_view, false),
            (final_bg, final_dest, false),
        ];

        for (bg, output_view, is_down) in passes {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("kawase_blur_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: output_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            rpass.set_pipeline(if is_down {
                &self.blur_downsample_pipeline
            } else {
                &self.blur_upsample_pipeline
            });
            rpass.set_bind_group(0, bg, &[]);
            rpass.draw(0..3, 0..1);
        }
        // The blurred pixels no longer correspond to any recorded content key; a later
        // keyed call must not skip its blur just because its key matches an older one.
        self.blur_keys[usize::from(is_target_to)] = None;
    }

    /// [`Self::precompute_kawase_blur`], skipped while `content_key` is the key last blurred
    /// into the same target (the caller bumps the key whenever the source pixels change).
    /// Returns `true` when the blur ran.
    pub fn precompute_kawase_blur_keyed(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src_view: &wgpu::TextureView,
        is_target_to: bool,
        content_key: u64,
    ) -> bool {
        let slot = usize::from(is_target_to);
        if self.blur_keys[slot] == Some(content_key) {
            return false;
        }
        self.precompute_kawase_blur(device, encoder, src_view, is_target_to);
        self.blur_keys[slot] = Some(content_key);
        true
    }

    /// Drops only the cached compositor bind group (and the texture references it holds).
    pub fn release_bind_group(&mut self) {
        self.cached_bg = None;
    }

    /// Forgets cached blur results and bind groups (releases the textures they reference).
    pub fn invalidate_caches(&mut self) {
        self.blur_keys = [None, None];
        self.cached_bg = None;
        self.written_uniforms = None;
    }

    /// [`Self::render_frame`] with the per-frame allocations cached: the bind group is rebuilt
    /// only when the `(from, to)` view ids change and the uniform buffer is written only when
    /// the uniforms changed. With `shared_blur` both blurred slots read the `to` blur (the
    /// scene path blurs one source once).
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame_keyed(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        from: (&wgpu::TextureView, u64),
        to: (&wgpu::TextureView, u64),
        shared_blur: bool,
        target_surface_view: &wgpu::TextureView,
        uniforms: &CompositorUniforms,
    ) {
        let unchanged = self
            .written_uniforms
            .as_ref()
            .is_some_and(|u| bytemuck::bytes_of(u) == bytemuck::bytes_of(uniforms));
        if !unchanged {
            queue.write_buffer(
                &self.compositor_uniform_buf,
                0,
                bytemuck::bytes_of(uniforms),
            );
            self.written_uniforms = Some(*uniforms);
        }
        let hit = matches!(&self.cached_bg, Some((f, t, sb, _)) if *f == from.1 && *t == to.1 && *sb == shared_blur);
        if !hit {
            let from_blur = if shared_blur {
                &self.to_blurred_view
            } else {
                &self.from_blurred_view
            };
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("compositor_bg"),
                layout: &self.compositor_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(from.0),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(to.0),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(from_blur),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&self.to_blurred_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::Sampler(&self.sampler_linear),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: self.compositor_uniform_buf.as_entire_binding(),
                    },
                ],
            });
            self.cached_bg = Some((from.1, to.1, shared_blur, bg));
        }
        let Some((_, _, _, bg)) = &self.cached_bg else {
            return;
        };
        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("compositor_render_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_surface_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        rpass.set_pipeline(&self.compositor_pipeline);
        rpass.set_bind_group(0, bg, &[]);
        rpass.draw(0..3, 0..1);
    }

    /// Renders the fitted, transitioned, and color-graded wallpaper frame into `target_surface_view`.
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        from_sharp_view: &wgpu::TextureView,
        to_sharp_view: &wgpu::TextureView,
        target_surface_view: &wgpu::TextureView,
        uniforms: &CompositorUniforms,
    ) {
        queue.write_buffer(
            &self.compositor_uniform_buf,
            0,
            bytemuck::bytes_of(uniforms),
        );
        // Keep the keyed cache honest: the buffer now holds these uniforms, whatever a
        // previous keyed call left recorded.
        self.written_uniforms = Some(*uniforms);

        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compositor_bg"),
            layout: &self.compositor_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(from_sharp_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(to_sharp_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&self.from_blurred_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&self.to_blurred_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(&self.sampler_linear),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: self.compositor_uniform_buf.as_entire_binding(),
                },
            ],
        });

        let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("compositor_render_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_surface_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });

        rpass.set_pipeline(&self.compositor_pipeline);
        rpass.set_bind_group(0, &bg, &[]);
        rpass.draw(0..3, 0..1);
    }
}

// ---------------------------------------------------------------------------------------------
// Photo decode + upload (the host crate has no `image` dependency, so decoding lives here).
// ---------------------------------------------------------------------------------------------

/// Largest photo edge uploaded as a texture (`wgpu::Limits::default().max_texture_dimension_2d`).
pub const MAX_PHOTO_TEXTURE_DIMENSION: u32 = 8192;

/// A decoded photo: tightly packed straight-alpha RGBA8 rows (`width * height * 4` bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImageData {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImageData {
    /// `width / height` (`CompositorUniforms::{from,to}_image_aspect`).
    pub fn aspect(&self) -> f32 {
        self.width.max(1) as f32 / self.height.max(1) as f32
    }
}

/// Headroom over the monitor's physical pixels kept when decoding at display size.
pub const PHOTO_DISPLAY_HEADROOM: f32 = 1.25;

/// Texture size for a `src` photo shown on displays up to `max_display` physical pixels: the
/// smallest size that still covers `max_display * PHOTO_DISPLAY_HEADROOM` (fill / crop / fit),
/// aspect preserved, never larger than the source and never above
/// [`MAX_PHOTO_TEXTURE_DIMENSION`].
pub fn photo_display_target(src: (u32, u32), max_display: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1), src.1.max(1));
    let tw = (max_display.0.max(1) as f32 * PHOTO_DISPLAY_HEADROOM).ceil();
    let th = (max_display.1.max(1) as f32 * PHOTO_DISPLAY_HEADROOM).ceil();
    let mut scale = (tw / sw as f32).max(th / sh as f32).min(1.0);
    let longest = sw.max(sh) as f32 * scale;
    if longest > MAX_PHOTO_TEXTURE_DIMENSION as f32 {
        scale *= MAX_PHOTO_TEXTURE_DIMENSION as f32 / longest;
    }
    if scale >= 1.0 {
        return (sw, sh);
    }
    (
        ((sw as f32 * scale).round() as u32).max(1),
        ((sh as f32 * scale).round() as u32).max(1),
    )
}

/// Downscales `img` to [`photo_display_target`] for `max_display` (box/triangle filter; a
/// no-op returning the input when it is already small enough).
pub fn downscale_for_display(
    img: std::sync::Arc<RgbaImageData>,
    max_display: (u32, u32),
) -> std::sync::Arc<RgbaImageData> {
    let (w, h) = photo_display_target((img.width, img.height), max_display);
    // Checked product: a crafted header with huge dimensions overflowed
    // `width * height * 4` (panic in debug, wrap in release) instead of
    // taking the return-input-unchanged path.
    let expected_len = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|px| px.checked_mul(4));
    if (w, h) == (img.width, img.height) || expected_len != Some(img.pixels.len()) {
        return img;
    }
    // Single-copy ownership: an unshared Arc moves its pixels straight
    // into the ImageBuffer; a shared Arc clones exactly once into it
    // (the previous shape cloned the pixels out of the Arc and then
    // cloned them again into `from_raw`, two extra full allocations
    // while the original stayed live in other owners).
    let (sw, sh, buf) = match std::sync::Arc::try_unwrap(img) {
        Ok(d) => {
            let (sw, sh, pixels) = (d.width, d.height, d.pixels);
            let buf = image::RgbaImage::from_raw(sw, sh, pixels);
            (sw, sh, buf)
        }
        Err(shared) => {
            let buf =
                image::RgbaImage::from_raw(shared.width, shared.height, shared.pixels.clone());
            (shared.width, shared.height, buf)
        }
    };
    let Some(buf) = buf else {
        // Length was validated above, so `from_raw` cannot refuse here;
        // never panic on the photo path regardless.
        return std::sync::Arc::new(RgbaImageData {
            width: sw,
            height: sh,
            pixels: vec![
                0;
                (sw as usize)
                    .checked_mul(sh as usize)
                    .and_then(|px| px.checked_mul(4))
                    .unwrap_or(0)
            ],
        });
    };
    // The Triangle resize path materializes an Rgba32F intermediate
    // (source width × target height × 16 bytes) beside the u8 source
    // and output. Gate it on the decode cap: past the cap, take the
    // u8-native `thumbnail` path instead (no f32 intermediate), so a
    // huge-but-valid decoded frame cannot peak 4× its own size here.
    let tmp_bytes = (sw as u64).saturating_mul(u64::from(h)).saturating_mul(16);
    let resized = if tmp_bytes > MAX_PHOTO_DECODE_ALLOC {
        image::imageops::thumbnail(&buf, w, h)
    } else {
        image::imageops::resize(&buf, w, h, image::imageops::FilterType::Triangle)
    };
    std::sync::Arc::new(RgbaImageData {
        width: resized.width(),
        height: resized.height(),
        pixels: resized.into_raw(),
    })
}

/// Largest decoded photo edge / allocation, so a crafted header cannot expand into
/// gigabytes before the downscale below runs (mirrors the scene texture decoder).
const MAX_PHOTO_DECODE_DIMENSION: u32 = 16384;
const MAX_PHOTO_DECODE_ALLOC: u64 = 512 * 1024 * 1024;

/// Decodes a cached photo (JPEG / PNG / WebP / GIF / BMP / TGA, sniffed from the content) to
/// RGBA8. Images whose longer edge exceeds `max_dimension` are downscaled (aspect preserved) so
/// they fit in a texture.
pub fn load_rgba_image(
    path: &std::path::Path,
    max_dimension: u32,
) -> anyhow::Result<RgbaImageData> {
    use image::ImageDecoder as _;
    use std::io::Read as _;
    // Read the (bounded) file bytes up front so the WebP retained-peak
    // probe below charges the same shared formula the scene container
    // decoder uses; a file larger than the decode cap is refused
    // rather than read unboundedly.
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_PHOTO_DECODE_ALLOC + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PHOTO_DECODE_ALLOC {
        anyhow::bail!(
            "photo {} exceeds the {MAX_PHOTO_DECODE_ALLOC} byte decode cap",
            path.display()
        );
    }
    let make_reader = || -> anyhow::Result<image::ImageReader<std::io::Cursor<&[u8]>>> {
        let mut reader =
            image::ImageReader::new(std::io::Cursor::new(&bytes[..])).with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_PHOTO_DECODE_DIMENSION);
        limits.max_image_height = Some(MAX_PHOTO_DECODE_DIMENSION);
        limits.max_alloc = Some(MAX_PHOTO_DECODE_ALLOC);
        reader.limits(limits);
        Ok(reader)
    };
    // Bound the peak before decoding: `max_alloc` caps the decoder's
    // native-format buffer, but `to_rgba8()` (and the downscale below)
    // keep that buffer alive while allocating their copies, and a
    // WebP decoder additionally retains VP8L meta-Huffman tables /
    // VP8 YUV planes the alloc limit never sees. Charge native + RGBA
    // (RGBA8 inputs convert in place) plus the shared WebP retained
    // allowance — over the meta-group cap maps to `u64::MAX`, so the
    // peak check rejects outright like the scene path.
    // Pre-charge the embedded retained-input bound BEFORE constructing
    // the probe decoder below: `into_decoder()` itself copies the JPEG
    // input and inflates PNG profiles, so a post-hoc charge arrives too
    // late (mirrors the scene container path's pre-charge).
    let retained_bound = truongpaper_we_formats::binary::embedded_retained_bound(&bytes);
    // Sum the carrier with the bound: the probe decoder below copies
    // its input while `bytes` stays alive, so a just-under-cap bound
    // beside a large carrier peaks past the cap during the probe
    // itself — before the post-probe peak check could ever run.
    let retained_precheck = (bytes.len() as u64).saturating_add(retained_bound);
    if retained_precheck > MAX_PHOTO_DECODE_ALLOC {
        anyhow::bail!(
            "photo carrier {} + retained-input bound {retained_bound} exceeds the {MAX_PHOTO_DECODE_ALLOC} byte cap",
            bytes.len()
        );
    }
    // Probe in a scope: the probe decoder's retained buffers drop at
    // the end of the block, BEFORE the real decode below, so the two
    // decoders' native/retained allocations never coexist (the peak
    // charge accounts one decode's peak) — mirroring the scene path's
    // probe scope.
    let (orientation, needs_resize, w, h, native_bpp, peak_bytes) = {
        let mut decoder = make_reader()?.into_decoder()?;
        // EXIF orientation (rotated phone JPEGs): captured here, under the same
        // limits, and applied to the decoded image below — decoding without it
        // left rotated photos sideways.
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let (w, h) = decoder.dimensions();
        if w > MAX_PHOTO_DECODE_DIMENSION || h > MAX_PHOTO_DECODE_DIMENSION {
            anyhow::bail!("photo {w}x{h} exceeds the {MAX_PHOTO_DECODE_DIMENSION}px side cap");
        }
        let max = max_dimension.max(1);
        let needs_resize = w > max || h > max;
        let native_bpp = (decoder.color_type().bytes_per_pixel() as u64).max(1);
        let px = u64::from(w).saturating_mul(u64::from(h));
        let rgba_bytes = px.saturating_mul(4);
        let native_bytes = px.saturating_mul(native_bpp);
        // The carrier `bytes` (up to the 512 MiB read cap above) stay alive
        // for the whole decode below, alongside every buffer charged here:
        // a crafted large ancillary payload plus a just-under-the-cap
        // decode otherwise peaks at ~1 GiB while the charge reads ~512 MiB.
        let mut peak_bytes = (bytes.len() as u64).saturating_add(
            if decoder.color_type() == image::ColorType::Rgba8 {
                rgba_bytes
            } else {
                native_bytes.saturating_add(rgba_bytes)
            },
        );
        if needs_resize {
            // `resize` allocates its output while the decoded image
            // lives — and the image crate's resize path ALWAYS builds
            // an Rgba32F intermediate (`vertical_sample` into a
            // full-width × resized-height f32 buffer, 16 bytes/px of
            // the SOURCE extent) between the native buffer and the
            // resized output. Charge both: the resized native output
            // (bounded by the full native size) plus the Rgba32F
            // intermediate, or a just-under-cap decode peaks gigabytes
            // over the charge.
            peak_bytes = peak_bytes
                .saturating_add(native_bytes)
                .saturating_add(px.saturating_mul(16));
        } else if orientation != image::metadata::Orientation::NoTransforms {
            // `apply_orientation` allocates a second native-format buffer
            // while the decoded image lives: with no resize copy already
            // charged, the peak needs the orientation copy too (an RGBA8
            // input was charged only its single buffer).
            peak_bytes = peak_bytes.saturating_add(native_bytes);
        }
        let webp_retained =
            truongpaper_we_formats::binary::webp_retained_peak(&bytes, w, h).unwrap_or(u64::MAX);
        peak_bytes = peak_bytes.saturating_add(webp_retained);
        // Embedded retained-input charge (the decoder's whole-input copy /
        // ancillary buffers alongside the carrier charged above).
        peak_bytes = peak_bytes.saturating_add(retained_bound.min(MAX_PHOTO_DECODE_ALLOC));
        (orientation, needs_resize, w, h, native_bpp, peak_bytes)
        // `decoder` (and the probe reader behind it) drop here.
    };
    if peak_bytes > MAX_PHOTO_DECODE_ALLOC {
        anyhow::bail!(
            "photo {w}x{h} would peak at {peak_bytes} bytes (carrier + native {native_bpp}bpp + RGBA + WebP retained + embedded retained-input), over the {MAX_PHOTO_DECODE_ALLOC} byte cap"
        );
    }
    let max = max_dimension.max(1);
    let mut img = make_reader()?.decode()?;
    // Shrink first (square box: orientation only swaps the axes), then
    // rotate/flip into display orientation so no second full-size buffer
    // is allocated beyond the resize's own.
    if needs_resize {
        img = img.resize(max, max, image::imageops::FilterType::Triangle);
    }
    img.apply_orientation(orientation);
    let rgba = match img {
        image::DynamicImage::ImageRgba8(buf) => buf,
        other => other.to_rgba8(),
    };
    let (width, height) = rgba.dimensions();
    Ok(RgbaImageData {
        width,
        height,
        pixels: rgba.into_raw(),
    })
}

/// Uploads a decoded photo as an `Rgba8UnormSrgb` texture usable as a compositor `from`/`to`
/// layer (and as a Kawase blur source).
pub fn upload_rgba_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    image: &RgbaImageData,
    label: &str,
) -> Option<wgpu::Texture> {
    // Validate the pixel buffer against the declared extent: a mismatch
    // (or a zero dimension) made `create_texture_with_data` panic on the
    // size check, taking the caller down with a malformed image.
    let expected = (image.width as usize)
        .checked_mul(image.height as usize)?
        .checked_mul(4)?;
    if image.width == 0 || image.height == 0 || image.pixels.len() != expected {
        return None;
    }
    // Extent beyond the device's texture-dimension limit (or the photo
    // cap) made `create_texture_with_data` panic on validation instead
    // of failing soft like the length check above.
    let limit = device
        .limits()
        .max_texture_dimension_2d
        .min(MAX_PHOTO_TEXTURE_DIMENSION);
    if image.width > limit || image.height > limit {
        return None;
    }
    Some(device.create_texture_with_data(
        queue,
        &wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: image.width.max(1),
                height: image.height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
        wgpu::util::TextureDataOrder::LayerMajor,
        &image.pixels,
    ))
}

// ---------------------------------------------------------------------------------------------
// CPU-side helpers mirroring `compositor.wgsl`: they encode the constants documented in the
// WGSL comments (including the transition duration range) so the host can build `CompositorUniforms` without magic numbers, and so the UV math is unit-testable).
// ---------------------------------------------------------------------------------------------

/// `CompositorUniforms::{from,to}_fit_mode` values.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FitMode {
    /// 0 = Fill (Cover / center-crop).
    Fill = 0,
    /// 1 = Fit + Blurred Backdrop (dual Kawase).
    #[default]
    FitBlur = 1,
    /// 2 = Fit + Black Bars.
    FitBlack = 2,
    /// 3 = Stretch.
    Stretch = 3,
}

impl FitMode {
    /// Parses the IPC / settings string form (`'fill' | 'fit_blur' | 'fit_black' | 'stretch'`).
    pub fn from_setting_str(s: &str) -> Option<Self> {
        match s {
            "fill" => Some(Self::Fill),
            "fit_blur" => Some(Self::FitBlur),
            "fit_black" => Some(Self::FitBlack),
            "stretch" => Some(Self::Stretch),
            _ => None,
        }
    }
}

/// `CompositorUniforms::transition_mode` values.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransitionMode {
    /// 0 = Smooth Crossfade.
    Crossfade = 0,
    /// 1 = Blur-Dissolve.
    BlurDissolve = 1,
    /// 2 = Liquid Glass Morph.
    #[default]
    LiquidGlass = 2,
}

impl TransitionMode {
    /// Parses the settings string form (`AppSettings::transition_type`).
    pub fn from_setting_str(s: &str) -> Option<Self> {
        match s {
            "crossfade" | "smooth_crossfade" => Some(Self::Crossfade),
            "blur_dissolve" => Some(Self::BlurDissolve),
            "liquid_glass" | "liquid_glass_morph" => Some(Self::LiquidGlass),
            _ => None,
        }
    }
}

pub const MIN_TRANSITION_DURATION_SECS: f32 = 0.3;
pub const MAX_TRANSITION_DURATION_SECS: f32 = 3.0;
pub const DEFAULT_TRANSITION_DURATION_SECS: f32 = 1.2;

/// Clamps a user transition duration to `[0.3, 3.0]` seconds. Non-finite input yields the default.
pub fn clamp_transition_duration(secs: f32) -> f32 {
    if secs.is_finite() {
        secs.clamp(MIN_TRANSITION_DURATION_SECS, MAX_TRANSITION_DURATION_SECS)
    } else {
        DEFAULT_TRANSITION_DURATION_SECS
    }
}

/// Linear transition progress in `[0, 1]` for `elapsed` seconds into a (clamped) transition.
/// The shader applies `smoothstep` on top of this value.
pub fn transition_progress(elapsed_secs: f32, duration_secs: f32) -> f32 {
    if elapsed_secs.is_nan() {
        return 0.0;
    }
    let d = clamp_transition_duration(duration_secs);
    (elapsed_secs / d).clamp(0.0, 1.0)
}

/// Whether drawing with `uniforms` samples either Kawase-blurred texture: a FitBlur
/// layer needs its backdrop blur, and Blur-Dissolve samples both blurred textures
/// directly even in Fill/Stretch modes. Hosts must precompute the blur in both cases;
/// keying it on the fit mode alone leaves stale (or black) blurred textures under a
/// blur-dissolve transition.
pub fn uniforms_need_blur(uniforms: &CompositorUniforms) -> bool {
    uniforms.transition_mode == TransitionMode::BlurDissolve as u32
        || uniforms.from_fit_mode == FitMode::FitBlur as u32
        || uniforms.to_fit_mode == FitMode::FitBlur as u32
}

/// What `sample_fitted_layer` in `compositor.wgsl` samples for a given screen UV.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FittedSample {
    /// Sample the sharp layer texture at this UV.
    Sharp([f32; 2]),
    /// Sample the Kawase-blurred backdrop at this UV (result dimmed by 0.78).
    Blurred([f32; 2]),
    /// Opaque black bar.
    Black,
}

/// Exact CPU mirror of `sample_fitted_layer` in `compositor.wgsl`.
pub fn fitted_layer_sample(
    screen_uv: [f32; 2],
    img_aspect: f32,
    fit_mode: FitMode,
    u: &CompositorUniforms,
) -> FittedSample {
    let finite_or = |v: f32, default: f32| if v.is_finite() { v } else { default };
    let clamp01 = |v: f32| finite_or(v, 0.5).clamp(0.0, 1.0);
    let zoom = finite_or(u.zoom, 1.0).max(0.05);
    let screen_uv = [finite_or(screen_uv[0], 0.0), finite_or(screen_uv[1], 0.0)];
    // Mirror `canvas_uv` in `compositor.wgsl`: span mode maps the
    // monitor-local UV into the shared canvas sub-rectangle first
    // (`offset + uv * scale`), and zoom/offset act in canvas space.
    let canvas_uv = [
        finite_or(u.span_offset_x, 0.0) + screen_uv[0] * finite_or(u.span_scale_x, 1.0),
        finite_or(u.span_offset_y, 0.0) + screen_uv[1] * finite_or(u.span_scale_y, 1.0),
    ];
    let centered = [
        (canvas_uv[0] - 0.5) / zoom - finite_or(u.offset_x, 0.0) * 0.5,
        (canvas_uv[1] - 0.5) / zoom - finite_or(u.offset_y, 0.0) * 0.5,
    ];

    if fit_mode == FitMode::Stretch {
        return FittedSample::Sharp([clamp01(centered[0] + 0.5), clamp01(centered[1] + 0.5)]);
    }

    let monitor_aspect = if u.monitor_aspect.is_finite() && u.monitor_aspect > 0.0 {
        u.monitor_aspect
    } else {
        1.0
    };
    let img_aspect = if img_aspect.is_finite() && img_aspect > 0.0 {
        img_aspect
    } else {
        1.0
    };
    let ratio = monitor_aspect / img_aspect.max(0.001);
    // Cover scale (Fill + backdrop) and contain scale (Fit) are reciprocal-per-axis choices.
    let cover_scale = if ratio > 1.0 {
        [1.0, 1.0 / ratio]
    } else {
        [ratio, 1.0]
    };

    if fit_mode == FitMode::Fill {
        return FittedSample::Sharp([
            clamp01(centered[0] * cover_scale[0] + 0.5),
            clamp01(centered[1] * cover_scale[1] + 0.5),
        ]);
    }

    let fit_scale = if ratio > 1.0 {
        [ratio, 1.0]
    } else {
        [1.0, 1.0 / ratio]
    };
    let uv_fit = [
        centered[0] * fit_scale[0] + 0.5,
        centered[1] * fit_scale[1] + 0.5,
    ];
    let in_bounds = (0.0..=1.0).contains(&uv_fit[0]) && (0.0..=1.0).contains(&uv_fit[1]);

    if in_bounds {
        FittedSample::Sharp(uv_fit)
    } else if fit_mode == FitMode::FitBlur {
        // Mirror `sample_fitted_layer` in compositor.wgsl: the backdrop
        // UV derives from `centered` (zoom/offset applied), not raw
        // screen UV, or the blur seams against the fitted edge under
        // zoom/pan.
        FittedSample::Blurred([
            clamp01(centered[0] * cover_scale[0] + 0.5),
            clamp01(centered[1] * cover_scale[1] + 0.5),
        ])
    } else {
        FittedSample::Black
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round27_fitted_layer_sample_applies_span_uniforms() {
        // Span mode: canvas_uv = offset + uv * scale (mirrors
        // `canvas_uv` in `compositor.wgsl` line 53) before the
        // zoom/offset centring. monitor/img aspects are 1 and zoom 1,
        // so Stretch maps canvas UV straight through clamped.
        let mut u = CompositorUniforms::default();
        u.span_offset_x = 0.25;
        u.span_offset_y = 0.5;
        u.span_scale_x = 0.5;
        u.span_scale_y = 0.25;
        let got = fitted_layer_sample([0.5, 0.5], 1.0, FitMode::Stretch, &u);
        // canvas = (0.25 + 0.5*0.5, 0.5 + 0.5*0.25) = (0.5, 0.625)
        assert_eq!(got, FittedSample::Sharp([0.5, 0.625]));
        // Identity span (the default) leaves the mapping unchanged.
        let plain = fitted_layer_sample(
            [0.5, 0.5],
            1.0,
            FitMode::Stretch,
            &CompositorUniforms::default(),
        );
        assert_eq!(plain, FittedSample::Sharp([0.5, 0.5]));
    }
}
