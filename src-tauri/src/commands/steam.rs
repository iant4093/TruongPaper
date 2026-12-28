//! Steam Workshop & Wallpaper Engine commands:
//! `steam_inspect_url`, `steam_download_workshop_item`, `steam_login_qr`,
//! `steam_login_credentials`, `steam_submit_2fa_code`, `steam_logout`, `steam_sync_local_folders`.
//!
//! Wraps `truongpaper-steam`: argument builders (`commands`), the DepotDownloader sidecar runner,
//! public metadata client and local Steam folder sync. The saved account name lives in the
//! single keychain vault (`secrets.rs`, key `steam_username`); passwords are never stored.

use crate::commands::library::list_items;
use crate::db;
use crate::models::{
    Need2FaPayload, QrMatrixPayload, SteamDownloadProgress, WallpaperItem,
    EVENT_STEAM_DOWNLOAD_PROGRESS, EVENT_STEAM_NEED_2FA, EVENT_STEAM_QR_MATRIX,
};
use crate::secrets::VAULT;
use crate::state::AppState;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::{mpsc, Notify};
use truongpaper_steam::{
    core_assets_bootstrap_args, core_assets_bootstrapped, fetch_workshop_preview,
    find_local_we_core_assets_dir, parse_workshop_url_or_id, password_login_args,
    pubfile_download_args, qr_login_args, run_depot_downloader_sidecar, validate_password,
    write_core_assets_filelist, SidecarEvent, SidecarHandle, WorkshopPreview,
    DEFAULT_MAX_DOWNLOADS,
};

const SECRET_STEAM_USERNAME: &str = "steam_username";
/// Sidecar name as declared in `tauri.conf.json` `bundle.externalBin`.
const SIDECAR_NAME: &str = "DepotDownloader";

/// Running DepotDownloader processes and the 2FA code channel of the interactive one.
#[derive(Default)]
pub struct SteamSession {
    working_dir: PathBuf,
    downloads: Mutex<HashMap<String, Arc<Notify>>>,
    two_fa_tx: Mutex<Option<(u64, mpsc::Sender<String>)>>,
    tasks: Mutex<HashMap<u64, (tokio::task::AbortHandle, SidecarHandle)>>,
    /// Task ids of sign-in runs, so a closed sign-in window can stop its QR session.
    logins: Mutex<HashSet<u64>>,
    /// A core assets bootstrap is running.
    bootstrapping: std::sync::atomic::AtomicBool,
    /// Whether the old keychain copy of the account name has been looked up this launch.
    legacy_checked: std::sync::atomic::AtomicBool,
    next_id: AtomicU64,
}

/// DepotDownloader keeps refreshing the QR code and reconnecting. Stop after this long.
const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
const SIGN_IN_CANCELLED: &str = "Steam sign-in was cancelled.";

/// A download whose sidecar prints nothing for this long, and whose files stopped changing, is
/// stuck and gets killed. DepotDownloader prints progress only when a whole file is done, so a
/// single large file is silent for minutes while it downloads.
const DOWNLOAD_INACTIVITY: std::time::Duration = std::time::Duration::from_secs(180);
const DOWNLOAD_CANCELLED: &str = "Download cancelled.";

/// Limits for one sidecar run. `Default` means none.
#[derive(Default)]
struct SidecarLimits {
    /// Kill the process when no event arrives for this long (and `watch_dir` did not change).
    inactivity: Option<std::time::Duration>,
    /// Folder the sidecar writes into: while its files keep changing the run is not stalled.
    watch_dir: Option<PathBuf>,
    /// Kill the process when notified.
    cancel: Option<Arc<Notify>>,
}

/// Total size and newest modification time of the files under `dir` (bounded walk), so a
/// download that writes without printing still counts as alive.
fn folder_activity(dir: &Path) -> (u64, Option<std::time::SystemTime>) {
    const MAX_ENTRIES: usize = 20_000;
    let (mut bytes, mut newest, mut seen) = (0u64, None, 0usize);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return (bytes, newest);
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            // Not `entry.metadata()`: on Windows that comes from the directory listing, which
            // does not change while DepotDownloader keeps the (preallocated) file open.
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            bytes = bytes.saturating_add(meta.len());
            if let Ok(modified) = meta.modified() {
                newest = newest.max(Some(modified));
            }
        }
    }
    (bytes, newest)
}

/// [`folder_activity`] off the async runtime; `None` without a folder.
async fn watch_activity(dir: Option<&Path>) -> Option<(u64, Option<std::time::SystemTime>)> {
    let dir = dir?.to_path_buf();
    tokio::task::spawn_blocking(move || folder_activity(&dir))
        .await
        .ok()
}

struct DownloadGuard<'a> {
    downloads: &'a Mutex<HashMap<String, Arc<Notify>>>,
    id: String,
    cancel: Arc<Notify>,
}

impl Drop for DownloadGuard<'_> {
    fn drop(&mut self) {
        self.downloads.lock().remove(&self.id);
    }
}

