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
        let _overlay = make_module("photo_overlay.wgsl", truongpaper_renderer::OVERLAY_WGSL);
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
        // (@location(0) vec3 position, @location(1) vec2 uv): the
        // PRODUCTION attrs + layout builder (not a hand copy), so a
        // production layout change is validated here.
        let composite_layout =
            truongpaper_renderer::layer_vertex_layout(&truongpaper_renderer::COMPOSITE_ATTRS);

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
        // Production backdrop entries (exported helper), not a hand copy.
        let backdrop_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("scene_color_blend_backdrop"),
            entries: &truongpaper_renderer::color_blend_backdrop_layout_entries(),
        });
        let layer_color_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene_layer_color_layout"),
            bind_group_layouts: &[&simple_layout, &backdrop_layout],
            push_constant_ranges: &[],
        });
        // Photo overlay: no hand-built layout here — the production
        // `PhotoOverlay::new` constructions below validate its entries.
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
        // ModelVertex layout consumed by model3d's vs_main: the
        // PRODUCTION attrs (not a hand copy), with the size/layout
        // asserted against the struct so a stride/offset drift fails
        // here even though both sides now share the const.
        assert_eq!(
            std::mem::size_of::<truongpaper_renderer::model3d::ModelVertex>(),
            32
        );
        assert_eq!(
            truongpaper_renderer::model3d::MODEL_VERTEX_ATTRS[0].offset,
            std::mem::offset_of!(truongpaper_renderer::model3d::ModelVertex, position) as u64
        );
        assert_eq!(
            truongpaper_renderer::model3d::MODEL_VERTEX_ATTRS[1].offset,
            std::mem::offset_of!(truongpaper_renderer::model3d::ModelVertex, normal) as u64
        );
        assert_eq!(
            truongpaper_renderer::model3d::MODEL_VERTEX_ATTRS[2].offset,
            std::mem::offset_of!(truongpaper_renderer::model3d::ModelVertex, uv) as u64
        );
        let model_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<truongpaper_renderer::model3d::ModelVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &truongpaper_renderer::model3d::MODEL_VERTEX_ATTRS,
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
            // Format-name mapping asserts (the plan-side strings the
            // FBO formats above are keyed by): canonical names, the
            // half-float spellings, case/whitespace tolerance, and
            // the unknown/empty fallbacks to Rgba8Unorm.
            for (name, expected) in [
                ("rgba8888", wgpu::TextureFormat::Rgba8Unorm),
                ("rgba_backbuffer", wgpu::TextureFormat::Rgba8Unorm),
                ("", wgpu::TextureFormat::Rgba8Unorm),
                ("r8", wgpu::TextureFormat::R8Unorm),
                ("rg88", wgpu::TextureFormat::Rg8Unorm),
                ("r16f", wgpu::TextureFormat::R16Float),
                ("rg1616f", wgpu::TextureFormat::Rg16Float),
                ("rgba16161616f", wgpu::TextureFormat::Rgba16Float),
                (" R16F ", wgpu::TextureFormat::R16Float),
                ("RGBA16161616F", wgpu::TextureFormat::Rgba16Float),
                ("no_such_format", wgpu::TextureFormat::Rgba8Unorm),
            ] {
                assert_eq!(
                    truongpaper_renderer::effect_chain::fbo_texture_format(name),
                    expected,
                    "fbo_texture_format({name:?})"
                );
            }
            assert_eq!(
                truongpaper_renderer::scene_renderer::HDR_FORMAT,
                wgpu::TextureFormat::Rgba16Float
            );
            assert_eq!(
                truongpaper_renderer::scene_renderer::FBO_FORMAT,
                wgpu::TextureFormat::Rgba8Unorm
            );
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
        // Photo overlay caption strip through the PRODUCTION builder
        // (`PhotoOverlay::new` builds its shader module, bind-group
        // layout, pipeline layout and pipeline internally — any
        // validation error surfaces in the error scope below) at the
        // linear target and, when offered, the sRGB surface formats
        // production actually draws into.
        let _overlay_prod = truongpaper_renderer::PhotoOverlay::new(&device, TARGET);
        let rgba_srgb_offered = adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8UnormSrgb)
            .allowed_usages
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
        if rgba_srgb_offered {
            let _overlay_srgb = truongpaper_renderer::PhotoOverlay::new(
                &device,
                wgpu::TextureFormat::Rgba8UnormSrgb,
            );
        }
        if bgra_srgb_offered {
            let _overlay_bgra = truongpaper_renderer::PhotoOverlay::new(
                &device,
                wgpu::TextureFormat::Bgra8UnormSrgb,
            );
        }
        // PhotoOverlay update/draw through the production paths (not
        // just construction): `update` rasterizes + uploads the caption
        // strip, `draw` composites it over a cleared target, and the
        // readback must show strip pixels when a system font is
        // available (the strip is a no-op without one). A second
        // identical `update` must report no change.
        {
            let mut overlay = truongpaper_renderer::PhotoOverlay::new(&device, TARGET);
            let text = truongpaper_renderer::OverlayText {
                time: Some("12:00".to_string()),
                date: Some("Monday".to_string()),
                album: None,
                exif: None,
            };
            if !overlay.update(&device, &queue, Some(&text), 256, 256) {
                return Err("photo overlay first update must report a change".into());
            }
            if overlay.update(&device, &queue, Some(&text), 256, 256) {
                return Err("photo overlay identical update must report no change".into());
            }
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_overlay_target"),
                size: wgpu::Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TARGET,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&Default::default());
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("smoke_overlay_clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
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
                let _ = &mut pass;
            }
            overlay.draw(&mut encoder, &view, 256, 256);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_overlay_readback"),
                size: (256 * 4 * 256) as u64,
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
                        bytes_per_row: Some(256 * 4),
                        rows_per_image: Some(256),
                    },
                },
                wgpu::Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(Some(encoder.finish()));
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::Maintain::Wait);
            let any_lit = {
                // RGB only, stride 4: the alpha channel is lit (255)
                // across the whole strip even when the overlay draws
                // nothing, so counting alpha passed a black draw.
                let data = slice.get_mapped_range();
                data.chunks_exact(4)
                    .any(|px| px[0] > 0 || px[1] > 0 || px[2] > 0)
            };
            // The strip rasterizes only with a system font; when one is
            // available the draw must land lit pixels, otherwise the
            // exercised draw is the documented no-op strip path.
            let font_available =
                truongpaper_renderer::photo_overlay::rasterize_overlay(&text, 256, 256).is_some();
            if font_available && !any_lit {
                return Err("photo overlay draw must light strip pixels".into());
            }
        }
        // Production CompositorPipeline draw: `new` +
        // `precompute_kawase_blur` (both targets) + `render_frame`
        // into a real surface-format texture, read back at the centre.
        // The hand-built pipeline above only validated the shader
        // module/layouts; a broken production bind-group/pipeline
        // wiring passed silently. Crossfade at progress 1 must land
        // the blue `to` image.
        {
            let mut pipeline = truongpaper_renderer::CompositorPipeline::new(
                &device,
                wgpu::TextureFormat::Rgba8UnormSrgb,
                64,
                64,
            );
            let solid =
                |label: &str, rgba: [u8; 4]| -> Result<wgpu::Texture, Box<dyn std::error::Error>> {
                    let mut pixels = Vec::with_capacity(64 * 64 * 4);
                    for _ in 0..64 * 64 {
                        pixels.extend_from_slice(&rgba);
                    }
                    truongpaper_renderer::upload_rgba_texture(
                        &device,
                        &queue,
                        &truongpaper_renderer::RgbaImageData {
                            width: 64,
                            height: 64,
                            pixels,
                        },
                        label,
                    )
                    .ok_or_else(|| format!("{label} upload failed").into())
                };
            let from_tex = solid("smoke_compositor_from", [255, 0, 0, 255])?;
            let to_tex = solid("smoke_compositor_to", [0, 0, 255, 255])?;
            let from_view = from_tex.create_view(&Default::default());
            let to_view = to_tex.create_view(&Default::default());
            let dest = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_compositor_dest"),
                size: wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let dest_view = dest.create_view(&Default::default());
            let mut encoder = device.create_command_encoder(&Default::default());
            pipeline.precompute_kawase_blur(&device, &mut encoder, &from_view, false);
            pipeline.precompute_kawase_blur(&device, &mut encoder, &to_view, true);
            let mut uniforms = truongpaper_renderer::CompositorUniforms::default();
            uniforms.monitor_aspect = 1.0;
            uniforms.from_image_aspect = 1.0;
            uniforms.to_image_aspect = 1.0;
            pipeline.render_frame(
                &device,
                &queue,
                &mut encoder,
                &from_view,
                &to_view,
                &dest_view,
                &uniforms,
            );
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_compositor_readback"),
                size: (64 * 4 * 64) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::ImageCopyTexture {
                    texture: &dest,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::ImageCopyBuffer {
                    buffer: &buffer,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(64 * 4),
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
            let centre = {
                let data = slice.get_mapped_range();
                let i = (32 * 64 + 32) * 4;
                [data[i], data[i + 1], data[i + 2], data[i + 3]]
            };
            if !(centre[0] < 64 && centre[1] < 64 && centre[2] > 191) {
                return Err(format!(
                    "compositor render_frame crossfade at progress 1 must land the blue to-image, got {centre:?}"
                )
                .into());
            }
            // The precomputed Kawase outputs must actually be SAMPLED,
            // not just encoded (the solids above blur to themselves):
            // a split black/white pattern has distinct sharp vs blurred
            // colours at the split. Crossfade (mode 0) at progress 0
            // samples the sharp texture (white just right of the split);
            // BlurDissolve (mode 1) at progress 0.5 samples BOTH blurred
            // textures and lands mid-grey there. A blur that never ran
            // (black) or copied the sharp input (white) misses the band.
            let pattern =
                |label: &str, invert: bool| -> Result<wgpu::Texture, Box<dyn std::error::Error>> {
                    let mut pixels = Vec::with_capacity(64 * 64 * 4);
                    for _y in 0..64 {
                        for x in 0..64 {
                            let v = if (x >= 32) != invert { 255 } else { 0 };
                            pixels.extend_from_slice(&[v, v, v, 255]);
                        }
                    }
                    truongpaper_renderer::upload_rgba_texture(
                        &device,
                        &queue,
                        &truongpaper_renderer::RgbaImageData {
                            width: 64,
                            height: 64,
                            pixels,
                        },
                        label,
                    )
                    .ok_or_else(|| format!("{label} upload failed").into())
                };
            // Distinct from/to patterns (inverted split): sampling
            // the same texture for both blurred outputs could not
            // tell which blurred target a mode-1 render sampled.
            let pat_tex = pattern("smoke_compositor_pattern", false)?;
            let pat_view = pat_tex.create_view(&Default::default());
            let to_pat_tex = pattern("smoke_compositor_pattern_to", true)?;
            let to_pat_view = to_pat_tex.create_view(&Default::default());
            let read_centre_right = |mut encoder: wgpu::CommandEncoder| -> [u8; 4] {
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("smoke_compositor_pattern_readback"),
                    size: (64 * 4 * 64) as u64,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                encoder.copy_texture_to_buffer(
                    wgpu::ImageCopyTexture {
                        texture: &dest,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::ImageCopyBuffer {
                        buffer: &buffer,
                        layout: wgpu::ImageDataLayout {
                            offset: 0,
                            bytes_per_row: Some(64 * 4),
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
                let pixel = {
                    let data = slice.get_mapped_range();
                    let i = (32 * 64 + 33) * 4;
                    [data[i], data[i + 1], data[i + 2], data[i + 3]]
                };
                drop(slice);
                pixel
            };
            let mut pat_encoder = device.create_command_encoder(&Default::default());
            pipeline.precompute_kawase_blur(&device, &mut pat_encoder, &pat_view, false);
            pipeline.precompute_kawase_blur(&device, &mut pat_encoder, &to_pat_view, true);
            let mut cross_uniforms = uniforms;
            cross_uniforms.progress = 0.0;
            cross_uniforms.transition_mode = 0;
            pipeline.render_frame(
                &device,
                &queue,
                &mut pat_encoder,
                &pat_view,
                &to_pat_view,
                &dest_view,
                &cross_uniforms,
            );
            let sharp_centre = read_centre_right(pat_encoder);
            let mut blur_uniforms = uniforms;
            blur_uniforms.progress = 0.5;
            blur_uniforms.transition_mode = 1;
            let mut pat_encoder2 = device.create_command_encoder(&Default::default());
            pipeline.render_frame(
                &device,
                &queue,
                &mut pat_encoder2,
                &pat_view,
                &to_pat_view,
                &dest_view,
                &blur_uniforms,
            );
            let blur_centre = read_centre_right(pat_encoder2);
            // Progress 1 in blur mode lands the TO image (black right
            // of the inverted split): proves the to/blurred-to wiring
            // distinctly from the from pattern above.
            let mut blur_to_uniforms = uniforms;
            blur_to_uniforms.progress = 1.0;
            blur_to_uniforms.transition_mode = 1;
            let mut pat_encoder3 = device.create_command_encoder(&Default::default());
            pipeline.render_frame(
                &device,
                &queue,
                &mut pat_encoder3,
                &pat_view,
                &to_pat_view,
                &dest_view,
                &blur_to_uniforms,
            );
            let blur_to_centre = read_centre_right(pat_encoder3);
            if !(blur_to_centre[0] < 100 && blur_to_centre[1] < 100 && blur_to_centre[2] < 100) {
                return Err(format!(
                    "compositor blur-dissolve at progress 1 must land the inverted to-pattern (dark right of split), got {blur_to_centre:?}"
                )
                .into());
            }
            if !(sharp_centre[0] > 240 && sharp_centre[1] > 240 && sharp_centre[2] > 240) {
                return Err(format!(
                    "compositor crossfade at progress 0 must land the sharp pattern (white right of split), got {sharp_centre:?}"
                )
                .into());
            }
            if !(blur_centre[0] >= 120
                && blur_centre[0] <= 238
                && blur_centre[1] >= 120
                && blur_centre[1] <= 238
                && blur_centre[2] >= 120
                && blur_centre[2] <= 238
                && blur_centre[0] + 15 < sharp_centre[0])
            {
                return Err(format!(
                    "compositor blur-dissolve at progress 0.5 must sample the kawase-blurred outputs (mid-grey right of split, softer than sharp {sharp_centre:?}), got {blur_centre:?}"
                )
                .into());
            }
            // Progress 0.25 distinguishes the mix weight: quarter
            // progress keeps 75% of the from-blur (bright right of
            // the split), so it must land strictly between the 0.5
            // mix and the sharp pattern. A progress-blind kawase
            // path would reproduce the 0.5 value exactly.
            let mut quarter_uniforms = uniforms;
            quarter_uniforms.progress = 0.25;
            quarter_uniforms.transition_mode = 1;
            let mut pat_encoder_quarter = device.create_command_encoder(&Default::default());
            pipeline.render_frame(
                &device,
                &queue,
                &mut pat_encoder_quarter,
                &pat_view,
                &to_pat_view,
                &dest_view,
                &quarter_uniforms,
            );
            let quarter_centre = read_centre_right(pat_encoder_quarter);
            if !(quarter_centre[0] > blur_centre[0] + 10
                && quarter_centre[1] > blur_centre[1] + 10
                && quarter_centre[2] > blur_centre[2] + 10
                && quarter_centre[0] < sharp_centre[0]
                && quarter_centre[1] < sharp_centre[1]
                && quarter_centre[2] < sharp_centre[2])
            {
                return Err(format!(
                    "compositor blur-dissolve at progress 0.25 must sit between the 0.5 blur {blur_centre:?} and sharp {sharp_centre:?}, got {quarter_centre:?}"
                )
                .into());
            }
            // Fit modes at NONZERO aspect mismatch (monitor 2.0 vs
            // image 1.0, ratio 2 pillarbox): at the all-1.0 aspects
            // above every fit mode is identical, so FitBlur/FitBlack/
            // Stretch shaders branches never diverged. Progress 0
            // shows only the solid-red `from` layer: centre must be
            // red in every mode; the left bar pixel (x=2) must be
            // black (FitBlack), blurred red dimmed (FitBlur), or
            // direct-mapped red (Stretch).
            {
                let mut draw_solids = |u: &truongpaper_renderer::CompositorUniforms| -> Vec<u8> {
                    let mut enc = device.create_command_encoder(&Default::default());
                    pipeline.precompute_kawase_blur(&device, &mut enc, &from_view, false);
                    pipeline.precompute_kawase_blur(&device, &mut enc, &to_view, true);
                    pipeline.render_frame(
                        &device, &queue, &mut enc, &from_view, &to_view, &dest_view, u,
                    );
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("smoke_compositor_fit_readback"),
                        size: (64 * 4 * 64) as u64,
                        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    enc.copy_texture_to_buffer(
                        wgpu::ImageCopyTexture {
                            texture: &dest,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::ImageCopyBuffer {
                            buffer: &buffer,
                            layout: wgpu::ImageDataLayout {
                                offset: 0,
                                bytes_per_row: Some(64 * 4),
                                rows_per_image: Some(64),
                            },
                        },
                        wgpu::Extent3d {
                            width: 64,
                            height: 64,
                            depth_or_array_layers: 1,
                        },
                    );
                    queue.submit(Some(enc.finish()));
                    let slice = buffer.slice(..);
                    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
                    device.poll(wgpu::Maintain::Wait);
                    let data = slice.get_mapped_range().to_vec();
                    drop(slice);
                    data
                };
                let px = |data: &[u8], x: usize, y: usize| -> [u8; 4] {
                    let i = (y * 64 + x) * 4;
                    [data[i], data[i + 1], data[i + 2], data[i + 3]]
                };
                let fit_base = |mode: truongpaper_renderer::FitMode| {
                    let mut u = uniforms;
                    u.progress = 0.0;
                    u.transition_mode = 0;
                    u.from_fit_mode = mode as u32;
                    u.to_fit_mode = mode as u32;
                    u.monitor_aspect = 2.0;
                    u.from_image_aspect = 1.0;
                    u.to_image_aspect = 1.0;
                    u
                };
                // FitBlack: black pillarbox bars, red centre.
                let data = draw_solids(&fit_base(truongpaper_renderer::FitMode::FitBlack));
                let (centre, bar) = (px(&data, 32, 32), px(&data, 2, 32));
                if !(centre[0] > 200 && centre[1] < 64 && centre[2] < 64) {
                    return Err(format!(
                        "FitBlack centre must land the red from-image, got {centre:?}"
                    )
                    .into());
                }
                if !(bar[0] < 32 && bar[1] < 32 && bar[2] < 32) {
                    return Err(format!(
                        "FitBlack bar must be black at a nonzero aspect mismatch, got {bar:?}"
                    )
                    .into());
                }
                // FitBlur: dimmed blurred-red bars (not black, not
                // the sharp red), red centre.
                let data = draw_solids(&fit_base(truongpaper_renderer::FitMode::FitBlur));
                let (centre, bar) = (px(&data, 32, 32), px(&data, 2, 32));
                if !(centre[0] > 200 && centre[1] < 64 && centre[2] < 64) {
                    return Err(format!(
                        "FitBlur centre must land the red from-image, got {centre:?}"
                    )
                    .into());
                }
                if !(bar[0] > 120 && bar[1] < 80 && bar[2] < 80) {
                    return Err(format!(
                        "FitBlur bar must be the dimmed blurred backdrop (red-dominant, not black), got {bar:?}"
                    )
                    .into());
                }
                // Stretch: the bar pixel is direct-mapped red (no
                // pillarbox), same as the centre.
                let data = draw_solids(&fit_base(truongpaper_renderer::FitMode::Stretch));
                let (centre, bar) = (px(&data, 32, 32), px(&data, 2, 32));
                if !(centre[0] > 200 && bar[0] > 200 && bar[1] < 64 && bar[2] < 64) {
                    return Err(format!(
                        "Stretch must map the full frame (red bar pixel), got centre {centre:?} bar {bar:?}"
                    )
                    .into());
                }
                // LiquidGlass (mode 2) at progress 0.5 over the
                // solids: the refractive mix is half red/half blue
                // and the diagonal sweep adds a specular lift to
                // every channel at the centre — a crossfade would
                // leave green at ~0 there.
                let mut glass = uniforms;
                glass.transition_mode = truongpaper_renderer::TransitionMode::LiquidGlass as u32;
                glass.progress = 0.5;
                let data = draw_solids(&glass);
                let centre = px(&data, 32, 32);
                if !(centre[0] > 170
                    && centre[2] > 170
                    && centre[1] > 40
                    && centre[1] < 190
                    && centre[0] > centre[1] + 30
                    && centre[2] > centre[1] + 30)
                {
                    return Err(format!(
                        "LiquidGlass mode 2 at progress 0.5 must mix red/blue with a specular lift at the centre, got {centre:?}"
                    )
                    .into());
                }
            }
            // Keyed variants: keyed blur runs once per content key,
            // keyed render reuses the bind group per view-id pair,
            // and release/invalidate force both to rebuild — every
            // step pixel-checked against the unkeyed results above.
            {
                let pat_id = truongpaper_renderer::next_view_id();
                let to_pat_id = truongpaper_renderer::next_view_id();
                let mut ku = uniforms;
                ku.progress = 0.5;
                ku.transition_mode = 1;
                let mut kenc = device.create_command_encoder(&Default::default());
                if !pipeline
                    .precompute_kawase_blur_keyed(&device, &mut kenc, &pat_view, false, 1001)
                {
                    return Err("keyed blur first call for a key must run".into());
                }
                if pipeline.precompute_kawase_blur_keyed(&device, &mut kenc, &pat_view, false, 1001)
                {
                    return Err("keyed blur same-key call must be skipped".into());
                }
                pipeline.render_frame_keyed(
                    &device,
                    &queue,
                    &mut kenc,
                    (&pat_view, pat_id),
                    (&to_pat_view, to_pat_id),
                    false,
                    &dest_view,
                    &ku,
                );
                let keyed_centre = read_centre_right(kenc);
                if !(0..3).all(|c| keyed_centre[c].abs_diff(blur_centre[c]) <= 48) {
                    return Err(format!(
                        "keyed blur-dissolve must match the unkeyed draw {blur_centre:?}, got {keyed_centre:?}"
                    )
                    .into());
                }
                // Cache-hit redraw at progress 0 lands the sharp from.
                ku.progress = 0.0;
                ku.transition_mode = 0;
                let mut kenc = device.create_command_encoder(&Default::default());
                pipeline.render_frame_keyed(
                    &device,
                    &queue,
                    &mut kenc,
                    (&pat_view, pat_id),
                    (&to_pat_view, to_pat_id),
                    false,
                    &dest_view,
                    &ku,
                );
                let hit_centre = read_centre_right(kenc);
                if !(hit_centre[0] > 240 && hit_centre[1] > 240 && hit_centre[2] > 240) {
                    return Err(format!(
                        "keyed cache-hit crossfade at progress 0 must land the sharp pattern, got {hit_centre:?}"
                    )
                    .into());
                }
                // release_bind_group forces a bind-group rebuild.
                pipeline.release_bind_group();
                ku.progress = 1.0;
                ku.transition_mode = 1;
                let mut kenc = device.create_command_encoder(&Default::default());
                pipeline.render_frame_keyed(
                    &device,
                    &queue,
                    &mut kenc,
                    (&pat_view, pat_id),
                    (&to_pat_view, to_pat_id),
                    false,
                    &dest_view,
                    &ku,
                );
                let released_centre = read_centre_right(kenc);
                if !(released_centre[0] < 100
                    && released_centre[1] < 100
                    && released_centre[2] < 100)
                {
                    return Err(format!(
                        "keyed draw after release_bind_group at progress 1 must land the inverted to-pattern, got {released_centre:?}"
                    )
                    .into());
                }
                // invalidate_caches forgets blur keys + bind group:
                // the same content key must run its blur again.
                pipeline.invalidate_caches();
                ku.progress = 0.5;
                let mut kenc = device.create_command_encoder(&Default::default());
                if !pipeline
                    .precompute_kawase_blur_keyed(&device, &mut kenc, &pat_view, false, 1001)
                {
                    return Err("keyed blur after invalidate_caches must run again".into());
                }
                pipeline.render_frame_keyed(
                    &device,
                    &queue,
                    &mut kenc,
                    (&pat_view, pat_id),
                    (&to_pat_view, to_pat_id),
                    false,
                    &dest_view,
                    &ku,
                );
                let invalidated_centre = read_centre_right(kenc);
                if !(0..3).all(|c| invalidated_centre[c].abs_diff(blur_centre[c]) <= 48) {
                    return Err(format!(
                        "keyed draw after invalidate_caches must match the unkeyed draw {blur_centre:?}, got {invalidated_centre:?}"
                    )
                    .into());
                }
                // Shared-blur keyed draw: the from-blur slot reads
                // the TO blur. Blurring solid red (from) and solid
                // blue (to) then dissolving at 0.5 must land blue at
                // the centre (the from side itself mixes toward the
                // blue shared blur); a non-shared from-blur would
                // keep the centre red.
                let from_id = truongpaper_renderer::next_view_id();
                let to_id = truongpaper_renderer::next_view_id();
                let mut kenc = device.create_command_encoder(&Default::default());
                if !pipeline
                    .precompute_kawase_blur_keyed(&device, &mut kenc, &from_view, false, 2001)
                {
                    return Err("shared-blur setup: from keyed blur must run".into());
                }
                if !pipeline.precompute_kawase_blur_keyed(&device, &mut kenc, &to_view, true, 2002)
                {
                    return Err("shared-blur setup: to keyed blur must run".into());
                }
                pipeline.render_frame_keyed(
                    &device,
                    &queue,
                    &mut kenc,
                    (&from_view, from_id),
                    (&to_view, to_id),
                    true,
                    &dest_view,
                    &ku,
                );
                let shared_centre = read_centre_right(kenc);
                if !(shared_centre[2] > 180 && shared_centre[0] < 90 && shared_centre[1] < 90) {
                    return Err(format!(
                        "shared-blur keyed draw must mix toward the shared blue blur at the centre, got {shared_centre:?}"
                    )
                    .into());
                }
            }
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

        // Production `ModelResources` pipelines DRAWN (Alpha / Additive /
        // Front-cull): `ModelResources::new` + `create_model` +
        // `draw_sized_with_color_identity` exercise the production BGL,
        // bounded-variant pipelines and depth handling end to end — the
        // hand-built pipelines above only validate creation against a
        // hand-copied layout. A front-facing triangle must draw under
        // Alpha and Additive, and cull away under Front.
        {
            use truongpaper_renderer::{Mat4, Vec3, Vec4};
            let fmt = wgpu::TextureFormat::Rgba8UnormSrgb;
            let mut res = truongpaper_renderer::model3d::ModelResources::new(&device, fmt, 64, 64);
            let solid_tex =
                |label: &str, rgba: [u8; 4]| -> Result<wgpu::Texture, Box<dyn std::error::Error>> {
                    truongpaper_renderer::upload_rgba_texture(
                        &device,
                        &queue,
                        &truongpaper_renderer::RgbaImageData {
                            width: 1,
                            height: 1,
                            pixels: rgba.to_vec(),
                        },
                        label,
                    )
                    .ok_or_else(|| format!("{label} upload failed").into())
                };
            let white_tex = solid_tex("smoke_model_white", [255, 255, 255, 255])?;
            let black_tex = solid_tex("smoke_model_black", [0, 0, 0, 255])?;
            let white_view = white_tex.create_view(&Default::default());
            let black_view = black_tex.create_view(&Default::default());
            let mesh = truongpaper_we_formats::StaticMdl {
                version: "MDLV0023".into(),
                material: "materials/smoke_model.json".into(),
                bbox_min: [-1.0; 3],
                bbox_max: [1.0; 3],
                vertices: [[-0.5, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]]
                    .iter()
                    .map(|&position| truongpaper_we_formats::StaticMdlVertex {
                        position,
                        normal: [0.0, 0.0, 1.0],
                        tangent: [1.0, 0.0, 0.0, 1.0],
                        uv: [0.5, 0.5],
                    })
                    .collect(),
                // Winding matched to the production baseline front face
                // (`FrontFace::Cw` for unmirrored transforms).
                indices: vec![0, 2, 1],
            };
            let frame = truongpaper_renderer::model3d::ModelFrame {
                mvp: Mat4::IDENTITY,
                model: Mat4::IDENTITY,
                view: Mat4::IDENTITY,
                capture: Mat4::IDENTITY,
                tint: Vec4::ONE,
                ambient: Vec3::ONE,
                light_dir: truongpaper_renderer::model3d::DEFAULT_LIGHT_DIR,
                light_color: Vec3::ZERO,
            };
            for (case_idx, (label, blend, cull, expect_lit)) in [
                (
                    "alpha-back",
                    truongpaper_renderer::model3d::ModelBlend::Alpha,
                    truongpaper_renderer::model3d::ModelCull::Back,
                    true,
                ),
                (
                    "additive-back",
                    truongpaper_renderer::model3d::ModelBlend::Additive,
                    truongpaper_renderer::model3d::ModelCull::Back,
                    true,
                ),
                (
                    "alpha-front-cull",
                    truongpaper_renderer::model3d::ModelBlend::Alpha,
                    truongpaper_renderer::model3d::ModelCull::Front,
                    false,
                ),
            ]
            .iter()
            .enumerate()
            {
                let material = truongpaper_renderer::model3d::ModelMaterial {
                    lit: false,
                    color: Vec3::ONE,
                    brightness: 1.0,
                    alpha: 1.0,
                    emissive: Vec3::ZERO,
                    blend: *blend,
                    cull: *cull,
                    depth_test: true,
                    depth_write: true,
                };
                let model = res.create_model(&device, &mesh, material, &white_view, &black_view);
                let target = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("smoke_model_target"),
                    size: wgpu::Extent3d {
                        width: 64,
                        height: 64,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: fmt,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let view = target.create_view(&Default::default());
                let mut encoder = device.create_command_encoder(&Default::default());
                {
                    let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            // Bright red backdrop: a culled triangle
                            // must show red (not the old black clear,
                            // which a black/broken draw also matched),
                            // and a drawn white triangle must cover it.
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 1.0,
                                    g: 0.0,
                                    b: 0.0,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                    });
                }
                res.draw_sized_with_color_identity(
                    &device,
                    &queue,
                    &mut encoder,
                    &view,
                    (64, 64),
                    1001 + case_idx * 1000,
                    &model,
                    &frame,
                );
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("smoke_model_readback"),
                    size: (64 * 4 * 64) as u64,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                encoder.copy_texture_to_buffer(
                    target.as_image_copy(),
                    wgpu::ImageCopyBuffer {
                        buffer: &buffer,
                        layout: wgpu::ImageDataLayout {
                            offset: 0,
                            bytes_per_row: Some(64 * 4),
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
                let centre = {
                    let data = slice.get_mapped_range();
                    let i = (32 * 64 + 32) * 4;
                    [data[i], data[i + 1], data[i + 2], data[i + 3]]
                };
                drop(slice);
                let lit = centre[0] > 200 && centre[1] > 200 && centre[2] > 200;
                if lit != *expect_lit {
                    return Err(format!(
                        "production ModelResources draw {label}: centre {centre:?} lit={lit}, expected lit={expect_lit}"
                    )
                    .into());
                }
                if !expect_lit && !(centre[0] > 200 && centre[1] < 100 && centre[2] < 100) {
                    return Err(format!(
                        "production ModelResources draw {label}: culled centre must show the bright backdrop, got {centre:?}"
                    )
                    .into());
                }
            }
            // `begin_frame` two-frame depth test on ONE colour
            // identity: frame 1 draws the triangle near (z=0.1) and
            // writes depth; a second draw in the SAME frame at
            // z=0.9 must be depth-culled against it (the backdrop
            // stays); after `begin_frame()` the far draw must clear
            // depth on its first draw and land lit. The single-draw
            // cases above never distinguish a missing/extra depth
            // clear — both failure directions hide there.
            {
                let depth_material = truongpaper_renderer::model3d::ModelMaterial {
                    lit: false,
                    color: Vec3::ONE,
                    brightness: 1.0,
                    alpha: 1.0,
                    emissive: Vec3::ZERO,
                    blend: truongpaper_renderer::model3d::ModelBlend::Alpha,
                    cull: truongpaper_renderer::model3d::ModelCull::Back,
                    depth_test: true,
                    depth_write: true,
                };
                let depth_model =
                    res.create_model(&device, &mesh, depth_material, &white_view, &black_view);
                let depth_target = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("smoke_model_depth_target"),
                    size: wgpu::Extent3d {
                        width: 64,
                        height: 64,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: fmt,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                let depth_view = depth_target.create_view(&Default::default());
                let mut draw_at_z = |begin: bool, z: f32| -> [u8; 4] {
                    if begin {
                        res.begin_frame();
                    }
                    let mut depth_frame = frame;
                    depth_frame.mvp = Mat4::from_translation(Vec3::new(0.0, 0.0, z));
                    let mut enc = device.create_command_encoder(&Default::default());
                    {
                        let _pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: None,
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &depth_view,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: 1.0,
                                        g: 0.0,
                                        b: 0.0,
                                        a: 1.0,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                        });
                    }
                    res.draw_sized_with_color_identity(
                        &device,
                        &queue,
                        &mut enc,
                        &depth_view,
                        (64, 64),
                        9001,
                        &depth_model,
                        &depth_frame,
                    );
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("smoke_model_depth_readback"),
                        size: (64 * 4 * 64) as u64,
                        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    enc.copy_texture_to_buffer(
                        depth_target.as_image_copy(),
                        wgpu::ImageCopyBuffer {
                            buffer: &buffer,
                            layout: wgpu::ImageDataLayout {
                                offset: 0,
                                bytes_per_row: Some(64 * 4),
                                rows_per_image: Some(64),
                            },
                        },
                        wgpu::Extent3d {
                            width: 64,
                            height: 64,
                            depth_or_array_layers: 1,
                        },
                    );
                    queue.submit(Some(enc.finish()));
                    let slice = buffer.slice(..);
                    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
                    device.poll(wgpu::Maintain::Wait);
                    let centre = {
                        let data = slice.get_mapped_range();
                        let i = (32 * 64 + 32) * 4;
                        [data[i], data[i + 1], data[i + 2], data[i + 3]]
                    };
                    drop(slice);
                    centre
                };
                let is_lit = |c: [u8; 4]| c[0] > 200 && c[1] > 200 && c[2] > 200;
                let is_backdrop = |c: [u8; 4]| c[0] > 200 && c[1] < 100 && c[2] < 100;
                let near_centre = draw_at_z(true, 0.1);
                if !is_lit(near_centre) {
                    return Err(format!(
                        "depth frame 1 near draw must land lit, got {near_centre:?}"
                    )
                    .into());
                }
                let far_same_frame = draw_at_z(false, 0.9);
                if !is_backdrop(far_same_frame) {
                    return Err(format!(
                        "far draw in the same frame must be depth-culled by the near draw (backdrop), got {far_same_frame:?}"
                    )
                    .into());
                }
                let far_new_frame = draw_at_z(true, 0.9);
                if !is_lit(far_new_frame) {
                    return Err(format!(
                        "far draw after begin_frame must clear depth and land lit, got {far_new_frame:?}"
                    )
                    .into());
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
            // Predecode fixture: an Image layer with a real `.tex`
            // texture, so the predecode map below must carry its
            // decoded contents (not just load without warnings).
            write(
                "models/pic.json",
                r#"{ "material": "materials/pic.json", "width": 8, "height": 8 }"#,
            )?;
            write(
                "materials/pic.json",
                r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": ["pic"] } ] }"#,
            )?;
            {
                // Uncompressed RGBA8888 `.tex` (TEXV0005/TEXB0003, one
                // mip): first texel distinct, the rest a flat fill.
                let mut rgba = vec![200u8, 100, 50, 255].repeat(64);
                rgba[0..4].copy_from_slice(&[0, 255, 0, 255]);
                let mut b: Vec<u8> = Vec::new();
                let cstr = |b: &mut Vec<u8>, s: &str| {
                    b.extend_from_slice(s.as_bytes());
                    b.push(0);
                };
                cstr(&mut b, "TEXV0005");
                cstr(&mut b, "TEXI0001");
                for v in [0i32, 0, 8, 8, 8, 8, 0] {
                    b.extend(v.to_le_bytes());
                }
                cstr(&mut b, "TEXB0003");
                for v in [1i32, -1, 1, 8, 8, 0, 0, rgba.len() as i32] {
                    b.extend(v.to_le_bytes());
                }
                b.extend_from_slice(&rgba);
                let path = smoke_dir.join("materials/pic.tex");
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(path, &b)?;
            }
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
                    "origin": "0 0 0", "size": "8 8", "color": "1 1 1" },
                  { "id": 3, "name": "Pic", "image": "models/pic.json",
                    "origin": "8 8 0", "size": "8 8" } ] }"#,
            )?;
            let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/core-assets/assets");
            let vfs = truongpaper_we_formats::WeVirtualFileSystem::mount(
                smoke_dir.clone(),
                smoke_dir.join("core"),
            )
            .with_bundled_assets_dir(Some(bundled));
            // Explicit 64.0 monitor size (the `.into()` infers the
            // loader's Vec2 parameter type; no pointer-field abuse).
            let monitor = [64.0, 64.0].into();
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
            // The predecode map must carry the Pic layer's texture
            // decoded (dims + first texel), not merely be non-empty.
            match predecoded.get("materials/pic.tex") {
                Some(Ok(truongpaper_renderer::scene_renderer::TexDecode::Image(d))) => {
                    if d.width != 8
                        || d.height != 8
                        || d.rgba.len() != 8 * 8 * 4
                        || d.rgba[..4] != [0, 255, 0, 255]
                    {
                        return Err(format!(
                            "predecoded pic.tex contents mismatch: {}x{} len={} first4={:?}",
                            d.width,
                            d.height,
                            d.rgba.len(),
                            &d.rgba[..d.rgba.len().min(4)]
                        )
                        .into());
                    }
                }
                Some(Ok(truongpaper_renderer::scene_renderer::TexDecode::EmbeddedVideo {
                    ..
                })) => {
                    return Err("predecoded pic.tex unexpectedly an embedded video".into());
                }
                Some(Err(e)) => {
                    return Err(format!("predecoded pic.tex failed to decode: {e}").into());
                }
                None => {
                    return Err("predecoded map missing materials/pic.tex".into());
                }
            }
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
            let (tinted_red, far_tint_red, bloom_halo, max_red, halo_max, pic_first_dist) = {
                let data = slice.get_mapped_range();
                let mut tinted_red = false;
                let mut far_tint_red = false;
                let mut bloom_halo = false;
                let mut max_red = 0.0f32;
                let mut halo_max = 0.0f32;
                // Pic's first texel is bright green [0, 255, 0] (the rest is a flat
                // [200, 100, 50] fill): its linear-sRGB value is the
                // predecoded texture's fingerprint in the render.
                let srgb_lin = |v: f32| {
                    let s = v / 255.0;
                    if s <= 0.04045 {
                        s / 12.92
                    } else {
                        ((s + 0.055) / 1.055).powf(2.4)
                    }
                };
                let (pic_r, pic_g, pic_b) = (srgb_lin(0.0), srgb_lin(255.0), srgb_lin(0.0));
                // Bright-texel assert: the closest-match check below
                // is only discriminating if the first texel is far
                // from black, white and the flat fill — a dark texel
                // ([10, 20, 30] before) matched any dark pixel in the
                // rect and passed vacuously even when the predecoded
                // Pic never drew.
                if !(pic_g > 0.9 && pic_r < 0.1 && pic_b < 0.1) {
                    return Err(format!(
                        "Pic first-texel fixture must be bright green to discriminate, got lin ({pic_r}, {pic_g}, {pic_b})"
                    )
                    .into());
                }
                let mut pic_first_dist = f32::INFINITY;
                for (idx, px) in data.chunks_exact(8).enumerate() {
                    let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
                    let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
                    if r.is_finite() && r > max_red {
                        max_red = r;
                    }
                    let (x, y) = ((idx % 64) as i32, (idx / 64) as i32);
                    // Finite-positive only: a +Inf red channel passed
                    // the bare `>` comparisons and faked a tint hit.
                    // Bounded to the tinted child's rect (cols
                    // 44..=51, rows 28..=35): the Pic layer's flat
                    // orange fill (200, 100, 50) satisfies this same
                    // tint signature in linear space (r~0.58), so an
                    // unbounded whole-frame scan passed vacuously on
                    // the Pic pixels even if the tint effect never
                    // drew. Negative space (the four 4x4 corners,
                    // clear colour only) must carry no tint signature
                    // at all — bleed there means the tint pass leaked
                    // outside its layer.
                    let tint_signature = r.is_finite() && r > 0.5 && g < 0.25 && b < 0.25;
                    let in_child = (44..52).contains(&x) && (28..36).contains(&y);
                    if tint_signature && in_child {
                        tinted_red = true;
                    }
                    let in_corner_negative_space = (x < 4 || x >= 60) && (y < 4 || y >= 60);
                    if tint_signature && in_corner_negative_space {
                        far_tint_red = true;
                    }
                    // Bloom halo: red bleed OUTSIDE the child's rect
                    // (child is 8x8 centred near (48, 32): cols
                    // 44..=51, rows 28..=35), bounded to a halo band
                    // around that rect — within 8px on every side,
                    // above and below included — so red elsewhere in
                    // the frame (a far-away red pixel in the same row
                    // band) cannot fake a halo. A red-dominant pixel
                    // in the band can only come from the bloom
                    // blur/combine, not the tint pass itself.
                    let dx = if x < 44 {
                        44 - x
                    } else if x > 51 {
                        x - 51
                    } else {
                        0
                    };
                    let dy = if y < 28 {
                        28 - y
                    } else if y > 35 {
                        y - 35
                    } else {
                        0
                    };
                    let outside_child = (dx > 0 || dy > 0) && dx <= 8 && dy <= 8;
                    if outside_child && r > halo_max {
                        halo_max = r;
                    }
                    if outside_child && r.is_finite() && r > 0.02 && r > g * 2.0 && r > b * 2.0 {
                        bloom_halo = true;
                    }
                    // Predecoded Pic layer: 8x8 centred at (8, 8) —
                    // cols 4..12, rows 4..12 (or the y-flipped 52..60).
                    // Track the closest match to its first texel inside
                    // that rect; the flat fill texels are far in colour
                    // space, so a close hit proves the predecoded
                    // contents reached the render, not just the map.
                    if (4..12).contains(&x)
                        && ((4..12).contains(&y) || (52..60).contains(&y))
                        && r.is_finite()
                        && g.is_finite()
                        && b.is_finite()
                    {
                        let dist = (r - pic_r)
                            .abs()
                            .max((g - pic_g).abs())
                            .max((b - pic_b).abs());
                        if dist < pic_first_dist {
                            pic_first_dist = dist;
                        }
                    }
                }
                (
                    tinted_red,
                    far_tint_red,
                    bloom_halo,
                    max_red,
                    halo_max,
                    pic_first_dist,
                )
            };
            if !tinted_red {
                return Err(format!(
                    "production WE tint pixel not found in the child rect readback (max_red={max_red})"
                )
                .into());
            }
            if far_tint_red {
                return Err(
                    "production WE tint signature leaked into corner negative space".into(),
                );
            }
            if !bloom_halo {
                return Err(format!(
                    "production WE bloom halo not found in readback (max_red={max_red}, halo_max={halo_max})"
                )
                .into());
            }
            // Threshold 0.35 (not 0.15): the corner texel is drawn
            // through filtering/translucent compositing, so its
            // landed pixel is a blend near — not exactly — the texel
            // colour (~0.20 observed). Pure fill/black/white pixels
            // are >= 0.85 away in max-channel distance, so 0.35
            // still proves the green texel reached the render.
            if !(pic_first_dist < 0.35) {
                return Err(format!(
                    "production WE predecoded Pic first-texel pixel not found in readback (min channel distance {pic_first_dist})"
                )
                .into());
            }
            // `_smoke_guard` removes the temp dir at block exit.
        }

        // REFRACT particle drawn: one sprite quad with a +x-tilted
        // normal must refract the backdrop sample across the
        // red/blue boundary — the pixel just left of the boundary
        // comes out blue, proving the refract draw actually ran (a
        // plain mask/backdrop copy leaves it red).
        {
            use wgpu::util::DeviceExt as _;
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
            let mk_tex = |label: &str, fill: &dyn Fn(u32, u32) -> [u8; 4]| {
                let tex = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: 64,
                        height: 64,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let data: Vec<u8> = (0..64 * 64).flat_map(|i| fill(i % 64, i / 64)).collect();
                queue.write_texture(
                    tex.as_image_copy(),
                    &data,
                    wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(64 * 4),
                        rows_per_image: Some(64),
                    },
                    wgpu::Extent3d {
                        width: 64,
                        height: 64,
                        depth_or_array_layers: 1,
                    },
                );
                tex
            };
            // Backdrop: left half red, right half blue. Normal: +x tilt
            // (255, 128) -> n.x ~= 1 -> +6.4px refraction offset at
            // amount 1. Mask: opaque white.
            let backdrop = mk_tex("smoke_refract_backdrop", &|x, _| {
                if x < 32 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
            });
            let normal = mk_tex("smoke_refract_normal", &|_, _| [255, 128, 255, 255]);
            let mask = mk_tex("smoke_refract_mask", &|_, _| [255, 255, 255, 255]);
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            // Group 0: production simple layout (identity mvp, white color).
            let mut ugb: Vec<u8> = Vec::new();
            for i in 0..16 {
                let v = if i % 5 == 0 { 1.0f32 } else { 0.0 };
                ugb.extend(v.to_le_bytes());
            }
            ugb.extend([1.0f32, 1.0, 1.0, 1.0].iter().flat_map(|v| v.to_le_bytes()));
            let uni = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("smoke_refract_uniforms"),
                contents: &ugb,
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let group0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("smoke_refract_g0"),
                layout: &simple_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uni.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &mask.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            });
            // Group 1: production refract entries (normal, backdrop, params).
            let mut pgb: Vec<u8> = Vec::new();
            for v in [1.0f32, 0.0, 0.0, 0.0, 64.0, 64.0, 0.0, 0.0] {
                pgb.extend(v.to_le_bytes());
            }
            let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("smoke_refract_params"),
                contents: &pgb,
                usage: wgpu::BufferUsages::UNIFORM,
            });
            let group1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("smoke_refract_g1"),
                layout: &refract_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &normal.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(
                            &backdrop.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: params.as_entire_binding(),
                    },
                ],
            });
            let refract_pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("smoke_refract_draw"),
                layout: Some(&refract_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &modules[refract].1,
                    entry_point: Some("vs_main"),
                    buffers: &[particle_layout.clone()],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &modules[refract].1,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: HDR_FORMAT,
                        blend: Some(wgpu::BlendState {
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
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
                cache: None,
            });
            // One sprite quad (68-byte SpriteParticleVertex stride):
            // corners uv (0,0),(1,0),(1,1),(0,1) at half-size 0.5 -> the
            // centre half of the frame (pixels 16..48).
            let mut vtx: Vec<u8> = Vec::new();
            for (u, v) in [(0.0f32, 0.0f32), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
                for f in [
                    0.0f32, 0.0, 0.0, u, v, 0.0, 0.5, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, u, v,
                ] {
                    vtx.extend(f.to_le_bytes());
                }
            }
            let vbuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("smoke_refract_verts"),
                contents: &vtx,
                usage: wgpu::BufferUsages::VERTEX,
            });
            // Vertex order here is TL,TR,BR,BL (uv corners), so the
            // shared diagonal is TL-BR: indices [0,1,2, 0,2,3] (the
            // production QUAD_INDICES assumes its BL,BR,TL,TR order).
            let mut idx_bytes: Vec<u8> = Vec::new();
            for i in [0u16, 1, 2, 0, 2, 3] {
                idx_bytes.extend(i.to_le_bytes());
            }
            let ibuf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("smoke_refract_indices"),
                contents: &idx_bytes,
                usage: wgpu::BufferUsages::INDEX,
            });
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_refract_target"),
                size: wgpu::Extent3d {
                    width: 64,
                    height: 64,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: HDR_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let tview = target.create_view(&Default::default());
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_refract_readback"),
                size: (512 * 64) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("smoke_refract_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &tview,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&refract_pipe);
                pass.set_bind_group(0, &group0, &[]);
                pass.set_bind_group(1, &group1, &[]);
                pass.set_vertex_buffer(0, vbuf.slice(..));
                pass.set_index_buffer(ibuf.slice(..), wgpu::IndexFormat::Uint16);
                pass.draw_indexed(0..6, 0, 0..1);
            }
            encoder.copy_texture_to_buffer(
                wgpu::ImageCopyTexture {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::ImageCopyBuffer {
                    buffer: &readback,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(512),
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
            let slice = readback.slice(..);
            slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::Maintain::Wait);
            if let Some(err) = device.pop_error_scope().await {
                return Err(format!("refract draw validation failed: {err}").into());
            }
            let data = slice.get_mapped_range();
            let px = |x: u32, y: u32| -> [f32; 4] {
                let i = ((y * 64 + x) * 8) as usize;
                [
                    f16_to_f32(u16::from_le_bytes([data[i], data[i + 1]])),
                    f16_to_f32(u16::from_le_bytes([data[i + 2], data[i + 3]])),
                    f16_to_f32(u16::from_le_bytes([data[i + 4], data[i + 5]])),
                    f16_to_f32(u16::from_le_bytes([data[i + 6], data[i + 7]])),
                ]
            };
            let shifted = px(28, 32);
            let unshifted = px(20, 32);
            let outside = px(4, 4);
            if !(shifted[2].is_finite() && shifted[2] > 0.5 && shifted[0] < 0.25) {
                return Err(format!(
                    "refract pixel left of the boundary must sample blue across it, got {shifted:?}"
                )
                .into());
            }
            if !(unshifted[0].is_finite() && unshifted[0] > 0.5 && unshifted[2] < 0.25) {
                return Err(format!(
                    "refract pixel well left of the boundary must stay red, got {unshifted:?}"
                )
                .into());
            }
            // Finite check included: NaN and -Inf both slip past a
            // bare `> 0.05` comparison and faked a clear corner.
            if outside.iter().any(|c| !c.is_finite() || *c > 0.05) {
                return Err(format!(
                    "refract corner outside the quad must stay clear, got {outside:?}"
                )
                .into());
            }
        }

        // Puppet GPU render: a synthetic MDLV puppet (mesh + one-bone
        // skeleton + one-frame idle) through the production
        // SceneGraph -> SceneRenderer path must draw skinned pixels at
        // the layer centre (not fall back to a flat quad diagnostic).
        {
            let smoke_dir = std::env::temp_dir()
                .join(format!("truongpaper-smoke-puppet-{}", std::process::id()));
            let _smoke_guard = SmokeDirGuard::new(smoke_dir.clone());
            let mut b: Vec<u8> = b"MDLV0023\0".to_vec();
            b.extend([0u8; 3]);
            b.extend(1u32.to_le_bytes());
            b.extend((3 * 80u32).to_le_bytes());
            let mut vertex = |pos: [f32; 3]| {
                for v in pos {
                    b.extend(v.to_le_bytes());
                }
                for _ in 0..4 {
                    b.extend(0u32.to_le_bytes());
                }
                for v in [1.0f32, 0.0, 0.0, 0.0] {
                    b.extend(v.to_le_bytes());
                }
                b.extend([0u8; 28]);
                for v in [0.5f32, 0.5] {
                    b.extend(v.to_le_bytes());
                }
            };
            vertex([-16.0, -16.0, 0.0]);
            vertex([16.0, -16.0, 0.0]);
            vertex([0.0, 16.0, 0.0]);
            b.extend(6u32.to_le_bytes());
            for i in [0u16, 1, 2] {
                b.extend(i.to_le_bytes());
            }
            let cstr = |b: &mut Vec<u8>, s: &str| {
                b.extend_from_slice(s.as_bytes());
                b.push(0);
            };
            cstr(&mut b, "MDLS0001");
            b.extend(0u32.to_le_bytes());
            b.extend(1u16.to_le_bytes());
            b.extend(0u16.to_le_bytes());
            cstr(&mut b, "root");
            b.extend(0i32.to_le_bytes());
            b.extend(u32::MAX.to_le_bytes());
            b.extend(64u32.to_le_bytes());
            for i in 0..16 {
                b.extend((if i % 5 == 0 { 1.0f32 } else { 0.0 }).to_le_bytes());
            }
            cstr(&mut b, "");
            cstr(&mut b, "MDLA0004");
            b.extend(0u32.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(7i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            cstr(&mut b, "");
            cstr(&mut b, "wave");
            cstr(&mut b, "loop");
            b.extend(1.0f32.to_le_bytes());
            b.extend(1i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(36u32.to_le_bytes());
            // Non-identity posed frame: scale 0.5 (the bind pose is
            // scale 1), so a render that ignores the clip draws the
            // full-size triangle and fails the bbox/count asserts
            // below instead of passing on the centre pixel alone.
            for v in [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.5] {
                b.extend(v.to_le_bytes());
            }
            b.extend(0u32.to_le_bytes());
            let write = |rel: &str, content: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
                let path = smoke_dir.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, content)?;
                Ok(())
            };
            write("models/puppet.mdl", &b)?;
            write(
                "models/puppet.json",
                br#"{ "puppet": "models/puppet.mdl", "width": 64, "height": 64 }"#,
            )?;
            write(
                "scene.json",
                br#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
                "objects": [
                  { "id": 1, "name": "Puppet", "image": "models/puppet.json",
                    "origin": "32 32 0", "size": "64 64" } ] }"#,
            )?;
            let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/core-assets/assets");
            let vfs = truongpaper_we_formats::WeVirtualFileSystem::mount(
                smoke_dir.clone(),
                smoke_dir.join("core"),
            )
            .with_bundled_assets_dir(Some(bundled));
            let graph = truongpaper_renderer::SceneGraph::load(
                &vfs,
                "scene.json",
                None,
                [64.0, 64.0].into(),
            )
            .map_err(|e| format!("puppet smoke scene load failed: {e}"))?;
            let mut renderer = truongpaper_renderer::SceneRenderer::new(
                &device,
                &queue,
                truongpaper_renderer::scene_renderer::HDR_FORMAT,
                graph.scene_size,
            );
            let warnings = renderer.load(&device, &queue, &vfs, &graph);
            if !warnings.is_empty() {
                return Err(format!("puppet smoke load warnings: {warnings:?}").into());
            }
            let diags = renderer.diagnostics();
            if !diags.is_empty() {
                return Err(format!("puppet smoke renderer diagnostics: {diags:?}").into());
            }
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_puppet_target"),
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
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_puppet_readback"),
                size: (512 * 64) as u64,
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
                        bytes_per_row: Some(512),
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
            let data = slice.get_mapped_range();
            let i = ((32 * 64 + 32) * 8) as usize;
            let center = f16_to_f32(u16::from_le_bytes([data[i], data[i + 1]]));
            let mut max_lum = 0.0f32;
            let mut lit_count = 0usize;
            let (mut min_x, mut min_y, mut max_x, mut max_y) =
                (usize::MAX, usize::MAX, 0usize, 0usize);
            for (idx, px) in data.chunks_exact(8).enumerate() {
                let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                if !r.is_finite() {
                    continue;
                }
                if r > max_lum {
                    max_lum = r;
                }
                if r > 0.3 {
                    lit_count += 1;
                    let (x, y) = (idx % 64, idx / 64);
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
            // Centre-specific and finite: a NaN centre passed the old
            // `< 0.3` test, and any bright pixel elsewhere (max_lum)
            // masked a puppet that never drew at the centre.
            if !center.is_finite() || center < 0.3 {
                return Err(format!(
                    "puppet GPU render must draw at the centre (center={center}, max={max_lum})"
                )
                .into());
            }
            // Multi-pixel posed-frame assert: scale 0.5 shrinks the
            // bind triangle to a quarter of its area inside a tight
            // central box. The unposed (identity) triangle covers
            // roughly 4x the pixels out to the layer edges.
            if !(60..=300).contains(&lit_count)
                || min_x < 18
                || max_x > 46
                || min_y < 18
                || max_y > 46
            {
                return Err(format!(
                    "puppet posed frame (scale 0.5) must draw a shrunken multi-pixel triangle near the centre (lit={lit_count}, bbox x[{min_x}..={max_x}] y[{min_y}..={max_y}], center={center}, max={max_lum})"
                )
                .into());
            }
        }

        // Embedded-video GPU load/upload/render: an FIF_MP4 `.tex`
        // behind a plain image layer must decode to the white
        // placeholder texture, register in `embedded_video_paths`,
        // accept a production `upload_video_frame`, survive a
        // production `reload`, and draw the uploaded frame.
        {
            let smoke_dir = std::env::temp_dir()
                .join(format!("truongpaper-smoke-video-{}", std::process::id()));
            let _smoke_guard = SmokeDirGuard::new(smoke_dir.clone());
            let write = |rel: &str, content: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
                let path = smoke_dir.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, content)?;
                Ok(())
            };
            write(
                "models/vid.json",
                br#"{ "material": "materials/vid.json", "width": 64, "height": 64 }"#,
            )?;
            write(
                "materials/vid.json",
                br#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": ["vid"] } ] }"#,
            )?;
            {
                // TEXV0005/TEXB0003 with FIF_MP4 (35) and a minimal
                // `ftyp` payload: the loader routes it to the embedded
                // video placeholder sized from the header (64x64).
                let payload: [u8; 24] = [
                    0, 0, 0, 24, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 0, 0, b'i',
                    b's', b'o', b'm', b'i', b's', b'o', b'6',
                ];
                let mut b: Vec<u8> = Vec::new();
                let cstr = |b: &mut Vec<u8>, s: &str| {
                    b.extend_from_slice(s.as_bytes());
                    b.push(0);
                };
                cstr(&mut b, "TEXV0005");
                cstr(&mut b, "TEXI0001");
                for v in [0i32, 0, 64, 64, 64, 64, 0] {
                    b.extend(v.to_le_bytes());
                }
                cstr(&mut b, "TEXB0003");
                for v in [1i32, 35, 1, 64, 64, 0, 0, payload.len() as i32] {
                    b.extend(v.to_le_bytes());
                }
                b.extend_from_slice(&payload);
                write("materials/vid.tex", &b)?;
            }
            write(
                "scene.json",
                br#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
                "objects": [
                  { "id": 1, "name": "Vid", "image": "models/vid.json",
                    "origin": "32 32 0", "size": "64 64" } ] }"#,
            )?;
            let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/core-assets/assets");
            let vfs = truongpaper_we_formats::WeVirtualFileSystem::mount(
                smoke_dir.clone(),
                smoke_dir.join("core"),
            )
            .with_bundled_assets_dir(Some(bundled));
            let graph = truongpaper_renderer::SceneGraph::load(
                &vfs,
                "scene.json",
                None,
                [64.0, 64.0].into(),
            )
            .map_err(|e| format!("embedded-video smoke scene load failed: {e}"))?;
            let mut renderer = truongpaper_renderer::SceneRenderer::new(
                &device,
                &queue,
                truongpaper_renderer::scene_renderer::HDR_FORMAT,
                graph.scene_size,
            );
            let warnings = renderer.load(&device, &queue, &vfs, &graph);
            if !warnings.is_empty() {
                return Err(format!("embedded-video smoke load warnings: {warnings:?}").into());
            }
            let video_paths = renderer.embedded_video_paths();
            if !video_paths.iter().any(|p| p == "materials/vid.tex") {
                return Err(format!(
                    "embedded-video tex not registered as a video placeholder: {video_paths:?}"
                )
                .into());
            }
            // Production `upload_video_frame`: a solid-red BGRA frame
            // at the placeholder size must land (and an unknown path
            // must refuse) — the render below then draws RED, not the
            // white placeholder, proving the upload path ran.
            let red_frame = truongpaper_renderer::VideoFrame {
                width: 64,
                height: 64,
                stride: 64 * 4,
                format: truongpaper_renderer::VideoPixelFormat::Bgra8,
                data: [0u8, 0, 255, 255].repeat(64 * 64),
            };
            if !renderer.upload_video_frame(&queue, "materials/vid.tex", &red_frame) {
                return Err("upload_video_frame must accept the vid.tex frame".into());
            }
            if renderer.upload_video_frame(&queue, "materials/nope.tex", &red_frame) {
                return Err("upload_video_frame must refuse an unknown path".into());
            }
            // Production `reload` of the same scene: textures (and the
            // uploaded video frame above) stay on the GPU while
            // shaders/targets rebuild — the render below must still
            // draw the uploaded red frame, not a fresh placeholder.
            let reload_warnings = renderer.reload(&device, &queue, &vfs, &graph);
            if !reload_warnings.is_empty() {
                return Err(
                    format!("embedded-video smoke reload warnings: {reload_warnings:?}").into(),
                );
            }
            let video_paths = renderer.embedded_video_paths();
            if !video_paths.iter().any(|p| p == "materials/vid.tex") {
                return Err(
                    format!("embedded-video tex must survive reload: {video_paths:?}").into(),
                );
            }
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_video_target"),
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
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_video_readback"),
                size: (512 * 64) as u64,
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
                        bytes_per_row: Some(512),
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
            let data = slice.get_mapped_range();
            let i = ((32 * 64 + 32) * 8) as usize;
            let center = [
                f16_to_f32(u16::from_le_bytes([data[i], data[i + 1]])),
                f16_to_f32(u16::from_le_bytes([data[i + 2], data[i + 3]])),
                f16_to_f32(u16::from_le_bytes([data[i + 4], data[i + 5]])),
            ];
            // Red, not the white placeholder: the uploaded frame
            // survived `reload` (textures stay on the GPU) and the
            // render drew it. Finite checks included (a +Inf centre
            // channel must not pass the red-positive test).
            if !center[0].is_finite()
                || center[0] < 0.9
                || center.iter().any(|c| !c.is_finite())
                || center[1] > 0.25
                || center[2] > 0.25
            {
                return Err(format!(
                    "uploaded video frame (red) must draw at the centre after reload, got {center:?}"
                )
                .into());
            }
        }
        // R8/RG88 and half-float (R16F/RG1616F/RGBA16161616F)
        // effect-FBO formats through a passthrough effect:
        // a genericimage pass copies `previous` into a 1-channel /
        // 2-channel `_rt_` FBO, a second genericimage pass samples
        // that FBO back to the layer output. The pipeline-build loop
        // above only CREATES the composite pipelines at these
        // formats (lazy — no draw ever validated the pairing); here
        // the production scene path draws through them and the full
        // centre tuple must show exactly the channels the FBO format
        // carries: R8 keeps R only (G/B zero), RG88 keeps R+G (B zero),
        // and likewise for the half-float spellings.
        // Tuple: (format tag, G carries the source 100, B carries
        // the source 50). Covers the 8-bit formats AND the
        // half-float FBO formats whose pipelines were only CREATED
        // above — the r16f/rg1616f/rgba16161616f draws must land the
        // same channels through the production scene path.
        for (fmt_tag, expect_g, expect_b) in [
            ("r8", false, false),
            ("rg88", true, false),
            ("r16f", false, false),
            ("rg1616f", true, false),
            ("rgba16161616f", true, true),
        ] {
            let smoke_dir = std::env::temp_dir().join(format!(
                "truongpaper-smoke-fbo-{fmt_tag}-{}",
                std::process::id()
            ));
            let _smoke_guard = SmokeDirGuard::new(smoke_dir.clone());
            let write = |rel: &str, content: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
                let path = smoke_dir.join(rel);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, content)?;
                Ok(())
            };
            write(
                "models/pic.json",
                br#"{ "material": "materials/pic.json", "width": 64, "height": 64 }"#,
            )?;
            write(
                "materials/pic.json",
                br#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": ["pic"] } ] }"#,
            )?;
            {
                // Uncompressed RGBA8888 `.tex`: uniform (200, 100, 50).
                let rgba: Vec<u8> = [200u8, 100, 50, 255].repeat(64);
                let mut b: Vec<u8> = Vec::new();
                let cstr = |b: &mut Vec<u8>, s: &str| {
                    b.extend_from_slice(s.as_bytes());
                    b.push(0);
                };
                cstr(&mut b, "TEXV0005");
                cstr(&mut b, "TEXI0001");
                for v in [0i32, 0, 8, 8, 8, 8, 0] {
                    b.extend(v.to_le_bytes());
                }
                cstr(&mut b, "TEXB0003");
                for v in [1i32, -1, 1, 8, 8, 0, 0, rgba.len() as i32] {
                    b.extend(v.to_le_bytes());
                }
                b.extend_from_slice(&rgba);
                write("materials/pic.tex", &b)?;
            }
            write(
                "materials/passthrough.json",
                br#"{ "passes": [ { "shader": "genericimage2", "blending": "normal", "depthtest": "disabled", "depthwrite": "disabled", "cullmode": "nocull", "textures": [null] } ] }"#,
            )?;
            write(
                "effects/passthrough/effect.json",
                format!(
                    r#"{{ "version": 1, "name": "ProbePassthrough",
                       "passes": [
                         {{ "material": "materials/passthrough.json", "target": "_rt_ProbeBuf",
                            "bind": [{{ "name": "previous", "index": 0 }}] }},
                         {{ "material": "materials/passthrough.json",
                            "bind": [{{ "name": "_rt_ProbeBuf", "index": 0 }}] }} ],
                       "fbos": [ {{ "name": "_rt_ProbeBuf", "scale": 1, "format": "{fmt_tag}" }} ] }}"#
                )
                .as_bytes(),
            )?;
            write(
                "scene.json",
                br#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
                "objects": [
                  { "id": 1, "name": "Probe", "image": "models/pic.json",
                    "origin": "32 32 0", "size": "64 64",
                    "effects": [ { "file": "effects/passthrough/effect.json" } ] } ] }"#,
            )?;
            let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources/core-assets/assets");
            let vfs = truongpaper_we_formats::WeVirtualFileSystem::mount(
                smoke_dir.clone(),
                smoke_dir.join("core"),
            )
            .with_bundled_assets_dir(Some(bundled));
            let graph = truongpaper_renderer::SceneGraph::load(
                &vfs,
                "scene.json",
                None,
                [64.0, 64.0].into(),
            )
            .map_err(|e| format!("{fmt_tag} passthrough smoke scene load failed: {e}"))?;
            let mut renderer = truongpaper_renderer::SceneRenderer::new(
                &device,
                &queue,
                truongpaper_renderer::scene_renderer::HDR_FORMAT,
                graph.scene_size,
            );
            let warnings = renderer.load(&device, &queue, &vfs, &graph);
            if !warnings.is_empty() {
                return Err(
                    format!("{fmt_tag} passthrough smoke load warnings: {warnings:?}").into(),
                );
            }
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("smoke_fbo_target"),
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
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("smoke_fbo_readback"),
                size: (512 * 64) as u64,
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
                        bytes_per_row: Some(512),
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
            let data = slice.get_mapped_range();
            let i = ((32 * 64 + 32) * 8) as usize;
            let center = [
                f16_to_f32(u16::from_le_bytes([data[i], data[i + 1]])),
                f16_to_f32(u16::from_le_bytes([data[i + 2], data[i + 3]])),
                f16_to_f32(u16::from_le_bytes([data[i + 4], data[i + 5]])),
                f16_to_f32(u16::from_le_bytes([data[i + 6], data[i + 7]])),
            ];
            // Full tuple: R carries the source 200 (200/255 raw on
            // this path), G carries 100 (100/255) only where the FBO
            // format has a G channel, B carries 50 (50/255) only for
            // rgba16161616f, alpha stays opaque. All finite.
            let g_ok = if expect_g {
                center[1].is_finite() && (0.35..=0.44).contains(&center[1])
            } else {
                center[1].is_finite() && center[1].abs() < 0.02
            };
            let b_ok = if expect_b {
                center[2].is_finite() && (0.16..=0.23).contains(&center[2])
            } else {
                center[2].is_finite() && center[2].abs() < 0.02
            };
            if !center[0].is_finite()
                || !(0.75..=0.82).contains(&center[0])
                || !g_ok
                || !b_ok
                || !center[3].is_finite()
                || center[3] < 0.9
            {
                return Err(format!(
                    "{fmt_tag} passthrough centre tuple must be R~0.784 G{} B{} A~1 finite, got {center:?}",
                    if expect_g { "~0.392" } else { "~0" },
                    if expect_b { "~0.196" } else { "~0" },
                )
                .into());
            }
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
        // `FindWindowW` returns `Err` when Progman is not found, so
        // the `?` above is the not-found check (a null-HWND `Ok`
        // never occurs; the old post-`?` null check was dead).
        let progman = unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) }?;
        println!(
            "[wallpaper_smoke] Verified Windows Progman HWND: {:?}",
            progman
        );
    }

    println!("[wallpaper_smoke] PASS");
    Ok(())
}
