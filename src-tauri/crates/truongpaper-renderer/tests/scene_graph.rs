mod common;

use common::TempDir;
use glam::{Mat4, Vec2, Vec3};
use truongpaper_renderer::{
    build_pass_matrices, camera_shake_offset, CameraRuntime, CameraState, HAlign, SceneGraph,
    SceneLayerKind, SceneProjection, VAlign,
};
use truongpaper_we_formats::WeVirtualFileSystem;

const MONITOR: Vec2 = Vec2::new(3840.0, 2160.0);

/// TEXV0005 / TEXI0001 / TEXB0001 RGBA8888 texture: `tw x th` padded, `iw x ih` image.
fn synthetic_tex(tw: i32, th: i32, iw: i32, ih: i32) -> Vec<u8> {
    let mut b = Vec::new();
    for magic in ["TEXV0005", "TEXI0001"] {
        b.extend_from_slice(magic.as_bytes());
        b.push(0);
    }
    for v in [0, 0, tw, th, iw, ih, 0] {
        b.extend(v.to_le_bytes());
    }
    b.extend_from_slice(b"TEXB0001\0");
    b.extend(1i32.to_le_bytes()); // image count
    b.extend(1i32.to_le_bytes()); // mipmap count
    b.extend(2i32.to_le_bytes());
    b.extend(2i32.to_le_bytes());
    b.extend(16i32.to_le_bytes());
    b.extend([255u8; 16]);
    b
}

/// Writes `models/img.json` -> `materials/img.json` -> `materials/img.tex` (300x200 image).
fn write_image_assets(t: &TempDir) {
    t.write("models/img.json", r#"{ "material": "materials/img.json" }"#);
    t.write(
        "materials/img.json",
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": ["img", null, "noise"] } ] }"#,
    );
    std::fs::write(
        t.path().join("materials/img.tex"),
        synthetic_tex(512, 256, 300, 200),
    )
    .unwrap();
}

fn mount(t: &TempDir) -> WeVirtualFileSystem {
    WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("core"))
}

fn load(t: &TempDir, scene: &str, props: Option<&str>) -> SceneGraph {
    t.write("scene.json", scene);
    SceneGraph::load(&mount(t), "scene.json", props, MONITOR).expect("scene loads")
}

#[test]
fn orthographic_and_perspective_projection_selection() {
    let t = TempDir::new("sg-proj");
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 2560, "height": 1440 } }, "objects": [] }"#,
        None,
    );
    assert_eq!(
        g.camera.projection,
        SceneProjection::Orthographic {
            width: 2560.0,
            height: 1440.0
        }
    );
    assert_eq!(g.scene_size, Vec2::new(2560.0, 1440.0));

    // Absent => perspective with documented defaults and the monitor aspect.
    let g = load(&t, r#"{ "general": {}, "objects": [] }"#, None);
    match g.camera.projection {
        SceneProjection::Perspective {
            fov_degrees,
            nearz,
            farz,
            aspect,
            eye,
            center,
            up,
            ..
        } => {
            assert_eq!((fov_degrees, nearz, farz), (50.0, 0.01, 10000.0));
            assert!((aspect - 16.0 / 9.0).abs() < 1e-6);
            assert_eq!((eye, center, up), (Vec3::Z, Vec3::ZERO, Vec3::Y));
        }
        other => panic!("expected perspective, got {other:?}"),
    }
    assert_eq!(g.scene_size, MONITOR);

    // Explicit null + custom camera fields.
    let g = load(
        &t,
        r#"{ "camera": { "eye": "0 0 5", "center": "0 0 0", "up": "0 1 0" },
             "general": { "orthogonalprojection": null, "fov": 70, "nearz": 0.5, "farz": 500 }, "objects": [] }"#,
        None,
    );
    assert!(g.camera.projection.is_perspective());
    let expected = Mat4::perspective_rh(70f32.to_radians(), 16.0 / 9.0, 0.5, 500.0)
        * Mat4::look_at_rh(Vec3::new(0.0, 0.0, 5.0), Vec3::ZERO, Vec3::Y);
    assert!(g.camera.projection.matrix().abs_diff_eq(expected, 1e-5));
}

#[test]
fn auto_projection_uses_the_monitor_size() {
    let t = TempDir::new("sg-auto");
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "auto": true } }, "objects": [] }"#,
        None,
    );
    assert_eq!(g.scene_size, MONITOR);
    assert_eq!(
        g.camera.projection,
        SceneProjection::Orthographic {
            width: 3840.0,
            height: 2160.0
        }
    );
}

#[test]
fn alignment_parent_chain_and_size_fallbacks() {
    let t = TempDir::new("sg-parent");
    write_image_assets(&t);
    t.write(
        "models/sized.json",
        r#"{ "material": "materials/img.json", "width": 640, "height": 480 }"#,
    );
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "id": 1, "name": "Group", "origin": "100 100 0" },
            { "id": 2, "name": "Child", "parent": 1, "image": "models/img.json",
              "origin": "10 20 0", "alignment": "top-left", "size": "200 100" },
            { "id": 3, "name": "Orphan", "parent": 99, "image": "models/img.json", "origin": "5 5 0" },
            { "id": 4, "name": "Sized", "image": "models/sized.json" },
            { "id": 5, "name": "CycleA", "parent": 6, "image": "models/img.json", "origin": "1 0 0" },
            { "id": 6, "name": "CycleB", "parent": 5, "image": "models/img.json", "origin": "0 1 0" }
        ] }"#,
        None,
    );
    let names: Vec<&str> = g.layers.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["Child", "Orphan", "Sized", "CycleA", "CycleB"]);

    // Group (no payload) is a transform-only parent node.
    let child = &g.layers[0];
    assert_eq!(child.parent_object, Some(0));
    let p = child.world_matrix.transform_point3(Vec3::ZERO);
    // T(100,100) * T(10,20) * T(+w/2, -h/2)
    assert!(p.abs_diff_eq(Vec3::new(210.0, 70.0, 0.0), 1e-4), "{p}");
    assert_eq!(
        g.object_world_matrix(0).unwrap(),
        Mat4::from_translation(Vec3::new(100.0, 100.0, 0.0))
    );

    // Missing parent -> root, with a warning.
    let orphan = &g.layers[1];
    assert_eq!(orphan.parent_object, None);
    assert!(g
        .warnings
        .iter()
        .any(|w| w.contains("missing parent id 99")));
    // Size falls back to the TEXI image size (300x200), not the padded 512x256.
    assert_eq!(orphan.transform.size, Vec2::new(300.0, 200.0));
    // Model width/height win over the texture size.
    assert_eq!(g.layers[2].transform.size, Vec2::new(640.0, 480.0));

    // A cycle is broken: CycleA becomes a root, CycleB keeps CycleA as its parent.
    assert!(g.warnings.iter().any(|w| w.contains("cycle")));
    assert_eq!(g.layers[3].parent_object, None);
    assert_eq!(g.layers[4].parent_object, Some(4));
    let b = g.layers[4].world_matrix.transform_point3(Vec3::ZERO);
    assert!(b.abs_diff_eq(Vec3::new(1.0, 1.0, 0.0), 1e-5));

    // Image kind payload.
    match &child.kind {
        SceneLayerKind::Image {
            model_path,
            texture_paths,
            material,
            puppet_path,
            ..
        } => {
            assert_eq!(model_path, "models/img.json");
            assert_eq!(
                texture_paths,
                &vec![
                    Some("materials/img.tex".to_string()),
                    None,
                    Some("materials/noise.tex".to_string())
                ]
            );
            assert_eq!(material.as_ref().unwrap().passes[0].blending, "translucent");
            assert!(puppet_path.is_none());
        }
        other => panic!("expected image, got {other:?}"),
    }
}

