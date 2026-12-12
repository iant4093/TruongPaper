mod common;

use common::TempDir;
use glam::Vec2;
use truongpaper_renderer::{
    fbo_size, fbo_texture_format, json::Value, BlendMode, BloomPlan, BloomStage, EffectChainPlan,
    EffectStep, RenderTargetId, SceneGraph, TextureBinding, BLOOM_WGSL, RT_4_FRAME_BUFFER,
    RT_8_FRAME_BUFFER, RT_BLOOM, RT_SCENE,
};
use truongpaper_we_formats::WeVirtualFileSystem;

fn setup(t: &TempDir) {
    t.write(
        "models/sq.json",
        r#"{ "material": "materials/sq.json", "width": 400, "height": 200 }"#,
    );
    t.write(
        "materials/sq.json",
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent", "textures": [null] } ] }"#,
    );
    for name in ["a1", "a2", "b1", "b2", "blur"] {
        t.write(
            &format!("materials/fx/{name}.json"),
            &format!(r#"{{ "passes": [ {{ "shader": "effects/{name}", "textures": [null] }} ] }}"#),
        );
    }
    t.write(
        "materials/fx/combo.json",
        r#"{ "passes": [ { "shader": "effects/combo", "blending": "additive",
            "combos": { "A": 1, "B": 2 }, "constantshadervalues": { "speed": 1.0, "strength": 0.5 },
            "textures": [null, "util/white", "mask"] } ] }"#,
    );
    t.write(
        "effects/a/effect.json",
        r#"{ "name": "a", "passes": [ { "material": "materials/fx/a1.json" }, { "material": "materials/fx/a2.json" } ] }"#,
    );
    t.write(
        "effects/b/effect.json",
        r#"{ "name": "b", "passes": [ { "material": "materials/fx/b1.json" }, { "material": "materials/fx/b2.json" } ] }"#,
    );
    t.write(
        "effects/named/effect.json",
        r#"{ "name": "named",
             "fbos": [ { "name": "_rt_Half", "scale": 2, "format": "r8" }, { "name": "_rt_Q", "scale": 4, "format": "rg88" } ],
             "passes": [
                { "material": "materials/fx/blur.json", "target": "_rt_Half" },
                { "command": "copy", "source": "previous", "target": "_rt_Q" },
                { "material": "materials/fx/blur.json",
                  "bind": [ { "name": "previous", "index": 0 }, { "name": "_rt_Half", "index": 1 },
                            { "name": "_rt_FullFrameBuffer", "index": 2 } ] }
             ] }"#,
    );
    t.write(
        "effects/combo/effect.json",
        r#"{ "passes": [ { "material": "materials/fx/combo.json" } ] }"#,
    );
}

fn load(t: &TempDir, effects: &str, props: Option<&str>) -> (WeVirtualFileSystem, SceneGraph) {
    setup(t);
    t.write(
        "scene.json",
        &format!(
            r#"{{ "general": {{ "orthogonalprojection": {{ "width": 1920, "height": 1080 }},
                  "bloom": {{ "user": "bloom", "value": true }}, "bloomstrength": 1.5, "bloomthreshold": 0.8 }},
                  "objects": [ {{ "name": "L", "image": "models/sq.json", "effects": {effects} }} ] }}"#
        ),
    );
    let vfs = WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("core"));
    let g = SceneGraph::load(&vfs, "scene.json", props, Vec2::new(1920.0, 1080.0)).unwrap();
    (vfs, g)
}

fn plan(t: &TempDir, effects: &str, props: Option<&str>) -> EffectChainPlan {
    let (vfs, g) = load(t, effects, props);
    EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props)
}

/// `(shader, target, slot0, swaps)` per material pass.
fn pass_summary(p: &EffectChainPlan) -> Vec<(String, RenderTargetId, TextureBinding, bool)> {
    p.passes()
        .map(|p| {
            (
                p.shader.clone(),
                p.target.clone(),
                p.textures[&0].clone(),
                p.swaps,
            )
        })
        .collect()
}

#[test]
fn ping_pong_order_for_two_effects_with_two_passes() {
    let t = TempDir::new("fx-pingpong");
    let p = plan(
        &t,
        r#"[ { "file": "effects/a/effect.json" }, { "file": "effects/b/effect.json" } ]"#,
        None,
    );
    assert_eq!((p.width, p.height), (400, 200));
    assert_eq!(p.ping_pong[0].id, RenderTargetId::FboA);
    assert_eq!((p.ping_pong[1].width, p.ping_pong[1].height), (400, 200));
    assert_eq!(p.ping_pong[1].format, wgpu::TextureFormat::Rgba8Unorm);
    assert_eq!(
        p.steps.first(),
        Some(&EffectStep::DrawBase {
            into: RenderTargetId::FboA
        })
    );
    use RenderTargetId::{FboA, FboB};
    let t = |id| TextureBinding::Target(id);
    assert_eq!(
        pass_summary(&p),
        vec![
            ("effects/a1".into(), FboB, t(FboA), true),
            ("effects/a2".into(), FboA, t(FboB), true),
            ("effects/b1".into(), FboB, t(FboA), true),
            ("effects/b2".into(), FboA, t(FboB), true),
        ]
    );
    assert_eq!(
        p.steps.last(),
        Some(&EffectStep::Composite {
            source: FboA,
            blending: BlendMode::Translucent
        })
    );
    assert_eq!(p.final_source(), &FboA);
    assert!(!p.uses_full_frame_buffer);
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}

