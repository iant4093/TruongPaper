// src-tauri/examples/wallpaper_smoke.rs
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

        let (device, _queue) = adapter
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
        let model3d = make_module(
            "model3d_bounded.wgsl",
            &truongpaper_renderer::blend_bounded_wgsl(
                truongpaper_renderer::model3d::SHADER,
                truongpaper_renderer::BlendMode::Additive,
            ),
        );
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
            let composite_bounded = make_module(
                &format!("scene_composite_bounded_{blend:?}"),
                &truongpaper_renderer::blend_bounded_wgsl(
                    truongpaper_renderer::scene_renderer::SCENE_COMPOSITE_WGSL,
                    blend,
                ),
            );
            let particle_bounded = make_module(
                &format!("scene_particle_bounded_{blend:?}"),
                &truongpaper_renderer::blend_bounded_wgsl(
                    truongpaper_renderer::scene_renderer::SCENE_PARTICLE_WGSL,
                    blend,
                ),
            );
            bounded_blends.push((blend, composite_bounded, particle_bounded));
        }

        const TARGET: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
        // SpriteParticleVertex layout consumed by particle_refract's vs_main.
        const PARTICLE_ATTRS: &[wgpu::VertexAttribute] = &[
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 28,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 44,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 60,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        let particle_layout = wgpu::VertexBufferLayout {
            array_stride: 68,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: PARTICLE_ATTRS,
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

        let mut pipelines: Vec<wgpu::RenderPipeline> = Vec::new();
        let mut build = |label: String,
                         module: &wgpu::ShaderModule,
                         vertex: &str,
                         fragment: &str,
                         buffers: &[wgpu::VertexBufferLayout],
                         layout: Option<&wgpu::PipelineLayout>,
                         blend: Option<wgpu::BlendState>,
                         depth_stencil: Option<wgpu::DepthStencilState>| {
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
                            format: TARGET,
                            blend,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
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
            None,
            None,
            None,
        );
        build(
            "kawase fs_upsample".into(),
            &modules[kawase].1,
            "vs_main",
            "fs_upsample",
            &[],
            None,
            None,
            None,
        );
        build(
            "compositor".into(),
            &modules[compositor].1,
            "vs_main",
            "fs_main",
            &[],
            None,
            None,
            None,
        );
        for stage in [
            "fs_threshold_downsample",
            "fs_downsample_blur",
            "fs_blur",
            "fs_combine",
        ] {
            build(
                format!("bloom {stage}"),
                &modules[bloom].1,
                "vs_main",
                stage,
                &[],
                None,
                None,
                None,
            );
        }
        build(
            "particle_refract".into(),
            &modules[refract].1,
            "vs_main",
            "fs_main",
            &[particle_layout.clone()],
            None,
            None,
            None,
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
            );
            build(
                format!("scene_particle bounded {blend:?}"),
                &modules[particle_bounded].1,
                "vs_main",
                "fs_main",
                &[particle_layout.clone()],
                Some(&simple_pipeline_layout),
                blend.to_wgpu_blend(),
                None,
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
        );
        // Model3d (production `ensure_pipeline`: bounded variant
        // module, explicit BGL, additive blend, depth32 attachment).
        build(
            "model3d".into(),
            &modules[model3d].1,
            "vs_main",
            "fs_main",
            &[model_layout.clone()],
            Some(&model_pipeline_layout),
            truongpaper_renderer::BlendMode::Additive.to_wgpu_blend(),
            Some(wgpu::DepthStencilState {
                format: truongpaper_renderer::model3d::DEPTH_FORMAT,
                depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: Default::default(),
            }),
        );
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