#[test]
fn user_bound_values_forms_a_b_c() {
    let t = TempDir::new("sg-bound");
    write_image_assets(&t);
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
        { "name": "A", "image": "models/img.json", "alpha": 0.5, "visible": true },
        { "name": "B", "image": "models/img.json", "alpha": { "user": "opacity", "value": 1.0 },
          "color": { "user": "tint", "value": "1 1 1" }, "origin": { "user": "pos", "value": "1 2 3" } },
        { "name": "C", "image": "models/img.json",
          "visible": { "user": { "name": "mode", "condition": "2" }, "value": true } }
    ] }"#;

    let g = load(&t, scene, None);
    assert_eq!(g.layers[0].alpha, 0.5);
    assert_eq!(g.layers[1].alpha, 1.0);
    assert!(g.layers[2].visible);

    let mut g = load(
        &t,
        scene,
        Some(
            r#"{ "opacity": 0.25, "tint": "1 0 0", "mode": 1, "pos": { "type": "text", "value": "7 8 9" } }"#,
        ),
    );
    assert_eq!(g.layers[1].alpha, 0.25);
    assert_eq!(g.layers[1].color, Vec3::new(1.0, 0.0, 0.0));
    assert_eq!(g.layers[1].transform.origin, Vec3::new(7.0, 8.0, 9.0));
    assert!(!g.layers[2].visible);

    g.apply_user_properties(r#"{ "mode": 2, "opacity": "0.75" }"#)
        .unwrap();
    assert!(g.layers[2].visible);
    assert_eq!(g.layers[1].alpha, 0.75);
    // Previously set values are kept (merge, not replace).
    assert_eq!(g.layers[1].color, Vec3::new(1.0, 0.0, 0.0));
    assert!(g.apply_user_properties("[1, 2]").is_err());
}

#[test]
fn layer_kind_detection_and_missing_assets() {
    let t = TempDir::new("sg-kinds");
    write_image_assets(&t);
    t.write(
        "core/models/util/composelayer.json",
        r#"{ "material": "" }"#,
    );
    t.write("models/pass.json", r#"{ "passthrough": true }"#);
    t.write("models/full.json", r#"{ "fullscreen": true }"#);
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 50, "height": 60 }"#,
    );
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    t.write(
        "models/badtex.json",
        r#"{ "material": "materials/bad.json" }"#,
    );
    t.write(
        "materials/bad.json",
        r#"{ "passes": [ { "shader": "genericimage2", "textures": ["missing"] } ] }"#,
    );
    t.write(
        "particles/sparks.json",
        r#"{ "maxcount": 16, "emitter": [ { "name": "boxrandom", "rate": 10 } ], "renderer": [ { "name": "sprite" } ] }"#,
    );
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Compose", "image": "models/util/composelayer.json" },
            { "name": "Pass", "image": "models/pass.json" },
            { "name": "Full", "image": "models/full.json" },
            { "name": "Solid", "image": "models/solid.json", "color": "0 0.5 1" },
            { "name": "SolidUtil", "image": "models/util/solidlayer.json" },
            { "name": "Spark", "particle": "particles/sparks.json" },
            { "name": "Rain", "sound": ["sounds/rain.mp3"], "playbackmode": "random",
              "volume": { "user": "vol", "value": 0.8 }, "mintime": 1, "maxtime": 5 },
            { "name": "Label", "text": "Hello" },
            { "name": "Missing", "image": "models/nope.json" },
            { "name": "MissingParticle", "particle": "particles/nope.json" },
            { "name": "MissingTex", "image": "models/badtex.json" }
        ] }"#,
        Some(r#"{ "vol": 0.3 }"#),
    );
    let kinds: Vec<(&str, &str)> = g
        .layers
        .iter()
        .map(|l| (l.name.as_str(), l.kind.name()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("Compose", "composition"),
            ("Pass", "composition"),
            ("Full", "composition"),
            ("Solid", "solid"),
            ("SolidUtil", "solid"),
            ("Spark", "particle"),
            ("Rain", "sound"),
            ("Label", "text"),
        ]
    );
    // Composition layers default to the scene size; solid uses model width/height.
    assert_eq!(g.layers[0].transform.size, Vec2::new(1920.0, 1080.0));
    assert_eq!(g.layers[3].transform.size, Vec2::new(50.0, 60.0));
    match &g.layers[3].kind {
        SceneLayerKind::Solid { color } => assert_eq!(*color, Vec3::new(0.0, 0.5, 1.0)),
        other => panic!("{other:?}"),
    }
    match &g.layers[6].kind {
        SceneLayerKind::Sound {
            paths,
            playbackmode,
            volume,
            mintime,
            maxtime,
        } => {
            assert_eq!(paths, &vec!["sounds/rain.mp3".to_string()]);
            assert_eq!(playbackmode, "random");
            assert_eq!((*volume, *mintime, *maxtime), (0.3, 1.0, 5.0));
        }
        other => panic!("{other:?}"),
    }
    assert!(g.particle_system(5).is_some());
    assert_eq!(g.particle_systems().count(), 1);

    // Missing model / particle are skipped with warnings; text warns once.
    assert!(g.warnings.iter().any(|w| w.contains("'Missing' skipped")));
    assert!(g
        .warnings
        .iter()
        .any(|w| w.contains("'MissingParticle' skipped")));
    assert!(g
        .warnings
        .iter()
        .any(|w| w.contains("'MissingTex' skipped")));
    assert!(!g.warnings.iter().any(|w| w.contains("not drawn")));
    let diag = g.diagnostics.as_slice();
    assert!(
        diag.iter().any(|d| d.contains("'Missing' skipped")),
        "{diag:?}"
    );
}

