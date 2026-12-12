// src-tauri/src/main.rs
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Keep startup/render/download failures visible in local test logs.
    // An empty or separators-only `RUST_LOG` (e.g. `""`, `" "`, `",,,"`) parses
    // to an *empty* `EnvFilter`, which turns every target off and would bypass
    // the default-info directives below — treat it as unset instead.
    let default_filter =
        "truongpaper=info,truongpaper_platform=info,truongpaper_audio=info,scenescript=warn";
    let env_filter = match std::env::var("RUST_LOG") {
        Ok(raw) if raw.split(',').all(|directive| directive.trim().is_empty()) => {
            tracing_subscriber::EnvFilter::new(default_filter)
        }
        _ => tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
    truongpaper_lib::run();
}
