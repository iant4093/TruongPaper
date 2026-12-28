//! CI-only driver. Run the production Studio UI, data model, IPC and renderer on
//! WebView2 and WKWebView. No driver code or switches are included in installers.
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Listener, Manager};
use truongpaper_lib::{error_log, home};

#[path = "support/library.rs"]
mod library;
#[path = "support/photography.rs"]
mod photography;

struct Fixtures {
    root: PathBuf,
    imported_export: AtomicBool,
    bad_video: AtomicBool,
}

// Only replace the OS file chooser. The returned paths go through the normal
// import, validation, library, media scope, export and playback code.
#[tauri::command]
fn open(options: Value, fixtures: tauri::State<'_, Fixtures>) -> Value {
    let root = &fixtures.root;
    if options["title"] == "Choose a Wallpaper Engine item folder" {
        return json!(root.join("Good clip"));
    }
    if options["title"] == "Restore from backup" {
        return json!(root.join("source.json"));
    }
    if options["directory"] == true {
        return if options["title"]
            .as_str()
            .unwrap_or_default()
            .contains("containing")
        {
            if fixtures.imported_export.swap(true, Ordering::Relaxed) {
                json!(root.join("Scene"))
            } else {
                json!(root.join("Exports/TruongPaper - Recovered paint"))
            }
        } else {
            json!(root.join("Exports"))
        };
    }
    let path = if options["title"] == "Choose video"
        && fixtures.bad_video.swap(false, Ordering::Relaxed)
    {
        root.join("Unreadable.mp4")
    } else if options["title"] == "Choose video" {
        root.join("Motion.mp4")
    } else if options["multiple"] == false {
        root.join("Replacement.png")
    } else {
        root.join("Blue field.png")
    };
    if options["multiple"] == true {
        json!([path])
    } else {
        json!(path)
    }
}

fn prepare(root: &Path) {
    fs::create_dir_all(root.join("Exports")).unwrap();
    fs::write(root.join("Unreadable.mp4"), b"incomplete video").unwrap();
    fs::create_dir_all(root.join("Scene")).unwrap();
    fs::copy(
        "../tests/fixtures/creator-colors.mp4",
        root.join("Motion.mp4"),
    )
    .unwrap();
    for (name, rgb) in [
        ("Blue field.png", [14, 108, 195]),
        ("Replacement.png", [205, 48, 57]),
    ] {
        image::RgbImage::from_pixel(64, 36, image::Rgb(rgb))
            .save(root.join(name))
            .unwrap();
    }
    // A poorly compressible image exercises the large-file import and decode paths.
    let mut seed = 31u32;
    let pixels = image::RgbImage::from_fn(2560, 1440, |_, _| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        image::Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8])
    });
    pixels.save(root.join("Large.png")).unwrap();
    let bytes = fs::metadata(root.join("Large.png")).unwrap().len();
    println!("Creator E2E media fixture {bytes} bytes");
    assert!(bytes > 8_000_000);
    let scene = root.join("Scene");
    fs::write(
        scene.join("project.json"),
        json!({"title":"CI Twilight","type":"scene","file":"scene.json"}).to_string(),
    )
    .unwrap();
    fs::write(scene.join("scene.json"), json!({"general":{"orthogonalprojection":{"width":1280,"height":720}},"objects":[
        {"id":1,"name":"Greeting","origin":"640 360 0","size":"700 150","text":"Twilight","pointsize":48,"color":"1 1 1"},
        {"id":2,"name":"Unlit solid","origin":"300 300 0","size":"100 100","image":"models/util/solidlayer.json","color":"1 1 1","brightness":0}
    ]}).to_string()).unwrap();
}

fn saved_fixture(title: &str) -> (PathBuf, Value) {
    let local = home().data().join("wallpapers/local");
    for entry in fs::read_dir(&local).unwrap().flatten() {
        let dir = entry.path();
        let Ok(data) = fs::read(dir.join("creator.json")) else {
            continue;
        };
        let doc: Value = serde_json::from_slice(&data).unwrap();
        if doc["title"] == title {
            return (dir, doc);
        }
    }
    panic!("Missing saved fixture: {title}");
}

