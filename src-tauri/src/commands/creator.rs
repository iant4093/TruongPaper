//! Creator projects are regular local web wallpapers. The Studio only opens data and media.
//! Never run a third-party player's HTML or scripts in a privileged webview.
mod convert;
#[cfg(test)]
mod tests;

use super::{library, monitor};
use crate::db;
use crate::host::WebviewKind;
use crate::models::WallpaperItem;
use crate::state::AppState;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};
use truongpaper_steam::local_import::MAX_IMPORT_BYTES;
use truongpaper_steam::local_sync::{read_item_dir, DiscoveredWorkshopWallpaper};

const PLAYER: &str = include_str!("../../../src/creator/runtime.js");
const MAX_DOCUMENT: usize = 5 * 1024 * 1024;
const MAX_LAYERS: usize = 100;
const PREFIX: &str = "local:creator-";
const IMAGES: &[&str] = &["jpg", "jpeg", "png", "webp", "gif"];
const VIDEOS: &[&str] = &["mp4", "webm", "mov", "mkv"];

async fn work<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, String> {
    let guard = library::ImportRunning::start();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        f().map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn token() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn managed(id: &str) -> bool {
    id.strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn directory(root: &Path, id: &str, create: bool) -> Result<PathBuf> {
    ensure!(managed(id), "Only local Creator projects can be edited.");
    let dir = root.join(&id["local:".len()..]);
    if create {
        fs::create_dir_all(root)?;
        if !dir.exists() {
            fs::create_dir(&dir)?;
        }
    }
    ensure!(
        library::is_direct_child(&dir, root) && !dir.symlink_metadata()?.file_type().is_symlink(),
        "Project directory is unavailable."
    );
    let media = dir.join("assets");
    if create && !media.exists() {
        fs::create_dir(&media)?;
    }
    if media.exists() {
        ensure!(
            library::is_direct_child(&media, &dir)
                && !media.symlink_metadata()?.file_type().is_symlink(),
            "Invalid media folder."
        );
    }
    Ok(dir)
}

fn check_file(path: &Path, parent: &Path, limit: u64) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && library::is_strictly_within(path, parent),
        "File outside project."
    );
    ensure!(
        meta.len() > 0 && meta.len() <= limit,
        "File is empty or too large."
    );
    Ok(meta.len())
}

fn read_document(dir: &Path) -> Result<Value> {
    let project = load_document(dir)?;
    validate(&project, dir)?;
    Ok(project)
}

