//! Managed application state: SQLite connection (`truongpaper.db` in `app_data_dir`), settings,
//! wallpaper host runtime and the Steam sidecar session.

use crate::commands::steam::SteamSession;
use crate::host::WallpaperHost;
use parking_lot::Mutex;
use rusqlite::Connection;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use truongpaper_core::{get_setting, set_setting, AppSettings, CoreResult};

/// `settings` table key holding the serialized [`AppSettings`].
pub const SETTING_APP_SETTINGS: &str = "app_settings";
/// `settings` key read by `photo_rotate_next`.
pub const SETTING_SKIP_MISMATCHED_ORIENTATION: &str = "skip_mismatched_orientation";
/// `settings` key of the multi-monitor mode (`"independent"` by default). Photo rotation always
/// picks one photo per display; `"span"` is applied by the renderer.
pub const SETTING_MULTI_MONITOR_MODE: &str = "multi_monitor_mode";
/// Smallest accepted non-zero Photo API rotation interval (`0` = "Never (Manual Only)"). Every
/// rotation may download a new photo from the photographer's site, so it is minutes, not
/// seconds; playlists keep their own (10 s) minimum.
pub const MIN_PHOTO_ROTATION_INTERVAL_SECONDS: u64 = 5 * 60;
/// Largest Photo API rotation interval (24 h, the UI's maximum preset; `0` = manual only).
pub const MAX_PHOTO_ROTATION_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
/// Photo cache bounds matching the UI slider contract (100 MB .. 10 GB).
pub const MIN_PHOTO_CACHE_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_PHOTO_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Caps for the per-display caption overrides in [`sanitize_settings`]: real installs have
/// a handful of displays, and monitor ids are well under this length, so a stored blob
/// cannot force unbounded map/string retention.
pub const MAX_PHOTO_CAPTION_MONITORS: usize = 64;
pub const MAX_PHOTO_CAPTION_MONITOR_ID_LEN: usize = 256;

pub struct AppState {
    pub settings: Arc<Mutex<AppSettings>>,
    pub db: Arc<Mutex<Connection>>,
    pub app_data_dir: PathBuf,
    pub http: reqwest::Client,
    pub host: Arc<WallpaperHost>,
    pub steam: Arc<SteamSession>,
    /// Parsed `project.json` cache behind `library_list_wallpapers`.
    pub library: Arc<crate::commands::library::LibraryCache>,
    /// Workshop filesystem watcher handle (host agent spawns into this
    /// slot); dropping the token stops and joins the watcher thread
    /// (`WorkshopWatcherToken`'s `Drop` signals the stop flag and joins
    /// bounded). Behind a `Mutex` so shutdown — which only holds
    /// `&AppState` (managed state) — can take and drop it before the
    /// WAL checkpoint instead of leaving the watcher syncing (and
    /// writing) DB rows across the checkpoint.
    pub workshop_watcher_token: Mutex<Option<truongpaper_steam::WorkshopWatcherToken>>,
    /// Shared cancellation flag for the workshop-watcher *consumer*
    /// task (the `sync_library` drain loop in `lib.rs`): dropping the
    /// watcher token stops the watcher thread, but a notification the
    /// consumer already received can still be in its coalesce window
    /// when shutdown begins, and its `sync_library` would then write
    /// DB rows across the shutdown WAL checkpoint. `stop_workshop_watcher`
    /// sets this before dropping the token; the consumer checks
    /// [`Self::watcher_consumer_cancelled`] before each sync and
    /// abandons it. Shared (`Arc`) so the consumer can hold a clone
    /// captured at spawn if it prefers it over the managed state.
    pub workshop_watcher_cancelled: Arc<AtomicBool>,
    /// Workshop-watcher consumer syncs currently in flight. The
    /// cancelled flag above only stops a sync from *starting*; a sync
    /// already running when shutdown begins keeps writing DB rows, so
    /// the consumer increments this before each `sync_library` (via
    /// [`Self::begin_watcher_consumer_sync`]'s guard, decremented on
    /// drop) and `stop_workshop_watcher` drains it to zero (bounded)
    /// before the shutdown WAL checkpoint that follows.
    pub workshop_watcher_consumer_in_flight: Arc<AtomicUsize>,
}