impl SteamSession {
    fn track_download(&self, id: &str) -> Result<DownloadGuard<'_>, String> {
        let cancel = Arc::new(Notify::new());
        {
            let mut downloads = self.downloads.lock();
            if downloads.contains_key(id) {
                return Err("This wallpaper is already downloading.".into());
            }
            downloads.insert(id.to_owned(), Arc::clone(&cancel));
        }
        Ok(DownloadGuard {
            downloads: &self.downloads,
            id: id.to_owned(),
            cancel,
        })
    }

    /// Stops a running download. Returns false when none is running for `id`.
    pub fn cancel_download(&self, id: &str) -> bool {
        match self.downloads.lock().get(id) {
            Some(cancel) => {
                cancel.notify_one();
                true
            }
            None => false,
        }
    }

    pub fn new(working_dir: PathBuf) -> Self {
        Self {
            working_dir,
            ..Self::default()
        }
    }

    fn register(
        &self,
        handle: tokio::task::AbortHandle,
        child: SidecarHandle,
        two_fa: Option<mpsc::Sender<String>>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.tasks.lock().insert(id, (handle, child));
        if let Some(two_fa) = two_fa {
            *self.two_fa_tx.lock() = Some((id, two_fa));
            self.logins.lock().insert(id);
        }
        id
    }

    /// Stops every running sign-in. Downloads keep running.
    pub fn cancel_logins(&self) {
        let ids: Vec<u64> = self.logins.lock().drain().collect();
        let mut tasks = self.tasks.lock();
        for id in ids {
            if let Some((handle, _)) = tasks.remove(&id) {
                handle.abort();
            }
        }
        *self.two_fa_tx.lock() = None;
    }

    fn unregister(&self, id: u64) {
        self.tasks.lock().remove(&id);
        self.logins.lock().remove(&id);
        let mut tx = self.two_fa_tx.lock();
        if tx.as_ref().is_some_and(|(owner, _)| *owner == id) {
            *tx = None;
        }
    }

    fn two_fa_sender(&self) -> Option<mpsc::Sender<String>> {
        self.two_fa_tx.lock().as_ref().map(|(_, tx)| tx.clone())
    }

    // The registry also covers GGNetwork and the install after a sidecar exits.
    pub fn is_busy(&self) -> bool {
        !self.downloads.lock().is_empty() || !self.tasks.lock().is_empty()
    }

    /// Kills every sidecar process right away and aborts its task. The kill does not wait for
    /// the async runtime, which may not get to drop an aborted task when the app exits.
    pub fn abort_all(&self) {
        for (_, (handle, child)) in self.tasks.lock().drain() {
            child.kill();
            handle.abort();
        }
        self.logins.lock().clear();
        *self.two_fa_tx.lock() = None;
    }
}

/// Candidate sidecar locations, in priority order:
/// 1. next to the app executable (bundled app, and `tauri dev` which copies `externalBin` into
///    `target/<profile>/` with the target-triple suffix stripped);
/// 2. the un-bundled `src-tauri/bin/DepotDownloader-<triple>` produced by
///    `npm run bundle:depotdownloader` (debug builds only).
pub fn sidecar_candidates(
    exe_dir: Option<&Path>,
    manifest_dir: &Path,
    target_triple: Option<&str>,
    include_dev_path: bool,
) -> Vec<PathBuf> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let mut out = Vec::new();
    if let Some(dir) = exe_dir {
        out.push(dir.join(format!("{SIDECAR_NAME}{suffix}")));
    }
    if include_dev_path {
        if let Some(triple) = target_triple {
            out.push(
                manifest_dir
                    .join("bin")
                    .join(format!("{SIDECAR_NAME}-{triple}{suffix}")),
            );
        }
    }
    out
}

fn resolve_sidecar() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().ok();
    let triple = tauri::utils::platform::target_triple().ok();
    let candidates = sidecar_candidates(
        exe.as_deref().and_then(Path::parent),
        Path::new(env!("CARGO_MANIFEST_DIR")),
        triple.as_deref(),
        cfg!(debug_assertions),
    );
    candidates
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| {
            "DepotDownloader sidecar not found; run `npm run bundle:depotdownloader`".to_string()
        })
}

struct Stalled;

/// Next event, or `Stalled` when nothing arrives within `limit`.
async fn recv_within<T>(
    rx: &mut mpsc::Receiver<T>,
    limit: Option<std::time::Duration>,
) -> Result<Option<T>, Stalled> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, rx.recv())
            .await
            .map_err(|_| Stalled),
        None => Ok(rx.recv().await),
    }
}

async fn wait_cancel(cancel: Option<&Notify>) {
    match cancel {
        Some(cancel) => cancel.notified().await,
        None => std::future::pending().await,
    }
}

/// Runs DepotDownloader with `args`, feeding every [`SidecarEvent`] to `on_event` on the
/// calling task. The process is killed if the app shuts down (`SteamSession::abort_all`).
async fn run_sidecar(
    session: &Arc<SteamSession>,
    args: Vec<String>,
    signing_in: bool,
    password: Option<String>,
    limits: SidecarLimits,
    mut on_event: impl FnMut(SidecarEvent) + Send,
) -> Result<(), String> {
    let bin = resolve_sidecar()?;
    if signing_in {
        // Only one sign-in at a time, so an old QR session cannot reopen the window later.
        session.cancel_logins();
    }
    let working_dir = session.working_dir.clone();
    let (two_fa_tx, two_fa_rx) = mpsc::channel::<String>(4);
    let (event_tx, mut event_rx) = mpsc::channel::<SidecarEvent>(64);
    let child = SidecarHandle::default();
    let task_child = child.clone();
    let task = tokio::spawn(async move {
        run_depot_downloader_sidecar(
            &bin,
            &working_dir,
            &args,
            signing_in.then_some(two_fa_rx),
            password,
            signing_in.then_some(SIGN_IN_TIMEOUT + std::time::Duration::from_secs(5)),
            event_tx,
            task_child,
        )
        .await
        .map_err(|e| e.to_string())
    });
    let id = session.register(task.abort_handle(), child, signing_in.then_some(two_fa_tx));
    let mut activity = watch_activity(limits.watch_dir.as_deref()).await;
    loop {
        let next = tokio::select! {
            next = recv_within(&mut event_rx, limits.inactivity) => next,
            () = wait_cancel(limits.cancel.as_deref()) => {
                task.abort();
                let _ = task.await;
                session.unregister(id);
                return Err(DOWNLOAD_CANCELLED.into());
            }
        };
        let ev = match next {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(Stalled) => {
                // Silent but still writing files: keep waiting.
                let now = watch_activity(limits.watch_dir.as_deref()).await;
                if now.is_some() && now != activity {
                    activity = now;
                    continue;
                }
                task.abort();
                let _ = task.await;
                session.unregister(id);
                return Err("The download stopped responding. Try again.".into());
            }
        };
        if signing_in && ev == SidecarEvent::Authenticated {
            // The token is saved before Steam confirms the session. End the
            // manifest probe here so sign-in does not depend on a depot license.
            task.abort();
            let _ = task.await;
            session.unregister(id);
            return Ok(());
        }
        on_event(ev);
    }
    let res = task.await;
    session.unregister(id);
    match res {
        Ok(Ok(())) if signing_in => {
            Err("Steam ended the sign-in without confirming the session.".into())
        }
        Ok(r) => r,
        Err(err) if err.is_cancelled() && signing_in => Err(SIGN_IN_CANCELLED.into()),
        Err(err) if err.is_cancelled() => Err("Steam task was cancelled".into()),
        Err(err) => Err(err.to_string()),
    }
}

