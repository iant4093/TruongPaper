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
        let scene_particle = make_module(
            "scene_particle.wgsl",
            truongpaper_renderer::scene_renderer::SCENE_PARTICLE_WGSL,
        );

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

        let mut pipelines: Vec<wgpu::RenderPipeline> = Vec::new();
        let mut build = |label: String,
                         module: &wgpu::ShaderModule,
                         vertex: &str,
                         fragment: &str,
                         buffers: &[wgpu::VertexBufferLayout]| {
            pipelines.push(
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(&label),
                    layout: None,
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
                }),
            );
        };
        build(
            "kawase fs_downsample".into(),
            &modules[kawase].1,
            "vs_main",
            "fs_downsample",
            &[],
        );
        build(
            "kawase fs_upsample".into(),
            &modules[kawase].1,
            "vs_main",
            "fs_upsample",
            &[],
        );
        build(
            "compositor".into(),
            &modules[compositor].1,
            "vs_main",
            "fs_main",
            &[],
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
            );
        }
        build(
            "particle_refract".into(),
            &modules[refract].1,
            "vs_main",
            "fs_main",
            &[particle_layout.clone()],
        );
        // Scene composite: both fragment entry points (fs_main is the
        // plain textured-quad/blit path, fs_layer_color the blend-mode
        // path reading the group(1) backdrop).
        build(
            "scene_composite fs_main".into(),
            &modules[composite].1,
            "vs_main",
            "fs_main",
            &[composite_layout.clone()],
        );
        build(
            "scene_composite fs_layer_color".into(),
            &modules[composite].1,
            "vs_main",
            "fs_layer_color",
            &[composite_layout.clone()],
        );
        // Scene sprite particle shader (same 68-byte vertex layout as
        // the refract variant).
        build(
            "scene_particle".into(),
            &modules[scene_particle].1,
            "vs_main",
            "fs_main",
            &[particle_layout.clone()],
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