#[test]
fn invisible_and_missing_effects_are_skipped() {
    let t = TempDir::new("fx-invisible");
    let effects = r#"[ { "file": "effects/a/effect.json", "visible": false },
                       { "file": "effects/b/effect.json", "visible": { "user": "fx_b", "value": true } },
                       { "file": "effects/missing/effect.json" } ]"#;
    let p = plan(&t, effects, Some(r#"{ "fx_b": false }"#));
    assert_eq!(p.passes().count(), 0);
    assert_eq!(p.steps.len(), 2); // DrawBase + Composite
    assert_eq!(p.final_source(), &RenderTargetId::FboA);

    let p = plan(&t, effects, None);
    let shaders: Vec<String> = p.passes().map(|p| p.shader.clone()).collect();
    assert_eq!(shaders, ["effects/b1", "effects/b2"]);
    assert!(p
        .warnings
        .iter()
        .any(|w| w.contains("effects/missing/effect.json")));
}

#[test]
fn named_fbo_target_copy_and_full_frame_bind() {
    let t = TempDir::new("fx-named");
    let p = plan(&t, r#"[ { "file": "effects/named/effect.json" } ]"#, None);
    let half = RenderTargetId::Named {
        effect: 0,
        name: "_rt_Half".into(),
    };
    let q = RenderTargetId::Named {
        effect: 0,
        name: "_rt_Q".into(),
    };
    // FBO sizes are layer size / scale, formats mapped.
    assert_eq!(p.fbos.len(), 2);
    assert_eq!(p.fbos[0].id, half);
    assert_eq!((p.fbos[0].width, p.fbos[0].height), (200, 100));
    assert_eq!(p.fbos[0].format, wgpu::TextureFormat::R8Unorm);
    assert_eq!((p.fbos[1].width, p.fbos[1].height), (100, 50));
    assert_eq!(p.fbos[1].format, wgpu::TextureFormat::Rg8Unorm);
    assert_eq!(p.all_fbos().count(), 4);

    // DrawBase, Pass(-> _rt_Half, no swap), Copy(FboA -> _rt_Q), Pass(-> FboB, swap), Composite.
    assert_eq!(p.steps.len(), 5);
    let first = p.passes().next().unwrap();
    assert_eq!(first.target, half);
    assert!(!first.swaps);
    assert_eq!(
        first.textures[&0],
        TextureBinding::Target(RenderTargetId::FboA)
    );
    assert_eq!(
        p.steps[2],
        EffectStep::Copy {
            source: RenderTargetId::FboA,
            target: q,
            effect_index: 0,
            swap: false
        }
    );
    let second = p.passes().nth(1).unwrap();
    assert_eq!(second.target, RenderTargetId::FboB);
    assert!(second.swaps);
    assert_eq!(
        second.textures[&0],
        TextureBinding::Target(RenderTargetId::FboA)
    );
    assert_eq!(second.textures[&1], TextureBinding::Target(half));
    assert_eq!(
        second.textures[&2],
        TextureBinding::Target(RenderTargetId::FullFrame)
    );
    assert!(p.uses_full_frame_buffer);
    assert_eq!(p.final_source(), &RenderTargetId::FboB);
}

#[test]
fn combos_and_constants_override_merge() {
    let t = TempDir::new("fx-merge");
    let p = plan(
        &t,
        r#"[ { "file": "effects/combo/effect.json", "passes": [ {
               "combos": { "B": 5, "C": 1 },
               "constantshadervalues": { "strength": { "user": "str", "value": 0.7 }, "color": "1 0 0" },
               "textures": [null, null, "custommask"] } ] } ]"#,
        Some(r#"{ "str": 0.9 }"#),
    );
    let pass = p.passes().next().unwrap();
    assert_eq!(pass.combos.get("A"), Some(&1));
    assert_eq!(pass.combos.get("B"), Some(&5));
    assert_eq!(pass.combos.get("C"), Some(&1));
    assert_eq!(pass.constants.get("speed"), Some(&Value::Number(1.0)));
    let strength = pass
        .constants
        .get("strength")
        .and_then(Value::as_f64)
        .unwrap();
    assert!((strength - 0.9).abs() < 1e-6);
    assert_eq!(
        pass.constants.get("color"),
        Some(&Value::String("1 0 0".into()))
    );
    assert_eq!(pass.blending, BlendMode::Additive);
    // Material slot 1, override slot 2 wins over the material's "mask".
    assert_eq!(
        pass.textures[&1],
        TextureBinding::Asset("materials/util/white.tex".into())
    );
    assert_eq!(
        pass.textures[&2],
        TextureBinding::Asset("materials/custommask.tex".into())
    );

    // Without the user property the bound default is used.
    let p = plan(
        &t,
        r#"[ { "file": "effects/combo/effect.json", "passes": [ {
               "constantshadervalues": { "strength": { "user": "str", "value": 0.7 } } } ] } ]"#,
        None,
    );
    let s = p.passes().next().unwrap().constants["strength"]
        .as_f64()
        .unwrap();
    assert!((s - 0.7).abs() < 1e-6);
}

