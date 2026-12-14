//! GPU smoke tests for the scene renderer (skipped when no adapter is available).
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

/// Renders `scene` once into a `size`x`size` Rgba16Float target and returns RGBA f32 pixels.
/// The second element is the renderer's diagnostics; the third is the
/// `SceneRenderer::load` warnings return (threaded through instead of
/// discarded, so tests assert on load health explicitly).
fn render_hdr(t: &TempDir, scene: &str, size: u32) -> Option<(Vec<f32>, Vec<String>, Vec<String>)> {
    render_hdr_with(t, scene, size, false)
}

/// [`render_hdr`], optionally with the bundled stock assets (effects, `util/white`) mounted.
fn render_hdr_with(
    t: &TempDir,
    scene: &str,
    size: u32,
    bundled: bool,
) -> Option<(Vec<f32>, Vec<String>, Vec<String>)> {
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
        "non-finite pixels in scene_gpu framebuffer"
    );
    if let Some(err) = pollster::block_on(device.pop_error_scope()) {
        panic!("wgpu validation errors during scene_gpu render: {err:?}");
    }
    Some((px, renderer.diagnostics(), load_warnings))
}

#[test]
fn scene_target_keeps_values_above_one() {
    let t = TempDir::new("gpu-hdr");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 64, "height": 64 }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 } },
        "objects": [ { "name": "Bright", "image": "models/solid.json", "origin": "32 32 0",
                       "size": "64 64", "color": "1 1 1", "brightness": 3.0 } ] }"#;
    let Some((px, _, _)) = render_hdr(&t, scene, 64) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let mid = ((32 * 64 + 32) * 4) as usize;
    assert!(px[mid] > 2.5, "expected HDR value, got {}", px[mid]);
}

#[test]
fn text_layer_draws_glyph_pixels_when_a_font_exists() {
    let t = TempDir::new("gpu-text");
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [ { "name": "Label", "text": "MMMM", "size": "64 64", "origin": "32 32 0",
                       "pointsize": 40, "color": "1 1 1" } ] }"#;
    let Some((px, diag, warnings)) = render_hdr(&t, scene, 64) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    if diag.iter().any(|d| d.contains("no usable font")) {
        return;
    }
    assert!(diag.is_empty(), "{diag:?}");
    assert!(warnings.is_empty(), "load warnings: {warnings:?}");
    let lit = px.chunks_exact(4).filter(|p| p[0] > 0.5).count();
    assert!(lit > 40, "text should light some pixels, got {lit}");
}

/// Regression (2887099508): a composition layer that has no visible effect must not change the
/// image behind it (it used to redraw the whole frame squeezed into its own bounds).
#[test]
fn effectless_composition_layer_leaves_the_scene_unchanged() {
    let t = TempDir::new("gpu-compose-noop");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 32, "height": 64 }"#,
    );
    t.write(
        "core/models/util/composelayer.json",
        r#"{ "passthrough": true, "autosize": true }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [
          { "name": "Red", "image": "models/solid.json", "origin": "16 32 0", "size": "32 64",
            "color": "1 0 0" },
          { "name": "Blue", "image": "models/solid.json", "origin": "48 32 0", "size": "32 64",
            "color": "0 0 1" },
          { "name": "Glass", "image": "models/util/composelayer.json", "origin": "48 32 0",
            "size": "32 64", "copybackground": true } ] }"#;
    let Some((px, diag, warnings)) = render_hdr(&t, scene, 64) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    assert!(diag.is_empty(), "load diagnostics: {diag:?}");
    assert!(warnings.is_empty(), "load warnings: {warnings:?}");
    for x in [34u32, 40, 60] {
        let i = ((32 * 64 + x) * 4) as usize;
        assert!(
            px[i] < 0.1 && px[i + 2] > 0.9,
            "x={x}: expected blue, got {:?}",
            &px[i..i + 4]
        );
    }
}

