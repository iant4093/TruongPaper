//! Only the hosted desktop example loads these fixtures. Local files stand
//! in for the download provider while Studio and the player run normally.
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Listener, Manager};
use truongpaper_lib::{
    commands::library, db, home, models::WallpaperSource, AppState, DB_FILE_NAME,
};

const ID: &str = "987650123";

fn workshop() -> PathBuf {
    home().data().join("wallpapers/workshop").join(ID)
}

fn web(title: &str) {
    let dir = workshop();
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("project.json"),
        json!({
            "title":title,"type":"web","file":"index.html",
            "general":{"properties":{
                "text":{"type":"text","text":"Caption"},
                "speed":{"type":"slider","text":"Speed","value":1}
            }}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("index.html"),
        r#"<!doctype html><html><head><meta charset="utf-8"></head>
<body style="background:#164e63;color:white"><p id="message"></p><script>
const deliverVolume = window.__truongpaper_set_volume;
window.__truongpaper_set_volume = (volume) => {
  window.receivedVolume = volume;
  deliverVolume(volume);
};
window.wallpaperPropertyListener = {
  applyUserProperties(props) {
    if (props.text) document.querySelector('#message').textContent = props.text.value ?? '';
    if (props.speed) window.speedValue = props.speed.value;
  }
};
</script></body></html>"#,
    )
    .unwrap();
}

pub fn files(root: &Path) -> Value {
    json!({
        "video":root.join("Good clip"),
        "program":root.join("Broken program"),
        "backup":root.join("source.json"),
        "interim":root.join("waiting.json"),
        "windows":cfg!(windows),
        "id":ID
    })
}

pub fn prepare(root: &Path) {
    super::photography::prepare();
    let video = root.join("Good clip");
    fs::create_dir_all(&video).unwrap();
    fs::copy(
        "../tests/fixtures/creator-colors.mp4",
        video.join("good.mp4"),
    )
    .unwrap();
    fs::write(
        video.join("project.json"),
        r#"{"type":"Video","file":"good.mp4","title":"Original clip"}"#,
    )
    .unwrap();
    if cfg!(windows) {
        let broken = root.join("Broken program");
        fs::create_dir_all(&broken).unwrap();
        // Invalid image, so CreateProcess fails before a program can run.
        fs::write(broken.join("broken.exe"), b"not a program").unwrap();
        fs::write(
            broken.join("project.json"),
            r#"{"type":"Application","file":"broken.exe","title":"Broken program"}"#,
        )
        .unwrap();
    }
    // Simulate a project accepted by a previous version.
    let data = home().data();
    let local = data.join("wallpapers/local");
    if cfg!(target_os = "macos") {
        // A library copied from Windows can still contain a program wallpaper.
        let program = local.join("windows-program");
        fs::create_dir_all(&program).unwrap();
        fs::write(program.join("old.exe"), b"inert fixture").unwrap();
        fs::write(
            program.join("project.json"),
            r#"{"type":"Application","file":"old.exe","title":"Windows fixture"}"#,
        )
        .unwrap();
    }
    let old = local.join("old-preset");
    fs::create_dir_all(&old).unwrap();
    fs::write(
        old.join("project.json"),
        r#"{"type":"Preset","title":"Legacy preset"}"#,
    )
    .unwrap();
    let conn = truongpaper_core::open_and_initialize_db(&data.join(DB_FILE_NAME)).unwrap();
    for item in truongpaper_steam::local_import::scan_local_root(&local) {
        library::upsert_local(&conn, &item).unwrap();
    }
    web("Workshop example");
}

// Exercise a real player error while there are no Studio listeners. Use the same
// tray entry point as an ordinary reopen, then let the UI driver perform Retry.
pub fn open_after_background_failure(app: &AppHandle, root: &Path) {
    use truongpaper_lib::commands::monitor;
    assert!(
        app.get_webview_window("main").is_none(),
        "Login unexpectedly opened Studio"
    );
    let id = monitor::live_monitors(app)[0].id.clone();
    let state = app.state::<AppState>();
    tauri::async_runtime::block_on(async {
        let item = library::library_import_local(
            app.state(),
            root.join("Good clip").to_str().unwrap().to_owned(),
        )
        .await
        .unwrap();
        db::save_playlist(
            &state.db.lock(),
            serde_json::from_value(json!({
                "name": "Offline rotation",
                "items": [
                    {"kind": "workshop", "wallpaperId": "workshop:111"},
                    {"kind": "workshop", "wallpaperId": item.wallpaper_id},
                    {"kind": "workshop", "wallpaperId": "workshop:222"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        monitor::monitor_apply_wallpaper(
            app.clone(),
            app.state(),
            app.state(),
            id.clone(),
            WallpaperSource::Workshop {
                wallpaper_id: item.wallpaper_id,
            },
            None,
        )
        .await
        .unwrap();
    });
    observe(app, CLIP_PLAYING);
    break_player(app);
    let until = Instant::now() + Duration::from_secs(15);
    while state
        .host
        .monitor(&id)
        .is_none_or(|rt| rt.load_error.is_none())
    {
        assert!(Instant::now() < until, "No background failure recorded");
        thread::sleep(Duration::from_millis(50));
    }
    assert!(app.get_webview_window("main").is_none());
    truongpaper_lib::studio::request_open(app);
}

const CLIP_PLAYING: &str = "!window.brokenClip && document.querySelector('#fg-video')?.readyState >= 2 && document.querySelector('#fg-video').videoWidth > 0";

fn break_player(app: &AppHandle) {
    // Only break the running player. Retry must load the original URL in a fresh document.
    active_player(app).eval("window.brokenClip = true; const video = document.querySelector('#fg-video'); video.src = './absent-video.mp4'; video.load();").unwrap();
}

fn active_player(app: &AppHandle) -> tauri::WebviewWindow {
    app.state::<AppState>()
        .host
        .monitors_snapshot()
        .into_iter()
        .find_map(|(_, rt)| match rt.active {
            truongpaper_lib::host::ActiveRuntime::Webview { label, .. } => {
                app.get_webview_window(&label)
            }
            _ => None,
        })
        .expect("no active desktop webview")
}

fn observe(app: &AppHandle, predicate: &str) {
    let until = Instant::now() + Duration::from_secs(15);
    let probe = format!("({predicate}) ? 1 : 0");
    while Instant::now() < until {
        for (label, window) in app.webview_windows() {
            if !label.starts_with("wallpaper-") {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            if window
                .eval_with_callback(&probe, move |result| {
                    let _ = tx.send(result);
                })
                .is_ok()
                && rx
                    .recv_timeout(Duration::from_millis(800))
                    .is_ok_and(|v| v.trim_matches('"') == "1")
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    panic!("Desktop did not satisfy {predicate}");
}

/// Inject only the OS power decision. The wallpaper, renderer, cache, window
/// bridge and persisted display selection are the app's normal implementations.
fn battery_cycle(app: &AppHandle) {
    use truongpaper_platform::MonitorPlaybackPolicy;
    let state = app.state::<AppState>();
    let player = active_player(app);
    let (id, before) = state
        .host
        .monitors_snapshot()
        .into_iter()
        .find(|(_, rt)| {
            matches!(&rt.active, truongpaper_lib::host::ActiveRuntime::Webview { label, .. }
            if label == player.label())
        })
        .unwrap();
    let source = db::monitor_sources(&state.db.lock()).unwrap();
    let available = home().data().join("wallpapers/photos/peak-a.jpg");
    assert!(available.is_file());
    state.host.set_battery_photo(Some(available));
    let until = Instant::now() + Duration::from_secs(14);
    let mut presented = false;
    loop {
        let current = state.host.monitor(&id).unwrap();
        assert_eq!(current.generation, before.generation);
        if current.policy != MonitorPlaybackPolicy::PausedBattery {
            // The real host still polls the VM's power source in the background.
            state
                .host
                .set_policy(&id, MonitorPlaybackPolicy::PausedBattery);
        } else if state.host.battery_photo_visible(&id, &current) {
            presented = true;
            if !player.is_visible().unwrap() {
                break;
            }
        }
        assert!(
            Instant::now() < until,
            "Battery handoff failed (photo presented: {presented}, player visible: {:?}, policy: {:?})",
            player.is_visible(),
            current.policy,
        );
        thread::sleep(Duration::from_millis(80));
    }
    state.host.set_battery_photo(None);
    state.host.set_policy(&id, before.policy);
    let until = Instant::now() + Duration::from_secs(5);
    while !player.is_visible().unwrap() {
        assert!(
            Instant::now() < until,
            "video stayed hidden after leaving battery mode"
        );
        thread::sleep(Duration::from_millis(80));
    }
    assert_eq!(
        state.host.monitor(&id).unwrap().generation,
        before.generation
    );
    assert_eq!(db::monitor_sources(&state.db.lock()).unwrap(), source);
}

fn cycle_studio(app: &AppHandle) {
    let main = app.get_webview_window("main").unwrap();
    for _ in 0..3 {
        main.close().unwrap();
        for visible in [false, true] {
            if visible {
                truongpaper_lib::studio::request_open(app);
            }
            let until = Instant::now() + Duration::from_secs(4);
            while main.is_visible().unwrap() != visible {
                assert!(Instant::now() < until, "Studio failed to change visibility");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub fn step(app: &AppHandle, root: &Path, step: &str) {
    match step {
        "library-hold-copy" => {
            // Hold only this video's final install. The real import must stay active
            // while Studio opens a different item's details and attempts to update.
            let id = app
                .state::<AppState>()
                .host
                .monitors_snapshot()
                .into_iter()
                .find_map(|(_, rt)| rt.wallpaper_id)
                .unwrap();
            let _hold = tauri::async_runtime::block_on(library::lock_wallpaper_changes(&id));
            let (tx, rx) = mpsc::channel();
            app.once("finish-import", move |_| {
                let _ = tx.send(());
            });
            let window = app.get_webview_window("main").unwrap();
            window
                .eval("window.__fixtureStep = 'library-hold-copy'")
                .unwrap();
            let until = Instant::now() + Duration::from_secs(12);
            while !library::imports_running() {
                assert!(Instant::now() < until, "No active import");
                thread::sleep(Duration::from_millis(20));
            }
            window.eval("window.__copyActive = true").unwrap();
            rx.recv_timeout(Duration::from_secs(18))
                .expect("Copy not released by Studio");
            return;
        }
        "library-break-video" => {
            fs::write(root.join("Good clip/project.json"), r#"{"type":"video"}"#).unwrap()
        }
        "library-bad-type" => fs::write(
            root.join("Good clip/project.json"),
            r#"{"type":"Preset","file":"good.mp4"}"#,
        )
        .unwrap(),
        "library-clip" => observe(app, CLIP_PLAYING),
        "library-break-player" => break_player(app),
        "library-reload" => {
            let visible = r#"window.speedValue === 3 &&
                document.querySelector('#message')?.textContent === 'Before reset' &&
                document.documentElement.style.transform.includes('scale(1.5)') &&
                Number(getComputedStyle(document.documentElement).opacity) > 0.95 &&
                Math.abs(window.receivedVolume - 0.4) < 0.01"#;
            observe(app, visible);
            active_player(app)
                .eval("window.oldDocument = true; location.reload();")
                .unwrap();
            observe(app, &format!("!window.oldDocument && {visible}"));
        }
        "library-edited" => observe(
            app,
            "document.querySelector('#message')?.textContent === 'Before reset'",
        ),
        "library-reset" => observe(
            app,
            "window.speedValue === 3 && document.querySelector('#message')?.textContent === ''",
        ),
        "library-battery" => battery_cycle(app),
        "library-cycle" => cycle_studio(app),
        "library-missing" => fs::rename(workshop(), root.join("Offline")).unwrap(),
        "library-rename" => {
            fs::rename(root.join("Offline"), workshop()).unwrap();
            web("Returned wallpaper");
        }
        "library-reinstall" => {
            assert!(!workshop().exists());
            web("Restored wallpaper");
        }
        "library-waiting" => {
            let original: Value =
                serde_json::from_slice(&fs::read(root.join("source.json")).unwrap()).unwrap();
            let backup: Value =
                serde_json::from_slice(&fs::read(root.join("waiting.json")).unwrap()).unwrap();
            let id = format!("workshop:{ID}");
            let expected = json!({"kind":"workshop","wallpaperId":id});
            // Compare the exported file itself. Reinstalling in this process can
            // otherwise succeed using only the separate pending rows in SQLite.
            assert!(original["monitorSources"]
                .as_object()
                .unwrap()
                .values()
                .any(|v| v == &expected));
            assert_eq!(backup["monitorSources"], original["monitorSources"]);
            assert!(backup["favorites"].as_array().unwrap().contains(&json!(id)));
            let entry = backup["libraryIndex"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["wallpaperId"] == id)
                .expect("missing pending item");
            assert_eq!(entry["workshopId"], ID);
            assert_eq!(entry["title"], "Returned wallpaper");
            for key in [
                "wallpaperProperties",
                "wallpaperAdjustments",
                "wallpaperPresets",
            ] {
                assert_eq!(
                    backup[key][&id], original[key][&id],
                    "re-export changed {key}"
                );
            }
            assert_eq!(backup["wallpaperProperties"][&id]["speed"], 3);
            assert_eq!(backup["wallpaperAdjustments"][&id]["zoom"], 1.5);
            assert_eq!(backup["wallpaperPresets"][&id][0]["name"], "Initial");
        }
        "library-stopped" => {
            let state = app.state::<AppState>();
            let saved = db::monitor_sources(&state.db.lock()).unwrap();
            let until = Instant::now() + Duration::from_secs(12);
            loop {
                if state.host.monitors_snapshot().iter().any(|(id, rt)| {
                    saved.get(id) == Some(&WallpaperSource::None)
                        && rt.source == WallpaperSource::None
                        && truongpaper_lib::desktop_host::shows_system_wallpaper(Some(rt))
                }) {
                    break;
                }
                assert!(
                    Instant::now() < until,
                    "missing system desktop after stop: {saved:?}"
                );
                thread::sleep(Duration::from_millis(80));
            }
        }
        _ => panic!("Unknown Library step {step}"),
    }
    app.get_webview_window("main")
        .unwrap()
        .eval(format!("window.__fixtureStep='{step}'"))
        .unwrap();
}