#[test]
fn text_layers_carry_style_and_accept_script_text() {
    let t = TempDir::new("sg-text");
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Clock", "size": "400 100", "text": { "script": "export function update(v) { return v; }", "value": "00:00" },
              "pointsize": 48, "font": "fonts/a.ttf", "horizontalalign": "right",
              "verticalalign": "top", "padding": 6 },
            { "name": "Plain", "text": "Hi" }
        ] }"#,
        None,
    );
    match &g.layers[0].kind {
        SceneLayerKind::Text { text, style } => {
            assert_eq!(text, "00:00");
            assert_eq!(style.pointsize, 48.0);
            assert_eq!(style.font.as_deref(), Some("fonts/a.ttf"));
            assert_eq!(style.halign, HAlign::Right);
            assert_eq!(style.valign, VAlign::Top);
            assert_eq!(style.padding, 6.0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(g.layers[0].transform.size, Vec2::new(400.0, 100.0));
    match &g.layers[1].kind {
        SceneLayerKind::Text { style, .. } => {
            assert_eq!(style.halign, HAlign::Center);
            assert_eq!(style.valign, VAlign::Center);
        }
        other => panic!("{other:?}"),
    }
    let slots = g.property_scripts();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].slot_key, "Clock/text");
    assert_eq!(slots[0].initial_value, "00:00");

    assert!(g.apply_script_output("Clock/text", "12:34"));
    assert!(g.apply_layer_text("Plain", "Bye"));
    assert!(
        !g.apply_layer_text("Plain", "Bye"),
        "unchanged text reports false"
    );
    assert!(!g.apply_script_output("Missing/text", "x"));
    match (&g.layers[0].kind, &g.layers[1].kind) {
        (SceneLayerKind::Text { text: a, .. }, SceneLayerKind::Text { text: b, .. }) => {
            assert_eq!((a.as_str(), b.as_str()), ("12:34", "Bye"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn particles_step_with_cursor() {
    let t = TempDir::new("sg-particles");
    t.write(
        "particles/sparks.json",
        r#"{ "maxcount": 32, "emitter": [ { "name": "boxrandom", "rate": 100 } ], "renderer": [ { "name": "sprite" } ] }"#,
    );
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Spark", "particle": "particles/sparks.json", "origin": "960 540 0" } ] }"#,
        None,
    );
    assert_eq!(g.particle_system(0).unwrap().particles.len(), 0);
    g.step_particles(0.1, Vec2::new(100.0, 100.0));
    assert!(!g.particle_system(0).unwrap().particles.is_empty());
}

#[test]
fn parallax_smoothing_with_delay() {
    let rt = CameraRuntime {
        parallax_enabled: true,
        parallax_amount: 1.0,
        parallax_mouse_influence: 1.0,
        parallax_delay: 0.5,
        ..CameraRuntime::default()
    };
    let mut cam = CameraState::new();
    cam.step(0.1, Vec2::new(1.0, 0.5), &rt);
    assert_eq!(cam.parallax_target, Vec2::new(0.5, 0.0));
    let expected = 0.5 * (1.0 - (-0.2f32).exp());
    assert!((cam.parallax_offset.x - expected).abs() < 1e-6);
    // Converges toward the target.
    for _ in 0..200 {
        cam.step(0.1, Vec2::new(1.0, 0.5), &rt);
    }
    assert!((cam.parallax_offset.x - 0.5).abs() < 1e-4);

    // delay <= 0 is immediate.
    let mut cam = CameraState::new();
    cam.step(
        0.016,
        Vec2::new(0.0, 1.0),
        &CameraRuntime {
            parallax_delay: 0.0,
            ..rt.clone()
        },
    );
    assert_eq!(cam.parallax_offset, Vec2::new(-0.5, 0.5));

    // Disabled => no offset.
    let mut cam = CameraState::new();
    cam.step(0.1, Vec2::ONE, &CameraRuntime::default());
    assert_eq!(cam.parallax_offset, Vec2::ZERO);

    // Per-layer parallaxDepth scales the eye offset (fraction of the scene size).
    let mut cam = CameraState::new();
    cam.step(
        0.1,
        Vec2::new(1.0, 0.5),
        &CameraRuntime {
            parallax_delay: 0.0,
            ..rt
        },
    );
    assert_eq!(
        cam.eye_offset(Vec2::new(0.5, 1.0), Vec2::new(1000.0, 500.0)),
        Vec2::new(250.0, 0.0)
    );
}

#[test]
fn parallax_settings_and_pass_matrices_from_scene() {
    let t = TempDir::new("sg-parallax");
    write_image_assets(&t);
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 },
                "cameraparallax": { "user": "parallax", "value": false }, "cameraparallaxamount": 0.4,
                "cameraparallaxdelay": 0.2, "cameraparallaxmouseinfluence": 0.3 },
             "objects": [
                { "name": "Bg", "image": "models/img.json", "origin": "960 540 0", "size": "1920 1080",
                  "parallaxDepth": "1 0.5" } ] }"#,
        Some(r#"{ "parallax": true }"#),
    );
    assert!(g.camera.parallax_enabled);
    assert_eq!(
        (
            g.camera.parallax_amount,
            g.camera.parallax_delay,
            g.camera.parallax_mouse_influence
        ),
        (0.4, 0.2, 0.3)
    );
    let layer = &g.layers[0];
    assert_eq!(layer.parallax_depth, Vec2::new(1.0, 0.5));

    // Root layer, no camera motion: identical to scene_math::build_pass_matrices.
    let cam = CameraState::new();
    let m = g.layer_pass_matrices(0, &cam);
    let expected = build_pass_matrices(g.scene_size, &layer.transform, Vec2::ZERO);
    assert!(m
        .model_view_projection
        .abs_diff_eq(expected.model_view_projection, 1e-6));

    // With parallax the eye offset is scaled by parallaxDepth and the scene size.
    let mut cam = CameraState::new();
    cam.step(
        0.1,
        Vec2::new(1.0, 1.0),
        &CameraRuntime {
            parallax_delay: 0.0,
            ..g.camera.clone()
        },
    );
    let eye = cam.eye_offset(layer.parallax_depth, g.scene_size);
    let expected = build_pass_matrices(g.scene_size, &layer.transform, eye);
    let m = g.layer_pass_matrices(0, &cam);
    assert!(m
        .model_view_projection
        .abs_diff_eq(expected.model_view_projection, 1e-6));
    assert!(eye.x > 0.0 && eye.y > 0.0 && eye.x > eye.y);
}

#[test]
fn camera_shake_is_deterministic() {
    let a = camera_shake_offset(1.25, 2.0, 0.5, 3.0);
    let b = camera_shake_offset(1.25, 2.0, 0.5, 3.0);
    assert_eq!(a, b);
    assert_ne!(a, camera_shake_offset(1.5, 2.0, 0.5, 3.0));
    // Roughness 0 => pure base frequency.
    let base = camera_shake_offset(0.7, 1.0, 0.0, 2.0);
    assert!((base.x - (1.4f32).sin()).abs() < 1e-6);
    assert!((base.y - (1.4f32 * 1.3).cos()).abs() < 1e-6);
    assert!(a.length() <= 2.0 * 2f32.sqrt() + 1e-5);

    let t = TempDir::new("sg-shake");
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 },
             "camerashake": { "user": "shake", "value": false }, "camerashakeamplitude": 4,
             "camerashakeroughness": 0.25, "camerashakespeed": 2 }, "objects": [] }"#,
        Some(r#"{ "shake": true }"#),
    );
    assert!(g.camera.shake_enabled);
    let mut cam = CameraState::new();
    cam.step(0.5, Vec2::splat(0.5), &g.camera);
    assert_eq!(cam.shake_offset, camera_shake_offset(0.5, 4.0, 0.25, 2.0));
    let mut cam2 = CameraState::new();
    cam2.step(0.5, Vec2::splat(0.5), &g.camera);
    assert_eq!(cam, cam2);
}

