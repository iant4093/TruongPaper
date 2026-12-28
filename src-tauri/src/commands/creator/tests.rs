use super::*;
use crate::models::IpcFitMode;
use truongpaper_steam::local_import::{import_local, scan_local_root};

fn save(
    root: &Path,
    id: &str,
    project: &Value,
    preview: Option<&[u8]>,
) -> Result<DiscoveredWorkshopWallpaper> {
    save_and_register(root, id, project, preview, Ok)
}

fn item(conn: &rusqlite::Connection, found: &DiscoveredWorkshopWallpaper) -> WallpaperItem {
    library::upsert_local(conn, found).unwrap();
    db::get_wallpaper(conn, &found.wallpaper_id)
        .unwrap()
        .unwrap()
        .to_item(IpcFitMode::Fill)
        .unwrap()
}

fn project() -> Value {
    json!({
        "version":1,"title":"Sunset","width":1920,"height":1080,"duration":5000,"fps":30,"background":"#000000",
        "layers":[{"id":"a","name":"Caption","kind":"text","x":960,"y":540,"width":800,"height":400,"opacity":100,"rotation":0,
          "text":"</script><b>Studio</b>","color":"#ff0080","font":"Arial","keys":[],"controls":["text","visible","color","opacity"],"audio":15}]
    })
}

#[test]
fn project_library_edit_export_and_reimport() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("local");
    let conn = truongpaper_core::open_and_initialize_db(&t.path().join("test.db")).unwrap();
    let id = format!("{PREFIX}{}", token());
    let mut doc = project();
    let found = save(&root, &id, &doc, None).unwrap();
    let first = item(&conn, &found);
    assert_eq!(first.wallpaper_type, "web");
    assert!(first.audio_reactive);
    assert!(first.workshop_id.is_none());
    let props = &first.project_json["general"]["properties"];
    assert_eq!(props["tp_a_color"]["value"], "1.00000 0.00000 0.50196");
    assert_eq!(props["tp_a_visible"]["value"], true);
    assert_eq!(props["tp_a_opacity"]["value"], 100);
    assert_eq!(props["tp_a_text"]["value"], doc["layers"][0]["text"]);
    let dir = PathBuf::from(&first.install_dir);
    let html = fs::read_to_string(dir.join("index.html")).unwrap();
    assert!(html.contains("installPlayer(document.querySelector"));
    assert!(html.contains(r"\u003c/script>"));
    assert!(!html.contains("</script><b>"));
    db::set_wallpaper_favorite(&conn, &id, true).unwrap();
    let png = t.path().join("a photo.PNG");
    image::RgbaImage::from_pixel(2, 2, image::Rgba([245, 56, 4, 255]))
        .save(&png)
        .unwrap();
    let name = add_file(&png, &dir).unwrap();
    let unused = add_file(&png, &dir).unwrap();
    fs::remove_file(&png).unwrap();
    doc["layers"][0]["kind"] = json!("image");
    doc["layers"][0]["asset"] = json!(name);
    doc["layers"][0]["audio"] = json!(0);
    doc["title"] = json!("Sunrise");
    let second = item(&conn, &save(&root, &id, &doc, None).unwrap());
    assert!(second.is_favorite);
    assert!(!second.audio_reactive);
    assert_eq!(second.title, "Sunrise");
    assert_eq!(scan_local_root(&root).len(), 1);
    assert_eq!(read_document(&dir).unwrap(), doc);
    let external = export(&root, &id, t.path()).unwrap();
    assert_ne!(export(&root, &id, t.path()).unwrap(), external);
    assert!(!external.join("assets").join(&unused).exists());
    // The file is retained for Undo until the session ends. Hidden or shared
    // media referenced by the saved document must never be removed.
    assert!(dir.join("assets").join(&unused).is_file());
    let other = add_file(&dir.join("assets").join(&name), &dir).unwrap();
    release_media(
        &root,
        &id,
        &[
            name.clone(),
            unused.clone(),
            "../preview.jpg".into(),
            "../creator.json".into(),
        ],
    )
    .unwrap();
    assert!(!dir.join("assets").join(&unused).exists());
    assert!(dir.join("assets").join(other).is_file());
    assert!(dir.join("assets").join(&name).is_file());
    assert_eq!(read_document(&dir).unwrap(), doc);
    assert_eq!(read_document(&external).unwrap(), doc);
    assert!(export(&root, &id, &root).is_err());
    let again = import_local(&external, &root).unwrap();
    let reopened = item(&conn, &again);
    assert_ne!(reopened.wallpaper_id, id);
    let copy = t.path().join("copy");
    let (new_doc, report) = convert::read(&reopened, PathBuf::new(), Some(&copy)).unwrap();
    assert_eq!(report.editable, 1);
    assert_eq!(new_doc["layers"], doc["layers"]);
    assert!(copy.join("assets").join(name).is_file());
    assert!(!copy.join("index.html").exists());

    // Windows strips trailing spaces. An emoji-only title still needs a valid folder.
    doc["title"] = json!("🌅");
    save(&root, &id, &doc, None).unwrap();
    let sunrise = export(&root, &id, t.path()).unwrap();
    assert_eq!(sunrise.file_name().unwrap(), "TruongPaper - Untitled");
    assert_eq!(read_document(&sunrise).unwrap()["title"], "🌅");
}