/// RAII in-flight marker for one watcher-consumer `sync_library` call:
/// dropping it decrements the state's counter (see
/// [`AppState::workshop_watcher_consumer_in_flight`]).
pub struct WatcherConsumerSyncGuard {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for WatcherConsumerSyncGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AppState {
    /// Builds the state around an already-initialized connection and loads persisted settings.
    pub fn new(conn: Connection, app_data_dir: PathBuf, http: reqwest::Client) -> Self {
        let settings = load_settings(&conn);
        let steam = Arc::new(SteamSession::new(app_data_dir.join("steam-downloader")));
        let host = Arc::new(WallpaperHost::new());
        host.set_overlay_prefs(crate::photo_caption::CaptionSettings::from_settings(
            &settings,
        ));
        // Starts the first (background) read, so the caption clock is right from the start.
        truongpaper_platform::clock::uses_24_hour_clock();
        Self {
            settings: Arc::new(Mutex::new(settings)),
            db: Arc::new(Mutex::new(conn)),
            app_data_dir,
            http,
            host,
            steam,
            library: Arc::default(),
            workshop_watcher_token: Mutex::new(None),
            workshop_watcher_cancelled: Arc::new(AtomicBool::new(false)),
            workshop_watcher_consumer_in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// `<app_data_dir>/wallpapers/workshop` (DepotDownloader output root).
    pub fn workshop_dir(&self) -> PathBuf {
        workshop_dir(&self.app_data_dir)
    }

    /// `<app_data_dir>/we_core_assets` (DepotDownloader core assets bootstrap target).
    pub fn core_assets_root(&self) -> PathBuf {
        self.app_data_dir.join("we_core_assets")
    }

    /// Terminates DepotDownloader sidecars and releases every wallpaper host resource so the
    /// updater can overwrite the binary. Awaits the sidecar tasks: aborting them without
    /// waiting can leave a DepotDownloader child alive (its `kill_on_drop` runs at task
    /// teardown) holding the binary being replaced.
    pub async fn shutdown_all_wallpaper_hosts(&self) {
        // Async drain: `stop_workshop_watcher`'s sync poll would block
        // the runtime thread for up to the drain bound; the async path
        // awaits between polls instead (sync poll is only for
        // `shutdown_now`).
        //
        // The watcher token's drop signals the watcher thread and JOINS
        // it (bounded sleep-poll, up to its join bound): dropping it on
        // this executor thread would block the runtime thread for that
        // span, so the take + drop runs on `spawn_blocking` and is
        // awaited — the join still lands before the drain and the WAL
        // checkpoint below, exactly like the sync path.
        self.workshop_watcher_cancelled
            .store(true, Ordering::SeqCst);
        let token = self.workshop_watcher_token.lock().take();
        if token.is_some() {
            if let Err(err) = tokio::task::spawn_blocking(move || drop(token)).await {
                tracing::warn!("workshop watcher token drop task failed during shutdown: {err}");
            }
        }
        self.drain_workshop_watcher_async().await;
        self.steam.abort_all_and_wait().await;
        crate::wallpaper_webview::close_all();
        self.host.shutdown();
        self.checkpoint_db();
    }

    /// Stops DepotDownloader, closes the Web / Video wallpaper windows, and shuts the host down
    /// (the render thread, webview bridge and audio pushes exit; Application wallpaper
    /// processes are killed).
    pub fn shutdown_now(&self) {
        self.stop_workshop_watcher();
        self.steam.abort_all();
        crate::wallpaper_webview::close_all();
        self.host.shutdown();
        self.checkpoint_db();
    }

    /// Takes the workshop watcher token out of its slot and drops it:
    /// `WorkshopWatcherToken::drop` signals the watcher thread to exit
    /// and joins it (bounded), so no watcher-triggered sync can write
    /// DB rows across the shutdown WAL checkpoint that follows in both
    /// shutdown paths. Dropping immediately (not at scope end) is what
    /// makes the join happen *before* that checkpoint.
    fn stop_workshop_watcher(&self) {
        self.begin_stop_workshop_watcher();
        self.drain_workshop_watcher_sync();
    }

    /// Cancels the consumer and drops the watcher token (bounded join
    /// of the watcher thread) before either drain variant runs.
    fn begin_stop_workshop_watcher(&self) {
        // Cancel the consumer first: a notification already in its
        // coalesce window must not start a `sync_library` after this
        // point (the checkpoint below follows immediately). The
        // consumer-side check-call lives in `lib.rs` (hosts-owned):
        // `if state.watcher_consumer_cancelled() { break; }` before
        // its `sync_library` call — see [`Self::watcher_consumer_cancelled`].
        self.workshop_watcher_cancelled
            .store(true, Ordering::SeqCst);
        let token = self.workshop_watcher_token.lock().take();
        drop(token);
    }

    /// Bounded drain wait shared (in poll shape) by both shutdown
    /// paths: a consumer sync already in flight when the flag was set
    /// keeps writing rows across the shutdown checkpoint unless waited
    /// out. Past the bound, warn rather than hang shutdown on a wedged
    /// sync — the checkpoint is best-effort (see `checkpoint_db`).
    fn workshop_watcher_drain_timed_out(&self, timeout: std::time::Duration) -> bool {
        if self
            .workshop_watcher_consumer_in_flight
            .load(Ordering::SeqCst)
            > 0
        {
            tracing::warn!(
                "workshop watcher consumer sync still in flight after {timeout:?}; \
                 proceeding with shutdown anyway"
            );
            true
        } else {
            false
        }
    }

    /// Sync drain poll — only for the synchronous `shutdown_now` path.
    fn drain_workshop_watcher_sync(&self) {
        const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let deadline = std::time::Instant::now() + DRAIN_TIMEOUT;
        while self
            .workshop_watcher_consumer_in_flight
            .load(Ordering::SeqCst)
            > 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = self.workshop_watcher_drain_timed_out(DRAIN_TIMEOUT);
    }

    /// Async drain poll for `shutdown_all_wallpaper_hosts`: awaits
    /// between polls so the runtime thread is never blocked sleeping.
    async fn drain_workshop_watcher_async(&self) {
        const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        while self
            .workshop_watcher_consumer_in_flight
            .load(Ordering::SeqCst)
            > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let _ = self.workshop_watcher_drain_timed_out(DRAIN_TIMEOUT);
    }

    /// Registers one watcher-consumer sync as in flight, or returns
    /// `None` when shutdown has begun (the consumer must abandon the
    /// sync). Increment-then-recheck closes the race with
    /// `stop_workshop_watcher`: a sync that increments after the stop
    /// flag is set sees the flag on the recheck, decrements, and never
    /// starts — so no sync can begin once stopping begins, and the
    /// stop-side drain (which runs after setting the flag) either
    /// observes the increment and waits for the guard's drop, or the
    /// would-be sync backs itself out before writing anything.
    pub fn begin_watcher_consumer_sync(&self) -> Option<WatcherConsumerSyncGuard> {
        self.workshop_watcher_consumer_in_flight
            .fetch_add(1, Ordering::SeqCst);
        if self.watcher_consumer_cancelled() {
            self.workshop_watcher_consumer_in_flight
                .fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(WatcherConsumerSyncGuard {
            in_flight: Arc::clone(&self.workshop_watcher_consumer_in_flight),
        })
    }

    /// Whether workshop-watcher shutdown has begun: the consumer loop
    /// (`lib.rs`, hosts-owned) must check this before each
    /// `sync_library` (via [`Self::begin_watcher_consumer_sync`], which
    /// also registers the sync as in flight for the stop-side drain)
    /// and abandon the sync instead of writing DB rows across the
    /// shutdown checkpoint. Set once by `stop_workshop_watcher`, never
    /// cleared (a stopped watcher is not restarted within this state's
    /// lifetime).
    pub fn watcher_consumer_cancelled(&self) -> bool {
        self.workshop_watcher_cancelled.load(Ordering::SeqCst)
    }

    /// Folds the WAL into the main database file so a clean exit (or an updater restart)
    /// never leaves committed frames only in `-wal`. SQLite would fold them on last-close
    /// anyway; this is belt-and-braces and logs instead of failing shutdown.
    fn checkpoint_db(&self) {
        // Bounded lock: a wedged DB holder must not hang shutdown
        // forever on `lock()`. If the lock is unavailable within the
        // bound, skip the (best-effort) checkpoint with a warning —
        // SQLite folds the WAL on last close anyway.
        const CHECKPOINT_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
        match self.db.try_lock_for(CHECKPOINT_LOCK_TIMEOUT) {
            Some(conn) => {
                if let Err(err) = crate::data_dir::wal_checkpoint(&conn) {
                    tracing::warn!("shutdown WAL checkpoint failed: {err}");
                }
            }
            None => {
                tracing::warn!(
                    "shutdown WAL checkpoint skipped: database lock unavailable \
                     after {CHECKPOINT_LOCK_TIMEOUT:?}"
                );
            }
        }
    }
}

pub fn workshop_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("wallpapers").join("workshop")
}

/// Clamps non-finite float fields to their defaults. `transition_duration_seconds`
/// is `AppSettings`' only `f32` field, and a salvaged overflow literal (`1e999`
/// clamped to `1e308` for the document parse) deserializes into it as `inf`.
/// Left standing, the next [`merge_settings_patch`] serializes that base via
/// `serde_json::to_value`, which renders non-finite floats as `null` — the
/// `f32` then rejects the whole merged object, so an unrelated later field
/// (e.g. `transitionType` applied after `transitionDurationSeconds` in the
/// per-field salvage in [`load_settings`]) is dropped with the bad one.
fn clamp_non_finite_settings_fields(s: &mut AppSettings) {
    if !s.transition_duration_seconds.is_finite() {
        s.transition_duration_seconds = AppSettings::default().transition_duration_seconds;
    }
}

/// Applies a partial camelCase settings object on top of `current` (unknown keys are ignored,
/// wrong value types are rejected).
pub fn merge_settings_patch(current: &AppSettings, patch: &Value) -> Result<AppSettings, String> {
    let patch_obj = patch
        .as_object()
        .ok_or_else(|| "settings must be an object".to_string())?;
    // A base carrying a non-finite float (see
    // `clamp_non_finite_settings_fields`) would serialize that field as
    // `null` below and reject the whole patch; clamp the base copy first so
    // the patch applies onto finite defaults instead.
    let mut current = current.clone();
    clamp_non_finite_settings_fields(&mut current);
    let mut merged = serde_json::to_value(&current).map_err(|e| e.to_string())?;
    if let Some(cur_obj) = merged.as_object_mut() {
        for (k, v) in patch_obj {
            if cur_obj.contains_key(k) {
                cur_obj.insert(k.clone(), v.clone());
            }
        }
    }
    // Pre-filter whitespace-only caption keys before core's deserializer runs: it caps
    // the map at MAX_PHOTO_CAPTION_MONITORS counting every non-empty key, and
    // `sanitize_settings` (which drops whitespace-only keys) only runs afterwards —
    // a blob/patch with many whitespace keys would crowd out real monitors.
    if let Some(obj) = merged.as_object_mut() {
        if let Some(captions) = obj
            .get_mut("photoCaptionByMonitor")
            .and_then(Value::as_object_mut)
        {
            captions.retain(|k, _| !k.trim().is_empty());
        }
    }
    serde_json::from_value(merged).map_err(|e| format!("Invalid settings: {e}"))
}

/// Normalizes values the backend depends on.
pub fn sanitize_settings(mut s: AppSettings) -> AppSettings {
    // Whitespace-only caption keys are dropped here; core's sanitize (below) drops
    // empty/control-character/overlong keys and caps the count, so the union of both
    // rules applies regardless of which side a stored blob came from.
    s.photo_caption_by_monitor
        .retain(|k, _| !k.trim().is_empty());
    // Trim the battery/transition spellings BEFORE core's sanitize
    // canonicalizes them: core matches exact strings, so a padded
    // `" continue_playing "` / `" smooth_crossfade "` read there fell
    // through to the defaults (`pause_animations` / `liquid_glass`)
    // before the app-level trims below ever saw the intended value.
    s.battery_policy = s.battery_policy.trim().to_string();
    s.transition_type = s.transition_type.trim().to_string();
    // Core-owned bounds (rotation-interval cap, cache-budget clamp, caption caps).
    // Semantics are identical to the constants above, which now only name the
    // app-level rotation minimum / UI contract for callers and tests.
    s.sanitize();
    // 0 is the UI's "Never (Manual Only)"; any other value is at least the minimum (stored
    // values from builds that offered shorter intervals are raised when loaded). This
    // 300 s floor is app-level (a rotation may download a photo); core's clamp only
    // caps the maximum and preserves 1..=299 — a known divergence the core side is
    // being aligned on separately. Until then this raise must stay here.
    if s.rotation_interval_seconds != 0 {
        s.rotation_interval_seconds = s.rotation_interval_seconds.clamp(
            MIN_PHOTO_ROTATION_INTERVAL_SECONDS,
            MAX_PHOTO_ROTATION_INTERVAL_SECONDS,
        );
    }
    s.transition_duration_seconds =
        truongpaper_renderer::clamp_transition_duration(s.transition_duration_seconds);
    // Enum strings are trimmed before matching and the trimmed
    // (canonical) spelling is what persists: a stored `" fill "` must
    // validate as `fill` and persist as `fill`, not fall back to the
    // default or round-trip its padding forever.
    s.default_fit_mode = s.default_fit_mode.trim().to_string();
    if truongpaper_renderer::FitMode::from_setting_str(&s.default_fit_mode).is_none() {
        s.default_fit_mode = "fill".into();
    }
    s.transition_type = s.transition_type.trim().to_string();
    match s.transition_type.as_str() {
        // Legacy spellings the renderer still parses: canonicalize instead of
        // keeping them (mirrors the battery-policy legacy handling below).
        "smooth_crossfade" => s.transition_type = "crossfade".into(),
        "liquid_glass_morph" => s.transition_type = "liquid_glass".into(),
        _ => {
            if truongpaper_renderer::TransitionMode::from_setting_str(&s.transition_type).is_none()
            {
                s.transition_type = "liquid_glass".into();
            }
        }
    }
    // Accept an integral f64 spelling (`60.0`, from a hand-edited or
    // migrated blob) of an allowed cap and normalize it to the integer
    // form downstream (`fps_for_cap`) matches on — leaving `60.0`
    // standing reads as an unknown cap there.
    let fps_int = s
        .fps_cap
        .as_u64()
        .filter(|v| matches!(v, 30 | 60 | 120))
        .or_else(|| {
            s.fps_cap.as_f64().and_then(|v| {
                if v.is_finite() && v.fract() == 0.0 && (0.0..=120.0).contains(&v) {
                    let u = v as u64;
                    matches!(u, 30 | 60 | 120).then_some(u)
                } else {
                    None
                }
            })
        });
    if s.fps_cap
        .as_str()
        .is_some_and(|v| v.trim() == "display_native")
    {
        // Native-rate sentinel stands, persisted in canonical
        // (trimmed) form.
        s.fps_cap = serde_json::json!("display_native");
    } else if let Some(fps) = fps_int {
        s.fps_cap = serde_json::json!(fps);
    } else {
        s.fps_cap = serde_json::json!(60);
    }
    // An overlong hotkey on load is cleared (empty disables it), never
    // truncated: a truncated prefix can collide with a real binding
    // (or read as a plausible-but-wrong shortcut) instead of failing
    // visibly off.
    let sanitize_hotkey = |hotkey: &str| -> String {
        let trimmed = hotkey.trim();
        if trimmed.chars().count() > MAX_HOTKEY_LEN {
            String::new()
        } else {
            trimmed.to_string()
        }
    };
    s.next_hotkey = sanitize_hotkey(&s.next_hotkey);
    s.pause_hotkey = sanitize_hotkey(&s.pause_hotkey);
    s.quality_preset = s.quality_preset.trim().to_string();
    if !matches!(
        s.quality_preset.as_str(),
        "low" | "medium" | "high" | "ultra"
    ) {
        s.quality_preset = "high".into();
    }
    s.battery_policy = s.battery_policy.trim().to_string();
    match s.battery_policy.as_str() {
        // Legacy name for "continue_playing" (core's sanitize does not map it, and
        // the platform parser merely accepts it): canonicalize instead of
        // falling through to the default.
        "continue" => s.battery_policy = "continue_playing".into(),
        "continue_playing" | "pause_animations" | "switch_to_photo" => {}
        _ => s.battery_policy = "pause_animations".into(),
    }
    s.multi_monitor_mode = s.multi_monitor_mode.trim().to_string();
    if !matches!(
        s.multi_monitor_mode.as_str(),
        "independent" | "span" | "clone"
    ) {
        s.multi_monitor_mode = "independent".into();
    }
    // 0 means unlimited new photo downloads per day; positive values are capped.
    if s.photo_downloads_per_day > 0 {
        s.photo_downloads_per_day = s
            .photo_downloads_per_day
            .min(truongpaper_core::MAX_PHOTO_DOWNLOADS_PER_DAY);
    }
    s.render_gpu = s.render_gpu.trim().to_string();
    // A named adapter persists with its name TRIMMED, and the 200-char
    // cap counts that trimmed name (padding inside the setting must
    // neither count against the cap nor round-trip into the DB).
    if let Some(name) = s.render_gpu.strip_prefix("adapter:") {
        let name = name.trim();
        if !name.is_empty() && name.chars().count() <= crate::gpu_select::MAX_ADAPTER_NAME {
            s.render_gpu = format!("adapter:{name}");
        }
    }
    if !crate::gpu_select::GpuPreference::is_valid_setting(&s.render_gpu) {
        s.render_gpu = truongpaper_core::DEFAULT_RENDER_GPU.into();
    }
    s.photo_scheme_color =
        crate::accent::PhotoSchemeColor::parse(&s.photo_scheme_color).to_setting();
    s
}

/// Once only: moves hotkeys still on the old defaults ([`truongpaper_core::LEGACY_HOTKEYS`]) to
/// the current defaults and saves them. A hotkey the user changed stays. Returns whether any
/// hotkey changed.
pub fn migrate_legacy_hotkeys(conn: &Connection, s: &mut AppSettings) -> bool {
    const FLAG: &str = "hotkeys_altgr_migrated";
    if get_setting::<bool>(conn, FLAG)
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return false;
    }
    let (old_next, old_pause) = truongpaper_core::LEGACY_HOTKEYS;
    let mut candidate = s.clone();
    let mut changed = false;
    if candidate.next_hotkey == old_next && old_next != truongpaper_core::DEFAULT_NEXT_HOTKEY {
        candidate.next_hotkey = truongpaper_core::DEFAULT_NEXT_HOTKEY.into();
        changed = true;
    }
    if candidate.pause_hotkey == old_pause && old_pause != truongpaper_core::DEFAULT_PAUSE_HOTKEY {
        candidate.pause_hotkey = truongpaper_core::DEFAULT_PAUSE_HOTKEY.into();
        changed = true;
    }
    if changed {
        if let Err(err) = persist_settings(conn, &candidate) {
            tracing::warn!("hotkey migration could not be saved, will retry next launch: {err}");
            return false;
        }
        *s = candidate;
    }
    if let Err(err) = truongpaper_core::set_setting(conn, FLAG, &true) {
        tracing::warn!("hotkey migration flag could not be saved, will rerun next launch: {err}");
    }
    changed
}

/// Once only: `"integrated"` was the default GPU before `"auto"`, so every install has it
/// stored. Move it to `"auto"` (the GPU driving the displays); a later explicit choice stays.
/// Returns whether the setting changed.
pub fn migrate_render_gpu_auto(conn: &Connection, s: &mut AppSettings) -> bool {
    const FLAG: &str = "render_gpu_auto_migrated";
    if get_setting::<bool>(conn, FLAG)
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return false;
    }
    let changed = s.render_gpu == "integrated";
    if changed {
        let mut candidate = s.clone();
        candidate.render_gpu = truongpaper_core::DEFAULT_RENDER_GPU.into();
        if let Err(err) = persist_settings(conn, &candidate) {
            tracing::warn!("GPU migration could not be saved, will retry next launch: {err}");
            return false;
        }
        *s = candidate;
    }
    if let Err(err) = truongpaper_core::set_setting(conn, FLAG, &true) {
        tracing::warn!("GPU migration flag could not be saved, will rerun next launch: {err}");
    }
    changed
}

/// Once only: `1` was the default daily photo download limit before unlimited (`0`), so earlier
/// installs stored it. Move `1` to the current default; any other explicit limit (`3`, `10`,
/// `25`, ...) stays.
pub fn migrate_photo_downloads_unlimited(conn: &Connection, s: &mut AppSettings) -> bool {
    const FLAG: &str = "photo_downloads_unlimited_migrated";
    if get_setting::<bool>(conn, FLAG)
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return false;
    }
    let changed = s.photo_downloads_per_day == 1;
    if changed {
        let mut candidate = s.clone();
        candidate.photo_downloads_per_day = truongpaper_core::DEFAULT_PHOTO_DOWNLOADS_PER_DAY;
        if let Err(err) = persist_settings(conn, &candidate) {
            tracing::warn!(
                "download-limit migration could not be saved, will retry next launch: {err}"
            );
            return false;
        }
        *s = candidate;
    }
    if let Err(err) = truongpaper_core::set_setting(conn, FLAG, &true) {
        tracing::warn!(
            "download-limit migration flag could not be saved, will rerun next launch: {err}"
        );
    }
    changed
}