/// Regression (2370927443): a composition layer renders its child layers into itself, so its
/// effects apply to the children; `copybackground: false` starts the group transparent.
#[test]
fn composition_layer_renders_its_children_through_its_effects() {
    let t = TempDir::new("gpu-compose-group");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 8, "height": 8 }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [
          { "id": 1, "name": "Group", "image": "models/util/composelayer.json",
            "origin": "48 32 0", "size": "32 64", "copybackground": false,
            "effects": [ { "file": "effects/tint/effect.json", "passes": [
                { "constantshadervalues": { "color": "1 0 0", "alpha": 1.0 } } ] } ] },
          { "id": 2, "name": "Child", "image": "models/solid.json", "parent": 1,
            "origin": "0 0 0", "size": "8 8", "color": "1 1 1" } ] }"#;
    let Some((px, _, _)) = render_hdr_with(&t, scene, 64, true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let at = |x: u32, y: u32| {
        let i = ((y * 64 + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };
    let c = at(48, 32);
    assert!(
        c[0] > 0.9 && c[1] < 0.1 && c[2] < 0.1,
        "child tinted red, got {c:?}"
    );
    let bg = at(40, 8);
    assert!(
        bg.iter().all(|v| *v < 0.05),
        "group outside child is clear, got {bg:?}"
    );
}

/// Regression (2983846453 & co.): a named but missing texture draws nothing, not a white box.
#[test]
fn missing_texture_falls_back_to_transparent() {
    let t = TempDir::new("gpu-missing-tex");
    t.write(
        "models/img.json",
        r#"{ "material": "materials/img.json", "width": 64, "height": 64 }"#,
    );
    t.write(
        "materials/img.json",
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent",
             "textures": ["does_not_exist"] } ] }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [ { "name": "Img", "image": "models/img.json", "origin": "32 32 0",
                       "size": "64 64" } ] }"#;
    let Some((px, diag, warnings)) = render_hdr_with(&t, scene, 64, true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    // The genericimage2 pass must have COMPILED and run (diagnostics
    // clean of shader failures): a compile failure falls back to a
    // plain copy of the placeholder, which would paint the quad
    // instead of sampling the missing texture as transparent. A
    // texture-unreadable note is the only legitimate diagnostic here.
    assert!(
        diag.iter()
            .all(|d| d.contains("unreadable") || d.contains("placeholder")),
        "missing-texture pass was not cleanly compiled: {diag:?}"
    );
    // The load warnings are threaded through (not discarded): any
    // warning present must be the missing texture itself (the
    // unreadable note may instead ride in diagnostics, as here), and
    // nothing else may warn.
    assert!(
        warnings.iter().all(|w| w.contains("does_not_exist")
            || w.contains("unreadable")
            || w.contains("fallback")),
        "unexpected load warnings for missing texture: {warnings:?}"
    );
    let mid = ((32 * 64 + 32) * 4) as usize;
    assert!(
        px[mid..mid + 3].iter().all(|v| *v < 0.05),
        "{:?}",
        &px[mid..mid + 4]
    );
}

/// Regression (3299228616): `colorBlendMode` 9 (linear dodge) adds the layer to the scene, so a
/// mostly black ripple layer no longer paints a black box over the water.
#[test]
fn color_blend_mode_linear_dodge_adds() {
    let t = TempDir::new("gpu-blend-add");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 64, "height": 64 }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [
          { "name": "Bg", "image": "models/solid.json", "origin": "32 32 0", "size": "64 64",
            "color": "0 0.5 0" },
          { "name": "Add", "image": "models/solid.json", "origin": "32 32 0", "size": "64 64",
            "color": "0.25 0 0", "colorBlendMode": 9,
            "effects": [ { "file": "effects/tint/effect.json", "passes": [
                { "constantshadervalues": { "color": "0.25 0 0", "alpha": 0.0 } } ] } ] } ] }"#;
    let Some((px, diag, warnings)) = render_hdr_with(&t, scene, 64, true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    assert!(
        diag.is_empty() && warnings.is_empty(),
        "unexpected diagnostics/warnings: diag={diag:?} warnings={warnings:?}"
    );
    let i = ((32 * 64 + 32) * 4) as usize;
    let c = &px[i..i + 3];
    assert!(
        (c[0] - 0.25).abs() < 0.05 && (c[1] - 0.5).abs() < 0.05,
        "expected 0.25 0.5 0, got {c:?}"
    );
}

