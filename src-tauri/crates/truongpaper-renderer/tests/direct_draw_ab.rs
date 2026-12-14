//! A/B pixel check of the direct-draw path (skipped when no adapter is available). Lives in its
//! own test binary because it sets a process-wide environment variable.
mod common;

use common::TempDir;
use glam::Vec2;
use truongpaper_renderer::scene_renderer::{FrameUniformInputs, HDR_FORMAT};
use truongpaper_renderer::{CameraState, SceneGraph, SceneRenderer};
use truongpaper_we_formats::WeVirtualFileSystem;

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))?;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None)).ok()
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

/// Uncompressed RGBA8888 `.tex` (TEXV0005 / TEXB0003, one mip).
fn tex_file(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    let cstr = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    let i32le = |b: &mut Vec<u8>, v: i32| b.extend_from_slice(&v.to_le_bytes());
    cstr(&mut b, "TEXV0005");
    cstr(&mut b, "TEXI0001");
    for v in [
        0,
        0,
        width as i32,
        height as i32,
        width as i32,
        height as i32,
        0,
    ] {
        i32le(&mut b, v);
    }
    cstr(&mut b, "TEXB0003");
    for v in [
        1,
        -1,
        1,
        width as i32,
        height as i32,
        0,
        0,
        rgba.len() as i32,
    ] {
        i32le(&mut b, v);
    }
    b.extend_from_slice(rgba);
    b
}

/// Renders `scene` once into a `size`x`size` Rgba16Float target and returns RGBA f32 pixels,
/// the combined load/render messages, and the renderer's direct-draw
/// count for the render (distinguishable direct-vs-FBO path evidence).
fn render_hdr_with(
    t: &TempDir,
    scene: &str,
    size: u32,
    bundled: bool,
) -> Option<(Vec<f32>, Vec<String>, usize)> {
    let (device, queue) = device()?;
    device.push_error_scope(wgpu::ErrorFilter::Validation);
    t.write("scene.json", scene);
    let mut vfs = WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("core"));
    if bundled {
        vfs = vfs.with_bundled_assets_dir(Some(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../resources/core-assets/assets"),
        ));
    }
    let graph = SceneGraph::load(&vfs, "scene.json", None, Vec2::splat(size as f32)).unwrap();
    let mut renderer = SceneRenderer::new(&device, &queue, HDR_FORMAT, graph.scene_size);
    let load_warnings = renderer.load(&device, &queue, &vfs, &graph);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: size,
            height: size,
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
    let row = size * 8;
    assert_eq!(row % 256, 0);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * size) as u64,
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
                bytes_per_row: Some(row),
                rows_per_image: Some(size),
            },
        },
        wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::Maintain::Wait);
    let data = slice.get_mapped_range();
    let px: Vec<f32> = data
        .chunks_exact(2)
        .map(|c| f16_to_f32(u16::from_le_bytes([c[0], c[1]])))
        .collect();
    drop(data);
    drop(slice);
    assert!(
        px.iter().all(|v| v.is_finite()),
        "non-finite pixels in direct_draw_ab framebuffer"
    );
    if let Some(err) = pollster::block_on(device.pop_error_scope()) {
        panic!("wgpu validation errors during direct_draw_ab render: {err:?}");
    }
    // Load warnings + render diagnostics together: the A/B test asserts
    // this combined list is clean on BOTH paths (no skipped pass, no
    // plain-copy fallback) as positive evidence the intended paths ran.
    let mut messages = load_warnings;
    messages.extend(renderer.diagnostics());
    Some((px, messages, renderer.direct_draw_count()))
}