/// Once only: unlimited (`0`) was the default daily photo download limit before
/// [`truongpaper_core::DEFAULT_PHOTO_DOWNLOADS_PER_DAY`], and every rotation downloaded a new
/// full-size photo. Move installs still on `0` to the new default; an explicit limit stays, and
/// choosing "Unlimited" again afterwards is kept. Returns whether the setting changed.
pub fn migrate_photo_downloads_budget(conn: &Connection, s: &mut AppSettings) -> bool {
    const FLAG: &str = "photo_downloads_budget_migrated";
    if get_setting::<bool>(conn, FLAG)
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return false;
    }
    let changed = s.photo_downloads_per_day == 0;
    if changed {
        let mut candidate = s.clone();
        candidate.photo_downloads_per_day = truongpaper_core::DEFAULT_PHOTO_DOWNLOADS_PER_DAY;
        if let Err(err) = persist_settings(conn, &candidate) {
            tracing::warn!(
                "download-budget migration could not be saved, will retry next launch: {err}"
            );
            return false;
        }
        *s = candidate;
    }
    if let Err(err) = truongpaper_core::set_setting(conn, FLAG, &true) {
        tracing::warn!(
            "download-budget migration flag could not be saved, will rerun next launch: {err}"
        );
    }
    changed
}

/// Once only: installs still on the old 250 MB photo cache default move to
/// [`truongpaper_core::DEFAULT_MAX_CACHE_BYTES`], so rotation has more photos on disk to reuse
/// once the day's downloads are spent. A limit the user set stays, also when set to 250 MB
/// again later. Returns whether the setting changed.
pub fn migrate_photo_cache_default(conn: &Connection, s: &mut AppSettings) -> bool {
    const FLAG: &str = "photo_cache_default_migrated";
    if get_setting::<bool>(conn, FLAG)
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return false;
    }
    let changed = s.max_photo_cache_bytes == truongpaper_core::LEGACY_DEFAULT_MAX_CACHE_BYTES;
    if changed {
        let mut candidate = s.clone();
        candidate.max_photo_cache_bytes = truongpaper_core::DEFAULT_MAX_CACHE_BYTES;
        if let Err(err) = persist_settings(conn, &candidate) {
            tracing::warn!(
                "photo-cache migration could not be saved, will retry next launch: {err}"
            );
            return false;
        }
        *s = candidate;
    }
    if let Err(err) = truongpaper_core::set_setting(conn, FLAG, &true) {
        tracing::warn!(
            "photo-cache migration flag could not be saved, will rerun next launch: {err}"
        );
    }
    changed
}

