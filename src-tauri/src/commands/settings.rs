//! `settings_get` / `settings_update`. Settings are persisted in the SQLite
//! `settings` table; the photo pipeline keys are mirrored so `photo_*` commands see them.

use crate::commands::photo::PhotoServiceState;
use crate::state::AppState;
use crate::state::{merge_settings_patch, overlay_photo_keys, persist_settings, sanitize_settings};
use tauri::{AppHandle, Emitter, Manager, State};
use truongpaper_core::AppSettings;

/// Whether the live settings still match this update's `after` values for the
/// fields `matches` selects. Post-lock effects in `settings_update` capture
/// `after` values: a concurrent update that completed first (e.g. a backup
/// import's settings apply) must not be overwritten by a stale first call
/// applying its captured values afterwards, so each effect rechecks currency
/// under the settings lock and is skipped when a newer update superseded the
/// fields it would apply (the newer update applies its own effects).
fn settings_still_matching(
    state: &AppState,
    after: &AppSettings,
    matches: impl Fn(&AppSettings, &AppSettings) -> bool,
) -> bool {
    let current = state.settings.lock();
    matches(&current, after)
}

/// Whether the live settings are still exactly this update's `after` snapshot
/// (serialized equality avoids field-by-field `f32`/`Value` comparison).
fn settings_wholly_current(state: &AppState, after: &AppSettings) -> bool {
    let current = state.settings.lock();
    let current_value = serde_json::to_value(&*current).ok();
    current_value.is_some() && current_value == serde_json::to_value(after).ok()
}

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Result<AppSettings, String> {
    // Hold the settings lock across the DB overlay (settings → DB, the same
    // order `settings_update`/`photo_set_cache_limit` use): cloning first and
    // overlaying after releasing let a concurrent `settings_update` land in
    // between, yielding a torn snapshot (old in-memory keys with new photo
    // keys, or vice versa).
    let guard = state.settings.lock();
    let mut s = guard.clone();
    {
        let conn = state.db.lock();
        overlay_photo_keys(&conn, &mut s);
    }
    drop(guard);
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
        let merged = merge_settings_patch(&before, &settings)?;
        // Reject overlong accelerators outright: sanitizing would silently truncate them
        // into different shortcuts than the ones shown.
        if merged.next_hotkey.chars().count() > 64 || merged.pause_hotkey.chars().count() > 64 {
            return Err("Shortcut is too long (64 characters maximum)".into());
        }
        let after = sanitize_settings(merged);
        let hotkeys_changed =
            before.next_hotkey != after.next_hotkey || before.pause_hotkey != after.pause_hotkey;
        // Registered first: a shortcut that is invalid or taken rejects the whole update.
        // Same-value saves still route through apply_hotkeys when orphaned shortcuts are
        // pending, so their retry (apply_hotkeys' first step) isn't skipped indefinitely.
        // During the updater install window registration is skipped entirely: the
        // shutdown unregistered every shortcut on purpose, and re-arming them here would
        // let a stray press respawn a host the installer is tearing down.
        if (hotkeys_changed || crate::controls::has_orphaned_hotkeys())
            && !crate::commands::updater::updater_shutdown_requested()
        {
            crate::controls::apply_hotkeys(&app, &after.next_hotkey, &after.pause_hotkey)?;
            // Double-check (settings-side; the atomic recheck belongs inside
            // `apply_hotkeys`' own APPLYING lock in `controls.rs`): the flag check
            // above and the registration are not atomic against the updater
            // shutdown, which unregisters every shortcut — if the window opened
            // during registration, unregister again so a stray press cannot
            // respawn a host the installer is tearing down.
            if crate::commands::updater::updater_shutdown_requested() {
                let _ = crate::controls::apply_hotkeys(&app, "", "");
            }
        }
        // Rollback failures are reported, not just logged: the returned error must say when
        // the hotkeys/autostart could not be put back, or the caller believes the previous
        // state was fully restored when it was not.
        let restore_hotkeys = |app: &AppHandle| -> Result<(), String> {
            // Same gate as the forward registration above, but *re-read* now: the
            // updater window may have opened after the sample taken at entry (while
            // this update was registering/persisting), and a rollback then must not
            // re-arm the shortcuts either.
            if hotkeys_changed && !crate::commands::updater::updater_shutdown_requested() {
                crate::controls::apply_hotkeys(app, &before.next_hotkey, &before.pause_hotkey)
                    .map_err(|err| format!("could not restore the previous hotkeys: {err}"))?;
                // Same post-registration double-check as the forward path above.
                if crate::commands::updater::updater_shutdown_requested() {
                    let _ = crate::controls::apply_hotkeys(app, "", "");
                }
                Ok(())
            } else {
                Ok(())
            }
        };
        // The OS autostart entry is part of the update: a failure rejects it and the stored
        // setting keeps its old value.
        let launch_changed = before.launch_at_login != after.launch_at_login;
        if launch_changed {
            if let Err(err) = apply_launch_at_login(&app, after.launch_at_login) {
                return Err(match restore_hotkeys(&app) {
                    Ok(()) => err,
                    Err(rollback_err) => format!("{err}; {rollback_err}"),
                });
            }
        }
        let persisted = {
            let conn = state.db.lock();
            persist_settings(&conn, &after)
        };
        if let Err(err) = persisted {
            let mut messages = vec![err.to_string()];
            if let Err(rollback_err) = restore_hotkeys(&app) {
                messages.push(rollback_err);
            }
            if launch_changed {
                if let Err(rollback_err) = apply_launch_at_login(&app, before.launch_at_login) {
                    messages.push(format!("could not restore launch-at-login: {rollback_err}"));
                }
            }
            return Err(messages.join("; "));
        }
        *guard = after.clone();
        (before, after)
    };

    // Post-lock effects are re-checked against the updater window one by one: the
    // install window may have opened while this update waited on the settings lock,
    // and none of these may respawn/restart a host (renderer restart, caption or
    // lock-screen sync) the installer is tearing down. The settings themselves are
    // already persisted above, so skipping an effect only defers it to the next
    // launch's restore.
    //
    // Each effect is also rechecked for currency (`settings_still_matching`):
    // this call released the settings lock above, so a concurrent update
    // (e.g. a backup import's settings apply) may have completed first and
    // applied its own effects. Applying this call's captured `after` values
    // afterwards would silently overwrite the newer choice with stale ones.
    // A superseded effect is skipped; the newer update already applied its
    // own. (Effects are not all held under the settings lock because some —
    // `accent::refresh` — themselves read settings and would deadlock.)
    let updater_shutdown = crate::commands::updater::updater_shutdown_requested;
    if (before.default_fit_mode != after.default_fit_mode
        || before.transition_type != after.transition_type)
        && !updater_shutdown()
        && settings_still_matching(&state, &after, |current, after| {
            current.default_fit_mode == after.default_fit_mode
                && current.transition_type == after.transition_type
        })
    {
        state.host.update_photo_defaults(
            crate::models::IpcFitMode::from_setting(&after.default_fit_mode),
            crate::models::IpcTransitionType::from_setting(&after.transition_type),
        );
    }

    if before.render_gpu != after.render_gpu
        && !updater_shutdown()
        && settings_still_matching(&state, &after, |current, after| {
            current.render_gpu == after.render_gpu
        })
    {
        state.host.request_renderer_restart();
    }

    let overlay = crate::photo_caption::CaptionSettings::from_settings(&after);
    if crate::photo_caption::CaptionSettings::from_settings(&before) != overlay
        && !updater_shutdown()
        && settings_still_matching(&state, &after, |current, _after| {
            crate::photo_caption::CaptionSettings::from_settings(current) == overlay
        })
    {
        state.host.set_overlay_prefs(overlay);
        crate::commands::photo::refresh_photo_captions(&app);
    }

    if (before.adjust_windows_color != after.adjust_windows_color
        || before.photo_scheme_color != after.photo_scheme_color)
        && !updater_shutdown()
        && settings_still_matching(&state, &after, |current, after| {
            current.adjust_windows_color == after.adjust_windows_color
                && current.photo_scheme_color == after.photo_scheme_color
        })
    {
        crate::accent::refresh(&app);
    }

    if (before.photo_downloads_per_day != after.photo_downloads_per_day
        || before.exhaustion_auto_reset != after.exhaustion_auto_reset)
        && settings_still_matching(&state, &after, |current, after| {
            current.photo_downloads_per_day == after.photo_downloads_per_day
                && current.exhaustion_auto_reset == after.exhaustion_auto_reset
        })
    {
        if let Some(photo) = app.try_state::<PhotoServiceState>() {
            photo.quiet_filters.lock().clear();
        }
    }

    #[cfg(target_os = "windows")]
    if before.sync_lock_screen != after.sync_lock_screen
        && !updater_shutdown()
        && settings_still_matching(&state, &after, |current, after| {
            current.sync_lock_screen == after.sync_lock_screen
        })
    {
        super::lock_screen::request_sync(&app);
    }
    // Emit only while this update is still the current settings snapshot: a
    // stale emit would revert the frontend to this call's superseded values
    // (the newer update emits its own snapshot).
    if settings_wholly_current(&state, &after) {
        let _ = app.emit(crate::models::EVENT_SETTINGS_CHANGED, after);
    }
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
