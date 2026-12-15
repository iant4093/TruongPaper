// src-tauri/src/lib.rs
pub mod accent;
pub mod audio_bridge;
pub mod commands;
pub mod controls;
pub mod data_dir;
pub mod db;
pub mod desktop_host;
pub mod gpu_select;
pub mod host;
pub mod models;
pub mod photo_caption;
mod photo_preview;
pub mod power;
pub mod protocol;
pub mod scene_runtime;
pub mod scheduler;
pub mod secrets;
pub mod smart_pause;
pub mod state;
pub mod tray;
mod wallpaper_preview;
pub mod wallpaper_webview;

pub use state::AppState;

use commands::photo::PhotoServiceState;
use tauri::Manager;

/// SQLite file inside `app_data_dir`.
pub const DB_FILE_NAME: &str = "truongpaper.db";

/// Logs the time since setup started at the end of each startup stage (`RUST_LOG=info`).
struct StartupClock(std::time::Instant);

impl StartupClock {
    fn mark(&self, stage: &str) {
        tracing::info!(
            "startup: {stage} at +{:.1} ms",
            self.0.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Points the scene VFS at our own bundled stock-effect and shader-include implementations
/// (`resources/core-assets`, shipped through `bundle.resources`). Dev builds fall back to the
/// repository copy because resources are not copied next to the debug binary.
fn register_bundled_core_assets(app: &tauri::App) {
    let packaged = app
        .path()
        .resource_dir()
        .ok()
        .map(|dir| dir.join("core-assets").join("assets"))
        .filter(|dir| dir.is_dir());
    let dir = packaged.or_else(|| {
        let dev =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/core-assets/assets");
        (cfg!(debug_assertions) && dev.is_dir()).then_some(dev)
    });
    match dir {
        Some(dir) => truongpaper_we_formats::set_bundled_assets_dir(dir),
        None => {
            tracing::warn!("bundled core assets not found; stock effects need Wallpaper Engine")
        }
    }
}

/// Where TruongPaper keeps its database, downloads and caches, plus the old folder when this
/// launch moved them. On Windows that is Local AppData: hundreds of MB of wallpapers and the
/// WebView2 cache must not roam with the user profile. Older builds used Roaming; their data
/// moves over once.
fn data_dir(
    app: &tauri::App,
) -> Result<(std::path::PathBuf, Option<std::path::PathBuf>), Box<dyn std::error::Error>> {
    let roaming = app.path().app_data_dir()?;
    if !cfg!(target_os = "windows") {
        return Ok((roaming, None));
    }
    let local = app.path().app_local_data_dir()?;
    Ok(data_dir::choose_and_migrate_checked(
        &roaming,
        &local,
        DB_FILE_NAME,
    )?)
}

/// Argument the login item starts TruongPaper with: wallpapers start, Studio stays hidden.
const AUTOSTART_ARG: &str = "--autostart";

/// Stored hotkey strings that could not be registered at startup (invalid,
/// taken, or duplicate). Startup registration failure used to be log-only:
/// no orphan was tracked, so Settings kept showing the shortcut as
/// configured while it was silently dead, and re-saving the same value
/// never retried (`hotkeys_changed == false` and no orphans pending skipped
/// registration entirely). Recording the failures here lets
/// `settings_update` route a same-value save through `apply_hotkeys` again
/// (surfacing the error if it still cannot register, clearing the record
/// once it does) — the same retry contract as the orphan tracking in
/// `controls.rs`, for the startup path controls cannot see.
static STARTUP_HOTKEY_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn startup_hotkey_failures() -> Vec<String> {
    STARTUP_HOTKEY_FAILURES
        .lock()
        .map(|failures| failures.clone())
        .unwrap_or_default()
}

pub(crate) fn has_startup_hotkey_failures() -> bool {
    STARTUP_HOTKEY_FAILURES
        .lock()
        .map(|failures| !failures.is_empty())
        .unwrap_or(false)
}

pub(crate) fn record_startup_hotkey_failure(raw: &str) {
    let raw = raw.trim();
    if raw.is_empty() {
        return;
    }
    if let Ok(mut failures) = STARTUP_HOTKEY_FAILURES.lock() {
        if !failures.iter().any(|failure| failure == raw) {
            failures.push(raw.to_string());
        }
    }
}

pub(crate) fn clear_startup_hotkey_failures() {
    if let Ok(mut failures) = STARTUP_HOTKEY_FAILURES.lock() {
        failures.clear();
    }
}

/// Whether a `settings_update` must (re)register the stored hotkey pair.
///
/// Registration is attempted only when the pair changed or the patch itself
/// carries hotkey fields (a same-value hotkey save): that is the retry a
/// recorded startup failure / orphan needs. Routing *every* update through
/// the stored pair instead let one unregistrable stored shortcut reject
/// unrelated saves (and every backup-import settings attempt) forever; with
/// this gate an unrelated update skips registration and the recorded
/// failures persist for surface only, until a hotkey-field save retries.
pub(crate) fn should_attempt_hotkey_registration(
    hotkeys_changed: bool,
    patch_has_hotkey_fields: bool,
) -> bool {
    hotkeys_changed || patch_has_hotkey_fields
}

/// Startup registration with failure tracking: the combined attempt first,
/// then the same single-shortcut fallback as
/// `controls::register_startup_hotkeys`, but every stored shortcut that
/// ends up not registered is recorded in [`STARTUP_HOTKEY_FAILURES`] so a
/// later same-value Settings save retries (and surfaces) it instead of the
/// shortcut staying silently dead forever.
fn register_startup_hotkeys_tracked(app: &tauri::AppHandle, next: &str, pause: &str) {
    let Err(err) = controls::apply_hotkeys(app, next, pause) else {
        return;
    };
    tracing::warn!("global hotkeys not registered: {err}");
    if !next.trim().is_empty() {
        if controls::apply_hotkeys(app, next, "").is_ok() {
            tracing::warn!("only the Next wallpaper hotkey is registered");
            // Next is live; Pause (when configured) is the dead one.
            record_startup_hotkey_failure(pause);
            return;
        }
        record_startup_hotkey_failure(next);
    }
    if !pause.trim().is_empty() {
        if controls::apply_hotkeys(app, "", pause).is_ok() {
            tracing::warn!("only the Pause / Resume hotkey is registered");
            return;
        }
        record_startup_hotkey_failure(pause);
    }
}

/// Desktops that ship a StatusNotifierWatcher host for libappindicator tray icons
/// by default (token = lower-cased `XDG_CURRENT_DESKTOP`/`DESKTOP_SESSION` entry).
/// Only desktops verified to run a watcher out of the box belong here: a false
/// positive enables close-to-hide behind an invisible tray and strands a
/// windowless process, while a false negative merely loses close-to-hide, so
/// anything unsure is excluded. Notably excluded: `pantheon` (elementary OS
/// dropped the Ayatana wingpanel indicator in 0.4/Juno; stock installs have no
/// watcher — a manual wingpanel plugin is required), `lxde` (lxpanel's tray is
/// XEmbed-only; its indicator plugin is optional and not default), `mate`
/// (SNI support exists but `org.mate.panel enable-sni-support` defaults to
/// false), and `budgie`/`cinnamon`/`deepin` (watcher presence depends on
/// optional applets/daemons per distro). Plain `gnome` ships no watcher by
/// default either.
const LINUX_STATUS_NOTIFIER_DESKTOPS: &[&str] = &[
    // KDE Plasma runs its StatusNotifierWatcher service by default.
    "kde", "plasma",
    // Xfce's default panel includes the systray plugin, which registers the
    // StatusNotifierWatcher (integrated into xfce4-panel since 4.15).
    "xfce", // LXQt's default panel config includes the statusnotifier plugin.
    "lxqt",
    // Ubuntu's session enables GNOME's AppIndicators extension (bundled); plain
    // `GNOME` does not, so `ubuntu` is listed instead of `gnome`.
    "ubuntu", // Unity's panel is a StatusNotifier host by default.
    "unity",
    // COSMIC's panel (`cosmic-panel`) ships the StatusNotifierWatcher host
    // (`CosmicAppletStatusArea`) by default.
    "cosmic",
];

/// Verified compound session tokens, matched exactly. An open
/// `<known>-<anything>` suffix rule re-admitted deliberately pruned desktops
/// (`ubuntu-budgie` / `ubuntu-mate` / `ubuntu-cinnamon` / flavours of plain
/// GNOME via the `ubuntu` prefix, any other `<listed>-…` compound), so only
/// compounds verified to ship a StatusNotifierWatcher by default belong here;
/// anything unsure is excluded (fail safe: no close-to-hide). Shipped
/// compounds: `kde-plasma` (the Plasma session name some distros/DMs report),
/// `plasmawayland`/`plasmax11` (Plasma's session files, both setting
/// `XDG_CURRENT_DESKTOP=KDE` and running Plasma's SNI host), and
/// `ubuntu-wayland` (Ubuntu's Wayland session, which enables the bundled
/// AppIndicators extension like the X11 `ubuntu` session), and
/// `cosmic-wayland` (COSMIC's Wayland session name, running cosmic-panel's
/// StatusNotifierWatcher like plain `COSMIC`). Other hyphenated
/// forms — `ubuntu-gnome`, `kde-wayland` as a session-file name, XFCE
/// variants — are not verified watcher-shipping session names and stay out.
const LINUX_STATUS_NOTIFIER_COMPOUNDS: &[&str] = &[
    "kde-plasma",
    "plasmawayland",
    "plasmax11",
    "ubuntu-wayland",
    "cosmic-wayland",
];

/// Whether a `:`-separated desktop-session value names a desktop with a
/// StatusNotifierWatcher host. Pure core of [`linux_status_notifier_likely_present`].
fn status_notifier_likely_present(desktop: &str) -> bool {
    desktop.split(':').any(|token| {
        let token = token.trim().to_ascii_lowercase();
        LINUX_STATUS_NOTIFIER_DESKTOPS.contains(&token.as_str())
            || LINUX_STATUS_NOTIFIER_COMPOUNDS.contains(&token.as_str())
    })
}

/// Best available Linux tray-visibility signal.
///
/// Tauri/tray-icon has no query for whether an icon actually became visible, and on
/// Linux `TrayIconBuilder::build` returns `Ok` even when no StatusNotifier host is
/// running (libappindicator registers the item and nobody displays it). Trusting
/// that `Ok` would enable close-to-hide behind an invisible tray and strand a
/// windowless process. There is no D-Bus client dependency to ask the
/// StatusNotifierWatcher directly, so the desktop-session environment is the
/// signal: known watcher-shipping desktops enable close-to-hide, everything else
/// fails safe (closing Studio quits the app instead of hiding it).
///
/// Residual risk: the heuristic can false-positive (a listed desktop whose watcher
/// is not running, e.g. Ubuntu's AppIndicators extension disabled) — then the tray
/// is still invisible while close hides — and false-negative (an unlisted setup
/// with a watcher installed loses close-to-hide only). A real fix needs a D-Bus
/// `StatusNotifierWatcher` presence check behind a platform API.
fn linux_status_notifier_likely_present() -> bool {
    [
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
        "XDG_SESSION_DESKTOP",
    ]
    .iter()
    .any(|var| {
        std::env::var(var)
            .map(|value| status_notifier_likely_present(&value))
            .unwrap_or(false)
    })
}

/// Whether hiding the Studio window is safe, i.e. a visible tray exists to reopen it
/// from. Set once during setup from the same computation that gates the native
/// close-to-hide interception below (`tray_created` plus, on Linux, the
/// StatusNotifier desktop-session signal above); `false` until setup runs.
///
/// Tauri's tray API has no visibility query (`TrayIcon` offers `set_visible` but no
/// getter, and `AppHandle::tray_by_id` only proves the icon was built — on Linux that
/// succeeds even with no StatusNotifier host displaying it), so this computed flag is
/// the authoritative signal.
///
/// Frontend contract (the in-app close buttons in `WindowControls` call
/// `window.hide()` directly and bypass the native `CloseRequested` gate entirely):
/// when this is `false` the close button must NOT hide — it must close the window
/// (`window.close()`, which the un-installed gate lets quit the app) or minimize
/// instead. The frontend transport is the `tray_is_reopenable` command
/// (`commands/runtime.rs`, registered in `generate_handler!`/`build.rs`/capabilities);
/// `WindowControls` hides on `true` and closes for real on an explicit `false`
/// (a failed command falls back to close — hide is only sound when reopenability
/// is confirmed; the mock answers `true`, preserving dev/preview behaviour).
static TRAY_REOPENABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// See [`TRAY_REOPENABLE`]: `true` only when closing/hiding Studio can be undone from
/// a tray icon that is actually expected to be visible.
pub fn tray_reopenable() -> bool {
    TRAY_REOPENABLE.load(std::sync::atomic::Ordering::Relaxed)
}

/// A critical startup failure has been handed to the dialog thread, which
/// owns the process exit (`exit(1)` after the dialog is dismissed/grace
/// expires). Set synchronously in [`startup_fail_with_handle`] before the
/// dialog thread spawns — setup early-returns `Ok(())` on that path, so the
/// normal close-to-hide/close-to-exit window gate is never installed and
/// closing the sole Studio window would otherwise exit `0`, masking the
/// failure the dialog is about to report. The [`run`] event handler checks
/// this on `ExitRequested` and prevents the exit until the dialog thread
/// exits the process with the failure code.
static STARTUP_FAILURE_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether an app-exit request must be prevented (see
/// [`STARTUP_FAILURE_PENDING`]): only while a startup-failure dialog is
/// pending, so its thread remains the one to end the process (with `1`).
fn should_prevent_exit_for_startup_failure(startup_failure_pending: bool) -> bool {
    startup_failure_pending
}

/// A critical startup step failed: log it, show it to the user (release GUI builds have no
/// console to print to), then exit the process with a nonzero code. Never return an `Err`
/// for the setup hook to propagate: Tauri 2.12.5 panics on a setup-hook `Err` in its Ready
/// handler, so the `Builder::build` exit(1) path in [`run`] never sees these failures
/// and the user gets a panic after the dialog instead of a clean nonzero exit.
///
/// This runs inside the setup hook, which Tauri invokes from its Ready handler on the
/// main/event-loop thread — the very loop that must dispatch the dialog show
/// (`run_on_main_thread` queues there). The setup thread therefore must NOT wait for
/// the dialog (no join, no blocking show): parking it would deadlock against a main
/// loop its own thread is blocking. Instead this spawns a dedicated dialog thread and
/// returns immediately; `setup_app` early-returns `Ok(())` so Tauri proceeds into its
/// event loop, which dispatches the queued show. The dialog thread then exits the
/// process driven by the dialog's own callback, not a fixed timer from queueing:
/// the grace clock starts only when the show callback fires (see below), bounded
/// before that by a presentation cap, and exits(1) when the grace runs out.
/// Which class a startup failure belongs to, for the advice sentence the
/// startup-failure dialog appends: storage failures get the free-space /
/// permissions advice, while an HTTP-client (TLS) init failure must not tell
/// the user to free disk space, and other failures get a generic retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupFailKind {
    /// Finding/creating the data folder, or opening its database.
    Storage,
    /// Building the HTTP client (TLS backend init).
    ClientInit,
    /// Anything else.
    Other,
}

/// The advice sentence for a [`StartupFailKind`]. Pure; unit tested.
fn startup_fail_advice(kind: StartupFailKind) -> &'static str {
    match kind {
        StartupFailKind::Storage => {
            "Please free up space / check permissions for its data folder, then try again."
        }
        StartupFailKind::ClientInit => {
            "Please check your network and TLS settings (certificates, proxy, or security software), then try again."
        }
        StartupFailKind::Other => {
            "Please try again; if it keeps happening, reinstall TruongPaper."
        }
    }
}

fn startup_fail(app: &tauri::App, what: &str, kind: StartupFailKind, err: impl std::fmt::Display) {
    startup_fail_with_handle(app.handle().clone(), what, kind, err);
}

/// [`startup_fail`] from an [`tauri::AppHandle`] directly (the setup-hook
/// failure path in `setup_app`, which runs inside the event loop after a
/// successful build; a build failure itself has no app or loop to present
/// through and only logs + exits in [`run`]).
fn startup_fail_with_handle(
    handle: tauri::AppHandle,
    what: &str,
    kind: StartupFailKind,
    err: impl std::fmt::Display,
) {
    tracing::error!("startup failed while {what}: {err}");
    {
        // `writeln!` with the result ignored, not `eprintln!`: a failed
        // stderr write (broken pipe / closed console) panics in
        // `eprintln!`, and here that panic would strand the failure
        // before the latch below and the dialog-thread spawn.
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "TruongPaper could not start ({what}): {err}"
        );
    }
    // Latched before the dialog thread spawns (and before setup returns
    // `Ok(())` into the event loop): any `ExitRequested` from closing the
    // Studio window in this window is prevented in `run`, so the process
    // cannot exit `0` past the pending dialog — the dialog thread's
    // `exit(1)` is the only exit on this path.
    STARTUP_FAILURE_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
    let what = what.to_string();
    let err = err.to_string();
    let spawned = std::thread::Builder::new()
        .name("truongpaper-startup-fail".into())
        .spawn(move || {
            // Presented signal, from the dialog's own callback only. The
            // plugin API (tauri-plugin-dialog 2.x) has no presented/shown
            // hook: `.show(callback)` queues a main-thread closure that
            // spawns a thread polling the native (rfd) dialog, and the
            // callback fires when that dialog is dismissed — which proves
            // it was actually presented. The previous queued main-loop
            // marker fired on dispatch of the plugin closure, before the
            // spawned thread polled/presented the dialog, so a >2 s
            // presentation delay still exited unseen (and the later
            // dismissal signal was neutralized by the first-signal-wins
            // guard below). The callback is now the only sender and the
            // grace clock starts at it, unconditionally.
            let (presented_tx, presented_rx) = std::sync::mpsc::channel::<()>();
            // Keep a sender clone alive in this thread for the whole grace
            // loop below: the closure owns the original and drops it right
            // after sending, so without this clone the channel reads
            // `Disconnected` on the very next `recv_timeout` after the
            // dismissal signal and the loop breaks instantly — the grace
            // never elapses (the process exits the moment the dialog is
            // dismissed instead of `STARTUP_DIALOG_GRACE` later). With the
            // clone held, the post-signal receives time out until the grace
            // deadline (or the presentation cap) governs the exit.
            let _presented_tx_live = presented_tx.clone();
            let queued_at = std::time::Instant::now();
            {
                use tauri_plugin_dialog::DialogExt;
                // Non-blocking show: queues the dialog onto the main loop and
                // returns at once. Setup has already returned by the time the
                // loop runs, so the queued show dispatches normally.
                handle
                    .dialog()
                    .message(format!(
                        "TruongPaper could not start because it could not {what}:\n\n{err}\n\n{}",
                        startup_fail_advice(kind)
                    ))
                    .title("TruongPaper")
                    .show(move |_| {
                        let _ = presented_tx.send(());
                    });
            }
            // Grace-exit driven by the presented (dismissal-callback)
            // signal: the grace clock starts at that signal, not at
            // queueing — if presentation is deferred (main-loop dispatch
            // plus the plugin thread's first poll), a fixed timer from
            // queueing would exit while the dialog has never been seen.
            // The cap bounds only the wait *for* that signal (dialog
            // never presented/dismissed: startup failed critically, so
            // the process must not linger in its half-initialized state
            // past the cap either way). Once the signal fires, the cap
            // no longer truncates the grace: the deadline runs from the
            // presented instant, extending the total lifetime to at most
            // cap + grace from queueing.
            const STARTUP_DIALOG_GRACE: std::time::Duration =
                std::time::Duration::from_millis(2_000);
            const STARTUP_DIALOG_PRESENTATION_CAP: std::time::Duration =
                std::time::Duration::from_secs(30);
            let mut grace_deadline: Option<std::time::Instant> = None;
            loop {
                let now = std::time::Instant::now();
                if grace_deadline.is_some_and(|deadline| now >= deadline) {
                    break;
                }
                if grace_deadline.is_none() && now >= queued_at + STARTUP_DIALOG_PRESENTATION_CAP {
                    break;
                }
                match presented_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(()) => {
                        grace_deadline = Some(now + STARTUP_DIALOG_GRACE);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            std::process::exit(1);
        });
    match spawned {
        Ok(dialog_thread) => {
            // Detach: dropping the handle lets the dialog thread run (and
            // exit the process) while setup returns and the event loop runs.
            drop(dialog_thread);
        }
        // No dialog thread could be spawned: exit directly rather than
        // proceeding half-initialized with nothing to end the process.
        Err(_) => std::process::exit(1),
    }
}

/// Bounded wait for the consumer below to resolve managed `AppState`: the
/// consumer task is spawned from `spawn_workshop_watcher`, which `setup_app`
/// calls immediately *before* `app.manage(state)`, so a workshop change
/// burst landing in that window (or while setup is still finishing) finds
/// `try_state` empty. Dropping such a burst outright (as the previous
/// `if let Some(state)` did) lost the sync until the next file change;
/// polling briefly for the managed state queues the burst into the sync it
/// was coalesced for instead. The bound keeps a never-managed state (a
/// setup path that returns before `manage`) from parking the consumer
/// forever: after the timeout the burst is logged and dropped, and the
/// next change re-triggers a sync.
const WATCHER_STATE_RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const WATCHER_STATE_RESOLVE_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Whether the bounded `AppState` resolve wait has run out (see
/// [`WATCHER_STATE_RESOLVE_TIMEOUT`]). Pure; unit tested.
fn watcher_state_wait_expired(elapsed: std::time::Duration, timeout: std::time::Duration) -> bool {
    elapsed >= timeout
}

/// Starts the Steam workshop watcher (`truongpaper-steam`) and drains its
/// changed-`project.json` notifications into the manual sync
/// (`commands::steam::sync_library`, the `steam_sync_local_folders` entry),
/// so a Steam-side download/update — or a DepotDownloader write into the
/// app workshop dir — reaches the library without a manual sync.
///
/// Roots mirror the manual sync's resolution: the app workshop dir
/// ([`AppState::workshop_dir`], whose scan the manual sync runs first)
/// plus every local Steam `431960` content dir. Two watchers feed the
/// one consumer channel: the app dir is a single fixed root (the watcher
/// retries it until a later download creates it), while the local Steam
/// dirs go through `spawn_local_workshop_watcher`, whose roots provider
/// re-scans library discovery on every retry tick — so a Steam library
/// added after launch starts being watched without a restart, instead
/// of only the spawn-time snapshot of existing content dirs.
///
/// Returns one watcher token for the caller to store in
/// `AppState.workshop_watcher_token` (dropping it at app shutdown stops
/// and joins that watcher thread, bounded); the other watcher's token is
/// held by the consumer task below for its lifetime and drops (bounded
/// join) when the consumer exits on the shutdown-cancellation poll or
/// the channel closes: the slot is assigned before `app.manage(state)`
/// in `setup_app`, since managed state is immutable afterwards. The
/// consumer coalesces a burst of changed paths into one sync (resolving
/// managed state with the bounded retry above when a burst beats
/// `manage`) — the watchers already debounce per path, and a Steam
/// download rewrites many files.
fn spawn_workshop_watcher(
    app: &tauri::AppHandle,
    workshop_dir: std::path::PathBuf,
) -> Option<truongpaper_steam::WorkshopWatcherToken> {
    let (changed_tx, mut changed_rx) = tokio::sync::mpsc::unbounded_channel::<std::path::PathBuf>();
    let app_token = match truongpaper_steam::spawn_workshop_watcher(
        std::slice::from_ref(&workshop_dir),
        changed_tx.clone(),
    ) {
        Ok(token) => Some(token),
        Err(err) => {
            tracing::warn!("app workshop watcher unavailable, continuing without it: {err}");
            None
        }
    };
    let local_token = match truongpaper_steam::spawn_local_workshop_watcher(changed_tx) {
        Ok(token) => Some(token),
        Err(err) => {
            tracing::warn!("local workshop watcher unavailable, continuing without it: {err}");
            None
        }
    };
    // One token fills the state slot; the consumer task holds the other.
    let (token, held_token) = match (local_token, app_token) {
        (Some(local), app) => (local, app),
        (None, Some(app)) => (app, None),
        (None, None) => return None,
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Held for the consumer's lifetime: dropping it when this loop
        // breaks stops and bounded-joins the second watcher thread.
        let _held_token = held_token;
        'consumer: loop {
            // Wait for the first change, polling the shutdown flag so an
            // idle consumer still exits (and drops `_held_token`) once
            // shutdown cancels it, instead of parking on the channel
            // that the held watcher keeps open forever.
            loop {
                match tokio::time::timeout(std::time::Duration::from_millis(500), changed_rx.recv())
                    .await
                {
                    Ok(Some(_)) => break,
                    Ok(None) => break 'consumer,
                    Err(_) => {
                        if app
                            .try_state::<AppState>()
                            .is_some_and(|state| state.watcher_consumer_cancelled())
                        {
                            break 'consumer;
                        }
                    }
                }
            }
            // Coalesce the burst: keep draining while changes keep arriving
            // within a short quiet window, then sync once for all of them.
            let mut closed = false;
            loop {
                match tokio::time::timeout(std::time::Duration::from_millis(300), changed_rx.recv())
                    .await
                {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        closed = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            // Resolve managed state with a bounded retry: this consumer is
            // spawned before `app.manage(state)` in `setup_app`, so a burst
            // arriving in that window must queue into its sync instead of
            // being dropped on an empty `try_state`. Further changes keep
            // accumulating in the channel during the wait and coalesce into
            // the next loop iteration's sync.
            let mut state = app.try_state::<AppState>();
            if state.is_none() {
                let started = std::time::Instant::now();
                while state.is_none()
                    && !watcher_state_wait_expired(started.elapsed(), WATCHER_STATE_RESOLVE_TIMEOUT)
                {
                    tokio::time::sleep(WATCHER_STATE_RESOLVE_POLL).await;
                    state = app.try_state::<AppState>();
                }
            }
            if let Some(state) = state {
                let Some(_sync_guard) = state.begin_watcher_consumer_sync() else {
                    break;
                };
                if let Err(err) = commands::steam::sync_library(&app, &state).await {
                    tracing::warn!("workshop watcher sync failed: {err}");
                }
                drop(_sync_guard);
            } else {
                tracing::warn!(
                    "workshop watcher sync burst dropped: AppState was not managed \
                     within {WATCHER_STATE_RESOLVE_TIMEOUT:?}; the next workshop \
                     change will sync again"
                );
            }
            if closed {
                break;
            }
        }
    });
    Some(token)
}

fn setup_app(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let clock = StartupClock(std::time::Instant::now());
    // Studio is created hidden (tauri.conf.json), so a login start never flashes it.
    if !std::env::args_os().any(|a| a.as_os_str() == std::ffi::OsStr::new(AUTOSTART_ARG)) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
    // Closing Studio hides it — but only once the tray exists to reopen it from (see
    // the tray setup below). Installing this before tray creation would strand a
    // tray-less process with no visible window when tray creation fails.
    register_bundled_core_assets(app);
    // On a critical failure `startup_fail` spawns the dialog thread and returns
    // (never joins/blocks this main-loop setup thread); returning `Ok(())` here
    // lets Tauri enter its event loop so the queued dialog dispatches, and the
    // dialog thread exits the process. Propagating an `Err` would panic instead.
    let (app_data_dir, moved_from) = match data_dir(app) {
        Ok(dirs) => dirs,
        Err(err) => {
            startup_fail(app, "find its data folder", StartupFailKind::Storage, err);
            return Ok(());
        }
    };
    if let Err(err) = std::fs::create_dir_all(&app_data_dir) {
        startup_fail(app, "create its data folder", StartupFailKind::Storage, err);
        return Ok(());
    }
    let conn = match truongpaper_core::open_and_initialize_db(&app_data_dir.join(DB_FILE_NAME)) {
        Ok(conn) => conn,
        Err(err) => {
            startup_fail(app, "open its database", StartupFailKind::Storage, err);
            return Ok(());
        }
    };
    if let Some(old) = &moved_from {
        match data_dir::rewrite_moved_paths(&conn, old, &app_data_dir) {
            Ok(n) => tracing::info!(
                "moved app data from {} to {} ({n} library paths updated)",
                old.display(),
                app_data_dir.display()
            ),
            Err(err) => tracing::warn!("could not update library paths after the move: {err}"),
        }
    }
    commands::library::sweep_pending_deletes(&conn, &app_data_dir);
    clock.mark("database ready");
    let http = reqwest::Client::builder()
        .user_agent(concat!("TruongPaper/", env!("CARGO_PKG_VERSION")))
        // Connect and idle limits rather than a total one: photos are several MB, and a 60 s
        // total timeout made the 10-30 MB originals the API used to serve fail every time on
        // connections under about 4 Mbit/s. The `gzip` and `brotli` features make every request
        // send `Accept-Encoding: gzip, br` and decode the reply (the paginated photo list is a
        // few hundred KB of JSON per refresh, a fraction of that compressed).
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        // Redirects stay on HTTPS and on known hosts (the origin host, the photography
        // domain, or Steam CDN suffixes): no https→http downgrade, no third-party bounce.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let host_ok = |url: &reqwest::Url| {
                url.host_str().is_some_and(|h| {
                    let h = h.to_ascii_lowercase();
                    let initial = attempt.previous().first().and_then(|u| u.host_str());
                    Some(h.as_str()) == initial.map(str::to_ascii_lowercase).as_deref()
                        || h == "iantruongphotography.com"
                        || h.ends_with(".iantruongphotography.com")
                        || h.ends_with(".steamusercontent.com")
                        || h.ends_with(".steamstatic.com")
                        || h.ends_with(".akamaihd.net")
                })
            };
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if attempt.url().scheme() == "https" && host_ok(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build();
    let http = match http {
        Ok(client) => client,
        Err(err) => {
            startup_fail(
                app,
                "build its HTTP client",
                StartupFailKind::ClientInit,
                err,
            );
            return Ok(());
        }
    };
    clock.mark("http client ready");

    let mut state = AppState::new(conn, app_data_dir.clone(), http.clone());
    if cfg!(target_os = "windows") {
        let conn = state.db.lock();
        let mut settings = state.settings.lock();
        if state::migrate_legacy_hotkeys(&conn, &mut settings) {
            tracing::info!("default hotkeys now include Shift (AltGr is Ctrl+Alt on Windows)");
        }
    }
    {
        let conn = state.db.lock();
        let mut settings = state.settings.lock();
        if state::migrate_render_gpu_auto(&conn, &mut settings) {
            tracing::info!("wallpapers now draw on the GPU the displays are connected to");
        }
        if state::migrate_photo_downloads_unlimited(&conn, &mut settings) {
            tracing::info!("photo downloads moved off the old one-a-day default");
        }
        if state::migrate_photo_downloads_budget(&conn, &mut settings) {
            tracing::info!("photo downloads now use a daily budget; rotation reuses cached photos");
        }
        if state::migrate_photo_cache_default(&conn, &mut settings) {
            tracing::info!("photo cache default raised to 2 GB");
        }
    }
    // Windows ids used to be GDI names (`\\.\DISPLAY5`); carry their data over to stable ids.
    // Once only: a later run could otherwise move a disconnected monitor's old row onto a
    // different monitor that inherited its GDI number.
    if cfg!(target_os = "windows") {
        let conn = state.db.lock();
        let done = truongpaper_core::get_setting::<bool>(&conn, "monitor_ids_migrated")
            .ok()
            .flatten()
            .unwrap_or(false);
        if !done {
            let (renames, enumeration_complete) = controls::legacy_monitor_id_renames();
            // Guard for the retry-after-flag-failure case: if a previous launch moved
            // everything but could not save the flag, no legacy rows are left to move
            // and `migrate_monitor_ids` must not run again (it could otherwise move a
            // disconnected monitor's old row onto a different monitor that inherited
            // its GDI number). Pending means a legacy row/entry still exists.
            // The pending check is fail-closed (any read error reports
            // pending) and `migrate_monitor_ids` propagates its read errors,
            // so the migrated flag below is persisted only on definitive
            // reads: a definitive nothing-pending, or a successful move. An
            // unreadable store reaches the `Err` arm and retries next launch.
            // An incomplete identity enumeration is fail-closed the same
            // way: pending reports true, the move errors without touching
            // any row, and the flag stays unset for a retry next launch
            // instead of being persisted over a partial rename list.
            let migrated =
                if controls::monitor_id_migration_pending(&conn, &renames, enumeration_complete) {
                    controls::migrate_monitor_ids(&conn, &renames, enumeration_complete)
                } else {
                    Ok(0)
                };
            match migrated {
                Ok(n) => {
                    if n > 0 {
                        tracing::info!("moved {n} per-display records to stable monitor ids");
                    }
                    if let Err(err) =
                        truongpaper_core::set_setting(&conn, "monitor_ids_migrated", &true)
                    {
                        // Not marked migrated: the pending check above makes the
                        // retry on the next launch a no-op if the move itself landed.
                        tracing::warn!(
                            "monitor id migration flag could not be saved, will retry next launch: {err}"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!("could not move per-display records to stable ids: {err}")
                }
            }
        }
    }
    // Pause and display volumes survive restarts; restore them before any renderer starts.
    controls::restore_persisted(&state.db.lock(), &state.host);
    let hotkeys = {
        let s = state.settings.lock();
        (s.next_hotkey.clone(), s.pause_hotkey.clone())
    };
    let photo =
        PhotoServiceState::new(state.db.clone(), app_data_dir, http, state.settings.clone());
    let (settings, host) = (state.settings.clone(), state.host.clone());
    let (photo_db, photo_dir) = (photo.db.clone(), photo.app_data_dir.clone());
    let workshop_dir = state.workshop_dir();
    // Store the watcher token before `manage` (managed state is immutable
    // afterwards); the consumer task resolves the managed state when the
    // first change arrives. Non-critical: a watcher that cannot spawn
    // only loses automatic sync, never startup.
    state.workshop_watcher_token =
        parking_lot::Mutex::new(spawn_workshop_watcher(app.handle(), workshop_dir));
    app.manage(state);
    app.manage(photo);
    controls::listen_selected_monitor(app.handle());
    // Accent follows the primary display: a topology change can redesignate
    // the primary with span off (no span-source change fires then), so listen
    // for the monitors-changed broadcast and let the accent module re-drive
    // only when the primary identity actually moved.
    {
        use tauri::Listener as _;
        let accent_handle = app.handle().clone();
        let listener_handle = accent_handle.clone();
        accent_handle.listen(crate::desktop_host::EVENT_MONITORS_CHANGED, move |_| {
            crate::accent::topology_changed(&listener_handle)
        });
    }
    // Sync the login item to the stored setting, both ways: enabling
    // rewrites an existing item so it carries `--autostart` (older builds
    // registered it without, which opened Studio at every sign-in), and
    // disabling removes a stale item left behind by a crash between the
    // settings update's OS apply and its persist (the stored `false` must
    // win — startup previously only ever enabled, leaving such an item
    // enabled invisibly forever).
    {
        use tauri_plugin_autostart::ManagerExt;
        let autolaunch = app.autolaunch();
        // Warn, not debug: the default filter is `info`, so a debug line here
        // would silently leave the stored `launch_at_login` diverged from the
        // OS login item with no trace in a release log.
        if settings.lock().launch_at_login {
            if let Err(err) = autolaunch.enable() {
                tracing::warn!(
                    "could not refresh the login item (stored launch_at_login is on but \
                     the OS entry may be stale): {err}"
                );
            }
        } else if let Err(err) = autolaunch.disable() {
            tracing::warn!(
                "could not remove the stale login item (stored launch_at_login is off \
                 but the OS entry may remain): {err}"
            );
        }
    }
    clock.mark("state restored");

    // Critical path to the first frame: the live runtimes. Web / Video webview windows + their
    // bridge, then the desktop render thread (photos and scenes). Both stop on
    // `AppState::shutdown_now`.
    wallpaper_webview::start(app.handle().clone(), host.clone());
    desktop_host::start(app.handle().clone(), host.clone(), settings.clone());
    clock.mark("render threads started");

    // Everything below is not needed for the first frame, so it runs while the render thread
    // is already setting up wgpu and decoding the first photo. Library scans, Steam sync,
    // catalog fetches and cache eviction are not started here at all: they only run when the
    // UI asks for them.
    // Non-critical: a tray that cannot be created (e.g. no StatusNotifier on some Linux/macOS
    // setups) must not abort the whole app after the render threads have already started.
    let tray_created = match tray::setup_system_tray(app.handle()) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(
                "system tray unavailable, continuing without it: {err}; \
                 close-to-hide is disabled so the Studio window can still close the app"
            );
            false
        }
    };
    // On Linux `Ok` alone does not prove a visible tray (no StatusNotifier host),
    // so close-to-hide additionally needs the desktop-session signal above.
    let tray_reopenable =
        tray_created && (!cfg!(target_os = "linux") || linux_status_notifier_likely_present());
    TRAY_REOPENABLE.store(tray_reopenable, std::sync::atomic::Ordering::Relaxed);
    if tray_created && !tray_reopenable {
        tracing::warn!(
            "system tray created but no StatusNotifier host detected (Linux); \
             close-to-hide is disabled so the Studio window can still close the app"
        );
    }
    if let Some(window) = app.get_webview_window("main") {
        if tray_reopenable {
            // Closing Studio hides it. The tray keeps running and uses it for Pause and Next.
            let studio = window.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = studio.hide();
                }
            });
        } else {
            // No visible tray to reopen Studio from: destroying only the Studio
            // window would strand a windowless process while the Web/Video
            // wallpaper windows stay alive (Tauri exits only once every window
            // is destroyed). Exit the app instead so all windows are torn down.
            let studio = window.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    studio.app_handle().exit(0);
                }
            });
        }
    }
    register_startup_hotkeys_tracked(app.handle(), &hotkeys.0, &hotkeys.1);
    power::start(app.handle());
    smart_pause::spawn(app.handle().clone(), settings, host);
    #[cfg(target_os = "windows")]
    commands::lock_screen::start_sync(app.handle());
    scheduler::spawn(app.handle().clone());
    tauri::async_runtime::spawn_blocking(move || {
        match commands::photo::drop_cached_photos_without_camera_settings(&photo_db, &photo_dir) {
            Ok(0) => {}
            Ok(n) => tracing::info!("dropped {n} cached photos without camera settings"),
            Err(err) => tracing::warn!("could not refresh cached photos: {err}"),
        }
    });
    clock.mark("setup finished");
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    #[cfg(target_os = "macos")]
    let context = {
        let mut context = context;
        if let Some(studio) = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|w| w.label == "main")
        {
            studio.decorations = true;
            studio.title_bar_style = tauri::TitleBarStyle::Overlay;
            studio.hidden_title = true;
            studio.traffic_light_position =
                Some(tauri::utils::config::LogicalPosition { x: 20.0, y: 18.0 });
        }
        context
    };
    let app = tauri::Builder::default()
        // First, as Tauri recommends: a second launch hands over before other plugins start.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|a| a == AUTOSTART_ARG) {
                tray::show_studio(app);
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    controls::on_shortcut(app, shortcut, event.state());
                })
                .build(),
        )
        .register_asynchronous_uri_scheme_protocol(
            protocol::WPE_SCHEME,
            |ctx, request, responder| {
                let host = ctx
                    .app_handle()
                    .try_state::<AppState>()
                    .map(|s| s.host.clone());
                let label = ctx.webview_label().to_string();
                // File reads (videos can be hundreds of MB) stay off the webview thread.
                tauri::async_runtime::spawn_blocking(move || {
                    responder.respond(protocol::serve(host.as_deref(), &label, request));
                });
            },
        )
        .register_asynchronous_uri_scheme_protocol(
            photo_preview::SCHEME,
            |ctx, request, responder| {
                let state = if matches!(ctx.webview_label(), "main" | "tray-popover") {
                    ctx.app_handle()
                        .try_state::<PhotoServiceState>()
                        .map(|state| state.inner().clone())
                } else {
                    None
                };
                tauri::async_runtime::spawn(async move {
                    responder.respond(photo_preview::serve(state, request).await);
                });
            },
        )
        .register_asynchronous_uri_scheme_protocol(
            wallpaper_preview::SCHEME,
            |ctx, request, responder| {
                let preview = if matches!(ctx.webview_label(), "main" | "tray-popover") {
                    ctx.app_handle()
                        .try_state::<state::AppState>()
                        .and_then(|state| {
                            // Pinned canonical cache dir: a symlinked
                            // `cache`/`wallpaper-previews` component
                            // refuses (no context -> forbidden) instead
                            // of redirecting generation/eviction outside.
                            wallpaper_preview::preview_cache_dir(&state.app_data_dir).map(
                                |cache_dir| wallpaper_preview::PreviewContext {
                                    db: state.db.clone(),
                                    cache_dir,
                                },
                            )
                        })
                } else {
                    None
                };
                tauri::async_runtime::spawn(async move {
                    responder.respond(wallpaper_preview::serve(preview, request).await);
                });
            },
        )
        .setup(|app| setup_app(app))
        .invoke_handler(tauri::generate_handler![
            // --- Photo API & Cache ---
            commands::photo::photo_get_status,
            commands::photo::photo_fetch_public_catalog,
            commands::photo::photo_rotate_next,
            commands::photo::photo_trigger_refill,
            commands::photo::photo_retry_now,
            commands::photo::photo_add_album,
            commands::photo::photo_list_albums,
            commands::photo::photo_toggle_album,
            commands::photo::photo_remove_album,
            commands::photo::photo_set_filter,
            commands::photo::photo_set_favorite,
            commands::photo::photo_apply_favorite,
            commands::photo::photo_blacklist_and_skip,
            commands::photo::photo_set_cache_limit,
            commands::photo::photo_clear_cache,
            commands::photo::photo_reset_history,
            // --- Steam Workshop & Wallpaper Engine ---
            commands::steam::steam_browse_workshop,
            commands::steam::steam_guest_availability,
            commands::steam::steam_inspect_url,
            commands::steam::steam_download_workshop_item,
            commands::steam::steam_login_qr,
            commands::steam::steam_login_credentials,
            commands::steam::steam_submit_2fa_code,
            commands::steam::steam_logout,
            commands::steam::steam_cancel_login,
            commands::steam::steam_cancel_download,
            commands::steam::steam_account,
            commands::steam::steam_sync_local_folders,
            commands::library::library_list_wallpapers,
            commands::library::library_delete_wallpaper,
            commands::library::library_import_local,
            commands::library::library_set_favorite,
            // --- Monitor, Playback & Property Customization ---
            commands::monitor::monitors_list,
            commands::monitor::monitor_apply_wallpaper,
            commands::lock_screen::wallpaper_set_lock_screen,
            commands::monitor::monitor_update_property,
            commands::monitor::monitor_update_adjustments,
            commands::library::wallpaper_save_preset,
            commands::library::wallpaper_apply_preset,
            commands::backup::wallpaper_list_presets,
            commands::monitor::playback_set_paused,
            controls::playback_next,
            commands::monitor::monitor_set_volume,
            commands::monitor::application_is_trusted,
            commands::monitor::application_fingerprint,
            commands::monitor::application_set_trusted,
            // --- Playlists, Auto-Updater & Global Settings ---
            commands::playlist::playlist_list,
            commands::playlist::playlist_save,
            commands::playlist::playlist_delete,
            commands::settings::settings_get,
            commands::settings::settings_update,
            commands::settings::gpu_list_adapters,
            commands::updater::update_feed_status,
            commands::updater::runtime_shutdown_for_update,
            commands::updater::restart_app_after_update,
            commands::runtime::runtime_get_memory_usage,
            commands::runtime::tray_is_reopenable,
            commands::backup::backup_export,
            commands::backup::backup_import,
            commands::backup::playlist_export,
        ])
        .build(context)
        .unwrap_or_else(|err| {
            // No dialog is possible here: `build` returning `Err` carries
            // no `App`, and Tauri 2.12 runs the setup hook inside
            // `App::run` only after `build` succeeds — so a build failure
            // (plugin/config init) happens before setup and before any
            // event loop exists to present a dialog through, and no app
            // handle has ever been stashed. (Setup-hook failures after a
            // successful build take the startup-fail dialog path in
            // `setup_app` instead.) Log, print for console builds, and
            // exit(1) directly.
            tracing::error!("error while building TruongPaper Tauri application: {err}");
            {
                // Ignored-result `writeln!`, not `eprintln!` (see
                // `startup_fail_with_handle`): a failed stderr write
                // must not panic ahead of the `exit(1)` below.
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "TruongPaper could not build its application ({err})"
                );
            }
            std::process::exit(1);
        });

    app.run(|handle, event| match event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => tray::show_studio(handle),
        tauri::RunEvent::ExitRequested { api, .. } => {
            // Startup-failure dialog pending (setup early-returned without
            // installing the Studio close gate): closing the sole window
            // must not exit `0` and mask the failure. Prevent the exit and
            // let the dialog thread end the process with `exit(1)` once the
            // dialog is dismissed (or its grace/presentation cap expires).
            if should_prevent_exit_for_startup_failure(
                STARTUP_FAILURE_PENDING.load(std::sync::atomic::Ordering::SeqCst),
            ) {
                api.prevent_exit();
            }
        }
        tauri::RunEvent::Exit => {
            if let Some(state) = handle.try_state::<AppState>() {
                // Await the sidecar teardown: `shutdown_now` only aborts the
                // DepotDownloader tasks, and a child killed via `kill_on_drop` at task
                // teardown could outlive this process and collide with the next launch.
                // This callback runs on the event-loop thread (not a runtime worker),
                // so `block_on` is safe here; the wait itself is bounded per sidecar
                // in `abort_all_and_wait`.
                tauri::async_runtime::block_on(state.shutdown_all_wallpaper_hosts());
            }
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    /// Command names registered in `generate_handler!` above.
    fn registered_commands() -> BTreeSet<String> {
        let src = include_str!("lib.rs");
        let start = src.find("generate_handler![").expect("handler list") + 18;
        let end = start + src[start..].find(']').expect("handler list end");
        src[start..end]
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("//"))
            .map(|l| {
                l.trim_end_matches(',')
                    .rsplit("::")
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// The frontend's IPC registry (`src/types/ipc.ts`), the single list of commands and events.
    const IPC_TS: &str = include_str!("../../src/types/ipc.ts");

    /// Quoted names inside `export const <name> = [ ... ] as const;` of `ipc.ts`.
    fn ipc_ts_list(name: &str) -> BTreeSet<String> {
        let start = IPC_TS
            .find(&format!("export const {name} = ["))
            .unwrap_or_else(|| panic!("{name} in ipc.ts"));
        let body = &IPC_TS[start..];
        let body = &body[..body.find("] as const").expect("end of list")];
        body.lines()
            .map(str::trim)
            .filter(|l| l.starts_with('\''))
            .filter_map(|l| l.split('\'').nth(1).map(str::to_string))
            .collect()
    }

    #[test]
    fn startup_hotkey_failures_are_tracked_until_cleared() {
        super::clear_startup_hotkey_failures();
        assert!(!super::has_startup_hotkey_failures());
        // Empty shortcuts are not failures.
        super::record_startup_hotkey_failure("  ");
        assert!(!super::has_startup_hotkey_failures());
        super::record_startup_hotkey_failure("Ctrl+Alt+P");
        super::record_startup_hotkey_failure("Ctrl+Alt+P");
        super::record_startup_hotkey_failure("Ctrl+Alt+N");
        assert!(super::has_startup_hotkey_failures());
        assert_eq!(
            super::startup_hotkey_failures(),
            vec!["Ctrl+Alt+P".to_string(), "Ctrl+Alt+N".to_string()],
            "failures are deduplicated, in recording order"
        );
        super::clear_startup_hotkey_failures();
        assert!(!super::has_startup_hotkey_failures());
    }

    #[test]
    fn startup_fail_advice_matches_the_failure_class() {
        // Storage failures keep the free-space/permissions advice...
        assert!(
            super::startup_fail_advice(super::StartupFailKind::Storage).contains("free up space")
        );
        // ...an HTTP-client/TLS init failure must not blame the data folder...
        let client_advice = super::startup_fail_advice(super::StartupFailKind::ClientInit);
        assert!(client_advice.contains("TLS"), "{client_advice}");
        assert!(!client_advice.contains("free up space"), "{client_advice}");
        // ...and other failures get the generic retry/reinstall advice.
        let other_advice = super::startup_fail_advice(super::StartupFailKind::Other);
        assert!(!other_advice.contains("free up space"), "{other_advice}");
        assert!(other_advice.contains("try again"), "{other_advice}");
    }

    #[test]
    fn startup_failure_pending_prevents_exit_so_dialog_thread_owns_the_exit_code() {
        assert!(super::should_prevent_exit_for_startup_failure(true));
        assert!(!super::should_prevent_exit_for_startup_failure(false));
        // Wired into the run loop: `ExitRequested` (closing the Studio
        // window during the pending dialog, before any close gate exists)
        // is prevented while the latch set by `startup_fail_with_handle`
        // stands, leaving the dialog thread's `exit(1)` as the only exit.
        let src = include_str!("lib.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            prod.contains("STARTUP_FAILURE_PENDING.store(true"),
            "the startup-failure path latches the pending flag"
        );
        assert!(
            prod.contains("tauri::RunEvent::ExitRequested"),
            "the run handler intercepts exit requests"
        );
        assert!(
            prod.contains("api.prevent_exit()"),
            "a pending startup failure prevents the exit (no `0` masking)"
        );
        // Adjacency pin (exact lines, like the settings.rs pins): the
        // `prevent_exit` call must sit inside the
        // `should_prevent_exit_for_startup_failure` guard block, a few
        // lines after the `if` — a substring presence check alone would
        // still pass if the call were moved outside (or above) the guard
        // and prevented every exit unconditionally.
        let lines: Vec<&str> = prod.lines().collect();
        let gate = lines
            .iter()
            .position(|l| l.trim() == "if should_prevent_exit_for_startup_failure(")
            .expect("the run handler gates on the startup-failure latch");
        let prevent = lines[gate..]
            .iter()
            .position(|l| l.trim() == "api.prevent_exit();")
            .expect("the guarded block prevents the exit");
        assert!(
            prevent <= 4,
            "prevent_exit sits immediately inside the guard block (found {prevent} lines after it)"
        );
        let gated_block = &lines[gate..gate + prevent];
        assert!(
            !gated_block.iter().any(|l| l.trim() == "}"),
            "no block close between the guard and prevent_exit: the call is inside the guard"
        );
    }

    #[test]
    fn hotkey_registration_retries_only_for_hotkey_field_updates() {
        // Changed pair: register. Same-value save carrying hotkey fields:
        // retry (the recorded startup-failure path). Unrelated patch: skip,
        // so an unregistrable stored shortcut cannot block unrelated saves.
        assert!(super::should_attempt_hotkey_registration(true, false));
        assert!(super::should_attempt_hotkey_registration(false, true));
        assert!(super::should_attempt_hotkey_registration(true, true));
        assert!(!super::should_attempt_hotkey_registration(false, false));
    }

    #[test]
    fn watcher_state_wait_is_bounded_and_expires_at_the_timeout() {
        use std::time::Duration;
        // Not yet expired below the timeout; expired exactly at it (the
        // consumer stops polling and logs the dropped burst instead of
        // parking forever on a state that was never managed).
        assert!(!super::watcher_state_wait_expired(
            Duration::ZERO,
            super::WATCHER_STATE_RESOLVE_TIMEOUT
        ));
        assert!(!super::watcher_state_wait_expired(
            super::WATCHER_STATE_RESOLVE_TIMEOUT - Duration::from_millis(1),
            super::WATCHER_STATE_RESOLVE_TIMEOUT
        ));
        assert!(super::watcher_state_wait_expired(
            super::WATCHER_STATE_RESOLVE_TIMEOUT,
            super::WATCHER_STATE_RESOLVE_TIMEOUT
        ));
        assert!(super::watcher_state_wait_expired(
            super::WATCHER_STATE_RESOLVE_TIMEOUT * 2,
            super::WATCHER_STATE_RESOLVE_TIMEOUT
        ));
        // The poll cadence fits inside the bound (at least one retry lands
        // before expiry) and the bound is a real wait, not an instant give-up.
        assert!(super::WATCHER_STATE_RESOLVE_POLL < super::WATCHER_STATE_RESOLVE_TIMEOUT);
        assert!(super::WATCHER_STATE_RESOLVE_TIMEOUT >= Duration::from_millis(100));
        // Wired into the consumer: a burst that finds no managed state yet
        // waits on the bounded poll instead of falling through the old
        // drop-on-`None` arm.
        let src = include_str!("lib.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(
            prod.contains("watcher_state_wait_expired("),
            "the watcher consumer resolves state through the bounded wait"
        );
        assert!(
            prod.contains("tokio::time::sleep(WATCHER_STATE_RESOLVE_POLL)"),
            "the resolve wait sleeps between try_state polls"
        );
    }

    #[test]
    fn linux_close_to_hide_needs_a_status_notifier_desktop() {
        for yes in [
            "KDE",
            "KDE-Plasma",
            "plasmawayland",
            "plasmax11",
            "ubuntu-wayland",
            "XFCE",
            "ubuntu:GNOME",
            "LXQt",
            "Unity",
            "COSMIC",
            "cosmic-wayland",
        ] {
            assert!(super::status_notifier_likely_present(yes), "{yes}");
        }
        // Plain GNOME has no watcher by default; Pantheon (elementary OS needs
        // a manual wingpanel plugin) and LXDE (lxpanel is XEmbed-only, its
        // indicator plugin optional) ship none stock; MATE's SNI defaults off
        // and Budgie/Cinnamon/Deepin watcher presence is distro-applet
        // dependent — all excluded (fail safe: no close-to-hide). Empty and
        // unknown values fail safe (off) too.
        for no in [
            "GNOME",
            "Pantheon",
            "LXDE",
            "MATE",
            "Budgie",
            "X-Cinnamon",
            "Deepin",
            // No open suffix rule: a listed prefix plus any hyphenated tail
            // must NOT re-admit pruned flavours (`ubuntu-budgie` & friends)
            // or unverified compounds.
            "Ubuntu-Budgie",
            "Ubuntu-MATE",
            "Ubuntu-Cinnamon",
            "Ubuntu-GNOME",
            "KDE-Wayland",
            "XFCE-Wayland",
            "Unity-Greeter",
            "",
            "unknownde",
            "kdenlive",
        ] {
            assert!(!super::status_notifier_likely_present(no), "{no}");
        }
    }

    #[test]
    fn registered_commands_match_the_frontend_registry() {
        let listed = ipc_ts_list("IPC_COMMANDS");
        assert!(listed.len() > 50, "IPC_COMMANDS parse: {listed:?}");
        assert_eq!(registered_commands(), listed);
    }

    #[test]
    fn event_names_match_the_frontend_registry() {
        // Exact set equality in both directions between the frontend registry
        // and the Rust EVENT_* constants. The expected set is *derived from
        // the defining sources* (models + desktop_host + controls) by
        // scanning their `pub const EVENT_*: &str = "..."` declarations, not
        // hand-listed here: a hand list silently misses a newly added Rust
        // constant (the test kept passing against the stale list while the
        // frontend lacked the event), whereas the scan ripples a new
        // constant into this comparison automatically and fails until the
        // frontend registers it. The per-file declaration count is pinned
        // against the scan yield, so a declaration whose shape drifts away
        // from the single-line `= "..."` form fails loudly instead of
        // quietly dropping out of the expected set.
        fn scan_event_constants(src: &str) -> BTreeSet<String> {
            let declared = src
                .lines()
                .map(str::trim)
                .filter(|line| line.starts_with("pub const EVENT_"))
                .count();
            let scanned: BTreeSet<String> = src
                .lines()
                .map(str::trim)
                .filter_map(|line| {
                    let rest = line.strip_prefix("pub const EVENT_")?;
                    let (_, quoted) = rest.split_once("= \"")?;
                    let (value, _) = quoted.split_once('"')?;
                    Some(value.to_string())
                })
                .collect();
            assert_eq!(
                scanned.len(),
                declared,
                "every EVENT_* declaration must scan to exactly one value \
                 (single-line `pub const EVENT_*: &str = \"...\"` form)"
            );
            assert!(
                !scanned.is_empty(),
                "an EVENT_*-defining source must yield at least one constant"
            );
            scanned
        }
        let listed = ipc_ts_list("IPC_EVENTS");
        let expected: BTreeSet<String> = [
            scan_event_constants(include_str!("models.rs")),
            scan_event_constants(include_str!("desktop_host.rs")),
            scan_event_constants(include_str!("controls.rs")),
        ]
        .into_iter()
        .flatten()
        .collect();
        assert_eq!(listed, expected);
        // The scan must agree with the live constants too: every scanned
        // value is asserted by the equality above, and these sentinels (one
        // per defining source) pin that the files scanned are the ones the
        // constants actually live in.
        for sentinel in [
            crate::models::EVENT_SYSTEM_POWER,
            crate::desktop_host::EVENT_MONITORS_CHANGED,
            crate::controls::EVENT_SELECTED_MONITOR,
        ] {
            assert!(
                expected.contains(sentinel),
                "{sentinel} must come out of the source scan"
            );
        }
    }

    #[test]
    fn tauri_config_has_required_windows_and_csp() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = conf["app"]["security"]["csp"].as_str().unwrap();
        let img_src = csp
            .split(';')
            .map(str::trim)
            .find(|d| d.starts_with("img-src"))
            .unwrap();
        assert!(
            !img_src.contains("cloudfront"),
            "no wildcard CDN tenant in img-src"
        );
        assert!(img_src.contains("https://*.steamusercontent.com"));
        let labels: Vec<&str> = conf["app"]["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["label"].as_str().unwrap())
            .collect();
        // The tray popover is built on first use (`tray.rs`), not at launch.
        assert_eq!(labels, ["main"]);

        assert_eq!(
            capability(include_str!("../capabilities/main.json"))["windows"],
            serde_json::json!(["main"])
        );
        assert_eq!(
            capability(include_str!("../capabilities/tray.json"))["windows"],
            serde_json::json!(["tray-popover"])
        );
    }

    fn capability(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    /// Sentinel for a permission entry in a shape this parser does not
    /// understand (neither a string nor an object with a string
    /// `identifier`). It starts with `allow-` so it survives the filter
    /// below and fails the exact/subset comparisons in the capability
    /// tests — fail closed: an unrecognized entry shape (e.g. a future
    /// capability entry form in the tray file) must never parse as
    /// "not granted".
    const UNEXPECTED_PERMISSION_SHAPE: &str = "allow-\u{0}unexpected-permission-shape";

    /// `allow-<command>` permissions granted by a capability file.
    /// Entries may be plain strings (`"allow-<command>"`) or object-form
    /// (`{"identifier": "allow-<command>", ...}`); both name the granted
    /// permission by their string/`identifier`. Any other shape yields
    /// [`UNEXPECTED_PERMISSION_SHAPE`] (see its doc).
    fn granted_commands(text: &str) -> BTreeSet<String> {
        capability(text)["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| match p {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Object(obj) => obj
                    .get("identifier")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(UNEXPECTED_PERMISSION_SHAPE)
                    .to_string(),
                _ => UNEXPECTED_PERMISSION_SHAPE.to_string(),
            })
            .filter(|p| p.starts_with("allow-"))
            .collect()
    }

    #[test]
    fn granted_commands_reads_object_form_and_fails_closed_on_unknown_shapes() {
        let text = r#"{"permissions": [
            "allow-foo",
            {"identifier": "allow-bar", "allow": [{"path": "/tmp"}]},
            {"identifier": "core:window:allow-close"},
            "core:event:allow-listen",
            42,
            {"allow": []},
            ["allow-nested"]
        ]}"#;
        let granted = granted_commands(text);
        // String and object forms both count; `core:` grants are filtered
        // out by the `allow-` prefix exactly as before.
        assert!(granted.contains("allow-foo"), "{granted:?}");
        assert!(granted.contains("allow-bar"), "{granted:?}");
        assert!(!granted.iter().any(|p| p.contains("core:")), "{granted:?}");
        // Unexpected shapes fail closed with the sentinel, which no
        // expected/subset set can contain.
        assert!(
            granted.contains(UNEXPECTED_PERMISSION_SHAPE),
            "unknown shapes must produce the fail-closed sentinel: {granted:?}"
        );
        assert!(
            !granted.is_subset(&BTreeSet::from([
                "allow-foo".to_string(),
                "allow-bar".to_string()
            ])),
            "the sentinel must break subset tests"
        );
    }

    /// Command names in the `APP_COMMANDS` app ACL manifest of `build.rs`.
    fn manifest_commands() -> BTreeSet<String> {
        let src = include_str!("../build.rs");
        let start = src
            .find("APP_COMMANDS: &[&str] = &[")
            .expect("APP_COMMANDS");
        let end = start + src[start..].find("];").expect("APP_COMMANDS end");
        src[start..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn app_acl_manifest_covers_every_registered_command() {
        // With an app manifest Tauri ACL-checks every app command, so a command missing here
        // would be unreachable from the Studio, and one missing from the handler list would
        // grant a permission for nothing.
        assert_eq!(manifest_commands(), registered_commands());

        let granted = granted_commands(include_str!("../capabilities/main.json"));
        let expected: BTreeSet<String> = registered_commands()
            .iter()
            .map(|c| format!("allow-{}", c.replace('_', "-")))
            .collect();
        assert_eq!(granted, expected);
    }

    #[test]
    fn tray_capability_is_a_small_subset_of_studio() {
        let studio = granted_commands(include_str!("../capabilities/main.json"));
        let tray_text = include_str!("../capabilities/tray.json");
        let tray = granted_commands(tray_text);
        assert!(tray.is_subset(&studio));
        // What TrayApp / the store call from the popover; anything else must stay Studio-only.
        let needed: BTreeSet<String> = [
            "photo_get_status",
            "photo_rotate_next",
            "photo_retry_now",
            "photo_set_favorite",
            "photo_blacklist_and_skip",
            "library_list_wallpapers",
            "monitors_list",
            "monitor_apply_wallpaper",
            "playback_set_paused",
            "playback_next",
            "application_is_trusted",
            "application_fingerprint",
            "application_set_trusted",
            "settings_get",
        ]
        .iter()
        .map(|c| format!("allow-{}", c.replace('_', "-")))
        .collect();
        assert_eq!(tray, needed);
        let all = capability(tray_text)["permissions"].to_string();
        for forbidden in [
            "dialog:",
            "updater:",
            "autostart:",
            "process:",
            "allow-close",
            "allow-minimize",
            "shell:default",
        ] {
            assert!(!all.contains(forbidden), "tray must not grant {forbidden}");
        }
    }

    #[test]
    fn no_capability_reaches_wallpaper_webviews() {
        // `wallpaper-*` windows run untrusted Workshop JavaScript: no capability file may name
        // them, directly or through a glob pattern.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let caps: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()));
            files += 1;
            // Both keys are optional in Tauri's capability schema, so an
            // absent key is not by itself a failure — but a present key
            // must be an array of strings, and at least one entry per
            // file must actually be checked. Previously a missing or
            // non-array key and a non-string entry (via
            // `unwrap_or_default`) silently checked nothing and passed.
            let mut checked = 0;
            for key in ["windows", "webviews"] {
                let Some(value) = caps.get(key) else {
                    continue;
                };
                let targets = value.as_array().unwrap_or_else(|| {
                    panic!("{}: {key} must be an array, got {value}", path.display())
                });
                for target in targets {
                    let w = target.as_str().unwrap_or_else(|| {
                        panic!(
                            "{}: {key} entries must be strings, got {target}",
                            path.display()
                        )
                    });
                    checked += 1;
                    assert!(
                        !w.contains(['*', '?', '[']) && !w.starts_with("wallpaper"),
                        "{} grants {key} '{w}'",
                        path.display()
                    );
                }
            }
            assert!(
                checked > 0,
                "{}: no windows/webviews entries checked (missing or empty arrays)",
                path.display()
            );
            assert!(caps.get("remote").is_none(), "no remote capabilities");
        }
        assert!(files >= 1);
        let label = crate::wallpaper_webview::wallpaper_window_label("DISPLAY-1");
        assert!(!["main", "tray-popover"].contains(&label.as_str()));
    }
}
