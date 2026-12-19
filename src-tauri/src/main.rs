// src-tauri/src/main.rs
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod uninstall;

fn main() {
    if let Some(cleanup) = uninstall::requested() {
        uninstall::run(cleanup);
        return;
    }
    // Info for local test runs; errors also go to logs/errors.log in TruongPaper's folder.
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let log = truongpaper_lib::error_log::ErrorLog::open(truongpaper_lib::home().logs());
    truongpaper_lib::error_log::install_panic_hook(log.clone());
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "truongpaper=info,truongpaper_platform=info,truongpaper_audio=info".into()
            }),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(truongpaper_lib::error_log::layer(log.clone()))
        .try_init();
    truongpaper_lib::run(log);
}