/// Maps sidecar auth events to the `steam-auth://*` channels.
pub fn auth_event_payload(ev: &SidecarEvent) -> Option<(&'static str, serde_json::Value)> {
    match ev {
        SidecarEvent::QrMatrix(matrix) => Some((
            EVENT_STEAM_QR_MATRIX,
            serde_json::to_value(QrMatrixPayload {
                matrix: matrix.clone(),
            })
            .ok()?,
        )),
        SidecarEvent::Need2Fa { kind, prompt } => Some((
            EVENT_STEAM_NEED_2FA,
            serde_json::to_value(Need2FaPayload {
                kind,
                prompt: prompt.clone(),
            })
            .ok()?,
        )),
        _ => None,
    }
}

fn emit_auth(app: &AppHandle, ev: &SidecarEvent) {
    if let Some((name, payload)) = auth_event_payload(ev) {
        let _ = app.emit(name, payload);
    }
}

fn saved_username(session: &SteamSession) -> Result<String, String> {
    session
        .account()
        .ok_or_else(|| "Sign in to Steam first (QR code or username/password)".to_string())
}

/// The Steam account name is not a secret (DepotDownloader keeps the real sign-in token in
/// its own folder), so it lives in a plain file. Reading the keychain made macOS ask for the
/// login password every time a rebuilt, ad-hoc signed app checked who was signed in.
const ACCOUNT_FILE: &str = "account-name.txt";

impl SteamSession {
    fn account_path(&self) -> PathBuf {
        self.working_dir.join(ACCOUNT_FILE)
    }

    /// Saved account name. Older builds kept it in the keychain; it is moved once.
    pub fn account(&self) -> Option<String> {
        if let Ok(name) = std::fs::read_to_string(self.account_path()) {
            let name = name.trim();
            return (!name.is_empty()).then(|| name.to_string());
        }
        if !self.legacy_checked.swap(true, Ordering::Relaxed) {
            if let Ok(Some(name)) = VAULT.get(SECRET_STEAM_USERNAME) {
                let _ = self.set_account(Some(&name));
                return Some(name);
            }
        }
        None
    }

    pub fn set_account(&self, name: Option<&str>) -> Result<(), String> {
        let path = self.account_path();
        match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => {
                std::fs::create_dir_all(&self.working_dir).map_err(|e| e.to_string())?;
                std::fs::write(&path, name).map_err(|e| e.to_string())
            }
            None => match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        }
    }
}

/// A cancelled download is not a failure: the UI drops it instead of showing a red card.
fn progress_state_for_error(err: &str) -> &'static str {
    if err == DOWNLOAD_CANCELLED {
        "cancelled"
    } else {
        "error"
    }
}

fn emit_progress(
    app: &AppHandle,
    workshop_id: &str,
    title: &str,
    pct: f32,
    state: &'static str,
    error: Option<String>,
) {
    let _ = app.emit(
        EVENT_STEAM_DOWNLOAD_PROGRESS,
        SteamDownloadProgress {
            workshop_id: workshop_id.to_string(),
            title: title.to_string(),
            progress_percent: pct.clamp(0.0, 100.0),
            state,
            error,
        },
    );
}

/// `<wallpapers>/workshop-staging/<id>`: a sibling of the library root, so scans never list it.
fn staging_dir_for(workshop_root: &Path, id: &str) -> PathBuf {
    sibling_dir(workshop_root, "workshop-staging").join(id)
}

fn backup_dir_for(workshop_root: &Path, id: &str) -> PathBuf {
    sibling_dir(workshop_root, "workshop-backup").join(id)
}

fn sibling_dir(workshop_root: &Path, name: &str) -> PathBuf {
    workshop_root.parent().unwrap_or(workshop_root).join(name)
}