/// Longest accepted accelerator string.
const MAX_HOTKEY_LEN: usize = 64;

/// The stored settings blob as a JSON value, salvaged when it does
/// not parse whole: an overflowing number literal or a >128-deep
/// subtree makes `get_setting::<Value>` fail, which used to map to
/// full defaults (a silent settings reset). The raw blob is read
/// directly, overflow literals are neutralized (clamped) and the
/// span salvage drops deep/malformed fields per-field, warned here;
/// the per-field merge in [`load_settings`] then keeps each field
/// that parses on its own. Absent (no row / no table) stays absent.
fn stored_settings_value(conn: &Connection) -> Option<Value> {
    let raw: Option<String> = match conn.query_row(
        "SELECT value_json FROM settings WHERE key = ?1",
        [SETTING_APP_SETTINGS],
        |r| r.get(0),
    ) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(_) => {
            // No readable raw row (e.g. no settings table in a minimal
            // database): keep the typed reader's verdict.
            return get_setting::<Value>(conn, SETTING_APP_SETTINGS)
                .ok()
                .flatten();
        }
    };
    let raw = raw?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(value) => Some(value),
        Err(err) => {
            tracing::warn!(
                "stored settings blob does not parse ({err}); \
                 salvaging per-field (overflow/deep subtrees neutralized)"
            );
            crate::models::tolerant_json_value(&raw)
        }
    }
}

