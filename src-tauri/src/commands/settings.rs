//! `settings_get` / `settings_update`. Settings are persisted in the SQLite
//! `settings` table; the photo pipeline keys are mirrored so `photo_*` commands see them.

use crate::commands::photo::PhotoServiceState;
use crate::state::AppState;
use crate::state::{merge_settings_patch, overlay_photo_keys, persist_settings, sanitize_settings};
use tauri::{AppHandle, Emitter, Manager, State};
use truongpaper_core::AppSettings;

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Result<AppSettings, String> {
    let mut s = state.settings.lock().clone();
    {
        let conn = state.db.lock();
        overlay_photo_keys(&conn, &mut s);
    }
    Ok(s)
}

#[tauri::command]
pub async fn settings_update(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: serde_json::Value,
) -> Result<(), String> {
    let (before, after) = {
        let mut guard = state.settings.lock();
        let before = guard.clone();
        let after = sanitize_settings(merge_settings_patch(&before, &settings)?);
        let hotkeys_changed =
            before.next_hotkey != after.next_hotkey || before.pause_hotkey != after.pause_hotkey;
        // Registered first: a shortcut that is invalid or taken rejects the whole update.
        if hotkeys_changed {
            crate::controls::apply_hotkeys(&app, &after.next_hotkey, &after.pause_hotkey)?;
        }
        let restore_hotkeys = |app: &AppHandle| {
            if hotkeys_changed {
                if let Err(err) =
                    crate::controls::apply_hotkeys(app, &before.next_hotkey, &before.pause_hotkey)
                {
                    tracing::warn!("cannot restore the previous hotkeys: {err}");
                }
            }
        };
        // The OS autostart entry is part of the update: a failure rejects it and the stored
        // setting keeps its old value.
        let launch_changed = before.launch_at_login != after.launch_at_login;
        if launch_changed {
            if let Err(err) = apply_launch_at_login(&app, after.launch_at_login) {
                restore_hotkeys(&app);
                return Err(err);
            }
        }
        let persisted = {
            let conn = state.db.lock();
            persist_settings(&conn, &after)
        };
        if let Err(err) = persisted {
            restore_hotkeys(&app);
            if launch_changed {
                let _ = apply_launch_at_login(&app, before.launch_at_login);
            }
            return Err(err.to_string());
        }
        *guard = after.clone();
        (before, after)
    };

    if before.default_fit_mode != after.default_fit_mode
        || before.transition_type != after.transition_type
    {
        state.host.update_photo_defaults(
            crate::models::IpcFitMode::from_setting(&after.default_fit_mode),
            crate::models::IpcTransitionType::from_setting(&after.transition_type),
        );
    }

    if before.render_gpu != after.render_gpu {
        state.host.request_renderer_restart();
    }
    if before.multi_monitor_mode != after.multi_monitor_mode {
        // A new span starts on the primary display; don't resurrect the old one on restart.
        if !crate::desktop_host::is_span_mode(&after.multi_monitor_mode) {
            let previous = state.host.span_source_id();
            state.host.sync_span_source(previous.as_deref(), None);
            if let Err(err) = crate::controls::persist_span_source(&state.db.lock(), None) {
                tracing::warn!("could not reset the span source: {err}");
            }
        }
        crate::scheduler::request_replan();
    }
    if before.fps_cap != after.fps_cap
        || before.quality_preset != after.quality_preset
        || before.multi_monitor_mode != after.multi_monitor_mode
    {
        state.host.wake();
    }

    let overlay = crate::photo_caption::CaptionSettings::from_settings(&after);
    if crate::photo_caption::CaptionSettings::from_settings(&before) != overlay {
        state.host.set_overlay_prefs(overlay);
        crate::commands::photo::refresh_photo_captions(&app);
    }

    if before.adjust_windows_color != after.adjust_windows_color
        || before.photo_scheme_color != after.photo_scheme_color
    {
        crate::accent::refresh(&app);
    }

    if before.photo_downloads_per_day != after.photo_downloads_per_day
        || before.exhaustion_auto_reset != after.exhaustion_auto_reset
    {
        if let Some(photo) = app.try_state::<PhotoServiceState>() {
            photo.quiet_filters.lock().clear();
        }
    }

    #[cfg(target_os = "windows")]
    if before.sync_lock_screen != after.sync_lock_screen {
        super::lock_screen::request_sync(&app);
    }
    let _ = app.emit(crate::models::EVENT_SETTINGS_CHANGED, after);
    Ok(())
}

fn apply_launch_at_login(app: &AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    let res = if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    };
    res.map_err(|err| {
        tracing::warn!("launch-at-login update failed: {err}");
        format!(
            "Could not {} launch at login: {err}",
            if enabled { "enable" } else { "disable" }
        )
    })
}

/// GPUs that can draw photos and scenes, with the one in use. Empty until the desktop renderer
/// has started once.
#[tauri::command]
pub async fn gpu_list_adapters(
    state: State<'_, AppState>,
) -> Result<Vec<crate::gpu_select::GpuAdapterInfo>, String> {
    Ok(state.host.gpu_adapters())
}