/// Cleans up after an install that did not finish: a `workshop-backup/<id>` whose item is gone
/// is moved back (the app stopped mid-swap), any other backup is deleted, and staging folders
/// no running download owns are deleted. Errors are ignored; the next download tries again.
fn recover_install_leftovers(workshop_root: &Path, active: &[String]) {
    let entries = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect::<Vec<_>>()
    };
    for entry in entries(sibling_dir(workshop_root, "workshop-backup")) {
        let target = workshop_root.join(entry.file_name());
        if target.exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        } else {
            let _ = std::fs::create_dir_all(workshop_root);
            let _ = std::fs::rename(entry.path(), &target);
        }
    }
    for entry in entries(sibling_dir(workshop_root, "workshop-staging")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `.guest-*` temp folders belong to GGNetwork downloads that may still be running.
        if !name.starts_with('.') && !active.contains(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Runs once at launch, before any download or import can start. Besides
/// [`recover_install_leftovers`], it deletes the hidden `.guest-*` folders of GGNetwork
/// downloads and the temp folders of local imports that a quit or crash left behind (the
/// per-download cleanup must keep them, as they may belong to a running download).
pub fn recover_leftovers_at_launch(workshop_root: &Path, local_root: &Path) {
    recover_install_leftovers(workshop_root, &[]);
    let staging = std::fs::read_dir(sibling_dir(workshop_root, "workshop-staging"));
    for entry in staging.into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(".guest-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    truongpaper_steam::local_import::recover_leftovers(local_root);
}

/// Replaces `target` with the finished `staged` folder. The old `target` is kept in `backup`
/// until the swap succeeds and restored if it does not.
fn install_staged(staged: &Path, target: &Path, backup: &Path) -> std::io::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.exists()) {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_dir_all(backup);
    let had_old = target.exists();
    if had_old {
        if let Some(parent) = backup.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(target, backup)?;
    }
    if let Err(err) = std::fs::rename(staged, target) {
        if had_old {
            let _ = std::fs::rename(backup, target);
        }
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(backup);
    Ok(())
}

/// Scans `<app_data>/wallpapers/workshop` + local Steam `431960` folders into the library.
/// An offline folder disappears from list_items, but keeps its settings,
/// playlists and monitor assignments until an explicit library removal.
type ScanResult = (Vec<WallpaperItem>, crate::commands::backup::AppliedSources);

async fn sync_with_steam_roots(
    state: &AppState,
    steam_roots: fn() -> Vec<PathBuf>,
) -> Result<ScanResult, String> {
    let root = state.workshop_dir();
    let local_root = crate::commands::library::local_dir(state);
    let existing: HashMap<String, db::WallpaperRow> = db::list_wallpapers(&state.db.lock())?
        .into_iter()
        .map(|r| (r.wallpaper_id.clone(), r))
        .collect();
    let (found, local, discovered) = tokio::task::spawn_blocking(move || {
        let mut roots = Vec::new();
        if root.is_dir() {
            roots.push(root);
        }
        roots.extend(steam_roots());
        let found = truongpaper_steam::local_sync::scan_workshop_roots(&roots);
        let local = truongpaper_steam::local_import::scan_local_root(&local_root);
        let discovered: Vec<_> = found.iter().map(|w| w.wallpaper_id.clone()).collect();
        let found: Vec<_> = found
            .into_iter()
            .filter(|w| !row_matches(existing.get(&w.wallpaper_id), w, Some(&w.workshop_id)))
            .collect();
        let local: Vec<_> = local
            .into_iter()
            .filter(|w| !row_matches(existing.get(&w.wallpaper_id), w, None))
            .collect();
        (found, local, discovered)
    })
    .await
    .map_err(|e| e.to_string())?;
    // One transaction: thousands of autocommits would hold the lock for seconds.
    let restored = {
        let conn = state.db.lock();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        for w in &found {
            db::upsert_discovered(&tx, w)?;
        }
        for w in &local {
            crate::commands::library::upsert_local(&tx, w)?;
        }
        let restored = crate::commands::backup::restore_registered(
            &tx,
            discovered.iter().map(String::as_str),
            &state.host,
        )?;
        tx.commit().map_err(|e| e.to_string())?;
        restored
    };
    Ok((list_items(state).await?, restored))
}

/// `true` when the stored row already says what the scan found.
fn row_matches(
    row: Option<&db::WallpaperRow>,
    w: &truongpaper_steam::local_sync::DiscoveredWorkshopWallpaper,
    workshop_id: Option<&str>,
) -> bool {
    row.is_some_and(|r| {
        r.workshop_id.as_deref() == workshop_id
            && r.title == w.title
            && r.wallpaper_type == w.r#type
            && r.install_dir == w.install_dir
            && r.preview_path.as_deref() == Some(w.preview_path.as_str())
            && r.bytes == w.bytes
            && r.audio_reactive == w.audio_reactive
    })
}

/// Register only the completed item. Full scans run on Refresh library.
async fn sync_installed_item(
    state: &AppState,
    dir: PathBuf,
    folder: String,
) -> Result<crate::commands::backup::AppliedSources, String> {
    let found = tokio::task::spawn_blocking(move || {
        truongpaper_steam::local_sync::read_item_dir(&dir, &folder)
    })
    .await
    .map_err(|e| e.to_string())?
    .ok_or("Download finished but the item has no readable project.json")?;
    let conn = state.db.lock();
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    db::upsert_discovered(&tx, &found)?;
    let restored = crate::commands::backup::restore_registered(
        &tx,
        [found.wallpaper_id.as_str()],
        &state.host,
    )?;
    tx.commit().map_err(|e| e.to_string())?;
    state.library.invalidate(Path::new(&found.install_dir));
    Ok(restored)
}

/// First-run Wallpaper Engine core `assets/` bootstrap (skipped when a local WE install exists).
async fn bootstrap_core_assets_if_needed(session: Arc<SteamSession>, root: PathBuf, user: String) {
    // Several downloads can finish while one bootstrap is still running.
    if session.bootstrapping.swap(true, Ordering::AcqRel) {
        return;
    }
    struct Done<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _done = Done(&session.bootstrapping);
    let needed = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || {
            !core_assets_bootstrapped(&root) && find_local_we_core_assets_dir().is_none()
        })
        .await
        .unwrap_or(false)
    };
    if !needed {
        return;
    }
    let args = match write_core_assets_filelist(&root)
        .map_err(|e| e.to_string())
        .and_then(|list| core_assets_bootstrap_args(&user, &list, &root).map_err(|e| e.to_string()))
    {
        Ok(a) => a,
        Err(err) => {
            tracing::warn!("core assets bootstrap skipped: {err}");
            return;
        }
    };
    let limits = SidecarLimits {
        inactivity: Some(DOWNLOAD_INACTIVITY),
        watch_dir: Some(root.clone()),
        cancel: None,
    };
    match run_sidecar(&session, args, false, None, limits, |_| {}).await {
        Ok(()) => {
            if let Err(err) = truongpaper_steam::mark_core_assets_bootstrapped(&root) {
                tracing::warn!("could not record the finished core assets bootstrap: {err}");
            }
        }
        Err(err) => tracing::warn!("core assets bootstrap failed: {err}"),
    }
}

#[tauri::command]
pub async fn steam_inspect_url(
    state: State<'_, AppState>,
    url_or_id: String,
) -> Result<WorkshopPreview, String> {
    fetch_workshop_preview(&state.http, &url_or_id)
        .await
        .map_err(|e| e.to_string())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkshopDownloadSource {
    Steam,
    #[serde(rename = "ggnetwork")]
    GgNetwork,
}

/// Downloads a Workshop item into `<app_data>/wallpapers/workshop/<id>` and adds it to the
/// library. Returns the new `wallpaperId` (`workshop:<id>`).
#[tauri::command]
pub async fn steam_download_workshop_item(
    app: AppHandle,
    state: State<'_, AppState>,
    url_or_id: String,
    source: Option<WorkshopDownloadSource>,
) -> Result<String, String> {
    let workshop_id = parse_workshop_url_or_id(&url_or_id).map_err(|e| e.to_string())?;
    let download_guard = state.steam.track_download(&workshop_id)?;
    let username = match source.unwrap_or(WorkshopDownloadSource::Steam) {
        WorkshopDownloadSource::Steam => Some(saved_username(&state.steam)?),
        WorkshopDownloadSource::GgNetwork => None,
    };
    let title = match fetch_workshop_preview(&state.http, &workshop_id).await {
        Ok(preview) => preview.title,
        Err(err) if username.is_none() => return Err(err.to_string()),
        Err(_) => workshop_id.clone(),
    };
    let out_dir = state.workshop_dir().join(&workshop_id);
    // Files land in a staging folder outside the library root and replace `out_dir` only once
    // complete, so a failed or cancelled (re)download never leaves a half-written item.
    let staging_dir = staging_dir_for(&state.workshop_dir(), &workshop_id);
    let backup_dir = backup_dir_for(&state.workshop_dir(), &workshop_id);
    // Never recover or clear another in-flight install's backup. Launch
    // recovery handles orphans, and this attempt owns only its own ID.
    if !out_dir.exists() && backup_dir.is_dir() {
        tokio::fs::create_dir_all(state.workshop_dir())
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::rename(&backup_dir, &out_dir)
            .await
            .map_err(|e| e.to_string())?;
    }
    let existed = out_dir.exists();
    let staging = staging_dir.clone();
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging)).await;
    emit_progress(&app, &workshop_id, &title, 0.0, "downloading", None);

    let download = async {
        if let Some(username) = username.as_deref() {
            tokio::fs::create_dir_all(&staging_dir)
                .await
                .map_err(|e| e.to_string())?;
            let args =
                pubfile_download_args(&workshop_id, username, &staging_dir, DEFAULT_MAX_DOWNLOADS)
                    .map_err(|e| e.to_string())?;
            let limits = SidecarLimits {
                inactivity: Some(DOWNLOAD_INACTIVITY),
                watch_dir: Some(staging_dir.clone()),
                cancel: Some(Arc::clone(&download_guard.cancel)),
            };
            run_sidecar(&state.steam, args, false, None, limits, |ev| match &ev {
                SidecarEvent::ProgressPercent(pct) => {
                    emit_progress(&app, &workshop_id, &title, *pct, "downloading", None);
                }
                other => emit_auth(&app, other),
            })
            .await?;
        } else {
            let guest = truongpaper_steam::guest_download::download_guest_workshop(
                &workshop_id,
                &staging_dir,
                |pct| {
                    emit_progress(&app, &workshop_id, &title, pct, "downloading", None);
                },
            );
            tokio::select! {
                res = guest => res.map_err(|e| e.to_string())?,
                () = download_guard.cancel.notified() => return Err(DOWNLOAD_CANCELLED.to_string()),
            }
        }

        let wallpaper_id = format!("workshop:{workshop_id}");
        let (staged, target, backup) = (staging_dir.clone(), out_dir.clone(), backup_dir.clone());
        let folder = workshop_id.clone();
        // Re-downloading the wallpaper on screen: let go of its files first (Windows cannot
        // rename a folder with open files) and show it again afterwards.
        let showing = if existed {
            crate::commands::library::release_wallpaper_files(&app, &state, &wallpaper_id).await?
        } else {
            Vec::new()
        };
        let guard = crate::commands::library::lock_wallpaper_changes(&wallpaper_id).await;
        if !state.host.monitors_showing(&wallpaper_id).is_empty() {
            drop(guard);
            crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing)
                .await;
            return Err(
                "This wallpaper was selected during installation. Please try again.".into(),
            );
        }
        state.host.unmount_if(&wallpaper_id);
        let from_mirror = username.is_none();
        let installed = tokio::task::spawn_blocking(move || {
            let Some(found) = truongpaper_steam::local_sync::read_item_dir(&staged, &folder) else {
                return Err(
                    "Download finished but the item has no readable project.json".to_string(),
                );
            };
            // Workshop tags can be wrong: a program from the third-party mirror is never installed.
            if from_mirror && found.r#type == "application" {
                return Err(
                    "This wallpaper is a program. Download it with Steam instead of GGNetwork."
                        .to_string(),
                );
            }
            truongpaper_steam::local_import::validate_entry(&staged, &found)
                .map_err(|e| e.to_string())?;
            crate::commands::library::with_io_retry(|| install_staged(&staged, &target, &backup))
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result);
        let restored = match installed {
            Ok(()) => sync_installed_item(&state, out_dir.clone(), workshop_id.clone()).await,
            Err(e) => Err(e),
        };
        drop(guard);
        crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing).await;
        crate::commands::backup::refresh_restored_displays(&app, &state, restored?).await;
        Ok(wallpaper_id)
    }
    .await;

    match download {
        Ok(wallpaper_id) => {
            emit_progress(&app, &workshop_id, &title, 100.0, "completed", None);
            if let Some(username) = username {
                tauri::async_runtime::spawn(bootstrap_core_assets_if_needed(
                    Arc::clone(&state.steam),
                    state.core_assets_root(),
                    username,
                ));
            }
            Ok(wallpaper_id)
        }
        Err(err) => {
            let staging = staging_dir.clone();
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging)).await;
            let state = progress_state_for_error(&err);
            let detail = (state == "error").then(|| err.clone());
            emit_progress(&app, &workshop_id, &title, 0.0, state, detail);
            Err(err)
        }
    }
}

