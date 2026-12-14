//! `settings_get` / `settings_update`. Settings are persisted in the SQLite
//! `settings` table; the photo pipeline keys are mirrored so `photo_*` commands see them.

use crate::commands::photo::PhotoServiceState;
use crate::state::AppState;
use crate::state::{merge_settings_patch, overlay_photo_keys, persist_settings, sanitize_settings};
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Manager, State};
use truongpaper_core::AppSettings;

/// Generation of quiet-filter clears, bumped on every photo-download budget
/// change (see the quiet-filter clear in `settings_update`). A refill that
/// started under the old budget inserts its quiet-filter entry on completion
/// (`PhotoServiceState::refill`), which used to resurrect the entry this
/// clear had just removed — the clear was lost whenever a refill was in
/// flight. Tagging the clear with a generation and re-applying it once no
/// refill from before the bump can still be running (serialized on the
/// refill mutex, which every refill holds across its completion insert)
/// makes the clear stick: the deferred clear lands after any in-flight
/// refill's insert, and only while its generation is still current.
static QUIET_FILTER_CLEAR_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Current quiet-filter clear generation.
pub(crate) fn quiet_filter_clear_generation() -> u64 {
    QUIET_FILTER_CLEAR_GENERATION.load(Ordering::SeqCst)
}