#[test]
fn property_scripts_and_script_output() {
    let t = TempDir::new("sg-scripts");
    write_image_assets(&t);
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Spark", "image": "models/img.json",
              "origin": { "script": "export function update(value) { return value; }", "value": "960 540 0" },
              "alpha": { "script": "export function update(v) { return v; }", "value": 0.5 } },
            { "id": 42, "image": "models/img.json",
              "visible": { "script": "export function update(v) { return v; }", "value": true } }
        ] }"#,
        None,
    );
    let slots = g.property_scripts();
    let keys: Vec<&str> = slots.iter().map(|s| s.slot_key.as_str()).collect();
    assert_eq!(keys, ["Spark/origin", "Spark/alpha", "42/visible"]);
    assert_eq!(slots[0].initial_value, "960 540 0");
    assert_eq!(slots[0].layer_name, "Spark");
    assert_eq!(slots[0].property, "origin");
    assert!(slots[0].script.contains("export function update"));
    assert_eq!(slots[1].initial_value, "0.5");
    assert_eq!(slots[2].initial_value, "true");
    assert_eq!(slots[2].layer_name, "");

    assert!(g.apply_script_output("Spark/origin", "1 2 3"));
    assert_eq!(g.layers[0].transform.origin, Vec3::new(1.0, 2.0, 3.0));
    assert!(g.layers[0]
        .world_matrix
        .transform_point3(Vec3::ZERO)
        .abs_diff_eq(Vec3::new(1.0, 2.0, 3.0), 1e-5));
    assert!(g.apply_script_output("Spark/origin", r#"{"x":5,"y":6,"z":7}"#));
    assert_eq!(g.layers[0].transform.origin, Vec3::new(5.0, 6.0, 7.0));
    assert!(g.apply_script_output("Spark/origin", "\"8 9\""));
    assert_eq!(g.layers[0].transform.origin, Vec3::new(8.0, 9.0, 7.0));
    // A bad middle component keeps its slot instead of shifting the last one into it.
    assert!(g.apply_script_output("Spark/origin", "20 bogus 40"));
    assert_eq!(g.layers[0].transform.origin, Vec3::new(20.0, 9.0, 40.0));
    // Non-finite visibility results are rejected, not read as true.
    assert!(!g.apply_script_output("42/visible", "NaN"));
    assert!(g.layers[1].visible);
    assert!(!g.apply_script_output("42/visible", "inf"));
    assert!(g.layers[1].visible);
    assert!(g.apply_script_output("Spark/alpha", "0.25"));
    assert_eq!(g.layers[0].alpha, 0.25);
    assert!(g.apply_script_output("42/visible", "false"));
    assert!(!g.layers[1].visible);
    assert!(g.apply_script_output("42/visible", "1"));
    assert!(g.layers[1].visible);
    assert!(g.apply_script_output("Spark/color", "0 1 0"));
    assert_eq!(g.layers[0].color, Vec3::new(0.0, 1.0, 0.0));
    assert!(g.apply_script_output("Spark/size", "10 20"));
    assert_eq!(g.layers[0].transform.size, Vec2::new(10.0, 20.0));

    assert!(!g.apply_script_output("Nope/origin", "1 2 3"));
    assert!(!g.apply_script_output("Spark/unknown", "1"));
    assert!(!g.apply_script_output("Spark/alpha", "abc"));
    assert!(!g.apply_script_output("Spark/origin", "not a vector"));
    assert!(!g.apply_script_output("no-slash", "1"));

    // thisLayer write-back.
    assert!(g.apply_layer_state(
        "Spark",
        Vec3::new(100.0, 50.0, 0.0),
        Vec3::splat(2.0),
        Vec3::ZERO,
        Vec2::new(30.0, 40.0),
        Vec3::ONE,
        0.9,
        true,
    ));
    let l = &g.layers[0];
    assert_eq!(
        (l.transform.origin, l.transform.scale, l.alpha),
        (Vec3::new(100.0, 50.0, 0.0), Vec3::splat(2.0), 0.9)
    );
    assert!(!g.apply_layer_state(
        "Ghost",
        Vec3::ZERO,
        Vec3::ONE,
        Vec3::ZERO,
        Vec2::ONE,
        Vec3::ONE,
        1.0,
        true
    ));
}

#[test]
fn round12_dup_keys_cross_class_and_collision_checked() {
    let t = TempDir::new("sg-dup12");
    write_image_assets(&t);
    let g = load(
        &t,
        r#"{
            "general": {},
            "objects": [
                { "name": "Dup", "image": "models/img.json" },
                { "name": "Dup", "text": "Hello" },
                { "name": "Dup#dup1", "image": "models/img.json" }
            ]
        }"#,
        None,
    );
    assert_eq!(g.layers.len(), 3);
    // Keys are unique across classes, and the generated dup key does not
    // alias the third layer actually named `Dup#dup1`.
    let keys: std::collections::HashSet<String> = g.layers.iter().map(|l| l.key()).collect();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert_ne!(g.layers[1].key(), "Dup");
    // Class-aware text lookup still finds the text layer by plain name.
    assert_eq!(g.find_text_layer("Dup"), Some(1));
    assert!(matches!(g.layers[1].kind, SceneLayerKind::Text { .. }));
}

#[test]
fn round12_apply_layer_state_resolves_pseudo_group_layer() {
    let t = TempDir::new("sg-pseudo12");
    write_image_assets(&t);
    let mut g = load(
        &t,
        r#"{
            "general": {},
            "objects": [
                { "id": 10, "name": "Group", "origin": "10 0 0" },
                { "id": 11, "name": "Child", "parent": 10, "image": "models/img.json", "origin": "1 0 0" }
            ]
        }"#,
        None,
    );
    // The group has no layer (transform-only parent), but scripted state
    // for it resolves to its node transform and moves its child.
    assert!(g.apply_layer_state(
        "Group",
        Vec3::new(100.0, 0.0, 0.0),
        Vec3::ONE,
        Vec3::ZERO,
        Vec2::ONE,
        Vec3::ONE,
        1.0,
        true,
    ));
    let (_, transform) = g.object_node(0).unwrap();
    assert_eq!(transform.origin, Vec3::new(100.0, 0.0, 0.0));
    let child = &g.layers[g.find_layer("Child").unwrap()];
    assert!(
        (child.world_matrix.w_axis.x - 101.0).abs() < 1e-4,
        "{}",
        child.world_matrix
    );
    assert!(!g.apply_layer_state(
        "Ghost",
        Vec3::ZERO,
        Vec3::ONE,
        Vec3::ZERO,
        Vec2::ONE,
        Vec3::ONE,
        1.0,
        true,
    ));
}