#[test]
fn managed_desktops_use_the_installed_player_while_portable_files_stay_intact() {
    use crate::{host::WallpaperHost, protocol};
    use std::sync::Arc;
    use tauri::http::{header, Request, StatusCode};
    use truongpaper_we_formats::WeVirtualFileSystem;

    let t = tempfile::tempdir().unwrap();
    let id = format!("{PREFIX}{}", token());
    let dir = PathBuf::from(save(t.path(), &id, &project(), None).unwrap().install_dir);
    let legacy = b"<html>Old standalone player</html>";
    fs::write(dir.join("index.html"), legacy).unwrap();
    let host = WallpaperHost::new();
    let vfs = Arc::new(WeVirtualFileSystem::mount(
        dir.clone(),
        t.path().join("core"),
    ));
    host.set_webview_vfs("wallpaper-A", &id, vfs.clone());
    host.set_webview_vfs("wallpaper-B", "workshop:42", vfs);
    let get = |label: &str| {
        protocol::serve(
            Some(&host),
            label,
            Request::builder()
                .uri("wpe://localhost/index.html")
                .body(vec![])
                .unwrap(),
        )
    };
    let page = get("wallpaper-A");
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(
        page.headers()[header::CONTENT_LENGTH],
        page.body().len().to_string()
    );
    let text = std::str::from_utf8(page.body()).unwrap();
    assert!(text.contains(PLAYER));
    assert!(text.contains(r"\u003c/script>"));
    assert_eq!(get("wallpaper-B").body().as_ref(), legacy);
    assert_eq!(fs::read(dir.join("index.html")).unwrap(), legacy);
}

#[test]
fn discard_rechecks_committed_media_even_when_an_original_is_missing() {
    let t = tempfile::tempdir().unwrap();
    let id = format!("{PREFIX}{}", token());
    let dir = directory(t.path(), &id, true).unwrap();
    let assets = dir.join("assets");
    let source = t.path().join("source.png");
    fs::write(&source, b"original").unwrap();
    let unused = add_file(&source, &dir).unwrap();
    release_media(t.path(), &id, std::slice::from_ref(&unused)).unwrap();
    assert!(!assets.join(unused).exists());
    assert!(!dir.exists());
    let dir = directory(t.path(), &id, true).unwrap();

    let saved = add_file(&source, &dir).unwrap();
    let missing = add_file(&source, &dir).unwrap();
    let copy = add_file(&source, &dir).unwrap();
    let mut doc = project();
    doc["layers"][0]["kind"] = json!("image");
    doc["layers"][0]["asset"] = json!(saved);
    let mut second = doc["layers"][0].clone();
    second["id"] = json!("b");
    second["asset"] = json!(missing);
    doc["layers"].as_array_mut().unwrap().push(second);
    save(t.path(), &id, &doc, None).unwrap();
    fs::remove_file(assets.join(missing)).unwrap();
    release_media(t.path(), &id, &[saved.clone(), copy.clone()]).unwrap();
    assert!(assets.join(&saved).is_file());
    assert!(!assets.join(copy).exists());
    assert_eq!(fs::read(source).unwrap(), b"original");

    fs::write(dir.join("creator.json"), "truncated").unwrap();
    assert!(release_media(t.path(), &id, std::slice::from_ref(&saved)).is_err());
    assert!(assets.join(saved).is_file());
}