fn bump_quiet_filter_clear_generation() -> u64 {
    QUIET_FILTER_CLEAR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// Deferred quiet-filter clear for one budget-change bump, generation-tagged
/// by the refill that produced each entry: every entry stamps the
/// generation current when its refill *started* (see
/// `PhotoServiceState::refill`), so the deferred clear removes every entry
/// with `generation < bump_generation` regardless of when it was inserted
/// — including a pre-bump refill that was still in flight at bump time and
/// inserts its entry (new key, fresh expiry) after the bump-time snapshot
/// and immediate clear. Entries from refills that started at or after the
/// bump carry `generation >= bump_generation` and survive, whatever
/// instant they inserted at. (A wrongly cleared entry merely re-asks the
/// API on the next refill, while a wrongly kept pre-bump entry quiets the
/// filter for the whole quiet period despite the budget change, so the
/// generation comparison is the fail-safe direction.)
fn clear_snapshot_quiet_entries(
    quiet: &mut std::collections::HashMap<String, (std::time::Instant, u64)>,
    bump_generation: u64,
) {
    quiet.retain(|_, (_, generation)| *generation >= bump_generation);
}

/// Whether the live settings still match this update's `after` values for the
/// fields `matches` selects. Used only for effects that re-read live settings
/// themselves (`accent::refresh`, which cannot run under the lock because it
/// reads settings): a concurrent update that completed first (e.g. a backup
/// import's settings apply) must not be overwritten by a stale first call, so
/// such an effect is skipped when a newer update superseded the fields it
/// would apply (the newer update applies its own effects). Pure state/DB
/// effects instead recheck-and-apply *under* the lock in `settings_update`,
/// using the live guard's values, so no concurrent update can land between
/// the currency check and the apply.
/// Whether a settings patch carries either hotkey field. Only the camelCase
/// spellings `merge_settings_patch` applies count; unknown keys are ignored
/// there, so they must not trigger registration here either.
fn patch_has_hotkey_fields(patch: &serde_json::Value) -> bool {
    patch
        .as_object()
        .is_some_and(|obj| obj.contains_key("nextHotkey") || obj.contains_key("pauseHotkey"))
}

fn settings_still_matching(
    state: &AppState,
    after: &AppSettings,
    matches: impl Fn(&AppSettings, &AppSettings) -> bool,
) -> bool {
    // The updater-shutdown flag is rechecked *under* the settings lock, in the
    // same critical section as the currency match: a pre-lock sample goes stale
    // while this call waits for the lock, and the install window may have
    // opened in between (see the post-lock effects in `settings_update`).
    let current = state.settings.lock();
    !crate::commands::updater::updater_shutdown_requested() && matches(&current, after)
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
        // Registration is attempted only for a changed pair or a patch carrying
        // hotkey fields (see `should_attempt_hotkey_registration`): a same-value
        // hotkey save retries recorded startup failures (lib.rs) and orphaned
        // shortcuts (apply_hotkeys' first step), surfacing instead of staying
        // configured-but-dead — but an unrelated patch must not route through
        // the stored pair, or one unregistrable stored shortcut would reject
        // every save (and every backup-import settings attempt) forever. On
        // unrelated updates the recorded failures simply persist.
        // During the updater install window registration is skipped entirely: the
        // shutdown unregistered every shortcut on purpose, and re-arming them here would
        // let a stray press respawn a host the installer is tearing down.
        let retry_pending =
            crate::controls::has_orphaned_hotkeys() || crate::has_startup_hotkey_failures();
        let attempt_hotkeys = crate::should_attempt_hotkey_registration(
            hotkeys_changed,
            patch_has_hotkey_fields(&settings),
        );
        if retry_pending && !attempt_hotkeys {
            tracing::debug!(
                "skipping stored-hotkey registration for an unrelated settings update; \
                 recorded hotkey failures persist until a hotkey-field save retries"
            );
        }
        if attempt_hotkeys && !crate::commands::updater::updater_shutdown_requested() {
            if let Err(err) =
                crate::controls::apply_hotkeys(&app, &after.next_hotkey, &after.pause_hotkey)
            {
                // Keep (or seed) the failure record so the next same-value
                // save retries again instead of skipping registration.
                crate::record_startup_hotkey_failure(&after.next_hotkey);
                crate::record_startup_hotkey_failure(&after.pause_hotkey);
                return Err(err);
            }
            // Double-check (settings-side; the atomic recheck belongs inside
            // `apply_hotkeys`' own APPLYING lock in `controls.rs`): the flag check
            // above and the registration are not atomic against the updater
            // shutdown, which unregisters every shortcut — if the window opened
            // during registration, unregister again so a stray press cannot
            // respawn a host the installer is tearing down.
            if crate::commands::updater::updater_shutdown_requested() {
                let _ = crate::controls::apply_hotkeys(&app, "", "");
                crate::record_startup_hotkey_failure(&after.next_hotkey);
                crate::record_startup_hotkey_failure(&after.pause_hotkey);
            } else {
                // Both configured shortcuts are registered now: any startup
                // failure record (for these or superseded values) is stale.
                crate::clear_startup_hotkey_failures();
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
        // Persist *before* applying the OS autostart entry: dying between
        // the two (the DB-lock wait here can be long) must leave the stored
        // setting matching the OS state the user picked — an OS-first
        // enable with the setting still `false` is an invisible, permanent
        // login item (startup only ever enabled, never disabled). Persist
        // first and a crash between leaves setting=`true` visible in the
        // UI, reconciled with the OS at the next launch (startup syncs the
        // login item to the stored setting both ways). Failure semantics
        // are unchanged in outcome: an OS failure rejects the update and
        // rolls the persisted setting back to its old value.
        let launch_changed = before.launch_at_login != after.launch_at_login;
        let persisted = {
            let conn = state.db.lock();
            persist_settings(&conn, &after)
        };
        if let Err(err) = persisted {
            let mut messages = vec![err.to_string()];
            if let Err(rollback_err) = restore_hotkeys(&app) {
                messages.push(rollback_err);
            }
            return Err(messages.join("; "));
        }
        // During the updater install window the OS login-item write (and
        // its rollback below) is deferred like the sibling effects: the
        // setting is already persisted above, so skipping the OS write
        // here only defers it to the next launch's startup sync, instead
        // of writing a login item while the installer is tearing the app
        // down (and possibly rolling the persisted setting back around
        // an OS state that was never applied).
        if launch_changed && !crate::commands::updater::updater_shutdown_requested() {
            if let Err(err) = apply_launch_at_login(&app, after.launch_at_login) {
                // Roll the persisted setting back to its old value (and make
                // a best-effort OS restore), so a failed OS apply rejects
                // the whole update exactly as the OS-first ordering did.
                let mut messages = vec![err];
                {
                    let conn = state.db.lock();
                    if let Err(rollback_err) = persist_settings(&conn, &before) {
                        messages.push(format!(
                            "could not restore the previous settings: {rollback_err}"
                        ));
                    }
                }
                if let Err(rollback_err) = restore_hotkeys(&app) {
                    messages.push(rollback_err);
                }
                // The OS restore is likewise gated on the install window
                // (re-read now: it may have opened during the failed
                // apply above): when it is open the rollback OS write is
                // skipped and the next launch's startup sync reconciles
                // the login item with the rolled-back persisted setting.
                if !crate::commands::updater::updater_shutdown_requested() {
                    if let Err(rollback_err) = apply_launch_at_login(&app, before.launch_at_login) {
                        messages.push(format!("could not restore launch-at-login: {rollback_err}"));
                    }
                }
                return Err(messages.join("; "));
            }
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
    // Currency: this call released the settings lock above, so a concurrent
    // update (e.g. a backup import's settings apply) may have completed first
    // and applied its own effects. Rechecking currency and then releasing the
    // lock before applying captured `after` values left a window where that
    // concurrent update landed and this call's stale effects overwrote it.
    // Pure state effects (photo defaults, renderer-restart flag, overlay
    // prefs, quiet-filter clear, the lock-screen notify) therefore
    // recheck-and-apply *while holding the settings lock*, using the live
    // guard's current values — no update can land between the check and the
    // apply, and a superseded call applies nothing (the newer update applied
    // its own). Effects that cannot hold the lock re-read live state at apply
    // time instead: `refresh_photo_captions` rebuilds captions from the
    // host's live overlay prefs, `accent::refresh` re-reads settings itself,
    // and the settings-changed emit below sends a freshly cloned live
    // snapshot rather than this call's captured `after`.
    //
    // The updater flag is likewise rechecked *under* the settings lock at every
    // site below (including `settings_still_matching`, whose match runs under
    // the lock): the pre-lock samples are stale once the lock wait passes, and
    // a restart fired from any of these effects mid-teardown is exactly what
    // the install window exists to prevent.
    let updater_shutdown = crate::commands::updater::updater_shutdown_requested;
    if (before.default_fit_mode != after.default_fit_mode
        || before.transition_type != after.transition_type)
        && !updater_shutdown()
    {
        let current = state.settings.lock();
        // Rechecked under the lock: the pre-lock sample above is stale by the
        // time the lock is acquired, and the install window may have opened
        // while waiting (nothing may respawn a host from that point on).
        if !updater_shutdown()
            && current.default_fit_mode == after.default_fit_mode
            && current.transition_type == after.transition_type
        {
            state.host.update_photo_defaults(
                crate::models::IpcFitMode::from_setting(&current.default_fit_mode),
                crate::models::IpcTransitionType::from_setting(&current.transition_type),
            );
        }
    }

    if before.render_gpu != after.render_gpu && !updater_shutdown() {
        let current = state.settings.lock();
        if !updater_shutdown() && current.render_gpu == after.render_gpu {
            state.host.request_renderer_restart();
        }
    }

    let overlay_after = crate::photo_caption::CaptionSettings::from_settings(&after);
    let overlay_applied = if crate::photo_caption::CaptionSettings::from_settings(&before)
        != overlay_after
        && !updater_shutdown()
    {
        let current = state.settings.lock();
        let overlay_current = crate::photo_caption::CaptionSettings::from_settings(&current);
        if !updater_shutdown() && overlay_current == overlay_after {
            state.host.set_overlay_prefs(overlay_current);
            true
        } else {
            false
        }
    } else {
        false
    };
    if overlay_applied && !updater_shutdown() {
        // Captions are rebuilt from the host's live overlay prefs
        // (`set_host_caption` consults `overlay_prefs()`), so a newer
        // update landing after the lock released is reflected here rather
        // than this call's captured overlay. The shutdown latch is
        // rechecked here, after the settings lock release above (unlike
        // the sibling effects, this refresh cannot hold that lock across
        // its DB/EXIF work): `refresh_photo_captions` is only called from
        // this site, so this entry recheck keeps a refresh started while
        // the updater install window is open from doing that work. (The
        // catalog-fetch spawn inside `set_host_caption` in `photo.rs` is
        // that file's owner's gate to add; this recheck covers the
        // refresh entry.)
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

    if before.photo_downloads_per_day != after.photo_downloads_per_day
        || before.exhaustion_auto_reset != after.exhaustion_auto_reset
    {
        let current = state.settings.lock();
        if !updater_shutdown()
            && current.photo_downloads_per_day == after.photo_downloads_per_day
            && current.exhaustion_auto_reset == after.exhaustion_auto_reset
        {
            if let Some(photo) = app.try_state::<PhotoServiceState>() {
                // Generation-tagged clear: bump first, clear now, and queue a
                // second clear behind the refill mutex. Every quiet entry
                // stamps the generation current when its refill *started*
                // (`PhotoServiceState::refill` captures it before its first
                // await), so the deferred clear removes exactly the
                // pre-bump refills' entries (`generation < bump`) whenever
                // they inserted — a refill in flight under the old budget
                // inserts on completion after this bump and after the
                // immediate clear, yet still carries the pre-bump stamp.
                // Entries from refills that started at/after the bump
                // carry the bump generation (or newer) and survive,
                // regardless of insertion time (see
                // `clear_snapshot_quiet_entries`).
                let generation = bump_quiet_filter_clear_generation();
                photo.quiet_filters.lock().clear();
                let photo_state = (*photo).clone();
                tauri::async_runtime::spawn(async move {
                    let _refill = photo_state.refill_mutex.lock().await;
                    if quiet_filter_clear_generation() == generation {
                        clear_snapshot_quiet_entries(
                            &mut photo_state.quiet_filters.lock(),
                            generation,
                        );
                    }
                });
            }
        }
    }

    #[cfg(target_os = "windows")]
    if before.sync_lock_screen != after.sync_lock_screen && !updater_shutdown() {
        let current = state.settings.lock();
        if !updater_shutdown() && current.sync_lock_screen == after.sync_lock_screen {
            super::lock_screen::request_sync(&app);
        }
    }
    // Emit the live snapshot re-read at apply time, never this call's
    // captured `after`, and emit *while holding the settings lock*:
    // cloning then releasing let a concurrent update commit and emit its
    // own snapshot in between, after which this call's stale clone landed
    // as the last event. Holding the lock across the (non-blocking,
    // queued) emit serializes snapshot+emit against concurrent updates —
    // the last event to land is always the latest committed snapshot.
    {
        let current = state.settings.lock();
        let _ = app.emit(crate::models::EVENT_SETTINGS_CHANGED, current.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_filter_clear_generation_bumps_monotonically() {
        let first = bump_quiet_filter_clear_generation();
        assert_eq!(quiet_filter_clear_generation(), first);
        let second = bump_quiet_filter_clear_generation();
        assert!(second > first, "each budget change tags a fresh generation");
        assert_eq!(quiet_filter_clear_generation(), second);
    }

    #[test]
    fn deferred_quiet_clear_only_removes_pre_bump_generation_entries() {
        let t0 = std::time::Instant::now();
        // Entries are (expiry, generation-of-the-refill-that-started).
        let mut quiet = std::collections::HashMap::new();
        quiet.insert("old".to_string(), (t0, 0));
        // A refill that started after the bump (generation == bump) and
        // completed before the deferred task first polled: its entry for
        // the same key is a new insertion under the new budget, stamped
        // with the bump generation. It must survive.
        quiet.insert(
            "reinserted".to_string(),
            (t0 + std::time::Duration::from_secs(5), 1),
        );
        quiet.insert(
            "new".to_string(),
            (t0 + std::time::Duration::from_secs(7), 1),
        );
        clear_snapshot_quiet_entries(&mut quiet, 1);
        assert!(!quiet.contains_key("old"), "pre-bump generation is cleared");
        assert_eq!(
            quiet.get("reinserted"),
            Some(&(t0 + std::time::Duration::from_secs(5), 1)),
            "post-bump reinsertion survives"
        );
        assert!(quiet.contains_key("new"), "post-bump insertion survives");
    }

    #[test]
    fn deferred_quiet_clear_removes_in_flight_refill_insertions() {
        let t0 = std::time::Instant::now();
        let mut quiet = std::collections::HashMap::new();
        quiet.insert("old".to_string(), (t0, 0));
        // The refill in flight at bump time (started before the bump, under
        // the old budget) completes after the bump + immediate clear and
        // inserts its entry — a new key and a re-inserted key, both with
        // fresh expiries but the pre-bump generation stamp captured at its
        // start. They must not let the quiet filter persist despite the
        // budget change.
        quiet.insert(
            "reinserted".to_string(),
            (t0 + std::time::Duration::from_secs(5), 0),
        );
        quiet.insert(
            "new".to_string(),
            (t0 + std::time::Duration::from_secs(7), 0),
        );
        clear_snapshot_quiet_entries(&mut quiet, 1);
        assert!(
            quiet.is_empty(),
            "pre-bump in-flight refill insertions are cleared, got {quiet:?}"
        );
    }

    #[test]
    fn caption_refresh_rechecks_updater_shutdown_after_the_lock_release() {
        // `refresh_photo_captions` (DB/EXIF work in `photo.rs`) is called
        // only after the settings lock released above, unlike the sibling
        // effects that recheck the latch under the lock. Its call site must
        // therefore recheck `updater_shutdown()` at the entry itself.
        // Exact-line pins (not substring finds): a comment or a differently
        // gated look-alike line must not satisfy this pin.
        let src = include_str!("settings.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let lines: Vec<&str> = prod.lines().collect();
        let gate = lines
            .iter()
            .position(|l| l.trim() == "if overlay_applied && !updater_shutdown() {")
            .expect("caption refresh gated on the updater latch after lock release");
        let refresh = lines[gate..]
            .iter()
            .position(|l| l.trim() == "crate::commands::photo::refresh_photo_captions(&app);")
            .expect("the gated call is the caption refresh");
        let gated_block = &lines[gate..gate + refresh];
        assert!(
            !gated_block.contains(&"    }"),
            "the refresh call sits inside the gated block, before its close"
        );
    }

    #[test]
    fn launch_at_login_writes_are_gated_on_updater_shutdown() {
        // Both the forward OS login-item write and its rollback restore
        // must be skipped while the updater install window is open (the
        // persisted setting reconciles at the next launch's startup sync).
        // Exact-line pins, like the caption pin above — strengthened to
        // *containment* (ordering inside the gate blocks, not mere
        // presence in a forward window) and to the rollback call itself
        // (the old pin never asserted the rollback write exists).
        let src = include_str!("settings.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        let lines: Vec<&str> = prod.lines().collect();
        let gate = lines
            .iter()
            .position(|l| {
                l.trim()
                    == "if launch_changed && !crate::commands::updater::updater_shutdown_requested() {"
            })
            .expect("forward launch-at-login write gated on the updater latch");
        let forward = lines[gate..]
            .iter()
            .position(|l| {
                l.trim() == "if let Err(err) = apply_launch_at_login(&app, after.launch_at_login) {"
            })
            .expect("the gated line guards the forward apply_launch_at_login call")
            + gate;
        // Containment: the forward write is the gate block's first
        // statement (immediately after the gate line, before any close).
        assert_eq!(
            forward,
            gate + 1,
            "forward apply is contained as the gated block's first statement"
        );
        // The rollback gate and the rollback *call* both sit inside the
        // forward error block, in that order, before the gate block's
        // own close (the 8-space `}` ending the `if launch_changed`).
        let rollback_gate = lines[forward..]
            .iter()
            .position(|l| {
                l.trim() == "if !crate::commands::updater::updater_shutdown_requested() {"
            })
            .expect("the rollback OS restore is likewise gated on the updater latch")
            + forward;
        let rollback_call = lines[rollback_gate..]
            .iter()
            .position(|l| {
                l.trim()
                    == "if let Err(rollback_err) = apply_launch_at_login(&app, before.launch_at_login) {"
            })
            .expect("the gated rollback actually calls apply_launch_at_login with the old value")
            + rollback_gate;
        let gate_close = lines[gate..]
            .iter()
            .position(|l| l.trim() == "}" && l.len() - l.trim_start().len() == 8)
            .expect("the launch_changed gate block closes")
            + gate;
        assert!(
            forward < rollback_gate && rollback_gate < rollback_call && rollback_call < gate_close,
            "rollback gate+call contained in the gated block \
             (forward={forward}, rollback_gate={rollback_gate}, \
             rollback_call={rollback_call}, gate_close={gate_close})"
        );
        // Contained directly under the rollback gate (its first statement).
        assert_eq!(
            rollback_call,
            rollback_gate + 1,
            "rollback apply is the rollback gate's first statement"
        );
    }

    #[test]
    fn patch_hotkey_detection_matches_the_applied_spellings() {
        assert!(patch_has_hotkey_fields(
            &serde_json::json!({"nextHotkey": ""})
        ));
        assert!(patch_has_hotkey_fields(
            &serde_json::json!({"pauseHotkey": "Ctrl+Alt+P"})
        ));
        assert!(!patch_has_hotkey_fields(
            &serde_json::json!({"transitionType": "crossfade"})
        ));
        // Unknown/non-object patches never trigger stored-pair registration.
        assert!(!patch_has_hotkey_fields(
            &serde_json::json!({"next_hotkey": ""})
        ));
        assert!(!patch_has_hotkey_fields(&serde_json::json!([])));
    }
}