#[test]
fn blend_mode_mapping() {
    use wgpu::BlendFactor as F;
    assert_eq!(BlendMode::parse("normal"), BlendMode::Normal);
    assert_eq!(BlendMode::parse("Translucent"), BlendMode::Translucent);
    assert_eq!(BlendMode::parse("additive"), BlendMode::Additive);
    assert_eq!(BlendMode::parse("multiply"), BlendMode::Multiply);
    assert_eq!(BlendMode::parse("screen"), BlendMode::Screen);
    assert_eq!(BlendMode::parse("weird"), BlendMode::Normal);
    assert_eq!(BlendMode::parse("disabled"), BlendMode::Normal);
    assert_eq!(BlendMode::Normal.to_wgpu_blend(), None);
    let factors = |m: BlendMode| {
        let b = m.to_wgpu_blend().unwrap();
        assert_eq!(b.color, b.alpha);
        assert_eq!(b.color.operation, wgpu::BlendOperation::Add);
        (b.color.src_factor, b.color.dst_factor)
    };
    assert_eq!(
        factors(BlendMode::Translucent),
        (F::SrcAlpha, F::OneMinusSrcAlpha)
    );
    assert_eq!(factors(BlendMode::Additive), (F::SrcAlpha, F::One));
    assert_eq!(factors(BlendMode::Multiply), (F::Dst, F::Zero));
    assert_eq!(factors(BlendMode::Screen), (F::One, F::OneMinusSrc));
}

#[test]
fn fbo_helpers() {
    assert_eq!(fbo_size(400, 200, 2), (200, 100));
    assert_eq!(fbo_size(3, 3, 8), (1, 1));
    assert_eq!(fbo_size(400, 200, 0), (400, 200));
    assert_eq!(
        fbo_texture_format("rgba8888"),
        wgpu::TextureFormat::Rgba8Unorm
    );
    assert_eq!(
        fbo_texture_format("rgba_backbuffer"),
        wgpu::TextureFormat::Rgba8Unorm
    );
    assert_eq!(fbo_texture_format("r8"), wgpu::TextureFormat::R8Unorm);
    assert_eq!(fbo_texture_format("rg88"), wgpu::TextureFormat::Rg8Unorm);
    assert_eq!(fbo_texture_format("?"), wgpu::TextureFormat::Rgba8Unorm);
}

#[test]
fn bloom_plan_sizes_and_settings() {
    let t = TempDir::new("fx-bloom");
    let (_vfs, g) = load(&t, "[]", None);
    let b = BloomPlan::from_general(&g.scene.general, &g.user_props, g.scene_size);
    assert!(b.enabled);
    assert_eq!((b.strength, b.threshold), (1.5, 0.8));
    let summary: Vec<_> = b
        .passes
        .iter()
        .map(|p| (p.stage, p.source, p.target, p.width, p.height, p.blending))
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                BloomStage::ThresholdDownsample,
                RT_SCENE,
                RT_4_FRAME_BUFFER,
                480,
                270,
                BlendMode::Normal
            ),
            (
                BloomStage::DownsampleBlur,
                RT_4_FRAME_BUFFER,
                RT_8_FRAME_BUFFER,
                240,
                135,
                BlendMode::Normal
            ),
            (
                BloomStage::Blur,
                RT_8_FRAME_BUFFER,
                RT_BLOOM,
                240,
                135,
                BlendMode::Normal
            ),
            (
                BloomStage::Combine,
                RT_BLOOM,
                RT_SCENE,
                1920,
                1080,
                BlendMode::Additive
            ),
        ]
    );

    // User property turns bloom off.
    let (_vfs, g) = load(&t, "[]", Some(r#"{ "bloom": false }"#));
    let b = BloomPlan::from_general(&g.scene.general, &g.user_props, g.scene_size);
    assert!(!b.enabled);
    assert!(b.passes.is_empty());
}

#[test]
fn bloom_wgsl_validates_with_naga() {
    let module = naga::front::wgsl::parse_str(BLOOM_WGSL)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(BLOOM_WGSL)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    )
    .validate(&module)
    .expect("bloom.wgsl validates");
    let names: Vec<&str> = module
        .entry_points
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    for stage in [
        BloomStage::ThresholdDownsample,
        BloomStage::DownsampleBlur,
        BloomStage::Blur,
        BloomStage::Combine,
    ] {
        assert!(names.contains(&stage.fragment_entry_point()), "{names:?}");
    }
    assert!(names.contains(&"vs_main"));
}

#[test]
fn unknown_render_targets_skip_the_effect_and_are_reported() {
    let t = TempDir::new("fx-unknown-target");
    t.write(
        "effects/badtarget/effect.json",
        r#"{ "passes": [ { "material": "materials/fx/a1.json", "target": "_rt_Nope" } ] }"#,
    );
    t.write(
        "effects/badbind/effect.json",
        r#"{ "passes": [ { "material": "materials/fx/b1.json" },
                         { "material": "materials/fx/b2.json",
                           "bind": [ { "name": "_rt_Missing", "index": 1 } ] } ] }"#,
    );
    let p = plan(
        &t,
        r#"[ { "file": "effects/a/effect.json" }, { "file": "effects/badtarget/effect.json" },
             { "file": "effects/badbind/effect.json" }, { "file": "effects/missing/effect.json" } ]"#,
        None,
    );
    // Only the good effect's passes survive; the chain is not corrupted by guessed targets.
    let shaders: Vec<String> = p.passes().map(|p| p.shader.clone()).collect();
    assert_eq!(shaders, ["effects/a1", "effects/a2"]);
    assert_eq!(p.final_source(), &RenderTargetId::FboA);
    assert_eq!(
        p.diagnostics,
        [
            "Effect badtarget/effect.json skipped: unknown render target '_rt_Nope'",
            "Effect badbind/effect.json skipped: unknown render target '_rt_Missing'",
            "Effect missing/effect.json skipped: file missing or invalid",
        ]
    );
}