fn remove_fixture() {
    let (dir, doc) = saved_fixture("Recovery fixture");
    let file = doc["layers"][0]["asset"].as_str().unwrap();
    let asset = dir.join("assets").join(file);
    assert_eq!(
        asset.canonicalize().unwrap().parent(),
        Some(dir.join("assets").canonicalize().unwrap().as_path())
    );
    fs::rename(asset, dir.parent().unwrap().join("moved-by-test.png")).unwrap();
}

fn fixture_step(app: &AppHandle, step: &str) {
    if step.starts_with("photo-") {
        photography::check(app, step);
    } else if step == "creator-bad-video" {
        app.state::<Fixtures>()
            .bad_video
            .store(true, Ordering::Relaxed);
    } else if let Some(rgb) = step.strip_prefix("creator-copy-pixel-") {
        let (dir, _) = saved_fixture("Live sample copy");
        let img = image::open(dir.join("preview.jpg")).unwrap().to_rgb8();
        let pixel = img.get_pixel(img.width() / 2, img.height() / 2);
        let expected = rgb.split(',').map(|v| v.parse::<u8>().unwrap());
        assert!(
            pixel
                .0
                .iter()
                .zip(expected)
                .all(|(v, target)| v.abs_diff(target) < 15),
            "Expected first video frame {rgb}, got {pixel:?}"
        );
    } else if step == "creator-video-kept" {
        let (dir, doc) = saved_fixture("Animation lab");
        let videos: Vec<_> = fs::read_dir(dir.join("assets"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "mp4"))
            .collect();
        assert_eq!(videos.len(), 1, "failed replacement left a copy on disk");
        let layer = doc["layers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["kind"] == "video")
            .unwrap();
        assert_eq!(
            dir.join("assets").join(layer["asset"].as_str().unwrap()),
            videos[0]
        );
        assert_eq!(
            fs::read(&videos[0]).unwrap(),
            fs::read(app.state::<Fixtures>().root.join("Motion.mp4")).unwrap()
        );
    } else if step == "creator-copy-cleaned" {
        let local = home().data().join("wallpapers/local");
        let abandoned = || {
            fs::read_dir(&local).unwrap().flatten().any(|entry| {
                entry.file_name().to_string_lossy().starts_with("creator-")
                    && !entry.path().join("creator.json").is_file()
                    && fs::read_dir(entry.path().join("assets"))
                        .is_ok_and(|mut media| media.next().is_some())
            })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while abandoned() && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!abandoned(), "Duplicate left unpublished media on disk");
    } else if step == "creator-undo-retained" || step == "creator-quit-cleaned" {
        let before = step == "creator-undo-retained";
        let (dir, doc) = saved_fixture(if before {
            "Recovery fixture"
        } else {
            "Recovered paint"
        });
        let assets = dir.join("assets");
        let expected = if before { 2 } else { 1 };
        let count = || fs::read_dir(&assets).unwrap().count();
        let until = Instant::now() + Duration::from_secs(5);
        while count() != expected && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(count(), expected);
        assert!(assets
            .join(doc["layers"][0]["asset"].as_str().unwrap())
            .is_file());
    } else if step.starts_with("creator-fps-") || step.starts_with("creator-rate-") {
        check_creator_player(app, step);
    } else if step.starts_with("creator-audio-") {
        let state = app.state::<truongpaper_lib::AppState>();
        let (dir, _) = saved_fixture("Live sample");
        let id = format!("local:{}", dir.file_name().unwrap().to_string_lossy());
        let monitors = state.host.monitors_showing(&id);
        assert!(!monitors.is_empty());
        for (_, runtime) in monitors {
            assert_eq!(runtime.audio_reactive, step == "creator-audio-on");
        }
    } else if step == "stale-player" {
        let (dir, _) = saved_fixture("Live sample");
        // Like a pre-2.1 player, this portable copy treats every key as a full pose.
        let path = dir.join("index.html");
        let page = fs::read_to_string(&path).unwrap();
        let legacy = r#"
const update = window.__truongpaper_creator_update;
window.__truongpaper_creator_update = (doc, props) => {
  for (const layer of doc.layers) for (const key of layer.keys) {
    delete key.tracks;
    delete key.curves;
  }
  update(doc, props);
};
</script></body>"#;
        let old = page.replace("</script></body>", legacy);
        assert_ne!(page, old);
        fs::write(path, old).unwrap();
    } else {
        let (dir, doc) = saved_fixture("Independent portable copy");
        let manifest = dir.join("project.json");
        let backup = dir.join("previous.json");
        let assets = dir.join("assets");
        let count = || fs::read_dir(&assets).unwrap().count();
        assert!(assets
            .join(doc["layers"][0]["asset"].as_str().unwrap())
            .is_file());
        match step {
            "block-save" => {
                assert_eq!(count(), 1);
                // Fail the *last* replacement, after the page and editable document.
                for name in ["index.html", "creator.json", "preview.jpg"] {
                    fs::copy(dir.join(name), dir.join(format!("{name}.before"))).unwrap();
                }
                fs::rename(&manifest, backup).unwrap();
                fs::create_dir(manifest).unwrap();
            }
            "check-cancel" => assert_eq!(count(), 2),
            "creator-unblock" => {
                for name in ["index.html", "creator.json", "preview.jpg"] {
                    let previous = dir.join(format!("{name}.before"));
                    assert!(
                        fs::read(dir.join(name)).unwrap() == fs::read(&previous).unwrap(),
                        "{name} changed on failure"
                    );
                    fs::remove_file(previous).unwrap();
                }
                fs::remove_dir(&manifest).unwrap();
                fs::rename(backup, manifest).unwrap();
            }
            "creator-empty-media" => {
                let file = assets.join(doc["layers"][0]["asset"].as_str().unwrap());
                assert_eq!(
                    file.canonicalize().unwrap().parent(),
                    Some(assets.canonicalize().unwrap().as_path())
                );
                fs::write(file, []).unwrap();
            }
            "creator-solo-thumbnail" => {
                let img = image::open(dir.join("preview.jpg")).unwrap().to_rgb8();
                let pixel = img.get_pixel(img.width() / 2, img.height() / 2);
                assert!(
                    pixel
                        .0
                        .into_iter()
                        .zip([16, 21, 33])
                        .all(|(c, k)| c.abs_diff(k) < 7),
                    "Expected the full hidden-layer background, got {pixel:?}"
                );
            }
            "check-discard" => {
                let until = Instant::now() + Duration::from_secs(5);
                while count() != 1 && Instant::now() < until {
                    thread::sleep(Duration::from_millis(50));
                }
                assert_eq!(count(), 1);
                assert!(assets
                    .join(doc["layers"][0]["asset"].as_str().unwrap())
                    .is_file());
            }
            _ => unreachable!(),
        }
    }
    app.get_webview_window("main")
        .unwrap()
        .eval(format!("window.__fixtureStep='{step}'"))
        .unwrap();
}

// Observe one real, off-document Creator video in the disposable CI player.
// Neither the fixture nor the observation hooks enter the packaged app.
fn check_creator_player(app: &AppHandle, step: &str) {
    let assertion = match step {
        "creator-fps-30" => "window.__truongpaper_fps_limit === 30",
        "creator-fps-60" => "window.__truongpaper_fps_limit === 60",
        "creator-rate-watch" => {
            r#"(() => {
            if (window.__ciRate) return true;
            const media = HTMLMediaElement.prototype;
            const play = media.play;
            const adjust = window.__truongpaper_apply_web_adjustments;
            if (!adjust) return false;
            const watch = window.__ciRate = { play, adjust };
            media.play = function(...args) {
                if (this.tagName === 'VIDEO' && !this.isConnected) watch.video = this;
                return play.apply(this, args);
            };
            window.__truongpaper_apply_web_adjustments = function(a) {
                watch.speed = a.playbackSpeed;
                return adjust(a);
            };
            return true;
        })()"#
        }
        "creator-rate-set" => "window.__ciRate?.speed === 2",
        "creator-rate-playing" => {
            "window.__ciRate?.video?.playbackRate === 2 && !window.__ciRate.video.paused"
        }
        "creator-rate-paused" => "window.__ciRate?.video?.paused === true",
        "creator-rate-changed" => "window.__ciRate?.speed === 1.5",
        "creator-rate-resumed" => {
            r#"(() => {
            const watch = window.__ciRate;
            if (!watch?.video || watch.video.paused || watch.video.playbackRate !== 1.5) return false;
            HTMLMediaElement.prototype.play = watch.play;
            window.__truongpaper_apply_web_adjustments = watch.adjust;
            delete window.__ciRate;
            return true;
        })()"#
        }
        _ => unreachable!(),
    };
    let probe = format!("window.__truongpaper_creator_update && ({assertion}) ? 1 : 0");
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        for (label, window) in app.webview_windows() {
            if !label.starts_with("wallpaper-") {
                continue;
            }
            let (tx, rx) = mpsc::channel();
            if window
                .eval_with_callback(&probe, move |value| {
                    let _ = tx.send(value);
                })
                .is_ok()
                && rx
                    .recv_timeout(Duration::from_millis(900))
                    .is_ok_and(|v| v.trim_matches('"') == "1")
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("Creator desktop check did not pass: {step}");
}