#[test]
fn invalid_updates_do_not_corrupt_the_previous_save() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let id = format!("{PREFIX}{}", token());
    let doc = project();
    save(root, &id, &doc, None).unwrap();
    let dir = directory(root, &id, false).unwrap();
    for filename in [
        "../data.png",
        "/data.png",
        "data.svg",
        r"..\data.png",
        "C:foo.mp4",
        "name.jpg.exe",
        "missing.png",
    ] {
        let mut bad = doc.clone();
        bad["layers"][0]["kind"] = json!("image");
        bad["layers"][0]["asset"] = json!(filename);
        assert!(save(root, &id, &bad, None).is_err());
    }
    assert!(save(root, "local:creator-../outside", &doc, None).is_err());
    assert!(save(root, "workshop:12", &doc, None).is_err());
    assert!(save(root, &id, &doc, Some(b"broken")).is_err());
    assert_eq!(read_document(&dir).unwrap(), doc);
}

#[test]
fn failures_during_publication_leave_the_last_commit_intact() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = format!("{PREFIX}{}", token());
    let doc = project();
    save(root, &id, &doc, Some(&[0xff, 0xd8, 0xff, 1])).unwrap();
    let dir = directory(root, &id, false).unwrap();
    let files = ["preview.jpg", "index.html", "creator.json", "project.json"];
    let before = files.map(|name| fs::read(dir.join(name)).unwrap());
    let mut edit = doc.clone();
    edit["title"] = json!("Rejected");
    for failed in files {
        let stage = tempfile::tempdir_in(root).unwrap();
        write_project_files(stage.path(), &edit, Some(&[0xff, 0xd8, 0xff, 2])).unwrap();
        // The injected missing staged file fails its rename after the
        // preceding files have all been replaced.
        fs::remove_file(stage.path().join(failed)).unwrap();
        assert!(publish(&dir, stage, &files, || Ok(())).is_err());
        assert_eq!(files.map(|name| fs::read(dir.join(name)).unwrap()), before);
        assert_eq!(read_document(&dir).unwrap(), doc);
        assert!(!desktop_page(&id, &dir).unwrap().contains("Rejected"));
    }
}

#[test]
fn registration_failure_rolls_back_files_and_library_together() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let conn = truongpaper_core::open_and_initialize_db(&root.join("test.db")).unwrap();
    let doc = project();
    let id = format!("{PREFIX}{}", token());
    let register =
        |found: DiscoveredWorkshopWallpaper| register_project(&conn, &found, IpcFitMode::Fill);
    let item = save_and_register(root, &id, &doc, None, register).unwrap();
    let dir = PathBuf::from(item.install_dir);
    let before = fs::read(dir.join("project.json")).unwrap();
    // upsert_local first upserts the row, then clears the Workshop id.
    conn.execute_batch(
        "CREATE TRIGGER fail_creator AFTER UPDATE OF workshop_id ON wallpaper_configs
        WHEN NEW.workshop_id IS NULL BEGIN SELECT RAISE(ABORT, 'injected fault'); END;",
    )
    .unwrap();
    let mut edit = doc.clone();
    edit["title"] = json!("Rejected");
    let preview = [0xff, 0xd8, 0xff, 3];
    assert!(save_and_register(root, &id, &edit, Some(&preview), register).is_err());
    assert_eq!(read_document(&dir).unwrap(), doc);
    assert!(!dir.join("preview.jpg").exists());
    assert_eq!(fs::read(dir.join("project.json")).unwrap(), before);
    assert_eq!(
        db::get_wallpaper(&conn, &id).unwrap().unwrap().title,
        "Sunset"
    );
    let fresh = format!("{PREFIX}{}", token());
    assert!(save_and_register(root, &fresh, &edit, Some(&preview), register).is_err());
    assert!(db::get_wallpaper(&conn, &fresh).unwrap().is_none());
    let fresh_dir = directory(root, &fresh, false).unwrap();
    for name in ["project.json", "creator.json", "preview.jpg", "index.html"] {
        assert!(!fresh_dir.join(name).exists());
    }
}