/// Loads [`AppSettings`] (stored blob merged over defaults), then overlays the photo keys that
/// `photo_*` commands write directly.
pub fn load_settings(conn: &Connection) -> AppSettings {
    let defaults = AppSettings::default();
    let mut s = match stored_settings_value(conn) {
        Some(stored) => match merge_settings_patch(&defaults, &stored) {
            Ok(merged) => merged,
            Err(err) => {
                // One wrongly-typed field must not discard every other stored setting:
                // re-apply the blob key by key, keeping each field that parses on its own.
                tracing::warn!(
                    "stored settings blob does not merge cleanly ({err}); applying per-field"
                );
                let mut fallback = defaults.clone();
                if let Some(obj) = stored.as_object() {
                    for (key, value) in obj {
                        let single = serde_json::json!({ key: value });
                        match merge_settings_patch(&fallback, &single) {
                            Ok(mut next) => {
                                // Sanitize the intermediate before storing it
                                // as the next field's base: an overflowing
                                // duration deserializes as `inf`, and the
                                // following field's merge would serialize
                                // that as `null` and reject the whole patch
                                // (dropping e.g. `transitionType`). Clamping
                                // non-finite fields to defaults at salvage
                                // time keeps each later field applicable;
                                // the full `sanitize_settings` below still
                                // runs on the final result.
                                clamp_non_finite_settings_fields(&mut next);
                                fallback = next;
                            }
                            Err(err) => {
                                tracing::warn!("ignoring stored setting {key}: {err}");
                            }
                        }
                    }
                }
                fallback
            }
        },
        _ => defaults,
    };
    overlay_photo_keys(conn, &mut s);
    sanitize_settings(s)
}

/// Keys owned by the photo pipeline win over the settings blob.
pub fn overlay_photo_keys(conn: &Connection, s: &mut AppSettings) {
    if let Ok(Some(v)) = get_setting::<u64>(conn, truongpaper_core::SETTING_MAX_CACHE_BYTES) {
        // `settings_get` overlays onto the live settings without a full sanitize, so
        // clamp here: a legacy/directly-written key must not reach the UI unclamped.
        s.max_photo_cache_bytes = truongpaper_core::clamp_max_cache_bytes(v);
    }
    if let Ok(Some(v)) = get_setting::<bool>(conn, truongpaper_core::SETTING_EXHAUSTION_AUTO_RESET)
    {
        s.exhaustion_auto_reset = v;
    }
    if let Ok(Some(v)) = get_setting::<bool>(conn, SETTING_SKIP_MISMATCHED_ORIENTATION) {
        s.skip_mismatched_orientation = v;
    }
    if let Ok(Some(v)) = get_setting::<String>(conn, SETTING_MULTI_MONITOR_MODE) {
        // `settings_get` overlays onto the live settings without a full sanitize, so
        // apply the same enum fallback as `sanitize_settings` here.
        // Trim before matching and persist the canonical (trimmed)
        // spelling, mirroring `sanitize_settings`.
        let v = v.trim().to_string();
        s.multi_monitor_mode = if matches!(v.as_str(), "independent" | "span" | "clone") {
            v
        } else {
            "independent".into()
        };
    }
}