#[test]
fn unknown_blend_modes_are_reported() {
    assert_eq!(BlendMode::try_parse("weird"), None);
    assert_eq!(BlendMode::try_parse("Additive"), Some(BlendMode::Additive));
    let t = TempDir::new("fx-blend");
    t.write(
        "materials/fx/wobble.json",
        r#"{ "passes": [ { "shader": "effects/w", "blending": "wobble", "textures": [null] } ] }"#,
    );
    t.write(
        "effects/wobble/effect.json",
        r#"{ "passes": [ { "material": "materials/fx/wobble.json" } ] }"#,
    );
    let p = plan(&t, r#"[ { "file": "effects/wobble/effect.json" } ]"#, None);
    assert!(p
        .diagnostics
        .iter()
        .any(|d| d == "Effect wobble/effect.json: unknown blend mode 'wobble' treated as normal"));
}

/// Regression (1444077782, 2269193950): pass overrides naming a unique effect FBO as
/// `<fbo>_<kind>_<id>` and another layer's `_b` composite resolve instead of skipping the effect.
#[test]
fn unique_fbo_override_names_and_layer_composite_b_resolve() {
    let t = TempDir::new("fx-unique");
    setup(&t);
    t.write(
        "effects/acc/effect.json",
        r#"{ "fbos": [ { "name": "_rt_Acc", "scale": 1, "unique": true } ],
             "passes": [ { "material": "materials/fx/combo.json" } ] }"#,
    );
    let p = plan(
        &t,
        r#"[ { "file": "effects/acc/effect.json", "passes": [
              { "textures": [ null, "_rt_Acc_fullscreen_90", "_rt_imageLayerComposite_13_b" ] } ] } ]"#,
        None,
    );
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    let pass = p.passes().next().unwrap();
    assert_eq!(
        pass.textures[&1],
        TextureBinding::Target(RenderTargetId::Named {
            effect: 0,
            name: "_rt_Acc".into()
        })
    );
    assert_eq!(
        pass.textures[&2],
        TextureBinding::Target(RenderTargetId::LayerOutput(13))
    );
}

#[test]
fn own_layer_composite_binds_the_current_source() {
    // 3152793212: a CRT effect binds `_rt_imageLayerComposite_<own id>_b` as its input; that is
    // the layer's own chain, not a finished layer output (which is still empty at that point).
    let t = TempDir::new("fx-own-composite");
    setup(&t);
    t.write(
        "scene.json",
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
              "objects": [ { "id": 246, "name": "L", "image": "models/sq.json", "effects": [
                { "file": "effects/combo/effect.json",
                  "passes": [ { "textures": [ "_rt_imageLayerComposite_246_b" ] } ] },
                { "file": "effects/combo/effect.json",
                  "passes": [ { "textures": [ "_rt_imageLayerComposite_13_a" ] } ] } ] } ] }"#,
    );
    let vfs = WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("core"));
    let g = SceneGraph::load(&vfs, "scene.json", None, Vec2::new(1920.0, 1080.0)).unwrap();
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    let passes: Vec<_> = p.passes().collect();
    assert_eq!(
        passes[0].textures[&0],
        TextureBinding::Target(RenderTargetId::FboA)
    );
    assert_eq!(
        passes[1].textures[&0],
        TextureBinding::Target(RenderTargetId::LayerOutput(13))
    );
}

#[test]
fn copy_with_unknown_source_skips_the_effect() {
    let t = TempDir::new("fx-copy-source");
    setup(&t);
    t.write(
        "effects/badcopy/effect.json",
        r#"{ "passes": [
            { "material": "materials/fx/a1.json" },
            { "command": "copy", "source": "_rt_NoSuchTarget", "target": "_rt_FullFrameBuffer" } ] }"#,
    );
    let p = plan(&t, r#"[ { "file": "effects/badcopy/effect.json" } ]"#, None);
    assert!(p.passes().next().is_none(), "whole effect rolled back");
    assert!(
        p.warnings.iter().any(|w| w.contains("_rt_NoSuchTarget")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn self_copy_is_a_noop_and_full_frame_copy_sets_the_flag() {
    let t = TempDir::new("fx-copy-self");
    setup(&t);
    t.write(
        "effects/selfcopy/effect.json",
        r#"{ "passes": [
            { "command": "copy", "source": "previous", "target": "previous" },
            { "command": "copy", "source": "_rt_FullFrameBuffer", "target": "_rt_FullFrameBuffer" },
            { "material": "materials/fx/a1.json" } ] }"#,
    );
    let p = plan(
        &t,
        r#"[ { "file": "effects/selfcopy/effect.json" } ]"#,
        None,
    );
    assert!(
        !p.steps.iter().any(|s| matches!(s, EffectStep::Copy { .. })),
        "{:?}",
        p.steps
    );
    assert_eq!(p.passes().count(), 1, "following pass still planned");

    // Writing INTO the full-frame buffer no longer lands there: the write
    // falls back to the ping-pong swap (read/write asymmetry), so the
    // full-frame flag is not set by the write alone…
    let t = TempDir::new("fx-copy-ff-write");
    setup(&t);
    t.write(
        "effects/ffwrite/effect.json",
        r#"{ "passes": [ { "command": "copy", "source": "previous", "target": "_rt_FullFrameBuffer" },
                          { "material": "materials/fx/a1.json" } ] }"#,
    );
    let p = plan(&t, r#"[ { "file": "effects/ffwrite/effect.json" } ]"#, None);
    assert!(
        p.steps.iter().any(|s| matches!(
            s,
            EffectStep::Copy {
                target: RenderTargetId::FboB,
                ..
            }
        )),
        "{:?}",
        p.steps
    );
    assert!(!p.uses_full_frame_buffer);

    // …but reading it as the copy *source* still counts as using it.
    let t = TempDir::new("fx-copy-ff-read");
    setup(&t);
    t.write(
        "effects/ffread/effect.json",
        r#"{ "passes": [ { "command": "copy", "source": "_rt_FullFrameBuffer", "target": "previous" },
                          { "material": "materials/fx/a1.json" } ] }"#,
    );
    let p = plan(&t, r#"[ { "file": "effects/ffread/effect.json" } ]"#, None);
    assert!(p.uses_full_frame_buffer, "{:?}", p.steps);
}