#[test]
fn import_budget_counts_unique_media_and_old_oversize_drafts_can_be_repaired() {
    let temp = tempfile::tempdir().unwrap();
    let id = format!("{PREFIX}{}", token());
    let dir = directory(temp.path(), &id, true).unwrap();
    let source = temp.path().join("input.png");
    fs::write(&source, b"12345").unwrap();
    let first = add_file_with_budget(&source, &dir, 10).unwrap();
    let retained = vec![first.clone(), first.clone()];
    let available = remaining_media(&dir, &retained, 10).unwrap();
    assert_eq!(available, 5);
    let second = add_file_with_budget(&source, &dir, available).unwrap();
    assert!(add_file_with_budget(&source, &dir, available - 1).is_err());
    assert_eq!(fs::read_dir(dir.join("assets")).unwrap().count(), 2);
    assert_eq!(remaining_media(&dir, &[], 10).unwrap(), 10);
    let mut doc = project();
    let mut a = doc["layers"][0].clone();
    a["kind"] = json!("image");
    a["asset"] = json!(first);
    let mut b = a.clone();
    b["id"] = json!("b");
    b["asset"] = json!(second);
    doc["layers"] = json!([a, b]);
    assert!(validate_with_limit(&doc, &dir, None, 10).is_ok());
    assert!(validate_with_limit(&doc, &dir, None, 9).is_err());
    let mut repair = Vec::new();
    validate_with_limit(&doc, &dir, Some(&mut repair), 9).unwrap();
    assert_eq!(repair, [second]);
    doc["layers"].as_array_mut().unwrap().pop();
    assert!(validate_with_limit(&doc, &dir, None, 9).is_ok());
}

fn package(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = b"\x08\0\0\0PKGV0019".to_vec();
    bytes.extend((entries.len() as i32).to_le_bytes());
    let mut offset = 0i32;
    for (name, data) in entries {
        bytes.extend((name.len() as i32).to_le_bytes());
        bytes.extend(name.as_bytes());
        bytes.extend(offset.to_le_bytes());
        bytes.extend((data.len() as i32).to_le_bytes());
        offset += data.len() as i32;
    }
    for (_, data) in entries {
        bytes.extend_from_slice(data);
    }
    bytes
}

#[test]
fn packed_scene_to_creator_preserves_pixels_text_placement_and_reports_omissions() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("local");
    let src = t.path().join("demo");
    fs::create_dir(&src).unwrap();
    let conn = truongpaper_core::open_and_initialize_db(&t.path().join("test.db")).unwrap();
    fs::write(
        src.join("project.json"),
        r#"{"type":"scene","file":"scene.json","title":"Demo"}"#,
    )
    .unwrap();
    let scene = br#"{"general":{"orthogonalprojection":{"width":1280,"height":720}},
      "objects":[
        {"name":"Sky","origin":"640 360 0","image":"models/sky.json","effects":[{"file":"effects/custom/effect.json","name":"Unusual"}]},
        {"name":"Caption","origin":"100 250 0","size":"220 100","text":"Hello",
         "alpha":{"value":0.5,"script":"export function update(v){return v;}" },
         "angles":{"value":"0 0 2.96706","animation":{
           "c0":[{"frame":0,"value":0}],"c1":[{"frame":0,"value":0}],
           "c2":[{"frame":0,"value":2.96706},{"frame":30,"value":3.31613}],
           "options":{"fps":30,"length":30,"mode":"single"}
         }}},
        {"name":"Absent","image":"models/missing.json"},
        {"name":"Dark","origin":"640 360 0","image":"models/util/solidlayer.json","brightness":0,"color":"1 1 1"},
        {"name":"Tinted","origin":"640 360 0","image":"models/sky.json","color":"0 1 1","brightness":0.5}
      ]}"#;
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for v in [0_i32, 0, 1, 1, 1, 1, 0] {
        tex.extend(v.to_le_bytes());
    }
    tex.extend(b"TEXB0001\0");
    for v in [1_i32, 1, 1, 1, 4] {
        tex.extend(v.to_le_bytes());
    }
    tex.extend([3, 71, 122, 255]);
    let bytes = package(&[
        ("scene.json", scene),
        (
            "models/sky.json",
            br#"{"width":1280,"height":720,"material":"materials/sky.json"}"#,
        ),
        (
            "materials/sky.json",
            br#"{"passes":[{"shader":"genericimage","textures":["sky"]}]}"#,
        ),
        ("materials/sky.tex", &tex),
    ]);
    fs::write(src.join("scene.pkg"), &bytes).unwrap();
    let input = item(&conn, &import_local(&src, &root).unwrap());
    let core = t.path().join("core");
    let (_, dry) = convert::read(&input, core.clone(), None).unwrap();
    let output = t.path().join("editable");
    fs::create_dir_all(output.join("assets")).unwrap();
    let (doc, report) = convert::read(&input, core, Some(&output)).unwrap();
    assert_eq!(dry.editable, 4, "{:?}", dry.notes);
    assert_eq!(report.editable, 4);
    assert!(report.notes.iter().any(|text| text.contains("Unusual")));
    assert!(report.notes.iter().any(|text| text.contains("SceneScript")));
    assert!(report.notes.iter().any(|text| text.contains("Absent")));
    let layer = &doc["layers"][0];
    assert_eq!(layer["kind"], "image");
    let img = image::open(output.join("assets").join(layer["asset"].as_str().unwrap()))
        .unwrap()
        .to_rgba8();
    assert_eq!(img.get_pixel(0, 0).0, [3, 71, 122, 255]);
    assert_eq!(doc["layers"][2]["color"], "#000000");
    let tinted = &doc["layers"][3];
    assert_ne!(tinted["asset"], layer["asset"]);
    let img = image::open(
        output
            .join("assets")
            .join(tinted["asset"].as_str().unwrap()),
    )
    .unwrap()
    .to_rgba8();
    assert_eq!(img.get_pixel(0, 0).0, [0, 36, 61, 255]);
    let caption = &doc["layers"][1];
    assert_eq!(caption["text"], "Hello");
    assert_eq!(caption["opacity"], 50.0);
    assert_eq!(caption["x"], 100.0);
    assert_eq!(caption["y"], 470.0);
    let angles: Vec<_> = caption["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["rotation"].as_f64().unwrap())
        .collect();
    assert!((angles[0] + 170.0).abs() < 0.1, "{angles:?}");
    assert!((angles.last().unwrap() + 190.0).abs() < 0.1, "{angles:?}");
    assert!(angles
        .windows(2)
        .all(|pair| (pair[1] - pair[0]).abs() < 21.0));
    assert_eq!(fs::read(src.join("scene.pkg")).unwrap(), bytes);
}