#[test]
fn load_errors() {
    let t = TempDir::new("sg-errors");
    let vfs = mount(&t);
    assert!(SceneGraph::load(&vfs, "scene.json", None, MONITOR).is_err());
    t.write("scene.json", "{ not json");
    assert!(SceneGraph::load(&vfs, "scene.json", None, MONITOR).is_err());
    t.write("scene.json", r#"{ "general": {} }"#);
    assert!(SceneGraph::load(&vfs, "scene.json", Some("[1]"), MONITOR).is_err());
    assert!(SceneGraph::load(&vfs, "scene.json", Some(""), MONITOR).is_ok());
    assert!(SceneGraph::load(&vfs, "../escape.json", None, MONITOR).is_err());
}

/// Regression (2887099508): keyframe animations on `general.zoom` and on layer properties drive
/// the live value; `startpaused` holds frame 0 instead of the editor `value`.
#[test]
fn keyframe_animations_drive_zoom_and_layer_properties() {
    let t = TempDir::new("sg-timeline");
    t.write(
        "models/solid.json",
        r#"{ "solidlayer": true, "width": 64, "height": 64 }"#,
    );
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 },
        "zoom": { "value": 3.0, "animation": {
            "c0": [ { "frame": 0, "value": 3 }, { "frame": 300, "value": 3 },
                    { "frame": 450, "value": 1 } ],
            "options": { "fps": 30, "length": 450, "mode": "single" } } } },
        "objects": [
          { "name": "Black", "image": "models/solid.json", "origin": "960 540 0",
            "alpha": { "value": 1.0, "animation": {
                "c0": [ { "frame": 0, "value": 0 }, { "frame": 30, "value": 1 } ],
                "options": { "fps": 30, "length": 150, "mode": "single", "startpaused": true } } } },
          { "name": "Mover", "image": "models/solid.json",
            "origin": { "value": "0 0 0", "animation": {
                "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 100 } ],
                "c1": [ { "frame": 0, "value": 50 }, { "frame": 10, "value": 50 } ],
                "options": { "fps": 10, "length": 10, "mode": "loop" } } } } ] }"#;
    let mut g = load(&t, scene, None);
    assert!(g.has_animations());
    assert_eq!(g.camera.zoom, 3.0);
    let black = g.find_layer("Black").unwrap();
    let mover = g.find_layer("Mover").unwrap();
    assert_eq!(g.layers[black].alpha, 0.0, "startpaused holds frame 0");
    g.step_animations(20.0);
    assert_eq!(g.camera.zoom, 1.0, "single-mode zoom ends at the last key");
    assert_eq!(g.layers[black].alpha, 0.0);
    g.step_animations(0.5);
    let o = g.layers[mover].transform.origin;
    assert!(
        (o.x - 50.0).abs() < 1e-3 && (o.y - 50.0).abs() < 1e-3,
        "{o:?}"
    );
    assert!((g.layers[mover].world_matrix.w_axis.x - 50.0).abs() < 1e-3);
}

/// Regression (3122339805): a child's origin is relative to its parent's origin point, not to
/// the parent's aligned quad; text boxes hang from their origin per text alignment; a solid
/// layer with effects becomes an image layer so the effects run.
#[test]
fn parent_alignment_text_anchor_and_solid_effects() {
    let t = TempDir::new("sg-pixels");
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
        "objects": [
          { "id": 1, "name": "Window", "image": "models/util/solidlayer.json",
            "origin": "100 800 0", "size": "600 30", "alignment": "topleft" },
          { "id": 2, "name": "Child", "image": "models/util/solidlayer.json", "parent": 1,
            "origin": "300 -400 0", "size": "10 10" },
          { "id": 3, "name": "Header", "text": "NIGHTLIFE", "parent": 1, "origin": "7 -15 0",
            "size": "116 23", "horizontalalign": "left", "verticalalign": "center",
            "anchor": "none" },
          { "id": 4, "name": "Bars", "image": "models/util/solidlayer.json",
            "origin": "500 500 0", "size": "500 100",
            "effects": [ { "file": "effects/tint/effect.json", "id": 5 } ] } ] }"#;
    let g = load(&t, scene, None);
    let child = &g.layers[g.find_layer("Child").unwrap()];
    let c = child.world_matrix.w_axis;
    assert!(
        (c.x - 400.0).abs() < 1e-3 && (c.y - 400.0).abs() < 1e-3,
        "{c:?}"
    );
    let header = &g.layers[g.find_layer("Header").unwrap()];
    assert_eq!(header.transform.alignment, "left");
    let h = header.world_matrix.w_axis;
    // Left edge at the origin: center = 100 + 7 + 116 / 2.
    assert!(
        (h.x - 165.0).abs() < 1e-3 && (h.y - 785.0).abs() < 1e-3,
        "{h:?}"
    );
    let bars = &g.layers[g.find_layer("Bars").unwrap()];
    assert!(
        matches!(&bars.kind, SceneLayerKind::Image { texture_paths, .. }
            if texture_paths[0].as_deref() == Some("materials/util/white.tex")),
        "{:?}",
        bars.kind.name()
    );
}

/// Regression (843532366): GIF-scene packages ship `gifscene.json` and no `scene.json`.
#[test]
fn gif_scene_packages_load_gifscene_json() {
    let t = TempDir::new("sg-gifscene");
    t.write(
        "gifscene.json",
        r#"{ "general": { "orthogonalprojection": { "auto": true } },
            "objects": [ { "name": "bg", "image": "models/util/solidlayer.json",
                           "origin": "240 150 0", "size": "480 300" } ] }"#,
    );
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    let g = SceneGraph::load(&mount(&t), "scene.json", None, MONITOR).expect("gifscene loads");
    assert_eq!(g.scene_size, Vec2::new(480.0, 300.0));
}

/// Regression (3299228616): a hidden parent (layer or transform-only node) hides its children.
#[test]
fn hidden_parents_hide_their_children() {
    let t = TempDir::new("sg-hidden-parent");
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } },
        "objects": [
          { "id": 1, "name": "Hidden", "image": "models/util/solidlayer.json",
            "visible": { "user": "lang", "value": false } },
          { "id": 2, "name": "Child", "image": "models/util/solidlayer.json", "parent": 1 },
          { "id": 3, "name": "Group", "visible": false },
          { "id": 4, "name": "Grandchild", "image": "models/util/solidlayer.json", "parent": 3 },
          { "id": 5, "name": "Shown", "image": "models/util/solidlayer.json", "parent": 2 } ] }"#;
    let g = load(&t, scene, None);
    let vis = |n: &str| g.effective_visible(g.find_layer(n).unwrap());
    assert!(!vis("Child") && !vis("Grandchild") && !vis("Shown"));
    let g = load(&t, scene, Some(r#"{ "lang": true }"#));
    let vis = |n: &str| g.effective_visible(g.find_layer(n).unwrap());
    assert!(vis("Child") && vis("Shown") && !vis("Grandchild"));
}

#[test]
fn depth_test_solid_layer_renders_as_a_solid_without_any_model_file() {
    let t = TempDir::new("sg-solid-depth");
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Depth", "image": "models/util/solidlayer_depthtest.json", "color": "1 0 0" }
        ] }"#,
        None,
    );
    assert_eq!(g.layers.len(), 1, "warnings: {:?}", g.warnings);
    match &g.layers[0].kind {
        SceneLayerKind::Solid { color } => assert_eq!(*color, Vec3::new(1.0, 0.0, 0.0)),
        other => panic!("{other:?}"),
    }
    assert_eq!(g.layers[0].transform.size, Vec2::new(1920.0, 1080.0));
}