#[test]
fn bloom_non_finite_strength_and_threshold_fall_back() {
    use truongpaper_we_formats::{SceneGeneral, UserBoundValue};
    let general = SceneGeneral {
        bloom: Some(UserBoundValue::Plain(true)),
        bloomstrength: Some(UserBoundValue::Plain(f32::INFINITY)),
        bloomthreshold: Some(UserBoundValue::Plain(f32::NAN)),
        ..Default::default()
    };
    let plan = BloomPlan::from_general(
        &general,
        &truongpaper_we_formats::UserPropertyMap::new(),
        Vec2::new(800.0, 600.0),
    );
    assert_eq!(plan.strength, 2.0);
    assert_eq!(plan.threshold, 0.65);
}

#[test]
fn spaced_command_and_fbo_names_trim_and_override_caps_at_eight_slots() {
    let t = TempDir::new("fx-trim");
    t.write(
        "effects/trim/effect.json",
        r#"{ "name": "trim",
             "fbos": [ { "name": " _rt_Half ", "scale": 2, "format": "r8" } ],
             "passes": [
                { "material": "materials/fx/blur.json", "target": " _rt_Half " },
                { "command": " Copy ", "source": "previous", "target": " _rt_Half " }
             ] }"#,
    );
    let p = plan(
        &t,
        r#"[ { "file": "effects/trim/effect.json",
               "passes": [ { "textures": [null, " ", "util/white", null, null, null, null, null, "util/white", "util/white"] } ] } ]"#,
        None,
    );
    let half = RenderTargetId::Named {
        effect: 0,
        name: "_rt_Half".into(),
    };
    assert_eq!(p.fbos[0].id, half);
    let pass = p.passes().next().unwrap();
    assert_eq!(pass.target, half);
    // Whitespace-only override names are skipped; slots past 7 are capped.
    assert!(!pass.textures.contains_key(&1), "{:?}", pass.textures);
    assert_eq!(
        pass.textures[&2],
        TextureBinding::Asset("materials/util/white.tex".into())
    );
    assert!(!pass.textures.contains_key(&8), "{:?}", pass.textures);
    assert!(!pass.textures.contains_key(&9), "{:?}", pass.textures);
    // The spaced ` Copy ` command is recognised as a copy step.
    assert!(
        p.steps.iter().any(|s| matches!(
            s,
            EffectStep::Copy {
                target: RenderTargetId::Named { .. },
                ..
            }
        )),
        "{:?}",
        p.steps
    );
}