#[test]
fn library_video_becomes_an_independent_layer() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("local");
    let video = t.path().join("Demo.webm");
    fs::write(&video, b"fixture media bytes").unwrap();
    let conn = truongpaper_core::open_and_initialize_db(&t.path().join("test.db")).unwrap();
    let input = item(&conn, &import_local(&video, &root).unwrap());
    let output = t.path().join("editable");
    fs::create_dir_all(output.join("assets")).unwrap();
    let (doc, report) = convert::read(&input, PathBuf::new(), Some(&output)).unwrap();
    assert_eq!(report.editable, 1);
    assert_eq!(doc["layers"][0]["kind"], "video");
    let name = doc["layers"][0]["asset"].as_str().unwrap();
    assert_eq!(
        fs::read(output.join("assets").join(name)).unwrap(),
        b"fixture media bytes"
    );
}

#[test]
fn only_managed_editing_can_relink_absent_media() {
    let t = tempfile::tempdir().unwrap();
    let id = format!("{PREFIX}{}", token());
    let dir = directory(t.path(), &id, true).unwrap();
    let mut p = project();
    p["layers"][0]["kind"] = json!("image");
    p["layers"][0]["asset"] = json!("old.png");
    let mut other = p["layers"][0].clone();
    other["id"] = json!("b");
    p["layers"].as_array_mut().unwrap().push(other);
    fs::write(dir.join("assets/old.png"), b"picture").unwrap();
    write_project(&dir, &p, None).unwrap();
    fs::remove_file(dir.join("assets/old.png")).unwrap();
    let mut missing = vec![];
    let doc = load_document(&dir).unwrap();
    validate_document(&doc, &dir, Some(&mut missing)).unwrap();
    assert_eq!(missing, ["old.png"]);
    assert!(write_project(&dir, &doc, None).is_err());
    assert!(read_document(&dir).is_err());
    assert!(export(t.path(), &id, t.path()).is_err());
    p["layers"][0]["asset"] = json!("../outside.png");
    assert!(validate_document(&p, &dir, Some(&mut missing)).is_err());
    // A damaged regular file can be repaired but still blocks publication.
    fs::write(dir.join("assets/old.png"), b"").unwrap();
    missing.clear();
    validate_document(&doc, &dir, Some(&mut missing)).unwrap();
    assert_eq!(missing, ["old.png"]);
    assert!(write_project(&dir, &doc, None).is_err());
    assert!(export(t.path(), &id, t.path()).is_err());
    fs::remove_file(dir.join("assets/old.png")).unwrap();
    fs::create_dir(dir.join("assets/old.png")).unwrap();
    assert!(validate_document(&doc, &dir, Some(&mut missing)).is_err());
    let mut fixed = doc;
    fs::write(dir.join("assets/new.png"), b"replacement").unwrap();
    for l in fixed["layers"].as_array_mut().unwrap() {
        l["asset"] = json!("new.png");
    }
    write_project(&dir, &fixed, None).unwrap();
    assert_eq!(read_document(&dir).unwrap(), fixed);
}