#[test]
fn model_objects_and_scripted_groups_become_layers() {
    let t = TempDir::new("model-objects");
    let g = load(
        &t,
        r#"{ "camera": { "center": "0 0 0", "eye": "0 0 10", "up": "0 1 0" },
             "general": { "orthogonalprojection": null },
             "objects": [
            { "id": 1, "name": "Pivot",
              "scale": { "script": "export function update(v) { return 2; }", "value": "1 1 1" } },
            { "id": 2, "name": "Plain group" },
            { "id": 3, "name": "Ball", "parent": 1, "model": "models/ball/ball.mdl",
              "origin": "1 0 0", "scale": "0.5 0.5 0.5" }
        ] }"#,
        None,
    );
    let kinds: Vec<&str> = g.layers.iter().map(|l| l.kind.name()).collect();
    assert_eq!(kinds, ["group", "model"]);
    let mut g = g;
    // A bare number returned for `scale` scales uniformly and reaches the child model.
    assert!(g.apply_script_output("Pivot/scale", "2"));
    assert_eq!(g.layers[0].transform.scale, Vec3::splat(2.0));
    let p = g.layers[1].world_matrix.transform_point3(Vec3::ZERO);
    assert!(p.abs_diff_eq(Vec3::new(2.0, 0.0, 0.0), 1e-5), "{p:?}");
}

#[test]
fn non_finite_camera_parameters_fall_back_to_defaults() {
    let t = TempDir::new("sg-nonfinite-cam");
    // 1e300 overflows f32 to inf when the schema deserializes the bound values.
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": null, "fov": 1e300, "nearz": -1, "farz": 0,
                "zoom": 1e300, "cameraparallaxamount": 1e300, "camerashakeamplitude": 1e300 },
            "objects": [] }"#,
        None,
    );
    match g.camera.projection {
        SceneProjection::Perspective {
            fov_degrees,
            nearz,
            farz,
            ..
        } => assert_eq!((fov_degrees, nearz, farz), (50.0, 0.01, 10000.0)),
        other => panic!("expected perspective, got {other:?}"),
    }
    assert_eq!(g.camera.zoom, 1.0);
    assert_eq!(g.camera.parallax_amount, 0.5);
    assert_eq!(g.camera.shake_amplitude, 0.5);
    assert!(g.camera.projection.matrix().is_finite());
    assert!(g.view_projection(Vec2::splat(f32::NAN)).is_finite());
    assert_eq!(
        camera_shake_offset(f32::NAN, f32::INFINITY, f32::NAN, f32::INFINITY),
        Vec2::ZERO
    );
    let mut cam = CameraState::new();
    cam.step(f32::NAN, Vec2::splat(f32::NAN), &g.camera);
    assert_eq!((cam.time, cam.parallax_offset), (0.0, Vec2::ZERO));
}

#[test]
fn scripted_color_and_animated_groups_are_promoted_so_children_move() {
    let t = TempDir::new("sg-group-promotion");
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
        "objects": [
          { "id": 1, "name": "Tinted",
            "color": { "script": "export function update(v) { return v; }", "value": "1 1 1" } },
          { "id": 2, "name": "Mover", "origin": { "value": "0 0 0", "animation": {
              "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 100 } ],
              "options": { "fps": 10, "length": 10, "mode": "loop" } } } },
          { "id": 3, "name": "Child", "image": "models/util/solidlayer.json", "parent": 2,
            "origin": "5 0 0", "size": "10 10" } ] }"#;
    let mut g = load(&t, scene, None);
    let kinds: Vec<&str> = g.layers.iter().map(|l| l.kind.name()).collect();
    assert_eq!(kinds, ["group", "group", "solid"]);
    assert!(g
        .property_scripts()
        .iter()
        .any(|s| s.slot_key == "Tinted/color"));
    g.step_animations(0.5);
    let child = &g.layers[g.find_layer("Child").unwrap()];
    assert!(
        (child.world_matrix.w_axis.x - 55.0).abs() < 1e-3,
        "animated parent origin must reach the child: {:?}",
        child.world_matrix.w_axis
    );
}

#[test]
fn deep_parent_chain_world_matrices_match_manual_composition() {
    let t = TempDir::new("sg-deep-chain");
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    let scene = r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
        "objects": [
          { "id": 1, "name": "GP", "image": "models/util/solidlayer.json",
            "origin": "100 0 0", "scale": "2 2 1", "size": "10 10" },
          { "id": 2, "name": "P", "image": "models/util/solidlayer.json", "parent": 1,
            "origin": "10 0 0", "size": "10 10", "alignment": "top-left" },
          { "id": 3, "name": "C", "image": "models/util/solidlayer.json", "parent": 2,
            "origin": "1 0 0", "size": "20 10", "alignment": "center" } ] }"#;
    let g = load(&t, scene, None);
    let child = &g.layers[g.find_layer("C").unwrap()];
    // GP pivot T(100)*S(2) -> P pivot T(10) (alignment ignored for children) ->
    // C anchored local T(1). Origin lands at 100 + 2*(10+1) = 122.
    let p = child.world_matrix.transform_point3(Vec3::ZERO);
    assert!(p.abs_diff_eq(Vec3::new(122.0, 0.0, 0.0), 1e-4), "{p}");
    // A non-finite script component keeps the current component.
    let mut g = g;
    assert!(g.apply_script_output("C/origin", "[1e300, 7, 0]"));
    let c = &g.layers[g.find_layer("C").unwrap()];
    assert_eq!(c.transform.origin, Vec3::new(1.0, 7.0, 0.0));
}

