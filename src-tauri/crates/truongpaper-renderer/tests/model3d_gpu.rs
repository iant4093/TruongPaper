//! GPU test for 3D model drawing: a near cube must occlude a far cube drawn after it
//! (skipped when no adapter is available).
mod common;
use glam::{Mat4, Quat, Vec3, Vec4};
use truongpaper_renderer::model3d::{
    ModelBlend, ModelCull, ModelFrame, ModelMaterial, ModelResources, DEFAULT_LIGHT_DIR,
};
use truongpaper_we_formats::{StaticMdl, StaticMdlVertex};

const SIZE: u32 = 64;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None)).ok()
}

fn cube() -> StaticMdl {
    let p = [
        [-1.0, -1.0, -1.0],
        [1.0, -1.0, -1.0],
        [1.0, 1.0, -1.0],
        [-1.0, 1.0, -1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [1.0, 1.0, 1.0],
        [-1.0, 1.0, 1.0],
    ];
    #[rustfmt::skip]
    let indices: Vec<u32> = vec![
        4, 5, 6, 4, 6, 7, 1, 0, 3, 1, 3, 2, 5, 1, 2, 5, 2, 6,
        0, 4, 7, 0, 7, 3, 7, 6, 2, 7, 2, 3, 0, 1, 5, 0, 5, 4,
    ];
    StaticMdl {
        version: "MDLV0023".into(),
        material: "materials/cube.json".into(),
        bbox_min: [-1.0; 3],
        bbox_max: [1.0; 3],
        vertices: p
            .iter()
            .map(|&position| StaticMdlVertex {
                position,
                normal: Vec3::from(position).normalize().to_array(),
                tangent: [1.0, 0.0, 0.0, 1.0],
                uv: [0.5, 0.5],
            })
            .collect(),
        indices,
    }
}

fn pixel_texture(device: &wgpu::Device, queue: &wgpu::Queue, rgba: [u8; 4]) -> wgpu::TextureView {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        tex.as_image_copy(),
        &rgba,
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    tex.create_view(&wgpu::TextureViewDescriptor::default())
}

fn material(depth_test: bool) -> ModelMaterial {
    ModelMaterial {
        lit: false,
        color: Vec3::ONE,
        brightness: 1.0,
        alpha: 1.0,
        emissive: Vec3::ZERO,
        blend: ModelBlend::Opaque,
        cull: ModelCull::Back,
        depth_test,
        depth_write: true,
    }
}

/// Draws the near green cube first, then the far red cube; returns the center pixel and a
/// pixel covered only by the far cube.
fn render(depth_test: bool) -> Option<([u8; 4], [u8; 4])> {
    let (device, queue) = device()?;
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let white = pixel_texture(&device, &queue, [255; 4]);
    let black = pixel_texture(&device, &queue, [0; 4]);
    let mut res = ModelResources::new(&device, FORMAT, SIZE, SIZE);
    let mesh = cube();
    let near = res.create_model(&device, &mesh, material(depth_test), &white, &black);
    let far = res.create_model(&device, &mesh, material(depth_test), &white, &black);

    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: SIZE,
            height: SIZE,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let capture = Mat4::look_at_rh(Vec3::new(0.0, 0.0, 6.0), Vec3::ZERO, Vec3::Y);
    let vp = Mat4::perspective_rh(60f32.to_radians(), 1.0, 0.1, 100.0) * capture;
    let frame = |model: Mat4, tint: Vec4| ModelFrame {
        mvp: vp * model,
        model,
        view: capture,
        capture: Mat4::IDENTITY,
        tint,
        ambient: Vec3::ONE,
        light_dir: DEFAULT_LIGHT_DIR,
        light_color: Vec3::ZERO,
    };
    let near_m = Mat4::from_scale_rotation_translation(
        Vec3::splat(0.5),
        Quat::from_rotation_y(0.3),
        Vec3::new(0.0, 0.0, 2.0),
    );
    let far_m = Mat4::from_scale_rotation_translation(
        Vec3::splat(2.0),
        Quat::IDENTITY,
        Vec3::new(0.0, 0.0, -3.0),
    );
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        // Clear the color target first.
        let _ = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }
    res.begin_frame();
    // Stable per-texture identity (the texture owner's own address), as
    // `draw_sized_with_color_identity` expects — not the view wrapper's.
    let color_identity = &target as *const wgpu::Texture as usize;
    res.draw_sized_with_color_identity(
        &device,
        &queue,
        &mut encoder,
        &view,
        (SIZE, SIZE),
        color_identity,
        &near,
        &frame(near_m, Vec4::new(0.0, 1.0, 0.0, 1.0)),
    );
    res.draw_sized_with_color_identity(
        &device,
        &queue,
        &mut encoder,
        &view,
        (SIZE, SIZE),
        color_identity,
        &far,
        &frame(far_m, Vec4::new(1.0, 0.0, 0.0, 1.0)),
    );
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (SIZE * SIZE * 4) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::ImageCopyBuffer {
            buffer: &buffer,
            layout: wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(SIZE * 4),
                rows_per_image: Some(SIZE),
            },
        },
        wgpu::Extent3d {
            width: SIZE,
            height: SIZE,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::Maintain::Wait);
    let data = buffer.slice(..).get_mapped_range().to_vec();
    let px = |x: u32, y: u32| {
        let i = ((y * SIZE + x) * 4) as usize;
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    };
    // Far cube (half-size 2 at distance 9) spans roughly +-0.38 of the view; pick a pixel near
    // its edge but outside the near cube.
    let pixels = (px(SIZE / 2, SIZE / 2), px(SIZE / 2 + 12, SIZE / 2));
    if let Some(err) = pollster::block_on(device.pop_error_scope()) {
        panic!("wgpu validation errors during model3d_gpu render: {err:?}");
    }
    Some(pixels)
}