/// Regression (2902406982, 1444077782-style clipping/opacity masks): a passthrough composition
/// whose chain ends with alpha 0 (a missing opacity mask) reveals the scene behind it; it used
/// to be written over the scene, leaving the effect colour as a solid white/coloured box.
#[test]
fn passthrough_composition_with_zero_alpha_output_keeps_the_scene() {
    let t = TempDir::new("gpu-compose-alpha0");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 32, "height": 64 }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [
          { "name": "Blue", "image": "models/solid.json", "origin": "32 32 0", "size": "64 64",
            "color": "0 0 1" },
          { "name": "Glass", "image": "models/util/composelayer.json", "origin": "32 32 0",
            "size": "64 64", "copybackground": true,
            "effects": [
              { "file": "effects/tint/effect.json", "passes": [
                { "constantshadervalues": { "color": "1 0 0", "alpha": 1.0 } } ] },
              { "file": "effects/opacity/effect.json", "passes": [
                { "constantshadervalues": { "opacity": 0.0 } } ] } ] } ] }"#;
    let Some((px, diag, warnings)) = render_hdr_with(&t, scene, 64, true) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    // The tint + opacity effects must have LOADED (no skipped-pass
    // diagnostics or load warnings): with both silently dropped the
    // passthrough copy shows the same blue and the pixel assert below
    // would pass without the effects ever running.
    assert!(diag.is_empty(), "load diagnostics: {diag:?}");
    assert!(warnings.is_empty(), "load warnings: {warnings:?}");
    let i = ((32 * 64 + 32) * 4) as usize;
    assert!(
        px[i] < 0.1 && px[i + 2] > 0.9,
        "expected the blue scene to stay, got {:?}",
        &px[i..i + 4]
    );
}

/// A particle layer must actually draw through the production
/// particle pipeline (`SCENE_PARTICLE_WGSL` + the production
/// `PARTICLE_ATTRS` vertex layout): the smoke example builds those
/// pipelines but never renders a quad with them, so a layout/pipeline
/// mismatch would only surface as missing particles in real scenes.
/// No material texture is named, so the soft-dot fallback texture is
/// drawn (the vertex path is identical either way).
#[test]
fn particle_layer_draws_lit_pixels() {
    let t = TempDir::new("gpu-particle-layer");
    t.write(
        "particles/test.json",
        // `starttime` prewarm spawns the instantaneous burst at load
        // (the host steps systems per frame; `render_hdr` renders the
        // load state, like a first frame after prewarm).
        r#"{ "maxcount": 40, "starttime": 0.5,
            "emitter": [ { "name": "boxrandom", "rate": 0, "instantaneous": 30,
                           "distancemax": "2 2 0", "origin": "0 0 0" } ],
            "initializer": [
              { "name": "lifetimerandom", "min": 100, "max": 100 },
              { "name": "sizerandom", "min": 10, "max": 14 },
              { "name": "colorrandom", "min": "255 255 255", "max": "255 255 255" }
            ],
            "operator": [ { "name": "movement", "gravity": "0 0 0", "drag": 0 } ],
            "renderer": [ { "name": "sprite" } ] }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 64, "height": 64 },
                       "clearcolor": "0 0 0" },
        "objects": [ { "name": "P", "particle": "particles/test.json",
                       "origin": "32 32 0", "size": "64 64" } ] }"#;
    let Some((px, diag, warnings)) = render_hdr(&t, scene, 64) else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    assert!(diag.is_empty(), "particle load diagnostics: {diag:?}");
    assert!(warnings.is_empty(), "particle load warnings: {warnings:?}");
    let lit = px
        .chunks_exact(4)
        .filter(|p| p[0] > 0.5 && p[1] > 0.5 && p[2] > 0.5)
        .count();
    assert!(lit > 40, "particle layer should light pixels, got {lit}");
    let mid = ((32 * 64 + 32) * 4) as usize;
    assert!(
        px[mid..mid + 3].iter().any(|v| *v > 0.5),
        "centre pixel should be lit by spawned particles: {:?}",
        &px[mid..mid + 4]
    );
}