#[test]
fn write_targets_to_full_frame_and_composite_fall_back_to_ping_pong() {
    let t = TempDir::new("fx-write-fallback");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/wf/effect.json" } ]"#, None);
    t.write(
        "effects/wf/effect.json",
        r#"{ "passes": [
            { "material": "materials/fx/a1.json", "target": "_rt_FullFrameBuffer" },
            { "material": "materials/fx/a2.json", "target": "_rt_imageLayerComposite_999_a" },
            { "command": "copy", "source": "previous", "target": "_rt_FullFrameBuffer" }
        ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    // Writes never land in FullFrame/LayerOutput: both passes swap ping-pong.
    let targets: Vec<(RenderTargetId, bool)> =
        p.passes().map(|x| (x.target.clone(), x.swaps)).collect();
    assert_eq!(
        targets,
        vec![(RenderTargetId::FboB, true), (RenderTargetId::FboA, true),],
        "{:?}",
        p.steps
    );
    assert!(
        p.steps.iter().all(|s| !matches!(
            s,
            EffectStep::Copy {
                target: RenderTargetId::FullFrame | RenderTargetId::LayerOutput(_),
                ..
            }
        )),
        "{:?}",
        p.steps
    );
}

#[test]
fn trailing_swap_after_steps_restores_last_written_before_composite() {
    let t = TempDir::new("fx-swap-restore");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/sw/effect.json" } ]"#, None);
    t.write(
        "effects/sw/effect.json",
        r#"{ "passes": [
            { "material": "materials/fx/a1.json" },
            { "command": "swap" }
        ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    // The pass wrote FboB; the trailing swap toggled current to FboA, which
    // no pass wrote. The composite must read the last written buffer (FboB),
    // even though the effect produced steps (not only for zero-step effects).
    assert_eq!(p.passes().count(), 1);
    assert_eq!(p.final_source(), &RenderTargetId::FboB);
}

#[test]
fn unique_fbo_spelling_requires_declared_unique_and_no_exact_match() {
    let t = TempDir::new("fx-unique-flag");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/uq/effect.json" } ]"#, None);
    // Non-unique FBO: the `<fbo>_<kind>_<id>` spelling is NOT an alias.
    t.write(
        "effects/uq/effect.json",
        r#"{ "fbos": [ { "name": "_rt_U" } ],
             "passes": [ { "material": "materials/fx/a1.json",
               "bind": [ { "name": "_rt_U_fullscreen_90", "index": 1 } ] } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 0, "{:?}", p.diagnostics);

    // Declared unique: the spelling resolves to the FBO.
    t.write(
        "effects/uq/effect.json",
        r#"{ "fbos": [ { "name": "_rt_U", "unique": true } ],
             "passes": [ { "material": "materials/fx/a1.json",
               "bind": [ { "name": "_rt_U_fullscreen_90", "index": 1 } ] } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    let pass = p.passes().next().expect("unique spelling binds");
    assert_eq!(
        pass.textures[&1],
        TextureBinding::Target(RenderTargetId::Named {
            effect: 0,
            name: "_rt_U".into(),
        })
    );
}

#[test]
fn fbo_condition_context_includes_material_texture_references() {
    let t = TempDir::new("fx-fbo-material-ref");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/gated/effect.json",
              "passes": [ {}, { "combos": { "GG": 0 } } ] } ]"#,
        None,
    );
    t.write(
        "materials/fx/gated.json",
        r#"{ "passes": [ { "shader": "effects/gated", "combos": { "GG": 1 },
            "textures": [null, "_rt_Gated"] } ] }"#,
    );
    t.write(
        "effects/gated/effect.json",
        r#"{ "fbos": [ { "name": "_rt_Gated", "conditions": [ { "GG": 1 } ] } ],
             "passes": [
                 { "material": "materials/fx/gated.json" },
                 { "material": "materials/fx/a1.json",
                   "bind": [ { "name": "_rt_Gated", "index": 1 } ] }
             ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    // Pass 0 references _rt_Gated only through its material texture list,
    // with merged GG=1: the FBO must allocate (the later pass's GG=0
    // override context must not gate it out via the union fallback).
    assert!(
        p.fbos.iter().any(|f| f.id
            == RenderTargetId::Named {
                effect: 0,
                name: "_rt_Gated".into(),
            }),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert_eq!(p.passes().count(), 2, "{:?}", p.diagnostics);
}

#[test]
fn round12_gated_fbo_texture_rolls_back_not_asset() {
    let t = TempDir::new("fx-gated12");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/gated12/effect.json" } ]"#, None);
    t.write(
        "materials/fx/gated12.json",
        r#"{ "passes": [ { "shader": "effects/gated12", "combos": { "GG": 0 },
            "textures": [null, "mybuf"] } ] }"#,
    );
    t.write(
        "effects/gated12/effect.json",
        r#"{ "fbos": [ { "name": "mybuf", "conditions": [ { "GG": 1 } ] } ],
             "passes": [ { "material": "materials/fx/gated12.json" } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    // `mybuf` is declared but gated out (GG=0 in its referencing pass): the
    // effect rolls back instead of binding `mybuf` as an asset texture.
    assert_eq!(p.passes().count(), 0, "{:?}", p.diagnostics);
    assert!(
        p.fbos.is_empty(),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert!(
        p.diagnostics
            .iter()
            .any(|d| d.contains("unknown render target 'mybuf'")),
        "{:?}",
        p.diagnostics
    );
}

#[test]
fn round19_gated_fbo_referenced_only_by_shader_default_allocates() {
    // The FBO-activity scan caches each pass's material parse and shader
    // defaults across the (FBO × pass) pairs; a gated FBO referenced
    // only by a shader-default texture must still allocate under the
    // referencing pass's merged combos, an unreferenced gated FBO must
    // not, and the defaults binding resolves to the allocated target.
    let t = TempDir::new("fx-gated19");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/gated19/effect.json" } ]"#, None);
    t.write(
        "materials/fx/gated19.json",
        r#"{ "passes": [ { "shader": "effects/gated19", "combos": { "GG": 1 },
            "textures": [null] } ] }"#,
    );
    t.write(
        "shaders/effects/gated19.frag",
        "uniform sampler2D g_Texture1; // {\"default\":\"_rt_Gated\"}\nvoid main() {}\n",
    );
    t.write(
        "effects/gated19/effect.json",
        r#"{ "fbos": [ { "name": "_rt_Gated", "conditions": [ { "GG": 1 } ] },
                         { "name": "_rt_Other", "conditions": [ { "GG": 1 } ] } ],
             "passes": [ { "material": "materials/fx/gated19.json" } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 1, "{:?}", p.diagnostics);
    assert!(
        p.fbos.iter().any(|f| f.id
            == RenderTargetId::Named {
                effect: 0,
                name: "_rt_Gated".into(),
            }),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert!(
        !p.fbos.iter().any(|f| f.id
            == RenderTargetId::Named {
                effect: 0,
                name: "_rt_Other".into(),
            }),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
}

#[test]
fn round12_non_swapping_copy_to_previous_updates_last_written() {
    let t = TempDir::new("fx-copy12");
    let (vfs, g) = load(&t, r#"[ { "file": "effects/copy12/effect.json" } ]"#, None);
    t.write(
        "effects/copy12/effect.json",
        r#"{ "fbos": [ { "name": "namedbuf" } ],
             "passes": [
                 { "material": "materials/fx/a1.json", "target": "namedbuf" },
                 { "command": "swap" },
                 { "command": "copy", "source": "namedbuf", "target": "previous" }
             ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    // The copy writes the (swapped-to) current ping-pong buffer without
    // swapping: the composite must read that buffer, not DrawBase's.
    assert_eq!(
        *p.final_source(),
        RenderTargetId::FboB,
        "{:?}",
        p.diagnostics
    );
}

#[test]
fn round12_zero_step_swap_is_kept_for_successors() {
    let t = TempDir::new("fx-zerostep12");
    t.write(
        "effects/swaponly/effect.json",
        r#"{ "passes": [ { "command": "swap" } ] }"#,
    );
    let p = plan(
        &t,
        r#"[ { "file": "effects/swaponly/effect.json" }, { "file": "effects/a/effect.json" } ]"#,
        None,
    );
    use RenderTargetId::FboB;
    // Successor's first pass reads the swapped current (FboB); its two
    // ping-pong passes end on FboB.
    let summary = pass_summary(&p);
    assert_eq!(summary[0].2, TextureBinding::Target(FboB), "{summary:?}");
    assert_eq!(*p.final_source(), FboB);
}

#[test]
fn round20_dead_pass_refs_do_not_activate_gated_fbo() {
    // Pass 0 never executes (its material file is missing): its bind and
    // override combos must not activate the gated FBO that the live
    // pass 1 (GG=0 context) samples — that pass must roll back instead
    // of reading a stale cleared target.
    let t = TempDir::new("fx-dead20");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/dead/effect.json",
              "passes": [ { "combos": { "GG": 1 } }, { "combos": { "GG": 0 } } ] } ]"#,
        None,
    );
    t.write(
        "effects/dead/effect.json",
        r#"{ "fbos": [ { "name": "_rt_Gated", "conditions": [ { "GG": 1 } ] } ],
             "passes": [
                 { "material": "materials/fx/missing.json",
                   "bind": [ { "name": "_rt_Gated", "index": 1 } ] },
                 { "material": "materials/fx/a1.json",
                   "bind": [ { "name": "_rt_Gated", "index": 1 } ] }
             ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 0, "{:?}", p.diagnostics);
    assert!(
        p.fbos.is_empty(),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert!(
        p.diagnostics
            .iter()
            .any(|d| d.contains("unknown render target '_rt_Gated'")),
        "{:?}",
        p.diagnostics
    );
}

#[test]
fn round20_nonunique_spelling_does_not_activate_gated_fbo() {
    // The `<fbo>_<kind>_<id>` spelling only aliases a declared-unique
    // FBO: a non-unique gated FBO referenced by that spelling in a GG=1
    // pass must not become active for the GG=0 pass binding it exactly.
    let t = TempDir::new("fx-unique20");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/unq/effect.json",
              "passes": [ { "combos": { "GG": 1 } }, { "combos": { "GG": 0 } } ] } ]"#,
        None,
    );
    t.write(
        "effects/unq/effect.json",
        r#"{ "fbos": [ { "name": "_rt_G", "conditions": [ { "GG": 1 } ] } ],
             "passes": [
                 { "material": "materials/fx/a1.json",
                   "bind": [ { "name": "_rt_G_fullscreen_90", "index": 1 } ] },
                 { "material": "materials/fx/a2.json",
                   "bind": [ { "name": "_rt_G", "index": 1 } ] }
             ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 0, "{:?}", p.diagnostics);
    assert!(
        p.fbos.is_empty(),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
}

#[test]
fn round21_fbo_activity_counts_only_effective_slot_assignments() {
    // Gated FBOs mentioned only in discarded/overwritten slots must
    // not activate (their live passes would read a stale cleared
    // target instead of executing): material slot 0 (discarded for
    // the current target), a material slot overwritten by a bind, a
    // shader default on an occupied slot, and an override slot ≥ 8.
    let t = TempDir::new("fx-effective21");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/eff/effect.json",
              "passes": [ {}, {},
                  { "combos": { "GG": 1 },
                    "textures": [null, null, null, null, null, null, null, null, "_rt_C"] } ] } ]"#,
        None,
    );
    t.write(
        "materials/fx/effA.json",
        r#"{ "passes": [ { "shader": "effects/effA", "combos": { "GG": 1 },
            "textures": [null, "_rt_A"] } ] }"#,
    );
    t.write(
        "materials/fx/effB.json",
        r#"{ "passes": [ { "shader": "effects/gated21", "combos": { "GG": 1 },
            "textures": ["_rt_B", "util/white"] } ] }"#,
    );
    t.write(
        "shaders/effects/gated21.frag",
        "uniform sampler2D g_Texture1; // {\"default\":\"_rt_D\"}\nvoid main() {}\n",
    );
    t.write(
        "effects/eff/effect.json",
        r#"{ "fbos": [ { "name": "_rt_A", "conditions": [ { "GG": 1 } ] },
                         { "name": "_rt_B", "conditions": [ { "GG": 1 } ] },
                         { "name": "_rt_C", "conditions": [ { "GG": 1 } ] },
                         { "name": "_rt_D", "conditions": [ { "GG": 1 } ] } ],
             "passes": [
                 { "material": "materials/fx/effA.json",
                   "bind": [ { "name": "previous", "index": 1 } ] },
                 { "material": "materials/fx/effB.json" },
                 { "material": "materials/fx/a1.json" }
             ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 3, "{:?}", p.diagnostics);
    assert!(
        p.fbos.is_empty(),
        "discarded/overwritten gated refs must not allocate: {:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert!(
        !p.diagnostics
            .iter()
            .any(|d| d.contains("unknown render target '_rt_")),
        "{:?}",
        p.diagnostics
    );
}