#[test]
fn depth_test_keeps_the_nearer_cube_in_front() {
    let Some((center, side)) = render(true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    assert_eq!(
        &center[..3],
        &[0, 255, 0],
        "near green cube must win the center"
    );
    assert_eq!(&side[..3], &[255, 0, 0], "far red cube visible beside it");
}

#[test]
fn without_depth_test_the_later_cube_overwrites() {
    let Some((center, _)) = render(false) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    assert_eq!(&center[..3], &[255, 0, 0], "painter's order without depth");
}

/// Synthetic static `.mdl` bytes (MDLV0023: one skin, bounding box,
/// 0xF vertex block of 48-byte vertices, u16 indices) for the shared
/// [`cube`] mesh — the real on-disk format the production loader parses.
fn synthetic_cube_mdl() -> Vec<u8> {
    let mesh = cube();
    let mut b = b"MDLV0023\0".to_vec();
    b.extend(0u32.to_le_bytes()); // flags
    b.extend(1u32.to_le_bytes()); // skin count
    b.extend(0u32.to_le_bytes());
    b.extend_from_slice(b"materials/cube.json\0");
    b.extend(0u32.to_le_bytes()); // separator word
    for v in [-1.0f32, -1.0, -1.0, 1.0, 1.0, 1.0] {
        b.extend(v.to_le_bytes()); // bbox min/max
    }
    b.extend(0xFu32.to_le_bytes()); // vertex format: pos|normal|tangent|uv
    b.extend(((mesh.vertices.len() * 48) as u32).to_le_bytes());
    for v in &mesh.vertices {
        for f in v
            .position
            .iter()
            .chain(&v.normal)
            .chain(&v.tangent)
            .chain(&v.uv)
        {
            b.extend(f.to_le_bytes());
        }
    }
    b.extend(((mesh.indices.len() * 2) as u32).to_le_bytes());
    for i in &mesh.indices {
        b.extend((*i as u16).to_le_bytes());
    }
    b
}

/// Uncompressed RGBA8888 `.tex` (TEXV0005 / TEXB0003, one mip).
fn tex_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    let mut cstr = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    cstr(&mut b, "TEXV0005");
    cstr(&mut b, "TEXI0001");
    for v in [
        0i32,
        0,
        width as i32,
        height as i32,
        width as i32,
        height as i32,
        0,
    ] {
        b.extend(v.to_le_bytes());
    }
    cstr(&mut b, "TEXB0003");
    for v in [
        1i32,
        -1,
        1,
        width as i32,
        height as i32,
        0,
        0,
        rgba.len() as i32,
    ] {
        b.extend(v.to_le_bytes());
    }
    b.extend_from_slice(rgba);
    b
}

