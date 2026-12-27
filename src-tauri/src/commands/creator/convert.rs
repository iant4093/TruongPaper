//! Read the same resolved graph as the native player. A dry run reports conversion
//! limits without writing any files or starting scripts, media or GPU rendering.
use super::*;
use glam::{Vec2, Vec3};
use std::collections::HashMap;
use truongpaper_renderer::{SceneGraph, SceneLayer, SceneLayerKind};
use truongpaper_we_formats::{
    decode_tex_mipmap_to_rgba8, parse_tex, WeVirtualFileSystem, FIF_UNKNOWN,
};

fn hex(c: Vec3) -> String {
    let [r, g, b] = c
        .clamp(Vec3::ZERO, Vec3::ONE)
        .to_array()
        .map(|x| (x * 255.).round() as u8);
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn document(title: &str, w: u32, h: u32) -> Value {
    json!({
        "version": 1,
        "title": title.chars().take(96).collect::<String>(),
        "width": w, "height": h, "background": "#000000",
        "duration": 10000, "fps": 30, "layers": []
    })
}

pub(super) fn read(
    item: &WallpaperItem,
    core: PathBuf,
    dest: Option<&Path>,
) -> Result<(Value, Report)> {
    let src = Path::new(&item.install_dir);
    let file = item.project_json["file"].as_str().unwrap_or("").trim();
    let mut report = Report {
        editable: 0,
        notes: vec![],
    };
    if item.project_json["truongpaper"]["version"] == 1 {
        let mut doc = read_document(src)?;
        if let Some(dir) = dest {
            copy_media(&doc, src, dir)?;
            doc["title"] = json!(format!(
                "{} copy",
                item.title.chars().take(90).collect::<String>()
            ));
        }
        report.editable = doc["layers"].as_array().map_or(0, Vec::len);
        return Ok((doc, report));
    }
    let mut doc = document(&item.title, 1920, 1080);
    match item.wallpaper_type.as_str() {
        "video" => {
            let path = src.join(WeVirtualFileSystem::sanitize_virtual_path(file)?);
            check_file(&path, src, MAX_IMPORT_BYTES)?;
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            ensure!(VIDEOS.contains(&ext.as_str()), "Unsupported video format.");
            let asset = dest.map(|dir| add_file(&path, dir)).transpose()?;
            doc["layers"] = json!([{"kind":"video", "asset":asset, "name":"Video", "fit":"contain"}]);
            report.editable = 1;
            report.notes.push(
                "The video becomes a muted, looping layer. Playback depends on system codecs.".into(),
            );
        }
        "scene" => {
            let core = truongpaper_steam::find_local_we_core_assets_dir().unwrap_or(core);
            let vfs = WeVirtualFileSystem::mount(src.to_path_buf(), core);
            let props = monitor::effective_user_properties(&item.project_json, &item.user_properties);
            let path = if file.is_empty() { "scene.json" } else { file };
            let graph = SceneGraph::load(
                &vfs, path, Some(&Value::Object(props).to_string()), Vec2::new(1920., 1080.),
            )?;
            doc = scene(&item.title, &vfs, graph, dest, &mut report)?;
        }
        "web" => report.notes.push(
            "This web wallpaper has no Creator document. Its HTML and JavaScript can play in the Library, but cannot be converted into layers.".into(),
        ),
        _ => report.notes.push("Application wallpapers cannot be edited as layers.".into()),
    }
    Ok((doc, report))
}

fn scene(
    title: &str,
    vfs: &WeVirtualFileSystem,
    mut graph: SceneGraph,
    dest: Option<&Path>,
    report: &mut Report,
) -> Result<Value> {
    let size = graph.scene_size;
    ensure!(
        size.is_finite() && size.min_element() >= 64. && size.max_element() <= 8192.,
        "This scene needs a canvas outside the supported range of 64 to 8192 pixels."
    );
    let mut doc = document(title, size.x.round() as u32, size.y.round() as u32);
    if graph.clear_enabled {
        doc["background"] = json!(hex(graph.clear_color));
    }
    let notes = &mut report.notes;
    notes.extend(graph.diagnostics.to_vec());
    for warning in &graph.warnings {
        if !notes.contains(warning) {
            notes.push(warning.clone());
        }
    }
    let scripts = graph.property_scripts().len();
    if scripts > 0 {
        notes.push(format!("{scripts} SceneScript bindings stay in the original wallpaper. The copy uses the initial values."));
    }
    if graph.camera.projection.is_perspective() {
        notes.push("The perspective camera is flattened to a 2D canvas.".into());
    }
    let mut layers = Vec::new();
    let mut images = HashMap::new();
    let mut videos = HashMap::new();
    let mut indices = Vec::new();
    for (index, l) in graph.layers.iter().enumerate() {
        if layers.len() >= MAX_LAYERS {
            notes.push(format!(
                "Only the first {MAX_LAYERS} editable layers are included."
            ));
            break;
        }
        let name = l.key();
        let mut layer = pose(l, &graph);
        layer["name"] = json!(name.chars().take(80).collect::<String>());
        layer["hidden"] = json!(!graph.effective_visible(index));
        let tint = l.color * l.brightness;
        layer["color"] = json!(hex(tint));
        if graph.camera.parallax_enabled {
            layer["depth"] = json!(
                (l.parallax_depth.x * graph.camera.parallax_amount * size.x).clamp(-250., 250.)
            );
        }
        match &l.kind {
            SceneLayerKind::Text { text, style } => {
                layer["kind"] = json!("text");
                layer["text"] = json!(text.chars().take(2048).collect::<String>());
                layer["fontSize"] = json!(style.pointsize.clamp(1., 2000.));
                layer["align"] = json!(format!("{:?}", style.halign).to_ascii_lowercase());
                layer["bold"] = json!(false);
                if style.font.is_some() {
                    notes.push(format!("{name} uses a system font in the copy."));
                }
            }
            SceneLayerKind::Solid { .. } => {
                layer["kind"] = json!("shape");
            }
            SceneLayerKind::Image {
                texture_paths,
                puppet_path,
                material,
                ..
            } => {
                if puppet_path.is_some() {
                    notes.push(format!("{name} is imported without its puppet rig."));
                }
                if let Some(pass) = material.as_ref().and_then(|m| m.passes.first()) {
                    if !matches!(
                        pass.shader.as_str(),
                        "genericimage" | "image" | "solid" | "copy"
                    ) {
                        notes.push(format!(
                            "{name} retains its base image without the {} shader.",
                            pass.shader
                        ));
                    }
                    match pass.blending.as_str() {
                        "additive" => layer["blend"] = json!("lighter"),
                        "multiply" => layer["blend"] = json!("multiply"),
                        _ => {}
                    }
                }
                let Some(path) = texture_paths.first().and_then(Option::as_deref) else {
                    notes.push(format!("{name} has no base texture and is skipped."));
                    continue;
                };
                // Bake separate PNGs for distinct tints, but keep sharing the
                // same original clip for every use of an embedded video.
                let variant = *videos
                    .get(path)
                    .unwrap_or(&tint.to_array().map(f32::to_bits));
                let media = images
                    .entry((path.to_owned(), variant))
                    .or_insert_with(|| texture(vfs, path, dest, tint).map_err(|e| e.to_string()));
                match media {
                    Ok((file, sprite)) => {
                        let video = file.ends_with(".mp4");
                        if video {
                            videos.insert(path.to_owned(), variant);
                        }
                        layer["kind"] = json!(if video { "video" } else { "image" });
                        if video && tint != Vec3::ONE {
                            notes.push(format!("{name} keeps its original video without tint or brightness adjustments."));
                        }
                        if truongpaper_renderer::scene_renderer::is_color_blend_mode(
                            l.color_blend_mode,
                        ) {
                            notes.push(format!(
                                "{name} does not retain its backdrop color blend mode."
                            ));
                        }
                        layer["asset"] = json!(file);
                        layer["fit"] = json!("stretch");
                        if *sprite {
                            notes.push(format!("{name} uses the first sprite frame."));
                        }
                    }
                    Err(e) => {
                        notes.push(format!(
                            "{name} was skipped. {path} could not be read ({e})."
                        ));
                        continue;
                    }
                }
            }
            SceneLayerKind::Group => continue,
            _ => {
                notes.push(format!(
                    "{name} is a {} layer and stays in the original.",
                    l.kind.name()
                ));
                continue;
            }
        }
        for (i, effect) in l.effects.iter().enumerate() {
            if !l.effect_on(i, &graph.user_props) {
                continue;
            }
            let path = effect.file.to_ascii_lowercase();
            let label = if effect.name.is_empty() {
                &effect.file
            } else {
                &effect.name
            };
            let effect_type = if path.contains("water") || path.contains("ripple") {
                Some("water")
            } else if path.contains("bloom") || path.contains("glow") {
                Some("bloom")
            } else if path.contains("lightshafts") {
                Some("light")
            } else {
                None
            };
            if let Some(kind) = effect_type {
                layer[kind] = json!(35);
                notes.push(format!("{name} uses Creator {kind} in place of {label}."));
            } else {
                notes.push(format!("{name} is copied without the {label} effect."));
            }
        }
        indices.push(index);
        layers.push(layer);
    }
    if graph.has_animations() && !layers.is_empty() {
        let duration = graph
            .animation_infos()
            .iter()
            .filter(|a| a.fps > 0.)
            .map(|a| a.length / a.fps * if a.mode == 1 { 2000. } else { 1000. })
            .fold(1000.0_f32, f32::max)
            .min(600000.)
            .round() as u32;
        doc["duration"] = json!(duration);
        notes.push("Animated transforms and opacity are sampled into linear keyframes. Other animated properties keep their initial values.".into());
        let samples = duration.div_ceil(125).clamp(2, 100);
        let mut tracks = vec![vec![]; layers.len()];
        for j in 0..=samples {
            let time = j * duration / samples;
            graph.step_animations(f64::from(time) / 1000.);
            graph.update_world();
            for (track, &index) in tracks.iter_mut().zip(&indices) {
                track.push(pose(&graph.layers[index], &graph));
            }
        }
        for (layer, mut track) in layers.iter_mut().zip(tracks) {
            if track.windows(2).any(|ab| ab[0] != ab[1]) {
                // atan2 wraps at ±180°. Keep neighboring samples continuous so
                // a layer passing through 180° does not spin the long way round.
                let mut previous = track[0]["rotation"].as_f64().unwrap_or_default();
                for (j, key) in track.iter_mut().enumerate() {
                    let angle = key["rotation"].as_f64().unwrap_or(previous);
                    previous += (angle - previous + 180.0).rem_euclid(360.0) - 180.0;
                    key["rotation"] = json!(previous);
                    key["time"] = json!(j as u32 * duration / samples);
                    key["ease"] = json!("linear");
                }
                layer["keys"] = Value::Array(track);
            }
        }
    }
    report.editable = layers.len();
    doc["layers"] = Value::Array(layers);
    Ok(doc)
}

fn pose(layer: &SceneLayer, graph: &SceneGraph) -> Value {
    let m = layer.world_matrix;
    let size = layer.transform.size;
    let scene = graph.scene_size;
    let zoom = graph.camera.zoom.max(0.01);
    let x = m.x_axis.truncate();
    let y = m.y_axis.truncate();
    let pos = (m.w_axis.truncate().truncate() - scene * 0.5) * zoom + scene * 0.5;
    json!({"x":pos.x,"y":scene.y-pos.y,"width":(x.length()*size.x*zoom).max(1.),
        "height":(y.length()*size.y*zoom).max(1.),"rotation":-x.y.atan2(x.x).to_degrees(),
        "opacity":layer.alpha.clamp(0.,1.)*100.})
}

fn texture(
    vfs: &WeVirtualFileSystem,
    path: &str,
    dest: Option<&Path>,
    tint: Vec3,
) -> Result<(String, bool)> {
    let file = vfs.open_asset(path)?;
    let len = file.size();
    ensure!(len <= 512 * 1024 * 1024, "texture exceeds 512 MB");
    let bytes = file.read(0..len)?;
    let tex = parse_tex(&bytes)?;
    let mip = tex
        .images
        .first()
        .and_then(|m| m.first())
        .context("missing image")?;
    let video = tex.is_mp4();
    let name = format!("{}.{}", token(), if video { "mp4" } else { "png" });
    let frames = tex.sprite_frames.as_ref().map(|(_, _, f)| f);
    let sprite = frames.is_some_and(|f| f.len() > 1);
    let Some(dir) = dest else {
        return Ok((name, sprite));
    };
    let output = dir.join("assets").join(&name);
    if video {
        fs::write(output, &mip.raw_bytes)?;
    } else {
        let pixels = if tex.free_image_format == FIF_UNKNOWN {
            let bytes = decode_tex_mipmap_to_rgba8(tex.header.format, tex.free_image_format, mip)?;
            image::RgbaImage::from_raw(mip.width as u32, mip.height as u32, bytes)
                .context("invalid pixel dimensions")?
        } else {
            truongpaper_renderer::scene_renderer::decode_container_image(&mip.raw_bytes)
                .map_err(|e| anyhow!(e))?
        };
        let (w, h) = pixels.dimensions();
        let crop = if let Some(frame) = frames.and_then(|f| f.first()) {
            (
                frame.x as u32,
                frame.y as u32,
                frame.width.abs() as u32,
                frame.height.abs() as u32,
            )
        } else {
            (
                0,
                0,
                tex.header.image_width as u32,
                tex.header.image_height as u32,
            )
        };
        let (x, y, cw, ch) = crop;
        let mut pixels = if cw > 0
            && ch > 0
            && x.saturating_add(cw) <= w
            && y.saturating_add(ch) <= h
            && (cw < w || ch < h)
        {
            image::imageops::crop_imm(&pixels, x, y, cw, ch).to_image()
        } else {
            pixels
        };
        if tint != Vec3::ONE {
            for pixel in pixels.pixels_mut() {
                for (channel, multiplier) in pixel.0[..3].iter_mut().zip(tint.to_array()) {
                    *channel = (f32::from(*channel) * multiplier).round().clamp(0., 255.) as u8;
                }
            }
        }
        pixels.save(output)?;
    }
    Ok((name, sprite))
}