#[test]
fn scripted_objects_with_broken_payloads_are_promoted_to_groups() {
    let t = TempDir::new("sg-broken-scripted");
    write_image_assets(&t);
    // The parent's image model is missing, so its payload load fails; its origin
    // script must still promote it to a group layer so the child moves with it.
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "id": 7, "name": "Broken", "image": "models/missing.json",
              "origin": { "script": "export function update(v) { return v; }", "value": "10 0 0" } },
            { "name": "Child", "image": "models/img.json", "parent": 7, "origin": "5 0 0" }
        ] }"#,
        None,
    );
    let broken = g
        .find_layer("Broken")
        .expect("broken scripted parent is a layer");
    assert!(matches!(g.layers[broken].kind, SceneLayerKind::Group));
    let child_before = g.layers[g.find_layer("Child").unwrap()]
        .world_matrix
        .w_axis
        .x;
    assert!(g.apply_script_output("Broken/origin", "110 0 0"));
    let child_after = g.layers[g.find_layer("Child").unwrap()]
        .world_matrix
        .w_axis
        .x;
    assert!(
        (child_after - child_before - 100.0).abs() < 1e-3,
        "{child_before} -> {child_after}"
    );

    // A payload-free object whose only script is an effect's visibility (or a scripted
    // effect constant) is likewise promoted instead of vanishing.
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "FxOnly", "effects": [ { "file": "effects/x/effect.json",
                "visible": { "script": "export function update(v) { return v; }", "value": true } } ] },
            { "name": "FxConst", "effects": [ { "file": "effects/y/effect.json",
                "passes": [ { "constantshadervalues": { "g_Speed": { "script": "export function update(v) { return v; }", "value": 1.0 } } } ] } ] }
        ] }"#,
        None,
    );
    for name in ["FxOnly", "FxConst"] {
        let li = g
            .find_layer(name)
            .unwrap_or_else(|| panic!("{name} promoted"));
        assert!(matches!(g.layers[li].kind, SceneLayerKind::Group), "{name}");
    }
}

#[test]
fn relative_animation_offsets_the_bound_base_value() {
    let t = TempDir::new("sg-relative");
    write_image_assets(&t);
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Rel", "image": "models/img.json", "origin": { "value": "100 0 0",
                "animation": { "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 10 } ],
                               "options": { "fps": 10, "length": 10, "mode": "single", "relative": true } } } }
        ] }"#,
        None,
    );
    let li = g.find_layer("Rel").unwrap();
    // Halfway: base 100 + relative midpoint 5.
    g.step_animations(0.5);
    let x = g.layers[li].transform.origin.x;
    assert!((x - 105.0).abs() < 1e-3, "origin x {x}");
    // Stepping again must not accumulate onto the animated value.
    g.step_animations(0.5);
    let x = g.layers[li].transform.origin.x;
    assert!((x - 105.0).abs() < 1e-3, "origin x {x}");
}

#[test]
fn apply_user_properties_resamples_animations_at_last_seconds() {
    let t = TempDir::new("sg-anim-resample");
    write_image_assets(&t);
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Mover", "image": "models/img.json",
              "origin": { "value": "0 0 0", "animation": {
                "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 100 } ],
                "c1": [ { "frame": 0, "value": 50 }, { "frame": 10, "value": 50 } ],
                "options": { "fps": 10, "length": 10, "mode": "loop" } } } }
        ] }"#,
        None,
    );
    let li = g.find_layer("Mover").unwrap();
    g.step_animations(0.5);
    let o = g.layers[li].transform.origin;
    assert!(
        (o.x - 50.0).abs() < 1e-3 && (o.y - 50.0).abs() < 1e-3,
        "{o:?}"
    );
    // Applying user properties re-resolves the authored origin
    // (0,0), overwriting the animation sample; the re-sample at the
    // last stepped time (0.5s) must restore the animated pose
    // immediately, with no further `step_animations` call.
    g.apply_user_properties(r#"{ "anything": 1 }"#)
        .expect("props apply");
    let o = g.layers[li].transform.origin;
    assert!(
        (o.x - 50.0).abs() < 1e-3 && (o.y - 50.0).abs() < 1e-3,
        "origin {o:?} after props"
    );
}

#[test]
fn downstream_cycle_roots_only_the_entry_member() {
    // Child -> DownA <-> DownB: the walk from Child enters the cycle at
    // DownA. Only DownA is rooted; DownB keeps DownA as its parent and
    // Child keeps DownA. The single cycle warning names DownA only.
    let t = TempDir::new("sg-downstream-cycle");
    write_image_assets(&t);
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "id": 1, "name": "Child", "parent": 2, "image": "models/img.json", "origin": "0 0 0" },
            { "id": 2, "name": "DownA", "parent": 3, "image": "models/img.json", "origin": "1 0 0" },
            { "id": 3, "name": "DownB", "parent": 2, "image": "models/img.json", "origin": "0 1 0" }
        ] }"#,
        None,
    );
    let by_name = |n: &str| g.find_layer(n).expect(n);
    assert_eq!(g.layers[by_name("DownA")].parent_object, None);
    assert_eq!(g.layers[by_name("DownB")].parent_object, Some(1));
    assert_eq!(g.layers[by_name("Child")].parent_object, Some(1));
    let cycle_warnings: Vec<&String> = g
        .warnings
        .iter()
        .filter(|w| w.contains("parent cycle"))
        .collect();
    assert_eq!(cycle_warnings.len(), 1, "{cycle_warnings:?}");
    assert!(cycle_warnings[0].contains("DownA"), "{cycle_warnings:?}");
}

#[test]
fn round16_bound_camera_and_layer_props_and_visible_animation() {
    let t = TempDir::new("sg-round16-bounds");
    write_image_assets(&t);
    // User-bound general fov/nearz and clearEnabled resolve live.
    let g = load(
        &t,
        r#"{ "general": { "fov": { "user": "myfov", "value": 60 },
                          "nearz": { "user": "mynear", "value": 0.5 },
                          "clearenabled": { "user": "doclear", "value": true } },
              "objects": [] }"#,
        Some(r#"{ "myfov": 33, "mynear": 0.25, "doclear": false }"#),
    );
    match g.camera.projection {
        SceneProjection::Perspective {
            fov_degrees, nearz, ..
        } => {
            assert_eq!(fov_degrees, 33.0);
            assert_eq!(nearz, 0.25);
        }
        other => panic!("expected perspective, got {other:?}"),
    }
    assert!(!g.clear_enabled);
    // User-bound parallaxDepth / colorBlendMode resolve on the layer.
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
              "objects": [ { "name": "L", "image": "models/img.json",
                             "parallaxDepth": { "user": "depth", "value": "0 0" },
                             "colorBlendMode": { "user": "blend", "value": 0 } } ] }"#,
        Some(r#"{ "depth": "1 2", "blend": 2 }"#),
    );
    let li = g.find_layer("L").unwrap();
    assert_eq!(g.layers[li].parallax_depth, Vec2::new(1.0, 2.0));
    assert_eq!(g.layers[li].color_blend_mode, 2);
    // Visible keyframes collect and drive the layer (and its child
    // through effective visibility), promoting the payload-free parent.
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
              "objects": [
                { "id": 1, "name": "P", "visible": { "value": true, "animation": {
                    "c0": [ { "frame": 0, "value": 1 }, { "frame": 10, "value": 0 } ],
                    "options": { "fps": 10, "length": 10, "mode": "single" } } } },
                { "id": 2, "name": "C", "parent": 1, "image": "models/img.json" }
              ] }"#,
        None,
    );
    assert!(g.has_animations());
    let p = g.find_layer("P").expect("visible-animated parent promotes");
    let c = g.find_layer("C").unwrap();
    assert!(g.effective_visible(c));
    g.step_animations(1.0);
    assert!(!g.layers[p].visible);
    assert!(!g.effective_visible(c));
}