/// Stops a running Workshop download by id (`steam_download_workshop_item` then fails with
/// "Download cancelled."). Returns `false` (and does nothing) when no download is registered
/// for the id, for example before it has started.
#[tauri::command]
pub async fn steam_cancel_download(
    state: State<'_, AppState>,
    url_or_id: String,
) -> Result<bool, String> {
    let workshop_id = parse_workshop_url_or_id(&url_or_id).map_err(|e| e.to_string())?;
    Ok(state.steam.cancel_download(&workshop_id))
}

/// `DepotDownloader -qr`: streams `steam-auth://qr-matrix`, saves and returns the account name.
#[tauri::command]
pub async fn steam_login_qr(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let mut account = None;
    let run = run_sidecar(
        &state.steam,
        qr_login_args(),
        true,
        None,
        SidecarLimits::default(),
        |ev| match &ev {
            SidecarEvent::LoggedInUsername(user) => account = Some(user.clone()),
            other => emit_auth(&app, other),
        },
    );
    let result = match tokio::time::timeout(SIGN_IN_TIMEOUT, run).await {
        Ok(result) => result,
        Err(_) => {
            state.steam.cancel_logins();
            return Err(
                "The QR code expired. Close this window and sign in again for a new code.".into(),
            );
        }
    };
    result?;
    let account = account.ok_or_else(|| "Steam signed in, but the downloader did not report the account name. Try Username & 2FA.".to_string())?;
    save_signed_in_account(&state, &account).await?;
    Ok(account)
}