#[test]
fn round24_shader_default_slot0_never_activates_gated_fbo() {
    // Execution pre-fills texture slot 0 with the current target, so
    // a shader-default naming a gated FBO on g_Texture0 is occupied
    // and never sampled: it must not allocate the FBO either.
    let t = TempDir::new("fx-default0-24");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/eff/effect.json", "passes": [ {} ] } ]"#,
        None,
    );
    t.write(
        "materials/fx/eff.json",
        r#"{ "passes": [ { "shader": "effects/gated24", "combos": { "GG": 1 },
            "textures": [null, "util/white"] } ] }"#,
    );
    t.write(
        "shaders/effects/gated24.frag",
        "uniform sampler2D g_Texture0; // {\"default\":\"_rt_G\"}\nvoid main() {}\n",
    );
    t.write(
        "effects/eff/effect.json",
        r#"{ "fbos": [ { "name": "_rt_G", "conditions": [ { "GG": 1 } ] } ],
             "passes": [ { "material": "materials/fx/eff.json" } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert_eq!(p.passes().count(), 1, "{:?}", p.diagnostics);
    assert!(
        p.fbos.is_empty(),
        "slot-0 shader default must not allocate: {:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
}

#[test]
fn round16_unknown_fbo_format_and_blend_warn_in_plan() {
    let t = TempDir::new("fx-warnings16");
    setup(&t);
    // The layer's own material carries the unknown composite blend.
    t.write(
        "materials/sq.json",
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "sparkle", "textures": [null] } ] }"#,
    );
    t.write(
        "materials/fx/weird.json",
        r#"{ "passes": [ { "shader": "effects/blur", "textures": [null] } ] }"#,
    );
    t.write(
        "effects/weird/effect.json",
        r#"{ "fbos": [ { "name": "_rt_Odd", "scale": 2, "format": "rgba9999" } ],
             "passes": [ { "material": "materials/fx/weird.json", "target": "_rt_Odd" } ] }"#,
    );
    t.write(
        "scene.json",
        r#"{ "general": { "orthogonalprojection": { "width": 1920, "height": 1080 } },
              "objects": [ { "name": "L", "image": "models/sq.json",
                             "effects": [ { "file": "effects/weird/effect.json" } ] } ] }"#,
    );
    let vfs = WeVirtualFileSystem::mount(t.path().to_path_buf(), t.path().join("core"));
    let g = SceneGraph::load(&vfs, "scene.json", None, Vec2::new(1920.0, 1080.0)).unwrap();
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert!(
        p.warnings.iter().any(|w| w.contains("rgba9999")),
        "{:?}",
        p.warnings
    );
    assert!(
        p.warnings.iter().any(|w| w.contains("sparkle")),
        "{:?}",
        p.warnings
    );
    // The fallbacks still apply: rgba8888 FBO, normal composite blend.
    assert_eq!(p.fbos[0].format, wgpu::TextureFormat::Rgba8Unorm);
    assert_eq!(
        p.steps.last(),
        Some(&EffectStep::Composite {
            source: p.final_source().clone(),
            blending: BlendMode::Normal,
        })
    );
}