// Sample the actual wallpaper webview. No test API is installed in wallpaper
// pages, which have a different permission set from Studio.
fn check_desktop(app: &AppHandle, expected: &str, mode: &str) {
    // Runners have no guaranteed loopback device. Exercise the same FFT,
    // desktop audio dispatcher and paint path without playing any sound.
    let dispatch = (mode != "pixel").then(|| {
        use truongpaper_audio::{SpectrumAnalyzer, FFT_SIZE};
        let pcm = std::array::from_fn(|i| {
            if mode == "bass" {
                (std::f32::consts::TAU * i as f32 / FFT_SIZE as f32).sin()
            } else {
                0.0
            }
        });
        let mut analyzer = SpectrumAnalyzer::new(48_000.0);
        let frame = analyzer.process_stereo_pcm(&pcm, &pcm, 1.0);
        truongpaper_renderer::audio_dispatch_js(&frame.web_stereo_128)
    });
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut last = String::new();
    let probe = r#"(() => {
      const c = document.querySelector('canvas');
      if (!c || !window.__truongpaper_creator_update) return 0;
      const scale = Math.max(c.width/1920, c.height/1080);
      const rgba = c.getContext('2d').getImageData(Math.floor(c.width/2 + OFFSET * scale), Math.floor(c.height/2), 1, 1).data;
      return rgba[0]*65536 + rgba[1]*256 + rgba[2];
    })()"#;
    // The shape's right edge is 250 project pixels from the centre at rest.
    let probe = probe.replace("OFFSET", if dispatch.is_some() { "264" } else { "0" });
    while Instant::now() < deadline {
        for (label, window) in app.webview_windows() {
            if !label.starts_with("wallpaper-") {
                continue;
            }
            if let Some(script) = &dispatch {
                window.eval(script).unwrap();
            }
            let (tx, rx) = mpsc::channel();
            if window
                .eval_with_callback(&probe, move |value| {
                    let _ = tx.send(value);
                })
                .is_err()
            {
                continue;
            }
            if let Ok(value) = rx.recv_timeout(Duration::from_millis(900)) {
                if let Ok(pixel) = value.trim_matches('"').parse::<u32>() {
                    let color = format!("{pixel:06x}");
                    if color.eq_ignore_ascii_case(expected) {
                        let main = app.get_webview_window("main").unwrap();
                        main.eval(format!("window.__verifiedPixel='{color}'"))
                            .unwrap();
                        println!("Creator E2E confirmed desktop #{color} on {label} ({mode})");
                        return;
                    }
                }
                last = value;
            }
        }
        thread::sleep(Duration::from_millis(160));
    }
    eprintln!("Desktop did not render #{expected}, last RGB value {last}");
    std::process::exit(1);
}

