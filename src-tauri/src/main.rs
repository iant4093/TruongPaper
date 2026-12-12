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
        // Normalize per-directive before parsing: padded directives
        // (`" info"`, `"info "`) must not reach the parser un-trimmed (they
        // become never-matching targets and silently turn logging off),
        // and empty/whitespace-only segments mixed with valid ones
        // (`"debug, "`) must be dropped instead of failing the whole parse
        // and losing the requested level to the default fallback.
        Ok(raw) => {
            let normalized = raw
                .split(',')
                .map(|directive| {
                    // Trim padding *around* `=` too (`"truongpaper =debug"`,
                    // `"truongpaper= debug"`): the parser would otherwise
                    // read the padded side as part of the target/level and
                    // the directive never matches.
                    let directive = directive.trim();
                    match directive.split_once('=') {
                        Some((target, level)) => {
                            let (target, level) = (target.trim(), level.trim());
                            if target.is_empty() {
                                level.to_string()
                            } else if level.is_empty() {
                                target.to_string()
                            } else {
                                format!("{target}={level}")
                            }
                        }
                        None => directive.to_string(),
                    }
                })
                .filter(|directive| !directive.is_empty())
                .collect::<Vec<_>>()
                .join(",");
            if normalized.is_empty() {
                tracing_subscriber::EnvFilter::new(default_filter)
            } else {
                tracing_subscriber::EnvFilter::try_new(normalized)
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter))
            }
        }
        Err(_) => tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
    truongpaper_lib::run();
}