fn f16_to_f32(bits: u16) -> f32 {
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
}

/// End-to-end: synthetic `.mdl` bytes on disk -> `SceneGraph::load` ->
/// `SceneRenderer::load` -> render to an HDR target. The cube's front
/// face must land green at the centre (diffuse texel), proving the
/// whole model path (mdl parse, material, texture upload, model draw)
/// — the direct `ModelResources` tests above never touch it.
#[test]
fn scene_graph_model_layer_renders_synthetic_mdl_to_hdr() {
    use truongpaper_renderer::scene_renderer::{FrameUniformInputs, HDR_FORMAT};
    use truongpaper_renderer::{CameraState, SceneGraph, SceneRenderer};
    use truongpaper_we_formats::WeVirtualFileSystem;

    let t = common::TempDir::new("model3d-e2e");
    std::fs::create_dir_all(t.path().join("models")).unwrap();
    std::fs::write(t.path().join("models/cube.mdl"), synthetic_cube_mdl()).unwrap();
    t.write(
        "materials/cube.json",
        r#"{ "passes": [ { "shader": "genericmodel", "blending": "none",
            "depthtest": "enabled", "depthwrite": "enabled", "textures": ["diffuse"] } ] }"#,
    );
    let green = tex_rgba(8, 8, &[0u8, 255, 0, 255].repeat(64).as_slice());
    std::fs::create_dir_all(t.path().join("materials")).unwrap();
    std::fs::write(t.path().join("materials/diffuse.tex"), &green).unwrap();
    t.write(
        "scene.json",
        r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
               "clearcolor": "0 0 0" },
        "objects": [ { "name": "Cube", "model": "models/cube.mdl",
                       "origin": "32 32 0", "size": "32 32" } ] }"#,
    );
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    let vfs = WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("no-core"));
    let graph = SceneGraph::load(&vfs, "scene.json", None, glam::Vec2::splat(64.0)).unwrap();
    let mut renderer = SceneRenderer::new(&device, &queue, HDR_FORMAT, graph.scene_size);
    let warnings = renderer.load(&device, &queue, &vfs, &graph);
    assert!(warnings.is_empty(), "{warnings:?}");
    let diags = renderer.diagnostics();
    assert!(diags.is_empty(), "{diags:?}");
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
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
    let view = target.create_view(&Default::default());
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (512 * 64) as u64,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    renderer.render(
        &device,
        &queue,
        &mut encoder,
        &view,
        &graph,
        &CameraState::new(),
        &FrameUniformInputs::default(),
    );
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::ImageCopyBuffer {
            buffer: &buffer,
            layout: wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(512),
                rows_per_image: Some(64),
            },
        },
        target.size(),
    );
    queue.submit(Some(encoder.finish()));
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::Maintain::Wait);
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
    let center = px(32, 32);
    let corner = px(2, 2);
    // Finite asserts first: a +Inf green channel passed the bare
    // `> 0.5` centre check, and NaN corner comparisons hide behind
    // `!(< 0.1)` only by accident of the assert negation.
    assert!(
        center.iter().all(|v| v.is_finite()),
        "centre pixel must be finite, got {center:?}"
    );
    assert!(
        corner.iter().all(|v| v.is_finite()),
        "corner pixel must be finite, got {corner:?}"
    );
    if let Some(err) = pollster::block_on(device.pop_error_scope()) {
        panic!("wgpu validation errors during model3d e2e render: {err:?}");
    }
    assert!(
        center[1] > 0.5 && center[0] < 0.4 && center[2] < 0.4,
        "cube front face must draw diffuse green at the centre, got {center:?}"
    );
    assert!(
        corner[1] < 0.1,
        "corner outside the cube must stay clear, got {corner:?}"
    );
}