/// Exercise the decoder used for embedded scene textures, separately from
/// playback in the editor and the desktop video webview. No encoder required.
#[cfg(any(windows, target_os = "macos"))]
fn check_native_video(path: &Path) {
    #[cfg(target_os = "macos")]
    use truongpaper_platform::mac_video::MacVideoDecoder as Decoder;
    #[cfg(windows)]
    use truongpaper_platform::win_video::WinVideoDecoder as Decoder;

    let mut decoder = Decoder::open(path).expect("open silent test video");
    assert!(decoder.is_paused());
    decoder.set_muted(true);
    decoder.play();
    let mut pixels = Vec::new();
    let mut first = None::<[u8; 3]>;
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if let Some((w, h, stride)) = decoder.copy_latest_bgra_frame_into(&mut pixels) {
            assert_eq!((w, h), (96, 54));
            let start = 27 * stride + 48 * 4;
            let color: [u8; 3] = pixels[start..start + 3].try_into().unwrap();
            if let Some(previous) = first {
                if previous.iter().zip(color).any(|(a, b)| a.abs_diff(b) > 80) {
                    decoder.pause();
                    assert!(decoder.is_paused());
                    println!(
                        "Creator E2E native H.264 playback changed pixels {previous:?} → {color:?}"
                    );
                    return;
                }
            } else {
                // Prime a still, then request another frame at a different playback rate.
                decoder.pause();
                decoder.set_rate(1.5);
                assert_eq!(decoder.rate(), 1.5);
                decoder.play();
                first = Some(color);
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    #[cfg(windows)]
    eprintln!("Media Foundation status {:?}", decoder.status());
    #[cfg(target_os = "macos")]
    eprintln!(
        "AVFoundation status {:?} {:?}",
        decoder.item_status(),
        decoder.item_error()
    );
    panic!("native video never changed color, first frame {first:?}");
}

fn drive(app: AppHandle, root: PathBuf, phase: String) {
    if phase == "library-login" {
        library::open_after_background_failure(&app, &root);
    }
    #[cfg(any(windows, target_os = "macos"))]
    if phase == "edit" {
        check_native_video(&root.join("Motion.mp4"));
    }
    let (tx, rx) = mpsc::channel();
    app.listen("creator-test", move |event| {
        let data: Value = serde_json::from_str(event.payload()).unwrap();
        let _ = tx.send(data);
    });
    let info = json!({"phase":phase,"large":root.join("Large.png"),"paths":library::files(&root)});
    let script=format!("if (document.querySelector('nav') && !window.__creatorTestStarted) {{ window.__creatorTestStarted = true; ({})({info}); }}",include_str!("../../scripts/verify-studio.js").trim().trim_end_matches(';'));
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut started = false;
    while Instant::now() < deadline {
        if !started {
            if let Some(window) = app.get_webview_window("main") {
                window.eval(&script).unwrap();
            }
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(message) => {
                started = true;
                println!(
                    "Creator E2E {phase} | {}",
                    message["detail"].as_str().unwrap_or_default()
                );
                match message["status"].as_str().unwrap_or_default() {
                    "fail" => {
                        let message = message["detail"].as_str().unwrap_or_default();
                        println!(
                            "::error file=scripts/verify-studio.js::{}",
                            message.lines().next().unwrap_or_default()
                        );
                        std::process::exit(1);
                    }
                    mode @ ("pixel" | "silence" | "bass") => {
                        check_desktop(&app, message["detail"].as_str().unwrap(), mode)
                    }
                    step if step.starts_with("library-") => library::step(&app, &root, step),
                    step if step.starts_with("creator-") => fixture_step(&app, step),
                    step @ ("block-save" | "check-cancel" | "check-discard" | "stale-player"
                    | "photo-system" | "photo-presented" | "photo-restore") => {
                        fixture_step(&app, step)
                    }
                    "interrupt" if phase == "edit" => {
                        // Terminate before the 650ms autosave, without a pagehide or close.
                        thread::sleep(Duration::from_millis(275));
                        std::process::exit(0);
                    }
                    "done" if phase.starts_with("photos") || phase.starts_with("library") => {
                        app.exit(0);
                        return;
                    }
                    "done" if phase == "recover" => {
                        let exported =
                            fs::read_dir(root.join("Exports"))
                                .unwrap()
                                .flatten()
                                .any(|d| {
                                    ["project.json", "index.html", "creator.json", "assets"]
                                        .iter()
                                        .all(|f| d.path().join(f).exists())
                                });
                        assert!(exported, "Exported wallpaper incomplete");
                        app.exit(0);
                        return;
                    }
                    "small" | "large" => {
                        let size = if message["status"] == "small" {
                            (980, 640)
                        } else {
                            (1280, 820)
                        };
                        let win = app.get_webview_window("main").unwrap();
                        win.set_size(tauri::LogicalSize::new(size.0, size.1))
                            .unwrap();
                    }
                    _ => {}
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
    eprintln!("Studio did not finish phase {phase} (driver started = {started})");
    std::process::exit(1);
}

fn main() {
    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted")
    );
    let phase = std::env::args().nth(1).unwrap();
    assert!(matches!(
        phase.as_str(),
        "edit"
            | "recover"
            | "photos"
            | "photos-reopen"
            | "photos-resume"
            | "library-login"
            | "library"
            | "library-reopen"
    ));
    let photos = phase.starts_with("photos");
    let library = phase.starts_with("library");
    let root =
        PathBuf::from(std::env::var_os("RUNNER_TEMP").unwrap()).join(if phase == "library-login" {
            "Studio login integration"
        } else if library {
            "Library integration"
        } else if photos {
            "Photography integration"
        } else {
            "Creator integration"
        });
    fs::create_dir_all(&root).unwrap();
    // This process has no other threads yet. Isolate the test library from
    // subsequent packaged installer tests on the same disposable VM.
    std::env::set_var(
        if cfg!(windows) {
            "LOCALAPPDATA"
        } else {
            "HOME"
        },
        &root,
    );
    match phase.as_str() {
        "edit" => prepare(&root),
        "recover" => remove_fixture(),
        "library" | "library-login" => library::prepare(&root),
        "photos" => photography::prepare(),
        _ => {}
    }
    let log = error_log::ErrorLog::open(home().logs());
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .try_init();
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(270));
        eprintln!("Studio timed out");
        std::process::exit(1);
    });
    truongpaper_lib::run_with_setup(log, move |app| {
        if photos || library {
            // Exercise normal offline cache behavior without depending on network or catalog changes.
            app.state::<truongpaper_lib::commands::photo::PhotoServiceState>()
                .limiter
                .trigger_cooldown_at(Instant::now(), Duration::from_secs(300));
        }
        app.manage(Fixtures {
            root: root.clone(),
            imported_export: AtomicBool::new(false),
            bad_video: AtomicBool::new(false),
        });
        app.remove_plugin("dialog");
        if phase == "library-login" {
            // The busy check must run before any lookup of the real update feed.
            app.remove_plugin("updater");
        }
        app.plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("dialog")
                .invoke_handler(tauri::generate_handler![open])
                .build(),
        )
        .unwrap();
        thread::spawn(move || {
            // A failed native assertion should fail the runner immediately.
            // Otherwise Studio's event loop waits for the 270-second watchdog.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drive(app, root, phase)))
                .is_err()
            {
                std::process::exit(1);
            }
        });
    });
}
