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

struct Fixtures {
    root: PathBuf,
    imported_export: AtomicBool,
}

// Only replace the OS file chooser. The returned paths go through the normal
// import, validation, library, media scope, export and playback code.
#[tauri::command]
fn open(options: Value, fixtures: tauri::State<'_, Fixtures>) -> Value {
    let root = &fixtures.root;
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
    let path = if options["title"] == "Choose video" {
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
    fs::write(scene.join("scene.json"), json!({"general":{"orthogonalprojection":{"width":1280,"height":720}},"objects":[{"id":1,"name":"Greeting","origin":"640 360 0","size":"700 150","text":"Twilight","pointsize":48,"color":"1 1 1"}]}).to_string()).unwrap();
}

fn remove_fixture() {
    let local = home().data().join("wallpapers/local");
    for entry in fs::read_dir(&local).unwrap().flatten() {
        let dir = entry.path();
        let Ok(data) = fs::read(dir.join("creator.json")) else {
            continue;
        };
        let doc: Value = serde_json::from_slice(&data).unwrap();
        if doc["title"] == "Recovery fixture" {
            let file = doc["layers"][0]["asset"].as_str().unwrap();
            let asset = dir.join("assets").join(file);
            assert_eq!(
                asset.canonicalize().unwrap().parent(),
                Some(dir.join("assets").canonicalize().unwrap().as_path())
            );
            fs::rename(asset, local.join("moved-by-test.png")).unwrap();
            return;
        }
    }
    panic!("The recovery fixture wasn't saved, or the interrupted change reached disk");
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

fn drive(app: AppHandle, root: PathBuf, phase: String) {
    let (tx, rx) = mpsc::channel();
    app.listen("creator-test", move |event| {
        let data: Value = serde_json::from_str(event.payload()).unwrap();
        let _ = tx.send(data);
    });
    let info = json!({"phase":phase,"large":root.join("Large.png")});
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
                    "interrupt" if phase == "edit" => {
                        // Terminate before the 650ms autosave, without a pagehide or close.
                        thread::sleep(Duration::from_millis(275));
                        std::process::exit(0);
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
    let root = PathBuf::from(std::env::var_os("RUNNER_TEMP").unwrap()).join("Creator integration");
    let phase = std::env::args().nth(1).unwrap();
    assert!(phase == "edit" || phase == "recover");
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
    if phase == "edit" {
        prepare(&root)
    } else {
        remove_fixture()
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
        app.manage(Fixtures {
            root: root.clone(),
            imported_export: AtomicBool::new(false),
        });
        app.remove_plugin("dialog");
        app.plugin(
            tauri::plugin::Builder::<tauri::Wry, ()>::new("dialog")
                .invoke_handler(tauri::generate_handler![open])
                .build(),
        )
        .unwrap();
        thread::spawn(move || drive(app, root, phase));
    });
}