#[test]
fn round16_mirrored_camera_uses_inverse_world_view() {
    let t = TempDir::new("sg-round16-mirror");
    let g = load(
        &t,
        r#"{ "general": {}, "objects": [
            { "id": 1, "name": "Mirror", "scale": "-1 1 1", "origin": "0 0 0" },
            { "id": 2, "name": "Cam", "camera": "default", "parent": 1,
              "origin": "10 0 0", "fov": 50 }
        ] }"#,
        None,
    );
    match g.camera.projection {
        SceneProjection::Perspective { view_matrix, .. } => {
            let vm = view_matrix.expect("mirrored camera carries a view matrix");
            assert!(vm.is_finite());
            assert!(vm.determinant() < 0.0, "view must mirror: {vm:?}");
            assert!(g.camera.projection.matrix().is_finite());
            assert!(g.view_matrix(Vec2::ZERO).determinant() < 0.0);
        }
        other => panic!("expected perspective, got {other:?}"),
    }
}

#[test]
fn round40_sound_and_anchor_bindings_resolve_live() {
    let t = TempDir::new("sg-sound-anchor-live");
    let mut g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } }, "objects": [
            { "name": "Rain", "sound": ["sounds/rain.mp3"],
              "playbackmode": { "user": "mode", "value": "loop" },
              "mintime": { "user": "mn", "value": 0 },
              "maxtime": { "user": "mx", "value": 9 } },
            { "name": "Label", "text": "Hello", "horizontalalign": "left", "verticalalign": "top",
              "anchor": { "user": "anch", "value": "bottomright" } }
        ] }"#,
        Some(r#"{ "mode": "single", "mn": 1, "mx": 2, "anch": "center" }"#),
    );
    let sound = |g: &SceneGraph| match &g.layers[0].kind {
        SceneLayerKind::Sound {
            playbackmode,
            mintime,
            maxtime,
            ..
        } => (playbackmode.clone(), *mintime, *maxtime),
        other => panic!("{other:?}"),
    };
    assert_eq!(sound(&g), ("single".into(), 1.0, 2.0));
    assert_eq!(g.layers[1].transform.alignment, "center");
    g.apply_user_properties(r#"{ "mode": "random", "mn": 3, "mx": 7, "anch": "bottomright" }"#)
        .expect("props apply");
    assert_eq!(sound(&g), ("random".into(), 3.0, 7.0));
    assert_eq!(g.layers[1].transform.alignment, "bottomright");
}

#[test]
fn round41_wrapped_null_ortho_solid_suffix_and_rotated_gif_fit() {
    let t = TempDir::new("sg-round41");
    // (16) Wrapped-null orthogonalprojection is absent => perspective.
    for src in [
        r#"{ "general": { "orthogonalprojection": {"value": null} }, "objects": [] }"#,
        r#"{ "general": { "orthogonalprojection": {"user": "x", "value": null} }, "objects": [] }"#,
    ] {
        let g = load(&t, src, None);
        assert!(
            matches!(g.camera.projection, SceneProjection::Perspective { .. }),
            "{src} -> {:?}",
            g.camera.projection
        );
    }
    // (18) solidlayer_depthtest.json under a prefix classifies Solid.
    t.write("foo/models/util/solidlayer_depthtest.json", r#"{ }"#);
    let g = load(
        &t,
        r#"{ "general": { "orthogonalprojection": { "width": 100, "height": 100 } },
            "objects": [ { "name": "s", "image": "foo/models/util/solidlayer_depthtest.json" } ] }"#,
        None,
    );
    assert!(
        matches!(g.layers[0].kind, SceneLayerKind::Solid { .. }),
        "{:?}",
        g.layers[0].kind
    );
    // (17) Rotated GIF image: extent follows the rotated corners
    // (100×100 square at 45° spans 50 + 50√2 ≈ 120.71 from origin).
    // Fresh dir: no scene.json, so the gifscene.json fallback path runs.
    let t = TempDir::new("sg-round41-gif");
    t.write("core/models/util/solidlayer.json", r#"{ }"#);
    t.write(
        "gifscene.json",
        r#"{ "general": { "orthogonalprojection": { "auto": true } },
            "objects": [ { "name": "bg", "image": "models/util/solidlayer.json",
                           "origin": "50 50 0", "size": "100 100",
                           "angles": "0 0 0.7853981633974483" } ] }"#,
    );
    let g = SceneGraph::load(&mount(&t), "scene.json", None, MONITOR).expect("gifscene loads");
    assert!(
        (g.scene_size.x - 120.710678).abs() < 0.01,
        "rotated gif extent x: {}",
        g.scene_size.x
    );
    assert!(
        (g.scene_size.y - 120.710678).abs() < 0.01,
        "rotated gif extent y: {}",
        g.scene_size.y
    );
}

#[test]
fn round56_perspective_eye_center_resolve_from_camera_raw() {
    // User-bound eye/center live in the top-level `camera` subtree:
    // they resolve live from the stored raw subtree (initial props,
    // then again on apply_user_properties), not from `general` and
    // not frozen at the schema `value` defaults.
    let t = TempDir::new("sg-round56-camraw");
    let mut g = load(
        &t,
        r#"{ "camera": { "eye": { "user": "cam_eye", "value": "0 0 5" },
                          "center": { "user": "cam_center", "value": "1 0 0" },
                          "up": "0 1 0" },
             "general": { "orthogonalprojection": null, "fov": 60 }, "objects": [] }"#,
        Some(r#"{ "cam_eye": "0 0 9", "cam_center": "2 0 0" }"#),
    );
    match g.camera.projection {
        SceneProjection::Perspective {
            eye, center, up, ..
        } => {
            assert_eq!(eye, Vec3::new(0.0, 0.0, 9.0));
            assert_eq!(center, Vec3::new(2.0, 0.0, 0.0));
            assert_eq!(up, Vec3::Y);
        }
        other => panic!("expected perspective, got {other:?}"),
    }
    g.apply_user_properties(r#"{ "cam_eye": "0 3 10" }"#)
        .expect("props apply");
    match g.camera.projection {
        SceneProjection::Perspective { eye, center, .. } => {
            assert_eq!(eye, Vec3::new(0.0, 3.0, 10.0), "eye re-resolves live");
            assert_eq!(center, Vec3::new(2.0, 0.0, 0.0), "merged props kept");
        }
        other => panic!("expected perspective, got {other:?}"),
    }
    assert_eq!(
        g.camera_raw
            .get("eye")
            .and_then(|e| e.get("user"))
            .and_then(|u| u.as_str()),
        Some("cam_eye")
    );
}