fn load_document(dir: &Path) -> Result<Value> {
    let path = dir.join("creator.json");
    check_file(&path, dir, MAX_DOCUMENT as u64)?;
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn safe_asset(path: &str, video: bool) -> bool {
    path.split_once('.').is_some_and(|(id, ext)| {
        let types = if video { VIDEOS } else { IMAGES };
        types.contains(&ext)
            && (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// Check the portable document independently from the editor. Only allow project-relative
/// generated media names, including for copies of imported folders.
fn validate(project: &Value, dir: &Path) -> Result<HashSet<String>> {
    validate_document(project, dir, None)
}

// Only a managed editing session can open with absent files. Saving, copying,
// granting access and exporting still require each referenced file to pass validation.
fn validate_document(
    project: &Value,
    dir: &Path,
    mut missing: Option<&mut Vec<String>>,
) -> Result<HashSet<String>> {
    ensure!(
        project["version"] == 1,
        "Unsupported Creator project version."
    );
    let layers = project["layers"].as_array().context("Missing layers")?;
    ensure!(
        layers.len() <= MAX_LAYERS,
        "Creator supports up to {MAX_LAYERS} layers."
    );
    ensure!(
        project["title"].as_str().is_some_and(|t| t.len() <= 512),
        "Invalid project title."
    );
    for key in ["width", "height"] {
        ensure!(
            project[key]
                .as_u64()
                .is_some_and(|v| (64..=8192).contains(&v)),
            "Invalid canvas size."
        );
    }
    ensure!(
        project["duration"]
            .as_u64()
            .is_some_and(|n| (1000..=600_000).contains(&n))
            && matches!(project["fps"].as_u64(), Some(15 | 24 | 30 | 60)),
        "Invalid timeline."
    );
    let mut assets = HashSet::new();
    let mut ids = HashSet::new();
    let mut total = 0;
    for layer in layers {
        let id = layer["id"].as_str().context("Missing layer ID")?;
        ensure!(
            !id.is_empty()
                && id.len() <= 32
                && id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                && ids.insert(id),
            "Invalid or duplicate layer ID."
        );
        let kind = layer["kind"].as_str().unwrap_or_default();
        match kind {
            "video" | "image" => {
                let file = layer["asset"].as_str().context("Missing media name")?;
                ensure!(safe_asset(file, kind == "video"), "Invalid media name.");
                if assets.insert(file.to_owned()) {
                    let path = dir.join("assets").join(file);
                    match check_file(&path, dir, MAX_IMPORT_BYTES) {
                        Ok(len) => total += len,
                        Err(e)
                            if missing.is_some()
                                && e.downcast_ref::<std::io::Error>().is_some_and(|err| {
                                    err.kind() == std::io::ErrorKind::NotFound
                                }) =>
                        {
                            if let Some(files) = missing.as_mut() {
                                files.push(file.to_owned());
                            }
                        }
                        Err(e) => return Err(e.context(format!("Cannot read {file}"))),
                    }
                    ensure!(total <= MAX_IMPORT_BYTES, "Project media exceeds 4 GB.");
                }
            }
            "shape" | "particles" | "text" => {
                ensure!(layer.get("asset").is_none(), "Unexpected media.")
            }
            _ => bail!("Unknown layer type."),
        }
        ensure!(
            layer["keys"].as_array().is_some_and(|a| a.len() <= 200)
                && layer["controls"].is_array(),
            "Invalid layer settings."
        );
        ensure!(
            layer["name"].is_string()
                && layer["text"].is_string()
                && layer["font"].is_string()
                && layer["color"].is_string(),
            "Invalid layer values."
        );
    }
    Ok(assets)
}

fn manifest(project: &Value) -> Value {
    let mut properties = Map::new();
    let mut audio = false;
    for l in project["layers"].as_array().into_iter().flatten() {
        audio |= l["audio"].as_f64().is_some_and(|n| n > 0.);
        let id = l["id"].as_str().unwrap_or_default();
        let name = l["name"].as_str().unwrap_or_default();
        for control in l["controls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let mut prop = match control {
                "visible" => json!({"type":"bool","value":l["hidden"]!=true}),
                "text" => json!({"type":"textinput","value":l["text"]}),
                "color" => {
                    let hex = l["color"].as_str().unwrap_or_default();
                    let Ok(rgb) = u32::from_str_radix(hex.trim_start_matches('#'), 16) else {
                        continue;
                    };
                    let color = [16, 8, 0]
                        .map(|s| format!("{:.5}", ((rgb >> s) & 255) as f32 / 255.))
                        .join(" ");
                    json!({"type":"color","value":color})
                }
                "opacity" => json!({"type":"slider","value":100,"min":0,"max":100,"step":1}),
                _ => continue,
            };
            prop["text"] = json!(format!("{name} · {control}"));
            prop["order"] = json!(properties.len());
            properties.insert(format!("tp_{id}_{control}"), prop);
        }
    }
    json!({"title":project["title"],"type":"web","file":"index.html","preview":"preview.jpg",
        "truongpaper":{"version":1,"revision":token()},
        "general":{"supportsaudioprocessing":audio,"properties":properties}})
}

fn html(document: &str) -> String {
    // The payload is data, including when a text layer contains HTML or a script end tag.
    let data = document.replace('<', r"\u003c");
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>html,body,canvas{{margin:0;width:100%;height:100%;overflow:hidden;display:block;background:#000}}</style></head><body>
<canvas></canvas><script type="application/json" id="project">{data}</script>
<script type="module">
{PLAYER}
installPlayer(document.querySelector('canvas'), JSON.parse(document.getElementById('project').textContent));
</script></body></html>"#
    )
}

// A portable index.html carries the player from the last save. Start managed
// desktops with the installed player so live edits use the same tracks and
// easing as Studio, even before an older project has been saved again.
pub(crate) fn desktop_page(id: &str, dir: &Path) -> Option<String> {
    if !managed(id) {
        return None;
    }
    let project = load_document(dir).ok()?;
    validate_document(&project, dir, Some(&mut Vec::new())).ok()?;
    Some(html(&project.to_string()))
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("No project folder")?)?;
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.persist(path)?;
    Ok(())
}

fn write_project(dir: &Path, project: &Value, preview: Option<&[u8]>) -> Result<()> {
    let data = serde_json::to_string(project)?;
    ensure!(data.len() <= MAX_DOCUMENT, "Project data is too large.");
    validate(project, dir)?;
    if let Some(bytes) = preview {
        ensure!(
            bytes.len() <= 1024 * 1024 && bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "Invalid preview."
        );
        replace(&dir.join("preview.jpg"), bytes)?;
    }
    replace(&dir.join("index.html"), html(&data).as_bytes())?;
    replace(&dir.join("creator.json"), data.as_bytes())?;
    replace(
        &dir.join("project.json"),
        &serde_json::to_vec_pretty(&manifest(project))?,
    )?;
    Ok(())
}

fn save(
    root: &Path,
    id: &str,
    project: &Value,
    preview: Option<&[u8]>,
) -> Result<DiscoveredWorkshopWallpaper> {
    let dir = directory(root, id, true)?;
    write_project(&dir, project, preview)?;
    let mut item =
        read_item_dir(&dir, &id["local:".len()..]).context("Cannot read saved wallpaper")?;
    item.wallpaper_id = id.to_owned();
    Ok(item)
}

#[tauri::command]
pub async fn creator_save(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
    project: Value,
    preview: Option<Vec<u8>>,
) -> Result<WallpaperItem, String> {
    let root = library::local_dir(&state);
    let (found, project) = work(move || {
        let found = save(&root, &wallpaper_id, &project, preview.as_deref())?;
        Ok((found, project))
    })
    .await?;
    let row = {
        let conn = state.db.lock();
        library::upsert_local(&conn, &found)?;
        db::get_wallpaper(&conn, &found.wallpaper_id)?
    };
    state.library.invalidate(Path::new(&found.install_dir));
    let item = row
        .and_then(|r| state.library.item(&r, library::default_fit(&state)))
        .ok_or("Cannot load saved project")?;
    library::allow_previews(&app, &state, std::slice::from_ref(&item));
    if !state.host.monitors_showing(&item.wallpaper_id).is_empty() {
        state
            .host
            .update_audio_demand(&item.wallpaper_id, item.audio_reactive);
        let props = monitor::effective_user_properties(&item.project_json, &item.user_properties);
        crate::wallpaper_webview::eval_for_wallpaper(
            &item.wallpaper_id,
            WebviewKind::Web,
            &format!(
                "window.__truongpaper_creator_update?.({project},{});",
                Value::Object(props)
            ),
        );
    }
    Ok(item)
}

fn add_file(source: &Path, dir: &Path) -> Result<String> {
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ensure!(
        IMAGES.contains(&ext.as_str()) || VIDEOS.contains(&ext.as_str()),
        "Choose an image or video."
    );
    let meta = source.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0 && meta.len() <= MAX_IMPORT_BYTES,
        "Media must be a non-empty file under 4 GB."
    );
    let name = format!("{}.{ext}", token());
    let mut file = tempfile::NamedTempFile::new_in(dir.join("assets"))?;
    std::io::copy(&mut fs::File::open(source)?, &mut file)?;
    file.persist_noclobber(dir.join("assets").join(&name))?;
    Ok(name)
}

#[tauri::command]
pub async fn creator_add_asset(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
    path: PathBuf,
) -> Result<String, String> {
    let root = library::local_dir(&state);
    work(move || {
        let dir = directory(&root, &wallpaper_id, true)?;
        let name = add_file(&path, &dir)?;
        app.asset_protocol_scope()
            .allow_file(dir.join("assets").join(&name))?;
        Ok(name)
    })
    .await
}

// Undo can bring back a deleted layer until the user leaves the editor. Only
// consider the session's own media names and recheck the committed document.
fn release_media(root: &Path, id: &str, candidates: &[String]) -> Result<()> {
    let dir = directory(root, id, false)?;
    // A newly imported copy can be discarded before its very first save.
    // If a save exists, fail closed on unreadable data, but allow missing
    // originals so discarding a partial relink can still release its copies.
    let used = if !dir.join("creator.json").try_exists()?
        && !dir.join("project.json").try_exists()?
        && !dir.join("index.html").try_exists()?
    {
        HashSet::new()
    } else {
        validate_document(&load_document(&dir)?, &dir, Some(&mut Vec::new()))?
    };
    for name in candidates {
        if used.contains(name.as_str()) || !(safe_asset(name, false) || safe_asset(name, true)) {
            continue;
        }
        let path = dir.join("assets").join(name);
        match fs::remove_file(path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn creator_release_media(
    state: State<'_, AppState>,
    wallpaper_id: String,
    candidates: Vec<String>,
) -> Result<(), String> {
    let root = library::local_dir(&state);
    work(move || release_media(&root, &wallpaper_id, &candidates)).await
}

fn copy_media(project: &Value, source: &Path, dest: &Path) -> Result<()> {
    let media = validate(project, source)?;
    fs::create_dir_all(dest.join("assets"))?;
    for asset in media {
        fs::copy(
            source.join("assets").join(&asset),
            dest.join("assets").join(asset),
        )?;
    }
    Ok(())
}

fn export(root: &Path, id: &str, parent: &Path) -> Result<PathBuf> {
    let source = directory(root, id, false)?;
    ensure!(
        parent.is_dir() && !parent.canonicalize()?.starts_with(root.canonicalize()?),
        "Choose a folder outside the local library."
    );
    let project = read_document(&source)?;
    let title = project["title"].as_str().unwrap_or_default();
    let clean: String = title
        .chars()
        .filter(|c| c.is_alphanumeric() || " -_".contains(*c))
        .take(64)
        .collect();
    let title = clean.trim();
    let stem = if title.is_empty() {
        "TruongPaper - Untitled".to_owned()
    } else {
        format!("TruongPaper - {title}")
    };
    // A new folder only. Never replace an existing export, even on a name collision.
    let mut dest = parent.join(&stem);
    for n in 2.. {
        match fs::create_dir(&dest) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                dest = parent.join(format!("{stem} ({n})"))
            }
            Err(e) => return Err(e.into()),
        }
    }
    let result = (|| -> Result<()> {
        copy_media(&project, &source, &dest)?;
        let thumb = source.join("preview.jpg");
        let bytes = if thumb.exists() {
            check_file(&thumb, &source, 1024 * 1024)?;
            Some(fs::read(thumb)?)
        } else {
            None
        };
        write_project(&dest, &project, bytes.as_deref())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&dest);
        return Err(error);
    }
    Ok(dest)
}

#[tauri::command]
pub async fn creator_export(
    state: State<'_, AppState>,
    wallpaper_id: String,
    path: PathBuf,
) -> Result<PathBuf, String> {
    let root = library::local_dir(&state);
    work(move || export(&root, &wallpaper_id, &path)).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    editable: usize,
    notes: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Opened {
    wallpaper_id: String,
    install_dir: PathBuf,
    project: Value,
    report: Report,
    missing: Vec<String>,
}

fn source(state: &AppState, id: &str) -> Result<WallpaperItem, String> {
    let row = db::get_wallpaper(&state.db.lock(), id)?;
    row.and_then(|r| state.library.item(&r, library::default_fit(state)))
        .ok_or_else(|| "This wallpaper is no longer available.".to_owned())
}

#[tauri::command]
pub async fn creator_report(
    state: State<'_, AppState>,
    wallpaper_id: String,
) -> Result<Report, String> {
    let item = source(&state, &wallpaper_id)?;
    let core = state.core_assets_root().join("assets");
    work(move || convert::read(&item, core, None).map(|(_, report)| report)).await
}

// The managed app data directory is distinct from Tauri's app-id folder. Grant
// Studio just the media this document uses, including when reopening after a restart.
fn grant_media(app: &AppHandle, dir: &Path, doc: &Value, missing: &[String]) -> Result<()> {
    let scope = app.asset_protocol_scope();
    for layer in doc["layers"].as_array().into_iter().flatten() {
        if let Some(file) = layer["asset"].as_str() {
            if missing.iter().any(|name| name == file) {
                continue;
            }
            ensure!(
                safe_asset(file, layer["kind"] == "video"),
                "Invalid media name."
            );
            let path = dir.join("assets").join(file);
            check_file(&path, dir, MAX_IMPORT_BYTES)?;
            scope.allow_file(path)?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn creator_open(
    app: AppHandle,
    state: State<'_, AppState>,
    wallpaper_id: String,
    copy: bool,
    draft: Option<Value>,
) -> Result<Opened, String> {
    let root = library::local_dir(&state);
    if !copy && managed(&wallpaper_id) {
        return work(move || {
            let dir = directory(&root, &wallpaper_id, draft.is_some())?;
            let project = match draft {
                Some(value) => {
                    ensure!(
                        serde_json::to_vec(&value)?.len() <= MAX_DOCUMENT,
                        "Project data is too large."
                    );
                    value
                }
                None => load_document(&dir)?,
            };
            let mut missing = vec![];
            validate_document(&project, &dir, Some(&mut missing))?;
            grant_media(&app, &dir, &project, &missing)?;
            let editable = project["layers"].as_array().map_or(0, Vec::len);
            Ok(Opened {
                wallpaper_id,
                missing,
                install_dir: dir,
                project,
                report: Report {
                    editable,
                    notes: vec![],
                },
            })
        })
        .await;
    }
    let item = source(&state, &wallpaper_id)?;
    let core = state.core_assets_root().join("assets");
    work(move || {
        fs::create_dir_all(&root)?;
        let stage = tempfile::Builder::new()
            .prefix(".import-")
            .tempdir_in(&root)?;
        let dir = stage.path().join("item");
        fs::create_dir_all(dir.join("assets"))?;
        let (project, report) = convert::read(&item, core, Some(&dir))?;
        ensure!(
            report.editable > 0 || item.project_json["truongpaper"]["version"] == 1,
            "No editable layers in this wallpaper."
        );
        let key = token();
        let install_dir = root.join(format!("creator-{key}"));
        fs::rename(dir, &install_dir)?;
        grant_media(&app, &install_dir, &project, &[])?;
        Ok(Opened {
            wallpaper_id: format!("{PREFIX}{key}"),
            install_dir,
            project,
            report,
            missing: vec![],
        })
    })
    .await
}