/// Image layers through the effect layer (no effects, so the plan is a
/// plain image composite eligible for the direct-draw path) must draw the
/// same pixels directly as through the offscreen FBO path
/// (`TRUONGPAPER_NO_DIRECT_DRAW`), within 1/255. A `solidlayer` model
/// would take the Solid shortcut and never exercise the effect-layer
/// direct draw, so the scene uses a real image model + texture instead
/// (64x64, matching the layer size the direct path requires).
#[test]
fn direct_draw_matches_the_offscreen_path() {
    let t = TempDir::new("gpu-direct-ab");
    let white = tex_file(64, 64, &vec![255u8; 64 * 64 * 4]);
    std::fs::create_dir_all(t.path().join("materials")).unwrap();
    std::fs::write(t.path().join("materials/img.tex"), &white).unwrap();
    t.write(
        "models/img.json",
        r#"{ "material": "materials/img.json", "width": 64, "height": 64 }"#,
    );
    t.write(
        "materials/img.json",
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": ["img"] } ] }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0.1 0.2 0.3" },
        "objects": [
          { "name": "A", "image": "models/img.json", "origin": "32 32 0", "size": "64 64",
            "color": "0.8 0.3 0.1" },
          { "name": "B", "image": "models/img.json", "origin": "24 40 0", "size": "64 64",
            "color": "0.2 0.9 0.4", "alpha": 0.5 },
          { "name": "C", "image": "models/img.json", "origin": "44 20 0", "size": "64 64",
            "color": "1 1 1", "brightness": 0.6, "alpha": 0.75 } ] }"#;
    std::env::remove_var("TRUONGPAPER_NO_DIRECT_DRAW");
    let Some((direct, direct_diag, direct_count)) = render_hdr_with(&t, scene, 64, true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    std::env::set_var("TRUONGPAPER_NO_DIRECT_DRAW", "1");
    let fbo = render_hdr_with(&t, scene, 64, true);
    std::env::remove_var("TRUONGPAPER_NO_DIRECT_DRAW");
    let (fbo, fbo_diag, fbo_count) = fbo.expect("adapter vanished");
    assert_eq!(direct.len(), fbo.len());
    // Positive intended-path evidence: neither render fell back (no
    // skipped pass / plain-copy diagnostics or load warnings), and the
    // direct render actually drew the tinted layers (corner pixel is
    // the A+B blend, not the clear color) — identical pixels alone
    // would also pass if both renders silently took the FBO path.
    assert!(
        direct_diag.is_empty(),
        "direct render warnings: {direct_diag:?}"
    );
    assert!(fbo_diag.is_empty(), "fbo render warnings: {fbo_diag:?}");
    // Distinguishable path evidence: the direct render must have taken
    // the bypass for all three eligible layers, and the env-forced
    // comparison render must have taken it for none — identical
    // pixels with both counters at zero would mean both renders
    // silently used the FBO path and the A/B proved nothing.
    assert_eq!(
        direct_count, 3,
        "direct render should draw all 3 layers directly, drew {direct_count}"
    );
    assert_eq!(
        fbo_count, 0,
        "env-forced FBO render drew {fbo_count} layers directly"
    );
    // Corner pixel: layer A (tint .8 .3 .1, opaque) with layer B
    // (.2 .9 .4 at alpha .5) blended over it => (.5, .6, .25); layer C
    // does not reach the corner. Anything near the (.1, .2, .3) clear
    // color would mean the layers never drew.
    let corner = &direct[0..3];
    assert!(
        (0.45..0.55).contains(&corner[0])
            && (0.55..0.65).contains(&corner[1])
            && (0.2..0.3).contains(&corner[2]),
        "direct corner should be A+B blend, got {corner:?}"
    );
    // NaN-aware diff: a NaN channel on either side counts as a failure
    // (`f32::max` silently discards NaN operands, hiding poisoned pixels).
    let worst = direct
        .iter()
        .zip(&fbo)
        .map(|(a, b)| {
            if a.is_nan() || b.is_nan() {
                f32::INFINITY
            } else {
                (a - b).abs()
            }
        })
        .fold(0.0f32, f32::max);
    assert!(worst <= 1.0 / 255.0, "max channel difference {worst}");
}