/// Stops a QR or password sign-in that the user closed.
#[tauri::command]
pub async fn steam_cancel_login(state: State<'_, AppState>) -> Result<(), String> {
    state.steam.cancel_logins();
    Ok(())
}

/// Saved Steam account name, or `None` when signed out.
#[tauri::command]
pub async fn steam_account(state: State<'_, AppState>) -> Result<Option<String>, String> {
    Ok(state.steam.account())
}

/// `-username -password` login; `steam-auth://need-2fa` is emitted when Steam Guard asks.
#[tauri::command]
pub async fn steam_login_credentials(
    app: AppHandle,
    state: State<'_, AppState>,
    username: String,
    password: String,
) -> Result<String, String> {
    validate_password(&password).map_err(|e| e.to_string())?;
    let args = password_login_args(&username).map_err(|e| e.to_string())?;
    // A token DepotDownloader remembered for another account name would be used instead of
    // the password, so a wrong password would "work". Drop it so the password is really
    // checked. The signed-in account keeps its token: a failed re-entry must not sign it out.
    let account = username.trim().to_string();
    let signed_in = state
        .steam
        .account()
        .is_some_and(|current| current.eq_ignore_ascii_case(&account));
    if !signed_in {
        let _ = tokio::task::spawn_blocking(move || {
            truongpaper_steam::account_store::forget_login_token(&account)
        })
        .await;
    }
    let run = run_sidecar(
        &state.steam,
        args,
        true,
        Some(password),
        SidecarLimits::default(),
        |ev| emit_auth(&app, &ev),
    );
    match tokio::time::timeout(SIGN_IN_TIMEOUT, run).await {
        Ok(result) => result?,
        Err(_) => {
            state.steam.cancel_logins();
            return Err("Steam sign-in timed out. Try again.".into());
        }
    }
    let account = username.trim().to_string();
    save_signed_in_account(&state, &account).await?;
    Ok(account)
}

#[tauri::command]
pub async fn steam_submit_2fa_code(state: State<'_, AppState>, code: String) -> Result<(), String> {
    let code = code.trim().to_string();
    if !truongpaper_steam::sidecar::is_valid_guard_code(&code) {
        return Err("Invalid Steam Guard code".into());
    }
    let tx = state
        .steam
        .two_fa_sender()
        .ok_or_else(|| "No Steam sign-in is waiting for a code".to_string())?;
    tx.send(code)
        .await
        .map_err(|_| "The Steam sign-in process already exited".to_string())
}

/// Saves `account` as the signed-in account. Switching from another account forgets that
/// one's saved DepotDownloader login, as signing out would.
async fn save_signed_in_account(state: &AppState, account: &str) -> Result<(), String> {
    if let Some(previous) = state
        .steam
        .account()
        .filter(|previous| !previous.eq_ignore_ascii_case(account))
    {
        let _ = tokio::task::spawn_blocking(move || {
            truongpaper_steam::account_store::forget_account(&previous)
        })
        .await;
    }
    state.steam.set_account(Some(account))
}

#[tauri::command]
pub async fn steam_logout(state: State<'_, AppState>) -> Result<(), String> {
    state.steam.abort_all();
    // DepotDownloader keeps its own remembered login outside TruongPaper's data: without
    // removing it, the account stayed usable (any password worked) after signing out.
    if let Some(account) = state.steam.account() {
        let removed = tokio::task::spawn_blocking(move || {
            truongpaper_steam::account_store::forget_account(&account)
        })
        .await
        .unwrap_or(0);
        tracing::info!("signed out of Steam; removed the saved login from {removed} store(s)");
    }
    state.steam.set_account(None)?;
    // Remove a copy left by older builds without reading it first (a read can prompt).
    let _ = VAULT.clear_all();
    Ok(())
}