/// Persists the settings blob and mirrors the keys read by the photo pipeline. All writes run in
/// one transaction: callers treat a persist error as "nothing was stored" and roll back, so a
/// half-written blob/mirror set must never commit.
pub fn persist_settings(conn: &Connection, s: &AppSettings) -> CoreResult<()> {
    let tx = conn.unchecked_transaction()?;
    set_setting(&tx, SETTING_APP_SETTINGS, s)?;
    set_setting(
        &tx,
        truongpaper_core::SETTING_MAX_CACHE_BYTES,
        &s.max_photo_cache_bytes,
    )?;
    set_setting(
        &tx,
        truongpaper_core::SETTING_EXHAUSTION_AUTO_RESET,
        &s.exhaustion_auto_reset,
    )?;
    set_setting(
        &tx,
        SETTING_SKIP_MISMATCHED_ORIENTATION,
        &s.skip_mismatched_orientation,
    )?;
    set_setting(&tx, SETTING_MULTI_MONITOR_MODE, &s.multi_monitor_mode)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(truongpaper_core::SQLITE_SCHEMA_SQL)
        .unwrap();
    conn
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_applies_known_keys_and_rejects_bad_types() {
        let base = AppSettings::default();
        let merged = merge_settings_patch(
            &base,
            &json!({"rotationIntervalSeconds": 60, "pauseOnMaximized": true, "unknownKey": 1}),
        )
        .unwrap();
        // 60s is below the 5-minute non-zero minimum, so deserialize raises it (core
        // clamp); sanitize_settings applies the same raise on the update path.
        assert_eq!(merged.rotation_interval_seconds, 300);
        assert!(merged.pause_on_maximized);
        assert_eq!(merged.transition_type, base.transition_type);
        assert!(merge_settings_patch(&base, &json!({"pauseOnMaximized": "yes"})).is_err());
        assert!(merge_settings_patch(&base, &json!([1, 2])).is_err());
    }

    #[test]
    fn sanitize_clamps_values() {
        let s = sanitize_settings(AppSettings {
            rotation_interval_seconds: 1,
            transition_duration_seconds: 99.0,
            default_fit_mode: "zoomy".into(),
            transition_type: "wipe".into(),
            fps_cap: json!(75),
            ..AppSettings::default()
        });
        assert_eq!(
            s.rotation_interval_seconds,
            MIN_PHOTO_ROTATION_INTERVAL_SECONDS
        );
        for (raw, expected) in [
            (9, 300),
            (10, 300),
            (60, 300),
            (299, 300),
            (300, 300),
            (900, 900),
            (86_400, 86_400),
        ] {
            let s = sanitize_settings(AppSettings {
                rotation_interval_seconds: raw,
                ..AppSettings::default()
            });
            assert_eq!(s.rotation_interval_seconds, expected, "{raw}");
        }
        // Cache size is clamped to the UI slider contract (100 MB .. 10 GB), and the
        // rotation interval to at most 24 h.
        for (raw, expected) in [
            (0, MIN_PHOTO_CACHE_BYTES),
            (1234, MIN_PHOTO_CACHE_BYTES),
            (500 * 1024 * 1024, 500 * 1024 * 1024),
            (u64::MAX, MAX_PHOTO_CACHE_BYTES),
        ] {
            let s = sanitize_settings(AppSettings {
                max_photo_cache_bytes: raw,
                ..AppSettings::default()
            });
            assert_eq!(s.max_photo_cache_bytes, expected, "{raw}");
        }
        let huge = sanitize_settings(AppSettings {
            rotation_interval_seconds: u64::MAX,
            ..AppSettings::default()
        });
        assert_eq!(
            huge.rotation_interval_seconds,
            MAX_PHOTO_ROTATION_INTERVAL_SECONDS
        );
        // Per-display caption overrides are capped in count and key length.
        {
            let mut captions = std::collections::BTreeMap::new();
            for i in 0..(MAX_PHOTO_CAPTION_MONITORS + 5) {
                captions.insert(format!("MONITOR-{i}"), Default::default());
            }
            captions.insert(
                "x".repeat(MAX_PHOTO_CAPTION_MONITOR_ID_LEN + 1),
                Default::default(),
            );
            let s = sanitize_settings(AppSettings {
                photo_caption_by_monitor: captions,
                ..AppSettings::default()
            });
            assert_eq!(s.photo_caption_by_monitor.len(), MAX_PHOTO_CAPTION_MONITORS);
        }
        assert_eq!(s.transition_duration_seconds, 3.0);
        assert_eq!(s.default_fit_mode, "fill");
        assert_eq!(s.transition_type, "liquid_glass");
        assert_eq!(s.fps_cap, json!(60));
        let native = sanitize_settings(AppSettings {
            fps_cap: json!("display_native"),
            ..AppSettings::default()
        });
        assert_eq!(native.fps_cap, json!("display_native"));
        // Integral f64 caps are accepted and normalized to integers;
        // fractional or out-of-set values fall back to 60.
        for (raw, expected) in [
            (json!(30.0), json!(30)),
            (json!(60.0), json!(60)),
            (json!(120.0), json!(120)),
            (json!(59.5), json!(60)),
            (json!(61.0), json!(60)),
        ] {
            let s = sanitize_settings(AppSettings {
                fps_cap: raw.clone(),
                ..AppSettings::default()
            });
            assert_eq!(s.fps_cap, expected, "{raw}");
        }
        // Overlong hotkeys clear outright instead of truncating.
        let s = sanitize_settings(AppSettings {
            next_hotkey: "x".repeat(MAX_HOTKEY_LEN + 1),
            pause_hotkey: format!(" {} ", "y".repeat(MAX_HOTKEY_LEN)),
            ..AppSettings::default()
        });
        assert_eq!(s.next_hotkey, "", "overlong next hotkey cleared");
        assert_eq!(
            s.pause_hotkey.len(),
            MAX_HOTKEY_LEN,
            "at-limit hotkey kept (trimmed)"
        );
        // Legacy battery policy "continue" canonicalizes to "continue_playing"
        // (core's sanitize leaves it untouched); unknown values still default.
        let legacy = sanitize_settings(AppSettings {
            battery_policy: "continue".into(),
            ..AppSettings::default()
        });
        assert_eq!(legacy.battery_policy, "continue_playing");
        // Padded battery/transition spellings trim BEFORE core's
        // sanitize canonicalizes them (slice-97 trim legs): without the
        // pre-trim, core's exact-string match defaulted them away.
        let padded = sanitize_settings(AppSettings {
            battery_policy: "  continue_playing  ".into(),
            transition_type: "  smooth_crossfade  ".into(),
            ..AppSettings::default()
        });
        assert_eq!(padded.battery_policy, "continue_playing");
        assert_eq!(padded.transition_type, "crossfade");
        let padded_legacy = sanitize_settings(AppSettings {
            battery_policy: " continue ".into(),
            transition_type: " liquid_glass_morph ".into(),
            ..AppSettings::default()
        });
        assert_eq!(padded_legacy.battery_policy, "continue_playing");
        assert_eq!(padded_legacy.transition_type, "liquid_glass");
        let unknown = sanitize_settings(AppSettings {
            battery_policy: "bogus".into(),
            ..AppSettings::default()
        });
        assert_eq!(unknown.battery_policy, "pause_animations");
        // Legacy transition spellings canonicalize (the renderer parses both,
        // but the stored/UI value is the canonical name).
        for (raw, expected) in [
            ("smooth_crossfade", "crossfade"),
            ("liquid_glass_morph", "liquid_glass"),
            ("crossfade", "crossfade"),
            ("blur_dissolve", "blur_dissolve"),
            ("liquid_glass", "liquid_glass"),
        ] {
            let s = sanitize_settings(AppSettings {
                transition_type: raw.into(),
                ..AppSettings::default()
            });
            assert_eq!(s.transition_type, expected, "{raw}");
        }
    }

    #[test]
    fn sanitize_drops_whitespace_only_and_control_caption_keys() {
        let mut captions = std::collections::BTreeMap::new();
        captions.insert("   ".to_string(), Default::default());
        captions.insert("MON\tBAD".to_string(), Default::default());
        captions.insert("".to_string(), Default::default());
        captions.insert("MONITOR-1".to_string(), Default::default());
        let s = sanitize_settings(AppSettings {
            photo_caption_by_monitor: captions,
            ..AppSettings::default()
        });
        assert_eq!(
            s.photo_caption_by_monitor.keys().collect::<Vec<_>>(),
            vec!["MONITOR-1"]
        );
    }

    #[test]
    fn overlay_clamps_the_direct_cache_key_for_settings_get() {
        let conn = test_db();
        // Written directly, bypassing the clamping write path (legacy blob).
        truongpaper_core::set_setting(&conn, truongpaper_core::SETTING_MAX_CACHE_BYTES, &1234u64)
            .unwrap();
        let mut s = AppSettings {
            max_photo_cache_bytes: 500 * 1024 * 1024,
            ..AppSettings::default()
        };
        overlay_photo_keys(&conn, &mut s);
        assert_eq!(s.max_photo_cache_bytes, MIN_PHOTO_CACHE_BYTES);
        truongpaper_core::set_setting(&conn, truongpaper_core::SETTING_MAX_CACHE_BYTES, &u64::MAX)
            .unwrap();
        overlay_photo_keys(&conn, &mut s);
        assert_eq!(s.max_photo_cache_bytes, MAX_PHOTO_CACHE_BYTES);
    }

    #[test]
    fn overlay_falls_back_for_unknown_multi_monitor_mode() {
        let conn = test_db();
        truongpaper_core::set_setting(&conn, SETTING_MULTI_MONITOR_MODE, &"diagonal".to_string())
            .unwrap();
        let mut s = AppSettings {
            multi_monitor_mode: "span".into(),
            ..AppSettings::default()
        };
        overlay_photo_keys(&conn, &mut s);
        assert_eq!(s.multi_monitor_mode, "independent");
        for mode in ["independent", "span", "clone"] {
            truongpaper_core::set_setting(&conn, SETTING_MULTI_MONITOR_MODE, &mode.to_string())
                .unwrap();
            overlay_photo_keys(&conn, &mut s);
            assert_eq!(s.multi_monitor_mode, mode);
        }
    }

    #[test]
    fn merge_prefilters_whitespace_caption_keys_before_the_core_cap() {
        // 70 distinct whitespace-only keys would fill core's 64-entry deserializer cap
        // (they sort before real monitor ids) and crowd out the real entries.
        let mut captions = serde_json::Map::new();
        for n in 1..=70 {
            captions.insert(
                " ".repeat(n),
                json!({"time": true, "album": true, "exif": true}),
            );
        }
        captions.insert(
            "MONITOR-1".into(),
            json!({"time": true, "album": false, "exif": true}),
        );
        captions.insert(
            "MONITOR-2".into(),
            json!({"time": false, "album": true, "exif": false}),
        );
        let merged = merge_settings_patch(
            &AppSettings::default(),
            &json!({"photoCaptionByMonitor": captions}),
        )
        .unwrap();
        let keys: Vec<&String> = merged.photo_caption_by_monitor.keys().collect();
        assert_eq!(keys, vec!["MONITOR-1", "MONITOR-2"]);
    }

    #[test]
    fn zero_rotation_interval_means_never() {
        let s = sanitize_settings(AppSettings {
            rotation_interval_seconds: 0,
            ..AppSettings::default()
        });
        assert_eq!(s.rotation_interval_seconds, 0);
        // Round trip through the UI patch + persistence keeps "Never (Manual Only)".
        let conn = test_db();
        let merged = merge_settings_patch(
            &AppSettings::default(),
            &json!({"rotationIntervalSeconds": 0}),
        )
        .unwrap();
        persist_settings(&conn, &sanitize_settings(merged)).unwrap();
        assert_eq!(load_settings(&conn).rotation_interval_seconds, 0);
    }

    #[test]
    fn settings_persist_and_photo_keys_overlay() {
        let conn = test_db();
        assert_eq!(
            load_settings(&conn).rotation_interval_seconds,
            AppSettings::default().rotation_interval_seconds
        );
        let s = AppSettings {
            rotation_interval_seconds: 900,
            skip_mismatched_orientation: false,
            ..AppSettings::default()
        };
        persist_settings(&conn, &s).unwrap();
        // photo_set_cache_limit writes the key directly; it must win over the blob.
        truongpaper_core::save_max_cache_bytes(&conn, 500 * 1024 * 1024).unwrap();
        let loaded = load_settings(&conn);
        assert_eq!(loaded.rotation_interval_seconds, 900);
        assert!(!loaded.skip_mismatched_orientation);
        assert_eq!(loaded.max_photo_cache_bytes, 500 * 1024 * 1024);
        assert_eq!(
            get_setting::<bool>(&conn, SETTING_SKIP_MISMATCHED_ORIENTATION).unwrap(),
            Some(false)
        );
    }

    #[test]
    fn legacy_hotkeys_move_once_and_custom_ones_stay() {
        let conn = test_db();
        let (old_next, old_pause) = truongpaper_core::LEGACY_HOTKEYS;
        let mut s = AppSettings {
            next_hotkey: old_next.into(),
            pause_hotkey: "Ctrl+F9".into(),
            ..AppSettings::default()
        };
        let changed = migrate_legacy_hotkeys(&conn, &mut s);
        assert_eq!(changed, cfg!(target_os = "windows"));
        assert_eq!(s.next_hotkey, truongpaper_core::DEFAULT_NEXT_HOTKEY);
        assert_eq!(s.pause_hotkey, "Ctrl+F9");
        assert_eq!(
            load_settings(&conn).pause_hotkey,
            if changed {
                "Ctrl+F9"
            } else {
                truongpaper_core::DEFAULT_PAUSE_HOTKEY
            }
        );
        // Choosing the old combination on purpose afterwards is kept.
        s.pause_hotkey = old_pause.into();
        assert!(!migrate_legacy_hotkeys(&conn, &mut s));
        assert_eq!(s.pause_hotkey, old_pause);
    }

    #[test]
    fn old_integrated_default_moves_to_auto_once() {
        let conn = test_db();
        let mut s = AppSettings {
            render_gpu: "integrated".into(),
            ..AppSettings::default()
        };
        assert!(migrate_render_gpu_auto(&conn, &mut s));
        assert_eq!(s.render_gpu, "auto");
        assert_eq!(load_settings(&conn).render_gpu, "auto");
        // Picking the integrated GPU again afterwards is kept.
        s.render_gpu = "integrated".into();
        assert!(!migrate_render_gpu_auto(&conn, &mut s));
        assert_eq!(s.render_gpu, "integrated");
    }

    #[test]
    fn render_gpu_padded_spellings_round_trip_through_persist_and_load() {
        // Slice-97 e2e leg: the prod settings path (merge patch →
        // sanitize → persist → load) trims padded `render_gpu`
        // spellings before validating, so a padded valid choice
        // survives the round trip in canonical form instead of
        // defaulting at load.
        let conn = test_db();
        let round_trip = |raw: &str| -> String {
            let merged =
                merge_settings_patch(&AppSettings::default(), &json!({"renderGpu": raw})).unwrap();
            persist_settings(&conn, &sanitize_settings(merged)).unwrap();
            load_settings(&conn).render_gpu
        };
        assert_eq!(round_trip("  dedicated  "), "dedicated");
        assert_eq!(
            round_trip("  adapter:  NVIDIA GeForce RTX 4080  "),
            "adapter:NVIDIA GeForce RTX 4080"
        );
        assert_eq!(round_trip(" integrated "), "integrated");
        // Invalid after trimming still defaults (end to end).
        assert_eq!(
            round_trip("  fastest  "),
            truongpaper_core::DEFAULT_RENDER_GPU
        );
        // The 200-char cap counts the TRIMMED adapter name e2e:
        // padded-to-201 trimmed chars default, padded 200-char kept.
        let kept_name = "x".repeat(200);
        assert_eq!(
            round_trip(&format!("  adapter:  {kept_name}  ")),
            format!("adapter:{kept_name}")
        );
        let over_name = "x".repeat(201);
        assert_eq!(
            round_trip(&format!("adapter:  {over_name}")),
            truongpaper_core::DEFAULT_RENDER_GPU
        );
    }

    #[test]
    fn stored_short_photo_interval_is_raised_when_loaded() {
        let conn = test_db();
        set_setting(
            &conn,
            SETTING_APP_SETTINGS,
            &json!({"rotationIntervalSeconds": 60}),
        )
        .unwrap();
        assert_eq!(
            load_settings(&conn).rotation_interval_seconds,
            MIN_PHOTO_ROTATION_INTERVAL_SECONDS
        );
        // Playlists keep their own 10 s minimum.
        assert_eq!(crate::db::MIN_PLAYLIST_INTERVAL_SECONDS, 10);
    }

    #[test]
    fn stored_blob_overflow_and_depth_salvage_per_field() {
        // An overflowing literal or a >128-deep subtree makes the
        // whole Value parse fail; load_settings must salvage the
        // valid fields instead of resetting everything to defaults.
        let conn = test_db();
        let deep = "[".repeat(200) + &"]".repeat(200);
        let raw = format!(
            r#"{{"rotationIntervalSeconds":900,"transitionDurationSeconds":1e999,"unknownDeep":{deep}}}"#
        );
        set_setting(
            &conn,
            SETTING_APP_SETTINGS,
            &json!({"rotationIntervalSeconds": 60}),
        )
        .unwrap();
        conn.execute(
            "UPDATE settings SET value_json = ?1 WHERE key = ?2",
            rusqlite::params![raw, SETTING_APP_SETTINGS],
        )
        .unwrap();
        let loaded = load_settings(&conn);
        assert_eq!(loaded.rotation_interval_seconds, 900);
    }

    #[test]
    fn per_field_salvage_clamps_overflowing_duration_before_later_fields() {
        // The wrongly-typed `pauseOnMaximized` forces the per-field
        // fallback in `load_settings`. `transitionDurationSeconds:1e999`
        // salvages to a finite `1e308` document value that deserializes
        // into the `f32` field as `inf`; stored unsanitized as the next
        // field's merge base it serialized as `null` and rejected the
        // whole `transitionType` patch. The intermediate must be clamped
        // to the default at salvage time so the later field applies.
        let conn = test_db();
        let raw = r#"{"transitionDurationSeconds":1e999,"transitionType":"crossfade",
"pauseOnMaximized":"yes"}"#;
        set_setting(
            &conn,
            SETTING_APP_SETTINGS,
            &json!({"rotationIntervalSeconds": 60}),
        )
        .unwrap();
        conn.execute(
            "UPDATE settings SET value_json = ?1 WHERE key = ?2",
            rusqlite::params![raw, SETTING_APP_SETTINGS],
        )
        .unwrap();
        let loaded = load_settings(&conn);
        assert_eq!(
            loaded.transition_type, "crossfade",
            "a field after the overflowing duration must not be dropped"
        );
        assert_eq!(
            loaded.transition_duration_seconds,
            AppSettings::default().transition_duration_seconds,
            "non-finite duration clamps to the default"
        );
        assert!(loaded.transition_duration_seconds.is_finite());
    }

    #[test]
    fn merge_onto_a_non_finite_base_clamps_instead_of_rejecting_the_patch() {
        // Direct regression for the poisoned-base path: a hand-built
        // non-finite duration (also covers NaN) must not make the next
        // merge serialize `null` and reject an unrelated field.
        for bad in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            let poisoned = AppSettings {
                transition_duration_seconds: bad,
                ..AppSettings::default()
            };
            let merged =
                merge_settings_patch(&poisoned, &json!({"transitionType": "blur_dissolve"}))
                    .unwrap_or_else(|err| panic!("merge onto {bad} base must apply: {err}"));
            assert_eq!(merged.transition_type, "blur_dissolve", "{bad}");
            assert_eq!(
                merged.transition_duration_seconds,
                AppSettings::default().transition_duration_seconds,
                "{bad}"
            );
        }
    }

    #[test]
    fn unlimited_downloads_move_to_the_daily_budget_once() {
        assert_eq!(
            AppSettings::default().photo_downloads_per_day,
            truongpaper_core::DEFAULT_PHOTO_DOWNLOADS_PER_DAY
        );
        assert_eq!(truongpaper_core::DEFAULT_PHOTO_DOWNLOADS_PER_DAY, 48);
        let conn = test_db();
        let mut s = AppSettings {
            photo_downloads_per_day: 0,
            ..AppSettings::default()
        };
        assert!(migrate_photo_downloads_budget(&conn, &mut s));
        assert_eq!(s.photo_downloads_per_day, 48);
        assert_eq!(load_settings(&conn).photo_downloads_per_day, 48);
        // Choosing "Unlimited" afterwards is kept.
        s.photo_downloads_per_day = 0;
        assert!(!migrate_photo_downloads_budget(&conn, &mut s));
        assert_eq!(s.photo_downloads_per_day, 0);

        // An explicit limit is never changed (and the migration still runs only once).
        let conn = test_db();
        let mut s = AppSettings {
            photo_downloads_per_day: 10,
            ..AppSettings::default()
        };
        assert!(!migrate_photo_downloads_budget(&conn, &mut s));
        assert_eq!(s.photo_downloads_per_day, 10);
        s.photo_downloads_per_day = 0;
        assert!(!migrate_photo_downloads_budget(&conn, &mut s));
        assert_eq!(s.photo_downloads_per_day, 0);
    }

    #[test]
    fn old_cache_default_moves_to_two_gigabytes_once() {
        const OLD: u64 = 250 * 1024 * 1024;
        const NEW: u64 = 2 * 1024 * 1024 * 1024;
        assert_eq!(AppSettings::default().max_photo_cache_bytes, NEW);
        let conn = test_db();
        truongpaper_core::save_max_cache_bytes(&conn, OLD).unwrap();
        let mut s = load_settings(&conn);
        assert_eq!(s.max_photo_cache_bytes, OLD);
        assert!(migrate_photo_cache_default(&conn, &mut s));
        assert_eq!(s.max_photo_cache_bytes, NEW);
        // Both the settings blob and the key the photo pipeline reads.
        assert_eq!(load_settings(&conn).max_photo_cache_bytes, NEW);
        assert_eq!(
            truongpaper_core::load_photo_settings(&conn)
                .unwrap()
                .max_cache_bytes,
            NEW
        );
        // Picking 250 MB on purpose later is kept.
        s.max_photo_cache_bytes = OLD;
        assert!(!migrate_photo_cache_default(&conn, &mut s));
        assert_eq!(s.max_photo_cache_bytes, OLD);

        // A limit the user chose is never changed.
        let conn = test_db();
        let mut s = AppSettings {
            max_photo_cache_bytes: 500 * 1024 * 1024,
            ..AppSettings::default()
        };
        assert!(!migrate_photo_cache_default(&conn, &mut s));
        assert_eq!(s.max_photo_cache_bytes, 500 * 1024 * 1024);
    }

    #[test]
    fn hotkey_settings_default_trim_and_persist() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.next_hotkey, truongpaper_core::DEFAULT_NEXT_HOTKEY);
        assert_eq!(
            defaults.pause_hotkey,
            truongpaper_core::DEFAULT_PAUSE_HOTKEY
        );
        // A blob saved before the hotkeys existed keeps the defaults.
        let conn = test_db();
        set_setting(
            &conn,
            SETTING_APP_SETTINGS,
            &json!({"rotationIntervalSeconds": 60}),
        )
        .unwrap();
        assert_eq!(
            load_settings(&conn).next_hotkey,
            truongpaper_core::DEFAULT_NEXT_HOTKEY
        );
        let merged = sanitize_settings(
            merge_settings_patch(
                &defaults,
                &json!({"nextHotkey": "  CmdOrCtrl+Alt+N ", "pauseHotkey": ""}),
            )
            .unwrap(),
        );
        assert_eq!(merged.next_hotkey, "CmdOrCtrl+Alt+N");
        assert_eq!(merged.pause_hotkey, "", "empty disables the hotkey");
        persist_settings(&conn, &merged).unwrap();
        let loaded = load_settings(&conn);
        assert_eq!(loaded.next_hotkey, "CmdOrCtrl+Alt+N");
        assert_eq!(loaded.pause_hotkey, "");
    }
}
