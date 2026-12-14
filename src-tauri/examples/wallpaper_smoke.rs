// src-tauri/examples/wallpaper_smoke.rs

/// RAII cleanup for the smoke temp directory: pre-cleans any stale
/// directory left by a crashed run with a reused pid, and removes the
/// directory on every exit path (success, `?` early returns, panics)
/// instead of only the two hand-placed removals the success/warnings
/// paths had.
struct SmokeDirGuard(std::path::PathBuf);

impl SmokeDirGuard {
    fn new(path: std::path::PathBuf) -> Self {
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }
}

impl Drop for SmokeDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let probe_mode = std::env::var("TRUONGPAPER_SMOKE_PROBE").as_deref() == Ok("1");
    println!("[wallpaper_smoke] Starting smoke check (probe_mode = {probe_mode})...");

    // 1. Validate headless wgpu adapter + shader module compilation.
    // Every bundled WGSL module gets a compilation-info check AND real
    // render pipelines for its entry points, inside a validation error
    // scope: `create_shader_module` alone never fails on broken WGSL
    // (errors surface asynchronously), so a broken shader used to pass
    // CI silently. Any error-severity message or scoped validation
    // error fails this check.
    pollster::block_on(async {
        let instance = wgpu::Instance::default();
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: false,
            })
            .await
            .ok_or("No compatible wgpu adapter found on runner")?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default(), None)
            .await?;

        device.push_error_scope(wgpu::ErrorFilter::Validation);

        // (label, module, [(vertex entry, fragment entry, needs vertex buffers)])
        let mut modules: Vec<(String, wgpu::ShaderModule)> = Vec::new();
        let mut make_module = |label: &str, source: &str| -> usize {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(source.into()),
            });
            modules.push((label.to_string(), module));
            modules.len() - 1
        };
        let kawase = make_module("kawase_blur.wgsl", truongpaper_renderer::KAWASE_BLUR_WGSL);
        let compositor = make_module("compositor.wgsl", truongpaper_renderer::COMPOSITOR_WGSL);
        let bloom = make_module("bloom.wgsl", truongpaper_renderer::BLOOM_WGSL);
        let refract = make_module(
            "particle_refract.wgsl",
            truongpaper_renderer::scene_renderer::SCENE_PARTICLE_REFRACT_WGSL,
        );
        let composite = make_module(
            "scene_composite.wgsl",
            truongpaper_renderer::scene_renderer::SCENE_COMPOSITE_WGSL,
        );
        let _scene_particle = make_module(
            "scene_particle.wgsl",
            truongpaper_renderer::scene_renderer::SCENE_PARTICLE_WGSL,
        );
        let overlay = make_module("photo_overlay.wgsl", truongpaper_renderer::OVERLAY_WGSL);
        // Model3d shader in its production bounded variant: the
        // half-range (±32752) source clamp `ensure_pipeline` builds via
        // its inline replaces is exactly `blend_bounded_wgsl(..,
        // Additive)` applied to the model shader (which carries only
        // the TP_BLEND_SRC_* constants).
        let model3d_bounded_src = truongpaper_renderer::blend_bounded_wgsl(
            truongpaper_renderer::model3d::SHADER,
            truongpaper_renderer::BlendMode::Additive,
        );
        // The bounded rewrite must actually land (output != input):
        // a silent no-op rewrite would validate the unbounded shader
        // while production draws the bounded variant.
        if model3d_bounded_src == truongpaper_renderer::model3d::SHADER {
            return Err("bounded rewrite did not land for model3d".into());
        }
        let model3d = make_module("model3d_bounded.wgsl", &model3d_bounded_src);
        // Bounded-rewrite modules for every blend mode, created up
        // front (module indices kept for the pipeline loop below —
        // `make_module` mutably borrows `modules`, so it cannot be
        // called between `&modules[i]` pipeline builds).
        let mut bounded_blends: Vec<(truongpaper_renderer::BlendMode, usize, usize)> = Vec::new();
        for blend in [
            truongpaper_renderer::BlendMode::Normal,
            truongpaper_renderer::BlendMode::Translucent,
            truongpaper_renderer::BlendMode::Additive,
            truongpaper_renderer::BlendMode::Multiply,
            truongpaper_renderer::BlendMode::Screen,
        ] {
            // Assert the bounded rewrite landed (output != input) for
            // both variants: a no-op rewrite must fail the smoke, not
            // silently validate the unbounded shader instead.
            let composite_bounded_src = truongpaper_renderer::blend_bounded_wgsl(
                truongpaper_renderer::scene_renderer::SCENE_COMPOSITE_WGSL,
                blend,
            );
            if composite_bounded_src == truongpaper_renderer::scene_renderer::SCENE_COMPOSITE_WGSL {
                return Err(
                    format!("bounded rewrite did not land for scene_composite {blend:?}").into(),
                );
            }
            let composite_bounded = make_module(
                &format!("scene_composite_bounded_{blend:?}"),
                &composite_bounded_src,
            );
            let particle_bounded_src = truongpaper_renderer::blend_bounded_wgsl(
                truongpaper_renderer::scene_renderer::SCENE_PARTICLE_WGSL,
                blend,
            );
            if particle_bounded_src == truongpaper_renderer::scene_renderer::SCENE_PARTICLE_WGSL {
                return Err(
                    format!("bounded rewrite did not land for scene_particle {blend:?}").into(),
                );
            }
            let particle_bounded = make_module(
                &format!("scene_particle_bounded_{blend:?}"),
                &particle_bounded_src,
            );
            bounded_blends.push((blend, composite_bounded, particle_bounded));
        }

        const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
        // SpriteParticleVertex layout consumed by particle_refract's vs_main:
        // the PRODUCTION attribute array from the renderer (not a local
        // hand copy), so a layout change in production is validated here.
        let particle_layout = wgpu::VertexBufferLayout {
            array_stride: 68,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &truongpaper_renderer::scene_renderer::PARTICLE_ATTRS,
        };
        // LayerVertex layout consumed by scene_composite's vs_main
        // (@location(0) vec3 position, @location(1) vec2 uv).
        const COMPOSITE_ATTRS: &[wgpu::VertexAttribute] = &[
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        let composite_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<truongpaper_renderer::LayerVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: COMPOSITE_ATTRS,
        };

        // Explicit bind-group/pipeline layouts matching production
        // entries (instead of auto layouts): the scene simple layout
        // (`simple_layout_entries`, reused from the renderer), the
        // color-blend backdrop layout (group 1 of `fs_layer_color`),
        // the photo-overlay entries (`PhotoOverlay::new`), and the
        // model3d entries (`ModelResources::new`).
        let simple_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_simple_bgl"),
            entries: &truongpaper_renderer::simple_layout_entries(),
        });
        let simple_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("scene_simple_layout"),
                bind_group_layouts: &[&simple_layout],
                push_constant_ranges: &[],
            });
        let backdrop_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_color_blend_backdrop"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let layer_color_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_layer_color_layout"),
            bind_group_layouts: &[&simple_layout, &backdrop_layout],
            push_constant_ranges: &[],
        });
        let overlay_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("photo_overlay"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let overlay_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("photo_overlay"),
                bind_group_layouts: &[&overlay_bgl],
                push_constant_ranges: &[],
            });
        let model_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("model3d_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let model_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("model3d_layout"),
                bind_group_layouts: &[&model_bgl],
                push_constant_ranges: &[],
            });
        // ModelVertex layout consumed by model3d's vs_main (production
        // `ensure_pipeline` attrs, stride = size_of::<ModelVertex>()).
        const MODEL_ATTRS: &[wgpu::VertexAttribute] = &[
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        let model_layout = wgpu::VertexBufferLayout {
            array_stride: 32,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: MODEL_ATTRS,
        };

        // Production layouts/formats for the compositor-family passes
        // (imported entry helpers from the renderer, matching
        // `CompositorPipeline::new` / `build_bloom` /
        // `ensure_refract_pipeline`): building these with auto layouts
        // at Rgba8 left the production bind-group shapes, HDR target
        // format and per-stage blends unvalidated.
        let blur_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blur_bgl"),
            entries: &truongpaper_renderer::blur_bind_group_layout_entries(),
        });
        let blur_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blur_pipeline_layout"),
            bind_group_layouts: &[&blur_bgl],
            push_constant_ranges: &[],
        });
        let compositor_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compositor_bgl"),
            entries: &truongpaper_renderer::compositor_bind_group_layout_entries(),
        });
        let comp_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor_pipeline_layout"),
            bind_group_layouts: &[&compositor_bgl],
            push_constant_ranges: &[],
        });
        let bloom_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_bloom_bgl"),
            entries: &truongpaper_renderer::bloom_bind_group_layout_entries(),
        });
        let bloom_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("scene_bloom_layout"),
                bind_group_layouts: &[&bloom_bgl],
                push_constant_ranges: &[],
            });
        let refract_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_particle_refract_bgl"),
            entries: &truongpaper_renderer::particle_refract_bind_group_layout_entries(),
        });
        let refract_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("scene_particle_refract_layout"),
                bind_group_layouts: &[&simple_layout, &refract_bgl],
                push_constant_ranges: &[],
            });
        // Production target formats: blur ping-pong targets are
        // Rgba8UnormSrgb, the compositor draws to the surface format
        // (Rgba8UnormSrgb standing in here), and the scene/bloom/
        // refract targets are HDR (Rgba16Float).
        const BLUR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
        const SURFACE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
        const HDR_FORMAT: wgpu::TextureFormat = truongpaper_renderer::scene_renderer::HDR_FORMAT;

        let mut pipelines: Vec<wgpu::RenderPipeline> = Vec::new();
        let mut build = |label: String,
                         module: &wgpu::ShaderModule,
                         vertex: &str,
                         fragment: &str,
                         buffers: &[wgpu::VertexBufferLayout],
                         layout: Option<&wgpu::PipelineLayout>,
                         blend: Option<wgpu::BlendState>,
                         depth_stencil: Option<wgpu::DepthStencilState>,
                         format: wgpu::TextureFormat,
                         primitive: wgpu::PrimitiveState| {
            pipelines.push(
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&label),
                    layout,
                    vertex: wgpu::VertexState {
                        module,
                        entry_point: Some(vertex),
                        buffers,
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module,
                        entry_point: Some(fragment),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive,
                    depth_stencil,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                }),
            );
        };
        build(
            "kawase fs_downsample".into(),
            &modules[kawase].1,
            "vs_main",
            "fs_downsample",
            &[],
            Some(&blur_pipeline_layout),
            None,
            None,
            BLUR_FORMAT,
            wgpu::PrimitiveState::default(),
        );
        build(
            "kawase fs_upsample".into(),
            &modules[kawase].1,
            "vs_main",
            "fs_upsample",
            &[],
            Some(&blur_pipeline_layout),
            None,
            None,
            BLUR_FORMAT,
            wgpu::PrimitiveState::default(),
        );
        build(
            "compositor".into(),
            &modules[compositor].1,
            "vs_main",
            "fs_main",
            &[],
            Some(&comp_pipeline_layout),
            None,
            None,
            SURFACE_FORMAT,
            wgpu::PrimitiveState::default(),
        );
        // Production surfaces are often Bgra8UnormSrgb (Windows/macOS
        // swapchains): when the adapter offers that format as a render
        // attachment, the compositor + photo-overlay pipelines must
        // also build at the BGRA pairing, not only RGBA.
        let bgra_srgb_offered = adapter
            .get_texture_format_features(wgpu::TextureFormat::Bgra8UnormSrgb)
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
        if bgra_srgb_offered {
            build(
                "compositor @ bgra8unormsrgb".into(),
                &modules[compositor].1,
                "vs_main",
                "fs_main",
                &[],
                Some(&comp_pipeline_layout),
                None,
                None,
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::PrimitiveState::default(),
            );
        }
        // Bloom stages carry their plan blends (Normal replace for the
        // threshold/blur stages, Additive for the combine) on HDR.
        for (stage, stage_blend) in [
            (
                "fs_threshold_downsample",
                truongpaper_renderer::BlendMode::Normal,
            ),
            (
                "fs_downsample_blur",
                truongpaper_renderer::BlendMode::Normal,
            ),
            ("fs_blur", truongpaper_renderer::BlendMode::Normal),
            ("fs_combine", truongpaper_renderer::BlendMode::Additive),
        ] {
            build(
                format!("bloom {stage}"),
                &modules[bloom].1,
                "vs_main",
                stage,
                &[],
                Some(&bloom_pipeline_layout),
                stage_blend.to_wgpu_blend(),
                None,
                HDR_FORMAT,
                wgpu::PrimitiveState::default(),
            );
        }
        build(
            "particle_refract".into(),
            &modules[refract].1,
            "vs_main",
            "fs_main",
            &[particle_layout.clone()],
            Some(&refract_pipeline_layout),
            // Production refract blend: the refracted colour already
            // carries the scene alpha — keep destination alpha.
            Some(wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::SrcAlpha,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
            }),
            None,
            HDR_FORMAT,
            wgpu::PrimitiveState::default(),
        );
        // Bounded rewrites with explicit production layouts: every
        // blend mode's `blend_bounded_wgsl` variant of the composite
        // `fs_main` and particle shaders, built with the scene simple
        // layout (`ensure_composite_pipeline` /
        // `ensure_particle_pipeline` entries) and the production
        // per-blend hardware blend state. Building only the shared
        // unbounded modules (auto layout) left the bounded variants —
        // the ones production actually draws with — unvalidated.
        for &(blend, composite_bounded, particle_bounded) in &bounded_blends {
            build(
                format!("scene_composite bounded {blend:?} fs_main"),
                &modules[composite_bounded].1,
                "vs_main",
                "fs_main",
                &[composite_layout.clone()],
                Some(&simple_pipeline_layout),
                blend.to_wgpu_blend(),
                None,
                HDR_FORMAT,
                wgpu::PrimitiveState::default(),
            );
            // Production also builds the Normal composite at the
            // (8-bit) FBO format (`ensure_composite_pipeline(device,
            // FBO_FORMAT, BlendMode::Normal)` at load) and at every
            // named effect-FBO format (`ensure_composite_pipeline`
            // per plan FBO at load): validate those format pairings
            // too, not only the HDR one.
            if matches!(blend, truongpaper_renderer::BlendMode::Normal) {
                for (tag, format) in [
                    ("FBO", truongpaper_renderer::scene_renderer::FBO_FORMAT),
                    ("r8", wgpu::TextureFormat::R8Unorm),
                    ("rg88", wgpu::TextureFormat::Rg8Unorm),
                    ("r16f", wgpu::TextureFormat::R16Float),
                    ("rg1616f", wgpu::TextureFormat::Rg16Float),
                ] {
                    build(
                        format!("scene_composite bounded Normal fs_main @{tag}"),
                        &modules[composite_bounded].1,
                        "vs_main",
                        "fs_main",
                        &[composite_layout.clone()],
                        Some(&simple_pipeline_layout),
                        blend.to_wgpu_blend(),
                        None,
                        format,
                        wgpu::PrimitiveState::default(),
                    );
                }
            }
            build(
                format!("scene_particle bounded {blend:?}"),
                &modules[particle_bounded].1,
                "vs_main",
                "fs_main",
                &[particle_layout.clone()],
                Some(&simple_pipeline_layout),
                blend.to_wgpu_blend(),
                None,
                HDR_FORMAT,
                wgpu::PrimitiveState::default(),
            );
        }
        // Scene composite `fs_layer_color`: production builds this from
        // the SHARED module with the simple + backdrop (group 1)
        // layouts (it clamps its own output in-shader).
        build(
            "scene_composite fs_layer_color".into(),
            &modules[composite].1,
            "vs_main",
            "fs_layer_color",
            &[composite_layout.clone()],
            Some(&layer_color_layout),
            truongpaper_renderer::BlendMode::Normal.to_wgpu_blend(),
            None,
            HDR_FORMAT,
            wgpu::PrimitiveState::default(),
        );
        // Photo overlay caption strip (production `PhotoOverlay::new`
        // entries + alpha blending).
        build(
            "photo_overlay".into(),
            &modules[overlay].1,
            "vs_main",
            "fs_main",
            &[],
            Some(&overlay_pipeline_layout),
            Some(wgpu::BlendState::ALPHA_BLENDING),
            None,
            TARGET,
            wgpu::PrimitiveState::default(),
        );
        // Production draws the overlay into the surface format, which
        // is Rgba8UnormSrgb on most adapters: validate that pairing
        // too, not only the linear TARGET above (and BGRA below).
        let rgba_srgb_offered = adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8UnormSrgb)
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
        if rgba_srgb_offered {
            build(
                "photo_overlay @ rgba8unormsrgb".into(),
                &modules[overlay].1,
                "vs_main",
                "fs_main",
                &[],
                Some(&overlay_pipeline_layout),
                Some(wgpu::BlendState::ALPHA_BLENDING),
                None,
                wgpu::TextureFormat::Rgba8UnormSrgb,
                wgpu::PrimitiveState::default(),
            );
        }
        if bgra_srgb_offered {
            build(
                "photo_overlay @ bgra8unormsrgb".into(),
                &modules[overlay].1,
                "vs_main",
                "fs_main",
                &[],
                Some(&overlay_pipeline_layout),
                Some(wgpu::BlendState::ALPHA_BLENDING),
                None,
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::PrimitiveState::default(),
            );
        }
        // Model3d (production `ensure_pipeline`: bounded variant
        // module, explicit BGL, additive OVER blend — colour
        // SrcAlpha/One with the alpha channel OVER, not
        // `BlendMode::Additive`'s SrcAlpha/One alpha — HDR target
        // format, depth32 attachment, and the production front-face /
        // cull state: baseline unmirrored is CW front face with back
        // culling, mirrored flips to CCW).
        let model_additive_blend = Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::OVER,
        });
        for (label, front_face) in [
            ("model3d", wgpu::FrontFace::Cw),
            ("model3d mirrored", wgpu::FrontFace::Ccw),
        ] {
            build(
                label.into(),
                &modules[model3d].1,
                "vs_main",
                "fs_main",
                &[model_layout.clone()],
                Some(&model_pipeline_layout),
                model_additive_blend,
                Some(wgpu::DepthStencilState {
                    format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                    depth_write_enabled: true,
                    depth_compare: wgpu::CompareFunction::LessEqual,
                    stencil: wgpu::StencilState::default(),
                    bias: Default::default(),
                }),
                HDR_FORMAT,
                wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    front_face,
                    cull_mode: Some(wgpu::Face::Back),
                    ..Default::default()
                },
            );
        }
        // Production `ensure_pipeline` also keys pipelines by material
        // blend (Opaque = no blend state, Alpha = ALPHA_BLENDING) and
        // cull mode (None/Back/Front): validate every Opaque/Alpha ×
        // cull pairing on the same bounded model module, not only the
        // additive/back-cull variant built above.
        for (blend_label, blend_state) in [
            ("opaque", None),
            ("alpha", Some(wgpu::BlendState::ALPHA_BLENDING)),
        ] {
            for (cull_label, cull_mode) in [
                ("none", None),
                ("back", Some(wgpu::Face::Back)),
                ("front", Some(wgpu::Face::Front)),
            ] {
                build(
                    format!("model3d {blend_label} cull_{cull_label}"),
                    &modules[model3d].1,
                    "vs_main",
                    "fs_main",
                    &[model_layout.clone()],
                    Some(&model_pipeline_layout),
                    blend_state,
                    Some(wgpu::DepthStencilState {
                        format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                        depth_write_enabled: true,
                        depth_compare: wgpu::CompareFunction::LessEqual,
                        stencil: wgpu::StencilState::default(),
                        bias: Default::default(),
                    }),
                    HDR_FORMAT,
                    wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        front_face: wgpu::FrontFace::Cw,
                        cull_mode,
                        ..Default::default()
                    },
                );
            }
        }
        // Production `ensure_pipeline` also keys by depth-test off
        // (`CompareFunction::Always` + depth-write disabled, for
        // materials without depthtest/depthwrite) and by the mirrored
        // front face combined with the opaque/alpha blends — validate
        // those pairings too, not only LessEqual+write at CW.
        for (front_label, front_face) in
            [("cw", wgpu::FrontFace::Cw), ("ccw", wgpu::FrontFace::Ccw)]
        {
            for (blend_label, blend_state) in [
                ("opaque", None),
                ("alpha", Some(wgpu::BlendState::ALPHA_BLENDING)),
                ("additive", model_additive_blend),
            ] {
                build(
                    format!("model3d {front_label} {blend_label} always-nodepthwrite"),
                    &modules[model3d].1,
                    "vs_main",
                    "fs_main",
                    &[model_layout.clone()],
                    Some(&model_pipeline_layout),
                    blend_state,
                    Some(wgpu::DepthStencilState {
                        format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                        depth_write_enabled: false,
                        depth_compare: wgpu::CompareFunction::Always,
                        stencil: wgpu::StencilState::default(),
                        bias: Default::default(),
                    }),
                    HDR_FORMAT,
                    wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        front_face,
                        cull_mode: Some(wgpu::Face::Back),
                        ..Default::default()
                    },
                );
                // Mirrored (CCW) opaque/alpha at the depth-tested
                // pairing as well (additive CCW is built above).
                if front_face == wgpu::FrontFace::Ccw && blend_label != "additive" {
                    build(
                        format!("model3d ccw {blend_label} depthwrite"),
                        &modules[model3d].1,
                        "vs_main",
                        "fs_main",
                        &[model_layout.clone()],
                        Some(&model_pipeline_layout),
                        blend_state,
                        Some(wgpu::DepthStencilState {
                            format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                            depth_write_enabled: true,
                            depth_compare: wgpu::CompareFunction::LessEqual,
                            stencil: wgpu::StencilState::default(),
                            bias: Default::default(),
                        }),
                        HDR_FORMAT,
                        wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleList,
                            front_face,
                            cull_mode: Some(wgpu::Face::Back),
                            ..Default::default()
                        },
                    );
                }
            }
        }

        // Full cross-product of the remaining production pipeline-key
        // dimensions the loops above only sampled diagonally:
        // depth-test × depth-write are INDEPENDENT keys (only the
        // test+write and no-test+no-write pairings were built), and
        // the mirrored CCW front face was only built with Back cull
        // (Front/None cull pairings missing). One representative
        // blend (opaque) over every depth pair × front face × cull.
        for (depth_label, depth_compare, depth_write) in [
            ("test-write", wgpu::CompareFunction::LessEqual, true),
            ("test-nowrap", wgpu::CompareFunction::LessEqual, false),
            ("notest-write", wgpu::CompareFunction::Always, true),
            ("notest-nowrap", wgpu::CompareFunction::Always, false),
        ] {
            for (front_label, front_face) in
                [("cw", wgpu::FrontFace::Cw), ("ccw", wgpu::FrontFace::Ccw)]
            {
                for (cull_label, cull_mode) in [
                    ("none", None),
                    ("back", Some(wgpu::Face::Back)),
                    ("front", Some(wgpu::Face::Front)),
                ] {
                    build(
                        format!(
                            "model3d cross {front_label} opaque cull_{cull_label} {depth_label}"
                        ),
                        &modules[model3d].1,
                        "vs_main",
                        "fs_main",
                        &[model_layout.clone()],
                        Some(&model_pipeline_layout),
                        None,
                        Some(wgpu::DepthStencilState {
                            format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                            depth_write_enabled: depth_write,
                            depth_compare,
                            stencil: wgpu::StencilState::default(),
                            bias: Default::default(),
                        }),
                        HDR_FORMAT,
                        wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleList,
                            front_face,
                            cull_mode,
                            ..Default::default()
                        },
                    );
                }
            }
        }

        // Production WE-pass pipeline through the real load path: a
        // bundled stock effect (tint) on a composition group, loaded
        // via `SceneGraph::load` + `SceneRenderer::load` from the
        // bundled core assets and rendered once — this compiles the
        // effect's GLSL through the production preprocessor/`naga`
        // path and builds its pipelines, which the hand-built WGSL
        // modules above never exercise.
        {
            let smoke_dir =
                std::env::temp_dir().join(format!("truongpaper-smoke-we-{}", std::process::id()));
            // Pre-clean a stale dir from a crashed run with a reused
            // pid; the guard removes it on every exit path below
            // (write/load `?` returns included), not just on success.
            let _smoke_guard = SmokeDirGuard::new(smoke_dir.clone());
            let write = |rel: &str, content: &str| -> Result<(), Box<dyn std::error::Error>> {
                let path = smoke_dir.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, content)?;
                Ok(())
            };
            write(
                "models/solid.json",
                r#"{ "solidlayer": true, "width": 8, "height": 8 }"#,
            )?;
            write(
                "core/models/util/composelayer.json",
                r#"{ "passthrough": true, "autosize": true }"#,
            )?;
            write(
                "scene.json",
                r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "bloom": true, "bloomstrength": 2.0, "bloomthreshold": 0.05,
                       "clearcolor": "0 0 0" },
                "objects": [
                  { "id": 1, "name": "Group", "image": "models/util/composelayer.json",
                    "origin": "48 32 0", "size": "32 64", "copybackground": false,
                    "effects": [ { "file": "effects/tint/effect.json", "passes": [
                        { "constantshadervalues": { "color": "1 0 0", "alpha": 1.0 } } ] } ] },
                  { "id": 2, "name": "Child", "image": "models/solid.json", "parent": 1,
                    "origin": "0 0 0", "size": "8 8", "color": "1 1 1" } ] }"#,
            )?;
            let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/core-assets/assets");
            let vfs = truongpaper_we_formats::WeVirtualFileSystem::mount(
                smoke_dir.clone(),
                smoke_dir.join("core"),
            )
            .with_bundled_assets_dir(Some(bundled));
            let monitor = {
                let mut cam = truongpaper_renderer::CameraState::new();
                cam.pointer.x = 64.0;
                cam.pointer.y = 64.0;
                cam.pointer
            };
            let graph = truongpaper_renderer::SceneGraph::load(&vfs, "scene.json", None, monitor)
                .map_err(|e| format!("production WE scene load failed: {e}"))?;
            if !graph.warnings.is_empty() {
                return Err(
                    format!("production WE scene graph warnings: {:?}", graph.warnings).into(),
                );
            }
            if !graph.diagnostics.as_slice().is_empty() {
                return Err(format!(
                    "production WE scene graph diagnostics: {:?}",
                    graph.diagnostics.as_slice()
                )
                .into());
            }
            // Bloom must be planned (threshold/blur/combine passes)
            // for this scene, not silently disabled by the general
            // block spelling above.
            let bloom_plan = truongpaper_renderer::effect_chain::BloomPlan::from_general(
                &graph.scene.general,
                &graph.user_props,
                graph.scene_size,
            );
            if !bloom_plan.enabled || bloom_plan.passes.is_empty() {
                return Err(format!(
                    "production WE bloom plan not enabled: enabled={} passes={}",
                    bloom_plan.enabled,
                    bloom_plan.passes.len()
                )
                .into());
            }
            let mut renderer = truongpaper_renderer::SceneRenderer::new(
                &device,
                &queue,
                truongpaper_renderer::scene_renderer::HDR_FORMAT,
                graph.scene_size,
            );
            // Production load path: predecode textures off the render
            // thread, then load_with_decoded (like desktop_host), not
            // the synchronous decode-in-load path.
            let predecoded = truongpaper_renderer::predecode_textures(&vfs, &graph, &|| true);
            let warnings = renderer.load_with_decoded(&device, &queue, &vfs, &graph, predecoded);
            if !warnings.is_empty() {
                return Err(format!("production WE pass load warnings: {warnings:?}").into());
            }
            let render_diagnostics = renderer.diagnostics();
            if !render_diagnostics.is_empty() {
                return Err(
                    format!("production WE renderer diagnostics: {render_diagnostics:?}").into(),
                );
            }
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_we_target"),
                size: wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: truongpaper_renderer::scene_renderer::HDR_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&Default::default());
            let mut encoder = device.create_command_encoder(&Default::default());
            renderer.render(
                &device,
                &queue,
                &mut encoder,
                &view,
                &graph,
                &truongpaper_renderer::CameraState::new(),
                &truongpaper_renderer::FrameUniformInputs::default(),
            );
            // Read the HDR target back: the group's white child must
            // land tinted red by the bundled tint effect — a clean
            // load that silently never drew the effect (or drew the
            // child untinted) fails here, not just on warnings.
            let row_bytes = 64 * 8;
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_we_readback"),
                size: (row_bytes * 64) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::ImageCopyTexture {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::ImageCopyBuffer {
                    buffer: &buffer,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(row_bytes),
                        rows_per_image: Some(64),
                    },
                },
                wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(Some(encoder.finish()));
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::Maintain::Wait);
            let f16_to_f32 = |bits: u16| -> f32 {
                let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
                let exp = ((bits >> 10) & 0x1f) as i32;
                let frac = (bits & 0x3ff) as f32;
                match exp {
                    0 => sign * frac * 2f32.powi(-24),
                    31 => {
                        if frac == 0.0 {
                            sign * f32::INFINITY
                        } else {
                            f32::NAN
                        }
                    }
                    _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
                }
            };
            let (tinted_red, bloom_halo, max_red, halo_max) = {
                let data = slice.get_mapped_range();
                let mut tinted_red = false;
                let mut bloom_halo = false;
                let mut max_red = 0.0f32;
                let mut halo_max = 0.0f32;
                for (idx, px) in data.chunks_exact(8).enumerate() {
                    let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
                    let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
                    if r.is_finite() && r > max_red {
                        max_red = r;
                    }
                    if r > 0.5 && g < 0.25 && b < 0.25 {
                        tinted_red = true;
                    }
                    // Bloom halo: red bleed OUTSIDE the child's rect
                    // (child is 8x8 centred near (48, 32): cols
                    // 44..=51, rows 28..=36), bounded to a halo band
                    // around that rect — within 8px on every side,
                    // above and below included — so red elsewhere in
                    // the frame (a far-away red pixel in the same row
                    // band) cannot fake a halo. A red-dominant pixel
                    // in the band can only come from the bloom
                    // blur/combine, not the tint pass itself.
                    let (x, y) = ((idx % 64) as i32, (idx / 64) as i32);
                    let dx = if x < 44 {
                        44 - x
                    } else if x > 51 {
                        x - 51
                    } else {
                        0
                    };
                    let dy = if y < 28 {
                        28 - y
                    } else if y > 36 {
                        y - 36
                    } else {
                        0
                    };
                    let outside_child = (dx > 0 || dy > 0) && dx <= 8 && dy <= 8;
                    if outside_child && r > halo_max {
                        halo_max = r;
                    }
                    if outside_child && r > 0.02 && r > g * 2.0 && r > b * 2.0 {
                        bloom_halo = true;
                    }
                }
                (tinted_red, bloom_halo, max_red, halo_max)
            };
            if !tinted_red {
                return Err(format!(
                    "production WE tint pixel not found in readback (max_red={max_red})"
                )
                .into());
            }
            if !bloom_halo {
                return Err(format!(
                    "production WE bloom halo not found in readback (max_red={max_red}, halo_max={halo_max})"
                )
                .into());
            }
            // `_smoke_guard` removes the temp dir at block exit.
        }
        drop(pipelines);

        // Compilation info per module: any error-severity message fails.
        for (label, module) in &modules {
            let info = module.get_compilation_info().await;
            for msg in &info.messages {
                if msg.message_type == wgpu::CompilationMessageType::Error {
                    return Err(format!("{label}: shader error: {}", msg.message).into());
                }
            }
        }

        if let Some(err) = device.pop_error_scope().await {
            return Err(format!("shader/pipeline validation failed: {err}").into());
        }

        println!(
            "[wallpaper_smoke] wgpu adapter & shaders initialized: {:?}",
            adapter.get_info().name
        );
        drop(device);
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;

    // 2. On Windows, verify Progman HWND discovery
    #[cfg(target_os = "windows")]
    if probe_mode {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        let progman = unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) }?;
        if progman.0.is_null() {
            return Err("Progman HWND not found on Windows desktop".into());
        }
        println!(
            "[wallpaper_smoke] Verified Windows Progman HWND: {:?}",
            progman
        );
    }

    println!("[wallpaper_smoke] PASS");
    Ok(())
}