#[tauri::command]
pub async fn steam_sync_local_folders(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<WallpaperItem>, String> {
    let (items, restored) = sync_with_steam_roots(
        &state,
        truongpaper_steam::local_sync::local_workshop_content_dirs,
    )
    .await?;
    crate::commands::library::allow_previews(&app, &state, &items);
    crate::commands::backup::refresh_restored_displays(&app, &state, restored).await;
    Ok(items)
}

/// One availability batch at a time, so a fast UI cannot hammer the third-party mirror.
static AVAILABILITY_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether the third-party GGNetwork mirror can serve each item as a guest. Max 30 ids; results
/// are cached for ten minutes. `unknown` means GGNetwork could not be reached or answered oddly.
#[tauri::command]
pub async fn steam_guest_availability(
    workshop_ids: Vec<String>,
) -> Result<HashMap<String, truongpaper_steam::guest_download::GuestAvailability>, String> {
    let _turn = AVAILABILITY_GATE.lock().await;
    truongpaper_steam::guest_download::guest_availability(&workshop_ids)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod folder_activity_tests {
    use super::folder_activity;

    #[test]
    fn folder_activity_sees_files_growing_in_subfolders() {
        let dir = std::env::temp_dir().join(format!("tp-activity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("depot/sub")).unwrap();
        let empty = folder_activity(&dir);
        assert_eq!(empty, (0, None));
        std::fs::write(dir.join("depot/sub/scene.pkg"), [0u8; 10]).unwrap();
        let first = folder_activity(&dir);
        assert_eq!(first.0, 10);
        assert!(first.1.is_some());
        std::fs::write(dir.join("depot/sub/scene.pkg"), [0u8; 25]).unwrap();
        assert_ne!(folder_activity(&dir), first);
        assert_eq!(folder_activity(&dir.join("missing")), (0, None));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_missing_folder_can_return_with_its_customizations_and_links() {
        use crate::models::{Playlist, PlaylistItem, PlaylistMode, WallpaperSource};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let state = AppState::new(
            crate::state::test_db(),
            crate::data_dir::Layout {
                home: home.to_owned(),
                data: home.join("data"),
                cache: home.join("cache"),
                auto_update: home.join("auto_update.json"),
            },
            reqwest::Client::new(),
        );
        let dir = state.workshop_dir().join("100000001");
        let offline = home.join("offline");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("project.json"), r#"{"type":"web","title":"One"}"#).unwrap();
        let scan = || async {
            sync_with_steam_roots(&state, Vec::new)
                .await
                .map(|result| result.0)
        };
        let item = scan().await.unwrap().pop().unwrap();
        let id = &item.wallpaper_id;
        let source = WallpaperSource::Workshop {
            wallpaper_id: id.clone(),
        };
        {
            let conn = state.db.lock();
            db::set_wallpaper_favorite(&conn, id, true).unwrap();
            conn.execute("UPDATE wallpaper_configs SET user_properties_json=?1, adjustments_json=?2 WHERE wallpaper_id=?3",
                [r#"{"speed":3}"#, r#"{"zoom":1.5}"#, id.as_str()]).unwrap();
            db::save_preset(&conn, id, "Saved", Default::default()).unwrap();
            for name in ["A", "B"] {
                db::set_monitor_source(&conn, name, &source).unwrap();
                db::save_playlist(
                    &conn,
                    Playlist {
                        playlist_id: String::new(),
                        name: name.into(),
                        mode: PlaylistMode::Mixed,
                        interval_seconds: 60,
                        items: vec![PlaylistItem::Workshop {
                            wallpaper_id: id.clone(),
                        }],
                        transition: None,
                    },
                )
                .unwrap();
            }
        }
        std::fs::rename(&dir, &offline).unwrap();
        assert!(scan().await.unwrap().is_empty());
        std::fs::rename(&offline, &dir).unwrap();
        std::fs::write(
            dir.join("project.json"),
            r#"{"type":"web","title":"New name"}"#,
        )
        .unwrap();
        let restored = scan().await.unwrap().pop().unwrap();
        assert_eq!(restored.title, "New name");
        assert!(restored.is_favorite);
        assert_eq!(restored.user_properties["speed"], 3);
        assert_eq!(restored.adjustments.zoom, 1.5);
        let conn = state.db.lock();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM wallpaper_presets", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        let playlists = db::list_playlists(&conn).unwrap();
        assert_eq!(playlists.len(), 2);
        assert!(playlists.iter().all(|p| p.items
            == vec![PlaylistItem::Workshop {
                wallpaper_id: id.clone()
            }]));
        let assignments = db::monitor_sources(&conn).unwrap();
        assert_eq!(assignments.len(), 2);
        assert!(assignments.values().all(|s| s == &source));
    }

    #[test]
    fn cancel_is_reported_as_cancelled_not_error() {
        assert_eq!(progress_state_for_error(DOWNLOAD_CANCELLED), "cancelled");
        assert_eq!(progress_state_for_error("disk full"), "error");
    }

    #[tokio::test]
    async fn silent_channel_is_reported_as_stalled() {
        let (tx, mut rx) = mpsc::channel::<u8>(4);
        let limit = Some(std::time::Duration::from_millis(30));
        assert!(matches!(recv_within(&mut rx, limit).await, Err(Stalled)));
        tx.send(7).await.unwrap();
        assert!(matches!(recv_within(&mut rx, limit).await, Ok(Some(7))));
        drop(tx);
        assert!(matches!(recv_within(&mut rx, limit).await, Ok(None)));
    }

    #[test]
    fn manual_update_cannot_abort_a_download_or_library_import() {
        use crate::commands::updater::check_manual_install;
        let session = SteamSession::default();
        let download = session.track_download("123").unwrap();
        let error = check_manual_install(&session).unwrap_err();
        assert!(!error.hosts_stopped);
        assert!(error.message.contains("Workshop"));
        assert!(session.is_busy());
        drop(download);
        let _import = crate::commands::library::ImportRunning::start();
        let error = check_manual_install(&session).unwrap_err();
        assert!(!error.hosts_stopped);
        assert!(error.message.contains("imported"));
    }

    #[test]
    fn cancel_download_only_hits_running_ids() {
        let session = SteamSession::default();
        assert!(!session.cancel_download("1"));
        assert!(!session.is_busy());
        let guard = session.track_download("1").unwrap();
        assert!(session.is_busy(), "a guest transfer has no sidecar");
        assert!(session.track_download("1").is_err());
        assert!(session.cancel_download("1"));
        assert!(
            session.is_busy(),
            "stay busy through cleanup and final installation"
        );
        drop(guard);
        assert!(!session.is_busy());
        assert!(!session.cancel_download("1"));
        assert!(session.track_download("1").is_ok());
    }

    #[test]
    fn leftovers_are_restored_or_removed() {
        let base = std::env::temp_dir().join(format!("tp-leftover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(root.join("kept")).unwrap();
        for d in [
            "workshop-backup/lost",
            "workshop-backup/kept",
            "workshop-staging/old",
            "workshop-staging/live",
        ] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        recover_install_leftovers(&root, &["live".to_string()]);
        assert!(
            root.join("lost").is_dir(),
            "a backup whose item vanished comes back"
        );
        assert!(!base.join("workshop-backup/kept").exists());
        assert!(!base.join("workshop-staging/old").exists());
        assert!(
            base.join("workshop-staging/live").is_dir(),
            "a running download keeps its staging"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn launch_cleanup_removes_hidden_guest_folders() {
        let base = std::env::temp_dir().join(format!("tp-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(base.join("workshop-staging/.guest-x1/a")).unwrap();
        std::fs::create_dir_all(base.join("workshop-staging/12")).unwrap();
        recover_leftovers_at_launch(&root, &base.join("local"));
        assert!(!base.join("workshop-staging/.guest-x1").exists());
        assert!(!base.join("workshop-staging/12").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_install_replaces_and_keeps_old_on_failure() {
        let root = std::env::temp_dir().join(format!("tp-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workshop = root.join("wallpapers").join("workshop");
        let (target, staged, backup) = (
            workshop.join("42"),
            staging_dir_for(&workshop, "42"),
            backup_dir_for(&workshop, "42"),
        );
        assert!(staged.starts_with(root.join("wallpapers").join("workshop-staging")));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("project.json"), "old").unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("project.json"), "new").unwrap();
        install_staged(&staged, &target, &backup).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("project.json")).unwrap(),
            "new"
        );
        assert!(!staged.exists() && !backup.exists());
        // A missing staged folder fails and the installed item stays intact.
        assert!(install_staged(&staged, &target, &backup).is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("project.json")).unwrap(),
            "new"
        );
        // First install (no old folder) works too.
        std::fs::remove_dir_all(&target).unwrap();
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("project.json"), "first").unwrap();
        install_staged(&staged, &target, &backup).unwrap();
        assert!(target.join("project.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sidecar_candidate_order() {
        let exe = Path::new("/Applications/TruongPaper.app/Contents/MacOS");
        let manifest = Path::new("/repo/src-tauri");
        let suffix = std::env::consts::EXE_SUFFIX;
        let c = sidecar_candidates(Some(exe), manifest, Some("aarch64-apple-darwin"), true);
        assert_eq!(c[0], exe.join(format!("DepotDownloader{suffix}")));
        assert_eq!(
            c[1],
            manifest.join(format!("bin/DepotDownloader-aarch64-apple-darwin{suffix}"))
        );
        let release = sidecar_candidates(Some(exe), manifest, Some("x"), false);
        assert_eq!(release.len(), 1);
        assert!(sidecar_candidates(None, manifest, None, true).is_empty());
    }

    #[test]
    fn auth_events_map_to_channels() {
        let (name, payload) =
            auth_event_payload(&SidecarEvent::QrMatrix(vec![vec![true, false]])).unwrap();
        assert_eq!(name, "steam-auth://qr-matrix");
        assert_eq!(payload, json!({"matrix": [[true, false]]}));
        let (name, payload) = auth_event_payload(&SidecarEvent::Need2Fa {
            kind: "email",
            prompt: "STEAM GUARD!".into(),
        })
        .unwrap();
        assert_eq!(name, "steam-auth://need-2fa");
        assert_eq!(payload, json!({"kind": "email", "prompt": "STEAM GUARD!"}));
        assert!(auth_event_payload(&SidecarEvent::Completed).is_none());
        assert!(auth_event_payload(&SidecarEvent::ProgressPercent(3.0)).is_none());
    }

    #[test]
    fn account_name_lives_in_a_plain_file() {
        let dir = std::env::temp_dir().join(format!("tp-steam-account-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let session = SteamSession::new(dir.clone());
        // Skip the keychain lookup that only migrates older installs.
        session.legacy_checked.store(true, Ordering::Relaxed);
        assert_eq!(session.account(), None);
        session.set_account(Some(" ian ")).unwrap();
        assert_eq!(session.account().as_deref(), Some("ian"));
        session.set_account(None).unwrap();
        assert_eq!(session.account(), None);
        session.set_account(None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tracks_and_aborts_tasks() {
        let session = SteamSession::default();
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        let (tx, mut rx) = mpsc::channel(1);
        let id = session.register(task.abort_handle(), SidecarHandle::default(), Some(tx));
        assert!(session.is_busy());
        session
            .two_fa_sender()
            .unwrap()
            .send("123".into())
            .await
            .unwrap();
        assert_eq!(rx.recv().await.as_deref(), Some("123"));
        session.abort_all();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(session.two_fa_sender().is_none());
        session.unregister(id);
        assert!(!session.is_busy());
    }

    #[tokio::test]
    async fn cancel_logins_stops_sign_in_but_not_downloads() {
        let session = SteamSession::default();
        let sleep = || {
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            })
        };
        let (download, login) = (sleep(), sleep());
        session.register(download.abort_handle(), SidecarHandle::default(), None);
        let (tx, _rx) = mpsc::channel(1);
        session.register(login.abort_handle(), SidecarHandle::default(), Some(tx));
        session.cancel_logins();
        assert!(login.await.unwrap_err().is_cancelled());
        assert!(session.two_fa_sender().is_none());
        assert!(session.is_busy());
        assert!(!download.is_finished());
        session.abort_all();
    }
}

/// Public, guest-visible wallpapers. Download authentication is a separate flow.
#[tauri::command]
pub async fn steam_browse_workshop(
    state: State<'_, AppState>,
    query: truongpaper_steam::WorkshopBrowseQuery,
) -> Result<truongpaper_steam::WorkshopBrowsePage, String> {
    truongpaper_steam::browse_workshop(&state.http, &query)
        .await
        .map_err(|e| e.to_string())
}