#[test]
fn round22_copy_target_gated_fbo_uses_override_context() {
    // A copy pass carrying a material field: execution evaluates its
    // conditions (and the FBO gate) against the *override* combos
    // only. The material's GG=0 must not deny the FBO the user
    // property GG=1 activates in the override context — otherwise the
    // copy hits an unallocated target and rolls back the whole effect.
    let t = TempDir::new("fx-copygated22");
    let (vfs, g) = load(
        &t,
        r#"[ { "file": "effects/copygated/effect.json", "passes": [ {} ] } ]"#,
        Some(r#"{ "GG": 1 }"#),
    );
    t.write(
        "materials/fx/copygated.json",
        r#"{ "passes": [ { "shader": "effects/copygated", "combos": { "GG": 0 } } ] }"#,
    );
    t.write(
        "effects/copygated/effect.json",
        r#"{ "fbos": [ { "name": "_rt_G", "conditions": [ { "GG": 1 } ] } ],
             "passes": [ { "command": "copy", "source": "previous",
                           "target": "_rt_G", "material": "materials/fx/copygated.json" } ] }"#,
    );
    let p = EffectChainPlan::build(&vfs, &g.layers[0], &g.user_props);
    assert!(
        p.fbos.iter().any(|f| f.id
            == RenderTargetId::Named {
                effect: 0,
                name: "_rt_G".into(),
            }),
        "{:?}",
        p.fbos.iter().map(|f| &f.id).collect::<Vec<_>>()
    );
    assert!(
        p.steps.iter().any(|s| matches!(s, EffectStep::Copy { .. })),
        "{:?}",
        p.steps
    );
}

#[test]
fn integral_float_combo_strings_parse_like_numbers() {
    let m = truongpaper_renderer::scene_assets::MaterialFile::from_json_str(
        r#"{ "passes": [ { "shader": "x", "combos": { "A": "1.0", "B": "2", "C": "1.5" } } ] }"#,
    )
    .unwrap();
    let combos = &m.passes[0].combos;
    assert_eq!(combos.get("A"), Some(&1));
    assert_eq!(combos.get("B"), Some(&2));
    assert!(!combos.contains_key("C"), "{combos:?}");
}
