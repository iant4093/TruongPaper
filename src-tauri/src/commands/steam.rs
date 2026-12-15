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
    find_local_we_core_assets_dir, mark_core_assets_bootstrapped, parse_workshop_url_or_id,
    password_login_args, pubfile_download_args, qr_login_args, run_depot_downloader_sidecar,
    scan_workshop_directories, validate_password, write_core_assets_filelist, SidecarEvent,
    WorkshopPreview, DEFAULT_MAX_DOWNLOADS,
};

const SECRET_STEAM_USERNAME: &str = "steam_username";
/// Sidecar name as declared in `tauri.conf.json` `bundle.externalBin`.
const SIDECAR_NAME: &str = "DepotDownloader";

/// Running DepotDownloader processes and the 2FA code channel of the interactive one.
#[derive(Default)]
pub struct SteamSession {
    working_dir: PathBuf,
    downloads: Mutex<HashMap<String, Arc<CancelSignal>>>,
    /// Workshop folder ids a leftover-recovery pass has claimed for
    /// delete/restore (see `recover_install_leftovers`): claimed under the
    /// `downloads` lock together with the not-active check, and refused by
    /// `track_download` under the same lock, so the recheck→delete window
    /// cannot let a registering download lose its staging/backup folder.
    /// Lock order is always `downloads` → `deleting_folders`. Maps folder id
    /// to the owning recovery pass's claim token: a pass may only delete its
    /// claimed folder and only releases its own claim (see
    /// `recover_install_leftovers`).
    deleting_folders: Mutex<HashMap<String, u64>>,
    /// Guest-download tempdir paths (`.guest-*` under `workshop-staging`)
    /// claimed by tracked downloads, recorded when a guest download's
    /// tempdir is discovered (see `DownloadGuard::record_guest_tempdir`)
    /// and released on guard drop. Leftover recovery's guest sweep
    /// skips these even when their contents look age-stale (a tracked
    /// download in a long lookup/stall phase must not lose its tempdir).
    claimed_guest_tempdirs: Mutex<HashSet<PathBuf>>,
    two_fa_tx: Mutex<Option<(u64, mpsc::Sender<String>)>>,
    tasks: Mutex<HashMap<u64, tokio::task::JoinHandle<Result<(), String>>>>,
    /// Task ids of sign-in runs, so a closed sign-in window can stop its QR session.
    logins: Mutex<HashSet<u64>>,
    /// Serializes sign-in supersede/cancel with registration, so a concurrent cancel cannot
    /// be lost between cancelling the old login and registering the new one.
    login_gate: tokio::sync::Mutex<()>,
    /// Bumped on sign-out *and* at the start of every sign-in attempt: a sign-in completing
    /// concurrently (or a delayed earlier one) must not resurrect/overwrite the account.
    /// Each attempt captures its generation as a token and `save_signed_in_account`
    /// re-checks it under `login_gate`.
    account_generation: AtomicU64,
    /// Core-assets bootstrap single-flight lock: concurrent callers queue on it (join the
    /// flight) and re-check whether the assets are present once they acquire it, so a
    /// failed winner is retried by the next waiter instead of being lost.
    core_assets_bootstrap_lock: tokio::sync::Mutex<()>,
    /// Tracked bootstrap tasks, so shutdown can abort/await them like sidecar tasks: an
    /// untracked bootstrap could spawn a sidecar after `abort_all_and_wait` returned.
    bootstrap_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Task slots reserved by `run_sidecar` before the inner sidecar task is spawned:
    /// `abort_all_and_wait` waits for reservations to resolve (registered, or refused
    /// with the aborted task's teardown awaited) instead of returning while a
    /// reserver is between the shutdown check and the spawn.
    reserved_tasks: Mutex<HashSet<u64>>,
    /// Single-flight guard for `abort_all_and_wait`: a concurrent second caller queues
    /// here and only runs its (idempotent) drain after the first drain completed, so
    /// it cannot return early while the first drain's teardowns are still running.
    drain_lock: tokio::sync::Mutex<()>,
    /// Set once an exit/updater drain (`abort_all` / `abort_all_and_wait`) begins and
    /// never cleared: a sign-in completing during the drain must not clear the session
    /// shutdown flag and reopen registrations (`reset_shutdown` checks this).
    exit_drain: std::sync::atomic::AtomicBool,
    /// Count of live quiesce guards (`quiesce_downloads` callers hold one across the
    /// account-token forget/verify that follows the drain): while non-zero, no new
    /// download/bootstrap registration is admitted — `track_download`,
    /// `reserve_task_slot`/`register_reserved` and `spawn_bootstrap_task` refuse — so
    /// a late-registering download cannot spawn a sidecar that rewrites the account
    /// store after the forget was verified. A refcount (not a bool) so nested
    /// quiesces (logout's verify retry) keep the gate closed until the outermost
    /// guard drops.
    quiesce_gate: AtomicU64,
    /// Serializes the legacy account migration's write with sign-in/sign-out account
    /// writes (which hold `login_gate`): the migration's generation recheck and file
    /// write happen under this lock, so a fresher login's write can never land between
    /// the migration's check and its write and then be undone by it.
    account_write_lock: Mutex<()>,
    /// Set by `abort_all`/`abort_all_and_wait` (real session end): no new bootstrap task
    /// may start afterwards. A successful sign-in clears *only this* flag (see
    /// `reset_shutdown`), and only when neither the updater flag nor an exit drain is
    /// in progress.
    session_shutdown: std::sync::atomic::AtomicBool,
    /// Set by the updater shutdown (`begin_updater_shutdown`, called from
    /// `runtime_shutdown_for_update` / `restart_app_after_update`): same refusal as the
    /// session flag, but a sign-in completing during the install window must never clear
    /// it — the installer is about to overwrite the binary other sidecars are running
    /// from. Either flag shutting down refuses new work (`is_shutting_down`).
    updater_shutdown: std::sync::atomic::AtomicBool,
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
    /// Kill the process when cancelled.
    cancel: Option<Arc<CancelSignal>>,
    /// Sign-in attempt generation (`SteamSession::account_generation`
    /// token captured at attempt start): a sign-in run rechecks it under
    /// `login_gate` immediately before spawning and refuses to spawn
    /// when it has moved on (a cancel/logout queued while the attempt
    /// waited — e.g. during its token-forget quiesce — bumped the
    /// generation, so this attempt is no longer the live one).
    login_generation: Option<u64>,
}

/// Total size and newest modification time of the files under `dir` (bounded walk), so a
/// download that writes without printing still counts as alive. The third
/// element flags an *incomplete* walk: the entry cap was hit, so the
/// returned (bytes, newest) are partial — writes past the cap are
/// invisible, and stall/sweep decisions must treat a capped walk as
/// active/unknown (fail safe), never as "nothing changed"/"stale".
fn folder_activity(dir: &Path) -> (u64, Option<std::time::SystemTime>, bool) {
    folder_activity_capped(dir, 20_000)
}

fn folder_activity_capped(
    dir: &Path,
    max_entries: usize,
) -> (u64, Option<std::time::SystemTime>, bool) {
    let (mut bytes, mut newest, mut seen) = (0u64, None, 0usize);
    // Any walk error (unreadable directory, failed entry/metadata)
    // makes the result partial: writes under the failed subtree are
    // invisible, so the walk must report incomplete (fail-safe: never
    // read as "nothing changed"/"stale") instead of silently skipping
    // the failed entries and claiming a complete, unchanged snapshot.
    let mut incomplete = false;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let entries = match std::fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    incomplete = true;
                    continue;
                }
            };
            seen += 1;
            if seen > max_entries {
                return (bytes, newest, true);
            }
            let Ok(kind) = entry.file_type() else {
                incomplete = true;
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
                continue;
            }
            // Not `entry.metadata()`: on Windows that comes from the directory listing, which
            // does not change while DepotDownloader keeps the (preallocated) file open.
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                incomplete = true;
                continue;
            };
            bytes = bytes.saturating_add(meta.len());
            match meta.modified() {
                Ok(modified) => {
                    newest = newest.max(Some(modified));
                }
                // An unreadable mtime is a partial walk, not "no
                // activity": the newest-write time is unknown, so
                // stall/sweep decisions must fail safe (incomplete).
                Err(_) => incomplete = true,
            }
        }
    }
    (bytes, newest, incomplete)
}

/// How long a GGNetwork guest-download tempdir (`workshop-staging/.guest-*`,
/// a `tempfile::TempDir` the guest installer creates) must be inactive
/// before leftover recovery sweeps it. A killed app strands these forever
/// when recovery skips every dot-prefixed staging entry; the age guard is
/// what makes sweeping safe while another download may still be running —
/// an active guest download keeps writing files inside its tempdir, so its
/// newest content mtime stays fresh long before this age.
const GUEST_TEMP_STALE_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Whether a guest tempdir's newest activity is older than
/// [`GUEST_TEMP_STALE_AGE`] (an empty dir falls back to its own mtime; a
/// future/unknown mtime is never stale).
fn guest_temp_is_stale(newest_activity: Option<std::time::SystemTime>) -> bool {
    match newest_activity {
        Some(newest) => newest
            .elapsed()
            .is_ok_and(|age| age >= GUEST_TEMP_STALE_AGE),
        None => false,
    }
}

/// Whether the `.guest-*` tempdir at `path` is stale enough to sweep: no
/// file inside it modified within [`GUEST_TEMP_STALE_AGE`].
fn guest_tempdir_is_stale(path: &Path) -> bool {
    let (_, newest_inside, incomplete) = folder_activity(path);
    // A capped walk cannot prove inactivity (active writes past the cap
    // are invisible): never sweep on partial evidence.
    if incomplete {
        return false;
    }
    let newest = newest_inside.or_else(|| {
        std::fs::symlink_metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok())
    });
    guest_temp_is_stale(newest)
}

/// The newest (latest directory mtime, path tie-break) of the
/// candidate guest tempdirs: a download's own tempdir was created
/// most recently, so the mtime-newest new `.guest-*` dir in the
/// staging root is this download's — claiming the first one a
/// `read_dir` scan happened to yield could claim a concurrent
/// download's tempdir instead (and leave this download's own
/// unclaimed, sweepable while it runs).
fn newest_guest_tempdir(candidates: &[PathBuf]) -> Option<PathBuf> {
    fn mtime(path: &Path) -> std::time::SystemTime {
        std::fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    }
    candidates
        .iter()
        .max_by(|a, b| mtime(a).cmp(&mtime(b)).then_with(|| a.cmp(b)))
        .cloned()
}

/// Claims this download's guest tempdir as soon as it appears in the
/// staging root: the newest `.guest-*` dir that was not already there
/// when the download started (see [`newest_guest_tempdir`] for why
/// newest-only). Polled on a short interval from the guest branch, so
/// the claim lands at tempdir CREATION — the guest installer creates
/// it right after its lookup, potentially long before its first
/// progress tick (slow CDN headers) — instead of leaving the fresh
/// tempdir unclaimed (sweepable by a concurrent recovery pass) until
/// that first tick. Idempotent: a claimed guard scans no further.
fn claim_newest_guest_tempdir(
    guard: &DownloadGuard<'_>,
    guest_scan_root: &Path,
    preexisting_guest_tempdirs: &HashSet<PathBuf>,
) {
    if guard.has_claimed_guest_tempdir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(guest_scan_root) else {
        return;
    };
    let candidates: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".guest-"))
        .map(|entry| entry.path())
        .filter(|path| !preexisting_guest_tempdirs.contains(path))
        .collect();
    if let Some(path) = newest_guest_tempdir(&candidates) {
        guard.record_guest_tempdir(path);
    }
}

/// Whether a silent sidecar is proven stalled by comparing the activity
/// snapshot at loop start (`previous`) with the one taken after an
/// inactivity timeout (`now`): only a *complete* walk that is unchanged
/// proves a stall. An incomplete (entry-cap) walk is active/unknown —
/// writes past the cap are invisible to it, so an unchanged partial
/// snapshot must never stall-kill (cancellation still works). `now = None`
/// (no watch folder) proves a stall on silence alone, as before.
fn activity_proves_stall(
    previous: Option<(u64, Option<std::time::SystemTime>, bool)>,
    now: Option<(u64, Option<std::time::SystemTime>, bool)>,
) -> bool {
    match now {
        None => true,
        Some(cur) => !cur.2 && Some(cur) == previous,
    }
}

/// [`folder_activity`] off the async runtime; `None` without a folder.
async fn watch_activity(dir: Option<&Path>) -> Option<(u64, Option<std::time::SystemTime>, bool)> {
    let dir = dir?.to_path_buf();
    tokio::task::spawn_blocking(move || folder_activity(&dir))
        .await
        .ok()
}

/// Sticky (level) download-cancellation signal: an `AtomicBool` flag plus a
/// `Notify` wakeup. A bare `Notify` permit is single-shot and losable — a
/// `select!` that polls `notified()` alongside a completion/event branch
/// consumes the permit when both are ready but the other branch wins, and
/// the permit is then gone for every later waiter (the install-phase cancel
/// watcher would never set `download_cancelled`, so a cancelled download
/// proceeded to install/commit). The flag survives any lost race: every
/// `wait` rechecks it, and `request` is idempotent.
struct CancelSignal {
    requested: std::sync::atomic::AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    fn new() -> Self {
        Self {
            requested: std::sync::atomic::AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    /// Records the cancel (sticky) and wakes current waiters.
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    /// Completes once `request` has been called (immediately if already).
    async fn wait(&self) {
        loop {
            if self.is_requested() {
                return;
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // `enable` registers the waiter before the recheck below, so a
            // `request` landing between the flag check and the await cannot
            // be lost (it either wakes this future or the recheck sees it).
            if notified.as_mut().enable() {
                return;
            }
            if self.is_requested() {
                return;
            }
            notified.await;
        }
    }
}

struct DownloadGuard<'a> {
    downloads: &'a Mutex<HashMap<String, Arc<CancelSignal>>>,
    claimed_guest_tempdirs: &'a Mutex<HashSet<PathBuf>>,
    /// Tempdir paths this guard claimed (released from
    /// `claimed_guest_tempdirs` on drop).
    guest_tempdir_paths: Mutex<Vec<PathBuf>>,
    id: String,
    cancel: Arc<CancelSignal>,
}

impl DownloadGuard<'_> {
    /// Claims a guest tempdir path discovered for this download: the
    /// first recorder wins (a concurrent download's scan of the same
    /// staging root must not double-claim or release another
    /// download's tempdir).
    fn record_guest_tempdir(&self, path: PathBuf) {
        if self.claimed_guest_tempdirs.lock().insert(path.clone()) {
            self.guest_tempdir_paths.lock().push(path);
        }
    }

    fn has_claimed_guest_tempdir(&self) -> bool {
        !self.guest_tempdir_paths.lock().is_empty()
    }
}

impl Drop for DownloadGuard<'_> {
    fn drop(&mut self) {
        self.downloads.lock().remove(&self.id);
        let claimed = std::mem::take(&mut *self.guest_tempdir_paths.lock());
        if !claimed.is_empty() {
            let mut set = self.claimed_guest_tempdirs.lock();
            for path in &claimed {
                set.remove(path);
            }
        }
    }
}

/// One live `quiesce_downloads` registration gate (see `SteamSession::quiesce_gate`):
/// created by `quiesce_downloads`, held by the caller across the token forget/verify
/// that follows, dropped (reopening registrations) when that sequence finishes.
struct QuiesceGuard<'a>(&'a SteamSession);

impl Drop for QuiesceGuard<'_> {
    fn drop(&mut self) {
        self.0.quiesce_gate.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SteamSession {
    /// Whether new download/sidecar/bootstrap registrations are gated by a live
    /// quiesce (account token being forgotten/verified).
    fn registrations_quiesced(&self) -> bool {
        self.quiesce_gate.load(Ordering::SeqCst) > 0
    }

    fn track_download(&self, id: &str) -> Result<DownloadGuard<'_>, String> {
        let cancel = Arc::new(CancelSignal::new());
        {
            let mut downloads = self.downloads.lock();
            if self.is_shutting_down() {
                return Err("Downloads are unavailable while TruongPaper is shutting down".into());
            }
            if self.registrations_quiesced() {
                return Err(
                    "Downloads are paused while the Steam account changes; please try again in a moment"
                        .into(),
                );
            }
            if self.deleting_folders.lock().contains_key(id) {
                return Err(
                    "This wallpaper is being cleaned up; please try again in a moment".into(),
                );
            }
            if downloads.contains_key(id) {
                return Err("This wallpaper is already downloading.".into());
            }
            downloads.insert(id.to_owned(), Arc::clone(&cancel));
        }
        Ok(DownloadGuard {
            downloads: &self.downloads,
            claimed_guest_tempdirs: &self.claimed_guest_tempdirs,
            guest_tempdir_paths: Mutex::new(Vec::new()),
            id: id.to_owned(),
            cancel,
        })
    }

    /// Stops a running download. Returns false when none is running for `id`.
    pub fn cancel_download(&self, id: &str) -> bool {
        match self.downloads.lock().get(id) {
            Some(cancel) => {
                cancel.request();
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

    /// Registers a sidecar task and returns its id, or `None` (aborting the task) when the
    /// session is shutting down. The check happens under the `tasks` lock, and
    /// `abort_all_and_wait` stores the shutdown flag *before* draining under the same
    /// lock, so a task registered here either lands in the drain snapshot or is refused —
    /// never spawned after shutdown began draining. Production spawn goes through
    /// `reserve_task_slot` + `register_reserved` instead; this remains for tests.
    #[cfg(test)]
    fn register(
        &self,
        handle: tokio::task::JoinHandle<Result<(), String>>,
        two_fa: Option<mpsc::Sender<String>>,
    ) -> Option<u64> {
        let id = {
            let mut tasks = self.tasks.lock();
            if self.is_shutting_down() || self.registrations_quiesced() {
                drop(tasks);
                handle.abort();
                return None;
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            tasks.insert(id, handle);
            id
        };
        if let Some(two_fa) = two_fa {
            *self.two_fa_tx.lock() = Some((id, two_fa));
            self.logins.lock().insert(id);
        }
        Some(id)
    }

    /// Reserves a task slot *before* spawning the sidecar task, checked under the
    /// `tasks` lock (the same lock the drain snapshots under, with the shutdown flag
    /// stored first). `abort_all_and_wait` waits for every reservation to resolve, so
    /// a reserver between the shutdown check and the spawn can neither slip a sidecar
    /// past a drain that already returned nor be missed by it.
    fn reserve_task_slot(&self) -> Option<u64> {
        let tasks = self.tasks.lock();
        if self.is_shutting_down() || self.registrations_quiesced() {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.reserved_tasks.lock().insert(id);
        drop(tasks);
        Some(id)
    }

    fn release_task_reservation(&self, id: u64) {
        self.reserved_tasks.lock().remove(&id);
    }

    /// Registers a previously reserved, already-spawned task. Refused (the task is
    /// handed to a detached reaper that aborts and awaits it, and only then releases
    /// the reservation, so a concurrent drain waiting on reservations cannot return
    /// before the sidecar child is actually dead) when shutdown began after the
    /// reservation.
    async fn register_reserved(
        self: &Arc<Self>,
        id: u64,
        handle: tokio::task::JoinHandle<Result<(), String>>,
        two_fa: Option<mpsc::Sender<String>>,
    ) -> Option<()> {
        // RAII reservation release: if this future is dropped before admission or
        // before the refused-task reaper below takes ownership, the guard releases
        // the reservation so it cannot leak (every later drain would wait out its
        // deadline on a phantom reservation). Admission and the reaper both disarm
        // it, since they own the release from then on.
        struct ReservationGuard<'a> {
            session: &'a SteamSession,
            id: u64,
            armed: bool,
        }
        impl Drop for ReservationGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.session.release_task_reservation(self.id);
                }
            }
        }
        let mut reservation = ReservationGuard {
            session: self,
            id,
            armed: true,
        };
        let mut handle = Some(handle);
        let admitted = {
            let mut tasks = self.tasks.lock();
            if self.is_shutting_down() || self.registrations_quiesced() {
                false
            } else {
                self.reserved_tasks.lock().remove(&id);
                reservation.armed = false;
                tasks.insert(id, handle.take().expect("handle present before insert"));
                true
            }
        };
        if !admitted {
            if let Some(handle) = handle {
                // Transfer the kill to a detached reaper that owns the handle and
                // releases the reservation only after the sidecar task has actually
                // ended: awaiting the handle here instead would, if *this* future
                // were aborted during that await, drop the handle (detaching the
                // still-dying sidecar) and release the reservation via the guard
                // while its child was still alive — a drain waiting on reservations
                // could then return before the child died. There is no await between
                // the admission check above and this spawn, so an abort of this
                // future cannot slip between them either. Drains/`quiesce_downloads`
                // wait on the outstanding reservation, which the reaper (the
                // pending-kill) clears when the teardown finishes.
                reservation.armed = false;
                let session = Arc::clone(self);
                tokio::spawn(async move {
                    handle.abort();
                    let _ = handle.await;
                    session.release_task_reservation(id);
                });
            }
            return None;
        }
        if let Some(two_fa) = two_fa {
            *self.two_fa_tx.lock() = Some((id, two_fa));
            self.logins.lock().insert(id);
        }
        Some(())
    }

    /// Aborts a registered task and waits (polling its `JoinHandle`) until it has
    /// finished — *without* unregistering it first. Taking the handle out before the
    /// abort+await let a concurrent drain (`abort_all_and_wait`, `cancel_logins`)
    /// miss the still-dying task entirely and return while its sidecar child was
    /// being torn down (or let a late login start while the old one was still dying).
    /// The caller unregisters once teardown completes; a drain that took the handle
    /// itself owns the wait and this returns as soon as the entry is gone.
    async fn abort_task_and_wait(&self, id: u64) {
        {
            let tasks = self.tasks.lock();
            if let Some(handle) = tasks.get(&id) {
                handle.abort();
            }
        }
        loop {
            let finished = {
                let tasks = self.tasks.lock();
                match tasks.get(&id) {
                    None => true,
                    Some(handle) => handle.is_finished(),
                }
            };
            if finished {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// Waits until a registered task finishes on its own. `false` when the task is no
    /// longer registered (a concurrent drain took it — the caller treats that as
    /// cancelled, as before).
    async fn wait_task_finished(&self, id: u64) -> bool {
        loop {
            let state = {
                let tasks = self.tasks.lock();
                tasks.get(&id).map(|handle| handle.is_finished())
            };
            match state {
                None => return false,
                Some(true) => return true,
                Some(false) => tokio::time::sleep(std::time::Duration::from_millis(1)).await,
            }
        }
    }

    /// Cancels every running download and waits (bounded) for the download registry
    /// to empty: registered downloads are notified (sidecar owners abort their inner
    /// task; guest downloads drain their blocking unpack at its next poll), and the
    /// non-login sidecar tasks are aborted and awaited directly. Used by sign-out
    /// before the saved login token is wiped and verified, so no still-running
    /// download sidecar can rewrite the account store after the verify.
    async fn quiesce_downloads(&self) -> Result<QuiesceGuard<'_>, String> {
        // Gate new registrations first (refcounted, see `quiesce_gate`): downloads
        // registering after this point are refused rather than needing to be caught
        // by the drain below, and the returned guard keeps the gate closed across
        // the caller's token forget/verify.
        self.quiesce_gate.fetch_add(1, Ordering::SeqCst);
        let guard = QuiesceGuard(self);
        // Guest downloads (no registered sidecar task) stop at their next poll; the
        // guest branch drains for up to 35s, so bound the whole drain with slack
        // beyond that: the guest can use its full 35s and still need cleanup time
        // (unregistering, the caller's guard-drop deadline) before this quiesce
        // reports timeout — an exactly-equal bound failed spuriously there.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
        loop {
            // Re-notify every pass: a download that registered before the gate closed
            // but after an earlier snapshot must still be cancelled, not run free.
            {
                let downloads = self.downloads.lock();
                for cancel in downloads.values() {
                    cancel.request();
                }
            }
            let login_ids: HashSet<u64> = self.logins.lock().clone();
            let handles: Vec<_> = {
                let mut tasks = self.tasks.lock();
                let ids: Vec<u64> = tasks
                    .keys()
                    .filter(|id| !login_ids.contains(*id))
                    .copied()
                    .collect();
                ids.into_iter().filter_map(|id| tasks.remove(&id)).collect()
            };
            for handle in &handles {
                handle.abort();
            }
            // Bootstrap tasks drain too: a running core-assets bootstrap owns a
            // sidecar run (registered above, so already aborted this pass — or
            // about to register one, which the closed gate now refuses), and
            // letting it outlive the quiesce could let it spawn after the
            // caller's token forget/verify. Abort + await (bounded) every
            // tracked bootstrap each pass; none can register anew while the
            // gate is closed (`spawn_bootstrap_task` refuses), so this list
            // only shrinks.
            let bootstraps: Vec<_> = self.bootstrap_tasks.lock().drain(..).collect();
            for handle in &bootstraps {
                handle.abort();
            }
            // Await every drained handle concurrently (JoinSet, like
            // `abort_all_and_wait`): sequential per-handle 5s timeouts
            // could overrun the overall quiesce deadline by 5s per stuck
            // task before the deadline is even rechecked. Each handle's
            // wait is capped at the time remaining to `deadline`.
            let per_handle = std::cmp::min(
                std::time::Duration::from_secs(5),
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
            let mut set = tokio::task::JoinSet::new();
            for handle in handles {
                set.spawn(async move {
                    let _ = tokio::time::timeout(per_handle, handle).await;
                });
            }
            for handle in bootstraps {
                set.spawn(async move {
                    let _ = tokio::time::timeout(per_handle, handle).await;
                });
            }
            while set.join_next().await.is_some() {}
            let downloads_empty = self.downloads.lock().is_empty();
            let tasks_drained = {
                let tasks = self.tasks.lock();
                tasks.keys().all(|id| login_ids.contains(id))
            };
            let reservations_drained = self.reserved_tasks.lock().is_empty();
            let bootstraps_drained = self
                .bootstrap_tasks
                .lock()
                .iter()
                .all(|handle| handle.is_finished());
            if downloads_empty && tasks_drained && reservations_drained && bootstraps_drained {
                break;
            }
            if std::time::Instant::now() >= deadline {
                // Fail closed: proceeding anyway would let the caller forget/verify
                // the account token while a download is still registered against it
                // (and able to rewrite it afterwards). The guard drops as this
                // returns, reopening registrations; the caller must abort its
                // forget/verify instead of proceeding.
                tracing::warn!(
                    "steam quiesce: downloads/tasks still registered after the bound; \
                     refusing to proceed"
                );
                return Err(
                    "Downloads did not stop in time while the Steam account changes; \
                     please try again in a moment"
                        .to_string(),
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Registries are empty, but aborted sidecar tasks hand their
        // process-tree kill to a detached tracker that outlives the
        // task: drain those pending kills (bounded, like
        // `abort_all_and_wait`) so no DepotDownloader child can still
        // rewrite the account store after the caller's forget/verify.
        if tokio::time::timeout(
            std::time::Duration::from_secs(30),
            truongpaper_steam::await_pending_kills_pub(),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                "steam quiesce: pending sidecar kills did not drain within the bound; \
                 proceeding with the registries empty"
            );
        }
        Ok(guard)
    }

    /// Whether new sidecar/bootstrap work is refused: the session ended
    /// (`abort_all`/`abort_all_and_wait`) or the updater is draining for an install
    /// (`begin_updater_shutdown`). Either flag alone is enough to refuse.
    fn is_shutting_down(&self) -> bool {
        self.session_shutdown.load(Ordering::SeqCst) || self.updater_shutdown.load(Ordering::SeqCst)
    }

    /// Marks the updater drain: from now on no new sidecar/bootstrap task may start, and
    /// a sign-in completing during the install window must not re-enable that (its
    /// `reset_shutdown` clears only the session flag). Called by the updater commands
    /// before `shutdown_all_wallpaper_hosts`.
    pub(crate) fn begin_updater_shutdown(&self) {
        self.updater_shutdown.store(true, Ordering::SeqCst);
    }

    /// Clears the *session* bootstrap-shutdown flag — but only when neither the
    /// updater flag nor an exit drain is in progress. Called on a successful sign-in
    /// save: a completed login is a live session again, so core-assets bootstraps must
    /// not stay refused just because an earlier sign-out abort set the flag. A login
    /// completing during the updater install window (updater flag) or during a plain
    /// exit drain (`abort_all`/`abort_all_and_wait`) must not reopen registrations:
    /// the spawn paths re-check `is_shutting_down` at reserve/register time, and
    /// clearing the session flag here would make that check pass mid-drain. (Real app
    /// shutdown never signs in again afterwards.)
    fn reset_shutdown(&self) {
        // CAS loop, not check-then-store: a drain (`abort_all*`) stores
        // `exit_drain = true` then `session_shutdown = true` (SeqCst). A bare
        // check-then-store could read both flags clear, then have its
        // `store(false)` land *after* the drain's `store(true)`, reopening
        // registrations mid-drain. The CAS makes the clear atomic against the
        // drain's store, and the post-CAS recheck restores `true` if a drain
        // began during the CAS (its exit store precedes its session store in
        // SeqCst order, so the recheck observes it whenever the CAS landed after
        // the drain's session store; if the CAS landed first, the drain's own
        // store overwrites ours).
        loop {
            if self.updater_shutdown.load(Ordering::SeqCst)
                || self.exit_drain.load(Ordering::SeqCst)
            {
                return;
            }
            match self.session_shutdown.compare_exchange(
                true,
                false,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    if self.updater_shutdown.load(Ordering::SeqCst)
                        || self.exit_drain.load(Ordering::SeqCst)
                    {
                        self.session_shutdown.store(true, Ordering::SeqCst);
                    }
                    return;
                }
                Err(false) => return,
                Err(true) => continue,
            }
        }
    }

    /// Stops every running sign-in and waits (bounded) for the sidecars to actually die, so an
    /// immediate retry or a logout token wipe cannot overlap a still-exiting DepotDownloader
    /// writing the shared account store. Downloads keep running.
    pub async fn cancel_logins(&self) {
        let _gate = self.login_gate.lock().await;
        self.cancel_logins_inner().await;
    }

    async fn cancel_logins_inner(&self) {
        // Generation-filtered drain: snapshot the login task ids
        // registered *now* (the monotonic `next_id` generation stamps)
        // and abort only those. A successor login registering after
        // this snapshot (its id is not in `ids`) must stay untouched —
        // the old `drain()` + unconditional `two_fa_tx = None` cleared
        // the successor's 2FA channel when it landed during the await
        // below. Snapshot ids are removed from the registry up front
        // (as before); later registrations remain. The snapshot is
        // additionally filtered by the `next_id` watermark and the
        // account generation captured with it: a successor registering
        // after the watermark load (its monotonic id is at/past the
        // watermark — defense in depth alongside the login gate its
        // registration normally serializes on) is never in `ids`, and
        // a generation bump landing during the awaits below keeps the
        // successor's 2FA channel (checked again at the clear).
        let generation_snapshot = self.account_generation.load(Ordering::SeqCst);
        let id_watermark = self.next_id.load(Ordering::SeqCst);
        let ids: Vec<u64> = {
            let mut logins = self.logins.lock();
            let ids: Vec<u64> = logins
                .iter()
                .copied()
                .filter(|id| *id < id_watermark)
                .collect();
            for id in &ids {
                logins.remove(id);
            }
            ids
        };
        let handles: Vec<_> = {
            let mut tasks = self.tasks.lock();
            ids.iter()
                .filter_map(|id| tasks.remove(id))
                .collect::<Vec<_>>()
        };
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        }
        // Aborted login sidecars hand their tree-kill to a detached
        // tracker (the task has finished already): drain pending kills
        // (bounded) so an immediate retry/logout token wipe cannot
        // overlap a still-exiting DepotDownloader writing the shared
        // account store.
        if tokio::time::timeout(
            std::time::Duration::from_secs(30),
            truongpaper_steam::await_pending_kills_pub(),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                "steam login cancel: pending sidecar kills did not drain within the bound"
            );
        }
        // Clear the 2FA channel only when its owner is one of this
        // drain's snapshot ids AND the account generation has not
        // moved since the snapshot; a successor's channel stays live.
        let mut two_fa_tx = self.two_fa_tx.lock();
        if self.account_generation.load(Ordering::SeqCst) == generation_snapshot
            && two_fa_tx
                .as_ref()
                .is_some_and(|(owner, _)| ids.contains(owner))
        {
            *two_fa_tx = None;
        }
    }

    /// Removes and returns the task handle (the owner awaits/aborts it itself).
    fn take_task(&self, id: u64) -> Option<tokio::task::JoinHandle<Result<(), String>>> {
        self.tasks.lock().remove(&id)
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

    pub fn running_count(&self) -> usize {
        self.tasks.lock().len()
    }

    /// Registers a core-assets bootstrap task so shutdown tracks it. Refused once shutting
    /// down; the check and the push happen under the same lock `abort_all_and_wait` drains
    /// under, so a bootstrap cannot slip in after the drain snapshot.
    fn spawn_bootstrap_task(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut tasks = self.bootstrap_tasks.lock();
        if self.is_shutting_down() || self.registrations_quiesced() {
            tracing::debug!("core assets bootstrap skipped: session is shutting down");
            return;
        }
        // Reap finished handles here (the only push point): the list must not grow by one
        // dead JoinHandle per bootstrap for the life of the session.
        tasks.retain(|handle| !handle.is_finished());
        tasks.push(tokio::spawn(fut));
    }

    /// Kills every sidecar (`kill_on_drop`) by aborting its task.
    pub fn abort_all(&self) {
        self.exit_drain.store(true, Ordering::SeqCst);
        self.session_shutdown.store(true, Ordering::SeqCst);
        for (_, handle) in self.tasks.lock().drain() {
            handle.abort();
        }
        for handle in self.bootstrap_tasks.lock().drain(..) {
            handle.abort();
        }
        self.logins.lock().clear();
        *self.two_fa_tx.lock() = None;
    }

    /// Aborts every sidecar and waits (bounded) until the tasks have actually ended, so no
    /// DepotDownloader child (kill_on_drop runs on task teardown) outlives the caller — the
    /// updater relies on this before the binary is overwritten / the process exits.
    pub async fn abort_all_and_wait(&self) {
        // Single-flight: a concurrent second caller waits here until the first drain
        // has fully completed (including its reservation wait below), instead of
        // draining an empty map and returning while the first drain's sidecar
        // teardowns are still running. The second caller's own drain afterwards is
        // idempotent and catches anything that registered in between.
        let _drain_guard = self.drain_lock.lock().await;
        let reservation_deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        self.exit_drain.store(true, Ordering::SeqCst);
        // Flag first: a bootstrap registering after this point is refused, and one that
        // registered before is drained below (both serialize on `bootstrap_tasks`).
        self.session_shutdown.store(true, Ordering::SeqCst);
        loop {
            let handles: Vec<_> = self.tasks.lock().drain().map(|(_, h)| h).collect();
            for handle in &handles {
                handle.abort();
            }
            let bootstraps: Vec<_> = self.bootstrap_tasks.lock().drain(..).collect();
            for handle in &bootstraps {
                handle.abort();
            }
            self.logins.lock().clear();
            *self.two_fa_tx.lock() = None;
            // Drain the downloads registry too and cancel every tracked
            // download: leaving the entries behind would keep their
            // guards (and any re-registration check) believing downloads
            // are still active after the drain returned.
            for (_, cancel) in self.downloads.lock().drain() {
                cancel.request();
            }
            // Await all drained tasks concurrently: sequential per-handle 5s timeouts could
            // stall Exit/shutdown by 5s per stuck sidecar.
            let mut set = tokio::task::JoinSet::new();
            for handle in handles {
                set.spawn(async move {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
                });
            }
            for handle in bootstraps {
                set.spawn(async move {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
                });
            }
            while set.join_next().await.is_some() {}
            // Tasks reserved before the flag but spawned/registered after the snapshot
            // above (or refused ones still awaiting teardown) must resolve before this
            // drain returns: loop until no reservation is outstanding and a pass
            // drained nothing new. Bounded regardless: a reserver that vanished
            // between reserving and registering (panic) must not hang shutdown.
            let reservations_pending = !self.reserved_tasks.lock().is_empty();
            let late_tasks = !self.tasks.lock().is_empty();
            if !reservations_pending && !late_tasks {
                break;
            }
            if std::time::Instant::now() >= reservation_deadline {
                tracing::warn!(
                    "steam drain: task reservations still outstanding after the bound; proceeding anyway"
                );
                break;
            }
            if reservations_pending {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
        // Aborted runs hand their tree-kill to a detached tracker (the task
        // finished already); drain those kills here so no DepotDownloader
        // child outlives the quiesce (it could still hold the sidecar binary
        // on Windows or write staging after cleanup). Bounded: the tracker
        // itself caps at its kill deadlines.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            truongpaper_steam::await_pending_kills_pub(),
        )
        .await;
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

async fn wait_cancel(cancel: Option<&CancelSignal>) {
    match cancel {
        Some(cancel) => cancel.wait().await,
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
    let working_dir = session.working_dir.clone();
    let (two_fa_tx, two_fa_rx) = mpsc::channel::<String>(4);
    let (event_tx, mut event_rx) = mpsc::channel::<SidecarEvent>(64);
    // Sign-in registration is atomic with superseding the previous sign-in: the gate is held
    // across cancel → spawn → register, so a concurrent cancel/login can neither be lost nor
    // leave two sign-ins running with only the newest able to receive 2FA codes.
    let _login_gate = if signing_in {
        let gate = session.login_gate.lock().await;
        // Only one sign-in at a time, so an old QR session cannot reopen the window later.
        session.cancel_logins_inner().await;
        // Generation recheck before spawn: a cancel/logout queued while
        // this attempt waited (on the gate during its quiesce, then —
        // tokio's mutex is FIFO — strictly ahead of this lock wait)
        // bumps `account_generation` before we acquire the gate, so a
        // changed generation means the attempt was cancelled/superseded
        // before its sidecar ever started. Refuse to spawn instead of
        // running a sign-in nobody wants (the save-side recheck would
        // reject its result, but the sidecar itself prompts for 2FA and
        // rewrites the account store's token in the meantime). The
        // gate stays held across the spawn+register below, so no bump
        // can land between this check and the registration either.
        if let Some(expected) = limits.login_generation {
            if session.account_generation.load(Ordering::SeqCst) != expected {
                return Err(
                    "Steam sign-in was cancelled or superseded; please sign in again".into(),
                );
            }
        }
        Some(gate)
    } else {
        None
    };
    // Reserve a task slot *before* spawning: the check under the tasks lock is the
    // admission decision, and `abort_all_and_wait` waits for outstanding reservations
    // to resolve. Spawning first and registering after let the inner task start its
    // sidecar child while a drain that had already snapshotted (and returned) could
    // not see it. Re-check right before the spawn too: callers checked before their
    // own awaits, and shutdown may have begun while waiting on the gate above.
    let refused = |session: &SteamSession| {
        if session.registrations_quiesced() {
            "Downloads are paused while the Steam account changes; please try again in a moment"
                .to_string()
        } else {
            "Steam session is shutting down".into()
        }
    };
    let Some(id) = session.reserve_task_slot() else {
        drop(_login_gate);
        return Err(refused(session));
    };
    if session.is_shutting_down() {
        session.release_task_reservation(id);
        drop(_login_gate);
        return Err(refused(session));
    }
    let task = tokio::spawn(async move {
        run_depot_downloader_sidecar(
            &bin,
            &working_dir,
            &args,
            signing_in.then_some(two_fa_rx),
            password,
            signing_in.then_some(SIGN_IN_TIMEOUT + std::time::Duration::from_secs(5)),
            event_tx,
        )
        .await
        .map_err(|e| e.to_string())
    });
    if session
        .register_reserved(id, task, signing_in.then_some(two_fa_tx))
        .await
        .is_none()
    {
        drop(_login_gate);
        return Err(refused(session));
    }
    drop(_login_gate);
    let mut activity = watch_activity(limits.watch_dir.as_deref()).await;
    // A task removed/aborted by a concurrent drain after the cancel was
    // notified (closed event channel / taken handle) is a *user* cancel
    // when the cancel signal was requested — map it to `DOWNLOAD_CANCELLED`
    // below instead of the generic red "Steam task was cancelled" error.
    let cancel_requested = |limits: &SidecarLimits| {
        limits
            .cancel
            .as_deref()
            .is_some_and(|cancel| cancel.is_requested())
    };
    loop {
        // Biased: when a cancel and an event are both ready, the cancel
        // branch wins the poll instead of racing the event branch (with
        // the sticky `CancelSignal` the cancel also survives losing here —
        // the next iteration's `wait` returns immediately).
        let next = tokio::select! {
            biased;
            () = wait_cancel(limits.cancel.as_deref()) => {
                // Keep the task registered until its teardown completed (see
                // `abort_task_and_wait`), so concurrent drains/late logins cannot miss it.
                session.abort_task_and_wait(id).await;
                session.unregister(id);
                return Err(DOWNLOAD_CANCELLED.into());
            }
            next = recv_within(&mut event_rx, limits.inactivity) => next,
        };
        let ev = match next {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(Stalled) => {
                // Silent but still writing files: keep waiting. A capped
                // (incomplete) walk also keeps waiting: writes past the
                // entry cap are invisible to it, so an unchanged partial
                // snapshot cannot prove the download stalled — treating
                // it as active/unknown fails safe (a genuinely hung
                // sidecar with a >cap folder is never stall-killed on
                // this evidence; cancellation still works).
                let now = watch_activity(limits.watch_dir.as_deref()).await;
                if !activity_proves_stall(activity, now) {
                    activity = now;
                    continue;
                }
                session.abort_task_and_wait(id).await;
                session.unregister(id);
                return Err("The download stopped responding. Try again.".into());
            }
        };
        if signing_in && ev == SidecarEvent::Authenticated {
            // The token is saved before Steam confirms the session. End the
            // manifest probe here so sign-in does not depend on a depot license.
            session.abort_task_and_wait(id).await;
            session.unregister(id);
            return Ok(());
        }
        let is_progress = matches!(ev, SidecarEvent::ProgressPercent(_));
        on_event(ev);
        // Refresh the activity snapshot on progress events: it must
        // describe the folder at the *last* event (the start of the
        // next silence window), not at loop start. A stale loop-start
        // snapshot compared equal to a post-write/no-change folder
        // (or missed writes between events) misjudged the stall.
        if is_progress {
            activity = watch_activity(limits.watch_dir.as_deref()).await;
        }
    }
    // Wait for the task to finish *while it stays registered* (so a concurrent drain
    // still finds and owns it), then take the handle only to collect its result.
    if !session.wait_task_finished(id).await {
        // Taken by abort_all/cancel_logins concurrently: the task was cancelled.
        session.unregister(id);
        return Err(if signing_in {
            SIGN_IN_CANCELLED
        } else if cancel_requested(&limits) {
            DOWNLOAD_CANCELLED
        } else {
            "Steam task was cancelled"
        }
        .into());
    }
    let res = match session.take_task(id) {
        Some(handle) => handle.await,
        None => {
            session.unregister(id);
            return Err(if signing_in {
                SIGN_IN_CANCELLED
            } else if cancel_requested(&limits) {
                DOWNLOAD_CANCELLED
            } else {
                "Steam task was cancelled"
            }
            .into());
        }
    };
    session.unregister(id);
    match res {
        Ok(Ok(())) if signing_in => {
            Err("Steam ended the sign-in without confirming the session.".into())
        }
        Ok(r) => r,
        Err(err) if err.is_cancelled() && signing_in => Err(SIGN_IN_CANCELLED.into()),
        Err(err) if err.is_cancelled() && cancel_requested(&limits) => {
            Err(DOWNLOAD_CANCELLED.into())
        }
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

    /// The account-file name re-read under `account_write_lock` (the same
    /// recheck the `Some` migration branch performs): a sign-in that landed
    /// while the vault read above ran — racing a vault clear — must be
    /// reported, not masked by the vault's stale `None`.
    fn account_file_name(&self) -> Option<String> {
        let _write_guard = self.account_write_lock.lock();
        let name = std::fs::read_to_string(self.account_path()).ok()?;
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    /// Saved account name. Older builds kept it in the keychain; it is moved once.
    pub fn account(&self) -> Option<String> {
        // Fast-path read under `account_write_lock` (the lock every account-file
        // writer holds): an unlocked read racing a writer's truncate+write could
        // observe an empty/partial name and report signed-out mid-sign-in. The
        // guard drops before the legacy migration below, which locks again for its
        // own recheck+write.
        {
            let _write_guard = self.account_write_lock.lock();
            if let Ok(name) = std::fs::read_to_string(self.account_path()) {
                let name = name.trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
        if !self.legacy_checked.load(Ordering::Relaxed) {
            // `legacy_checked` is set only once the migration *definitively*
            // completes below (no legacy copy, a superseding account file, or a
            // successful write). A vault read failure, a generation abort, or a
            // failed migration write leaves it clear so the next `account()`
            // call retries instead of poisoning the rest of the launch: the
            // vault caches its own read result, so a retry after a failed read
            // is cheap until a `put` clears that cache.
            // Generation check around the keychain read: a logout (or a newer sign-in)
            // landing meanwhile must not be undone by this migration writing the old
            // username back to the account file. The read itself runs unlocked (it can
            // prompt, and `account()` is synchronous and cannot hold `login_gate`), but
            // the recheck + write run under `account_write_lock` — the same lock the
            // sign-in save holds across its own generation recheck + write — so a
            // fresher login's write can never land between this check and write and
            // then be wrongly undone (a bare recheck-after-write undo could not tell
            // "my write just landed over a completed login" from "my write landed
            // first", and would delete the new login's account name).
            let generation = self.account_generation.load(Ordering::SeqCst);
            match VAULT.get(SECRET_STEAM_USERNAME) {
                // Each `None` verdict below re-reads the account file
                // under `account_write_lock` first (mirroring the `Some`
                // branch's recheck): a sign-in landing during the vault
                // read/clear race must not be reported as signed-out.
                Err(_) => return self.account_file_name(),
                Ok(None) => {
                    self.legacy_checked.store(true, Ordering::Relaxed);
                    return self.account_file_name();
                }
                Ok(Some(raw_name)) => {
                    let name = raw_name.trim().to_string();
                    if name.is_empty() {
                        self.legacy_checked.store(true, Ordering::Relaxed);
                        return self.account_file_name();
                    }
                    if self.account_generation.load(Ordering::SeqCst) != generation {
                        // Generation moved (a sign-in/sign-out landed during
                        // the vault read): re-read the account file under
                        // `account_write_lock` before reporting signed-out,
                        // mirroring the `None`/`Err` branches above — the
                        // fresher attempt may have just saved its name.
                        return self.account_file_name();
                    }
                    let _write_guard = self.account_write_lock.lock();
                    if self.account_generation.load(Ordering::SeqCst) != generation {
                        // Same re-read, here under the already-held write
                        // lock (inline read: `account_file_name` would
                        // re-lock the non-reentrant mutex).
                        let current = std::fs::read_to_string(self.account_path())
                            .map(|name| name.trim().to_string())
                            .unwrap_or_default();
                        return (!current.is_empty()).then_some(current);
                    }
                    // Recheck `legacy_checked` under the write lock too: the
                    // unlocked check at entry can be stale by now (a sign-out
                    // sets it after clearing the vault, a concurrent migration
                    // sets it after writing the account file). If the migration
                    // is already done, skip the write entirely — the legacy
                    // name read above may already have been cleared by a
                    // sign-out — and report only what the account file holds.
                    if self.legacy_checked.load(Ordering::SeqCst) {
                        let existing = std::fs::read_to_string(self.account_path())
                            .map(|current| current.trim().to_string())
                            .unwrap_or_default();
                        return (!existing.is_empty()).then_some(existing);
                    }
                    // Generation alone is not enough: a sign-in save for the *current*
                    // attempt does not bump the generation while it writes under this
                    // same lock, so a fresh account file it just wrote would still show
                    // `generation` unchanged — and this migration would overwrite the
                    // new sign-in with the legacy name. Require the file to still be
                    // empty/absent under the lock; if a name landed meanwhile, it (not
                    // the legacy copy) is the account.
                    let existing = std::fs::read_to_string(self.account_path())
                        .map(|current| current.trim().to_string())
                        .unwrap_or_default();
                    if !existing.is_empty() {
                        self.legacy_checked.store(true, Ordering::Relaxed);
                        return Some(existing);
                    }
                    let write_result = self.set_account_inner(Some(&name));
                    if self.account_generation.load(Ordering::SeqCst) != generation {
                        // Belt and braces: a generation *bump* landed during the write
                        // itself (its saver write is blocked on this lock, behind ours):
                        // undo the migrated name if the file still holds it. The pending
                        // saver then writes its own name over the cleared file. The
                        // migration aborted, so `legacy_checked` stays clear for a retry.
                        let still_migrated = std::fs::read_to_string(self.account_path())
                            .map(|current| current.trim() == name)
                            .unwrap_or(false);
                        if still_migrated {
                            let _ = self.set_account_inner(None);
                        }
                        // Re-read the account file (still under the held
                        // write lock) before reporting signed-out: the
                        // fresher attempt's name may already be there if
                        // its write was not the one blocked behind ours.
                        let current = std::fs::read_to_string(self.account_path())
                            .map(|name| name.trim().to_string())
                            .unwrap_or_default();
                        return (!current.is_empty()).then_some(current);
                    }
                    match write_result {
                        Ok(()) => {
                            self.legacy_checked.store(true, Ordering::Relaxed);
                        }
                        Err(err) => {
                            // Leave `legacy_checked` clear: the next `account()` call
                            // retries the write. This call still reports the legacy
                            // account (readable from the vault) rather than flipping
                            // signed-in state between calls.
                            tracing::warn!(
                                "could not migrate the legacy Steam account name to its file \
                                 ({err}); retrying on the next account read"
                            );
                        }
                    }
                    return Some(name);
                }
            }
        }
        // `legacy_checked` fallthrough: the migration is done, so the
        // account file is authoritative — re-read it under
        // `account_write_lock` instead of reporting the fast-path
        // read's stale empty. A sign-in landing between that read and
        // here (its save holds the same lock) is then reported, not
        // masked as signed-out for the rest of the call.
        self.account_file_name()
    }

    /// Writes the account file under `account_write_lock` (see `account()`).
    pub fn set_account(&self, name: Option<&str>) -> Result<(), String> {
        let _write_guard = self.account_write_lock.lock();
        self.set_account_inner(name)
    }

    fn set_account_inner(&self, name: Option<&str>) -> Result<(), String> {
        let path = self.account_path();
        match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => {
                std::fs::create_dir_all(&self.working_dir).map_err(|e| e.to_string())?;
                // Atomic write (temp + rename, like the migration
                // marker): `fs::write` truncates in place, so a crash
                // mid-write (or a reader racing the truncate) could
                // observe a torn/empty account name and report
                // signed-out. Writers are serialized by
                // `account_write_lock`, so the temp name cannot collide
                // across live writers; a stale regular leftover from a
                // pid-reused crash is reclaimed once.
                use std::io::Write as _;
                let tmp = self
                    .working_dir
                    .join(format!("{ACCOUNT_FILE}.tmp-{}", std::process::id()));
                let create_tmp = || {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&tmp)
                };
                let mut file = match create_tmp() {
                    Ok(file) => file,
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = std::fs::symlink_metadata(&tmp).map_err(|e| e.to_string())?;
                        if !meta.file_type().is_file() {
                            return Err(err.to_string());
                        }
                        std::fs::remove_file(&tmp).map_err(|e| e.to_string())?;
                        create_tmp().map_err(|e| e.to_string())?
                    }
                    Err(err) => return Err(err.to_string()),
                };
                let written = file
                    .write_all(name.as_bytes())
                    .and_then(|()| file.sync_all());
                drop(file);
                if let Err(err) = written {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err.to_string());
                }
                if let Err(err) = std::fs::rename(&tmp, &path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err.to_string());
                }
                #[cfg(unix)]
                {
                    if let Ok(dir) = std::fs::File::open(&self.working_dir) {
                        let _ = dir.sync_all();
                    }
                }
                Ok(())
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

/// RAII claim on one `deleting_folders` entry (see
/// `recover_install_leftovers`): releases exactly its own token on
/// drop — normal loop exit, `continue`, early return, *and panic
/// unwind* — so a folder can never stay claimed (and downloads for
/// it refused) forever because a manual release was skipped on some
/// path through the recovery pass. Token `0` with no registry is the
/// no-map fallback: drop is a no-op.
struct DeletingFolderClaim<'a> {
    deleting_folders: Option<&'a Mutex<HashMap<String, u64>>>,
    name: String,
    token: u64,
}

impl Drop for DeletingFolderClaim<'_> {
    fn drop(&mut self) {
        if let Some(deleting) = self.deleting_folders {
            let mut deleting = deleting.lock();
            if deleting.get(&self.name) == Some(&self.token) {
                deleting.remove(&self.name);
            }
        }
    }
}

/// Cleans up after an install that did not finish: a `workshop-backup/<id>` whose item is gone
/// is moved back (the app stopped mid-swap), any other backup is deleted, and staging folders
/// no running download owns are deleted. Errors are ignored; the next download tries again.
///
/// A backup is *never* restored when the user deleted the item: a
/// pending-delete tombstone covering the target (`pending_delete_dirs`,
/// snapshotted by the caller under the DB lock), a library deleting-set
/// registration, or a completed-delete generation newer than the backup's
/// marker (see `backup_generation_marker_path`, recorded at swap time)
/// each mean the folder's absence is the user's delete taking effect, not
/// a crashed swap — restoring it would resurrect the deleted wallpaper.
/// Such backups (and their stale siblings) are deleted instead.
fn recover_install_leftovers<F: Fn(&str) -> bool>(
    workshop_root: &Path,
    is_active: F,
    active_downloads: Option<&Mutex<HashMap<String, Arc<CancelSignal>>>>,
    deleting_folders: Option<&Mutex<HashMap<String, u64>>>,
    pending_delete_dirs: Option<&[String]>,
    claimed_guest_tempdirs: Option<&Mutex<HashSet<PathBuf>>>,
) {
    // The active set is re-checked under the registry lock immediately before each
    // folder delete/restore (per entry): a snapshot taken once at entry goes stale
    // during the (unlocked) deletes below, and a download that registers meanwhile
    // could have its staging/backup deleted or restored from under it. The lock is
    // only held for the membership check itself, never across a delete. The folder
    // entries are listed once up front, so a download registering after that works
    // in folders this pass never listed (it creates its staging after registering).
    // Claiming is atomic with the check: the folder id is inserted into
    // `deleting_folders` while the downloads lock is held, and `track_download`
    // refuses ids in that set under the same lock — so a download registering
    // after the claim is refused instead of losing its folder to the delete
    // below, and one registering before the claim is seen active and skipped.
    // The insert result is respected: an id already claimed by another
    // recovery pass is *not* claimed again (two passes must not both delete
    // the same folder, and the first pass's release must not reopen the
    // folder under the second). Each successful claim takes a unique token
    // and only its own token releases it.
    static NEXT_CLAIM_TOKEN: AtomicU64 = AtomicU64::new(0);
    let claim_deleting = |name: &str| -> Option<DeletingFolderClaim<'_>> {
        // Token `0` with no registry is the fallback (tests pass
        // neither map): the `is_active` check alone decides, and the
        // guard's drop is a no-op.
        let try_claim = |name: &str| -> Option<DeletingFolderClaim<'_>> {
            match deleting_folders {
                Some(deleting) => {
                    let mut lock = deleting.lock();
                    if lock.contains_key(name) {
                        return None;
                    }
                    let token = NEXT_CLAIM_TOKEN.fetch_add(1, Ordering::SeqCst) + 1;
                    lock.insert(name.to_string(), token);
                    Some(DeletingFolderClaim {
                        deleting_folders: Some(deleting),
                        name: name.to_string(),
                        token,
                    })
                }
                None => Some(DeletingFolderClaim {
                    deleting_folders: None,
                    name: name.to_string(),
                    token: 0,
                }),
            }
        };
        match active_downloads {
            Some(downloads) => {
                let downloads = downloads.lock();
                if downloads.contains_key(name) {
                    return None;
                }
                try_claim(name)
            }
            None => {
                if is_active(name) {
                    return None;
                }
                try_claim(name)
            }
        }
    };
    // Collect every occupant (`symlink_metadata`, not `is_dir`): a
    // regular file or a dangling link squatting on a backup/staging
    // name is a leftover too — `is_dir` (which follows links) skipped
    // dangling occupants entirely, and `remove_dir_all` alone could
    // never clear the non-directory ones below.
    let entries = |dir: PathBuf| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| std::fs::symlink_metadata(e.path()).is_ok())
            // Generation-marker FILES (`<id>.deleted-generation`) are
            // evidence beside a backup, never backups themselves: the
            // backup loop below would otherwise treat the marker as
            // an item folder (validating/renaming a file onto the
            // workshop target), and the stale-sibling loop would
            // clear a stale marker as a non-directory occupant.
            .filter(|e| {
                let file_name = e.file_name();
                let name = file_name.to_string_lossy();
                // `<id>.deleted-generation.tmp-<pid>-<n>` temp markers
                // (the `write_backup_completed_generation` temp+rename
                // staging files) are excluded too: a temp still being
                // written by marker publication must never be treated
                // as a backup/stale occupant and deleted under it.
                !name.ends_with(".deleted-generation") && !name.contains(".deleted-generation.tmp-")
            })
            .collect::<Vec<_>>()
    };
    // Whether the user deleted `target` since the backup at `backup_path`
    // was taken aside: in-flight removal, a tombstone, or a completed
    // delete newer than the backup's generation marker. A *markerless*
    // backup (pre-marker legacy, or a marker write that failed) proves
    // nothing on its own: the completed generation recorded nowhere near
    // the backup cannot say whether that delete preceded the backup
    // (restore the sole copy) or followed it (discard). The deleting-set
    // and tombstone checks above still discard a genuinely deleted item,
    // so a markerless backup with no tombstone and a missing target is
    // restored — resurrecting nothing the user provably deleted, and never
    // discarding the sole remaining copy on an unprovable guess.
    let user_deleted = |target: &Path, backup_path: &Path| -> bool {
        let target_string = target.to_string_lossy();
        if crate::commands::library::wallpaper_deleting_contains(&target_string) {
            return true;
        }
        if let Some(pending) = pending_delete_dirs {
            if crate::commands::library::tombstone_covers(pending, &target_string) {
                return true;
            }
        }
        match read_backup_completed_generation(backup_path) {
            Some(generation_at_backup) => {
                crate::commands::library::wallpaper_completed_delete_changed_since(
                    &target_string,
                    generation_at_backup,
                )
            }
            None => false,
        }
    };
    // Crash window in `install_staged`: a pre-existing backup was renamed
    // to a `.stale-` sibling and the process died before the swap recreated
    // `workshop-backup/<id>`. The backup loop below keys recovery on the
    // backup path and skips `.stale-` siblings, so that sole older copy was
    // orphaned forever (never restored, never cleaned). Before the scan,
    // restore each stale sibling whose backup path is missing back to that
    // path (validated as a workshop item folder; its generation marker
    // moves with it), claimed like every other folder this pass touches.
    // The backup loop then applies its usual user-deleted / target-exists
    // decisions to the restored backup — including discarding it when the
    // user deleted the item in the meantime.
    let backup_root = sibling_dir(workshop_root, "workshop-backup");
    for entry in entries(backup_root.clone()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix('.') else {
            continue;
        };
        if !rest.contains(".stale-") {
            continue;
        }
        let Some(id) = rest.split(".stale-").next().filter(|id| !id.is_empty()) else {
            continue;
        };
        let backup = backup_root.join(id);
        if std::fs::symlink_metadata(&backup).is_ok() {
            // A backup of record exists: the loop below (and its stale
            // cleanup) owns this sibling.
            continue;
        }
        // Newest-readable-or-none (`valid_stale_sibling`): only the
        // newest preserved sibling may be restored to the free backup
        // slot, and only when it is readable. Restoring whichever
        // readable sibling this iteration reached first (the old
        // per-entry check) could install an OLDER copy over a newer
        // unreadable one — a downgrade the backup loop then treats as
        // the copy of record. A non-chosen real directory stays for
        // the next pass; a non-directory stale occupant (regular
        // file, dangling link) can never be the preserved item copy
        // and is cleared (claimed) instead of leaking every pass.
        if valid_stale_sibling(&backup, id).as_deref() != Some(entry.path().as_path()) {
            let is_real_dir = std::fs::symlink_metadata(entry.path())
                .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
            if !is_real_dir {
                if let Some(_claim) = claim_deleting(id) {
                    let _ = remove_occupant(&entry.path());
                }
            }
            continue;
        }
        let Some(_claim) = claim_deleting(id) else {
            continue;
        };
        // Rechecked under the claim: another recovery pass may have
        // restored a backup for this id while this one was validating.
        if std::fs::symlink_metadata(&backup).is_err() {
            match std::fs::rename(&entry.path(), &backup) {
                Ok(()) => {
                    if let Err(err) = restore_stale_backup_marker(&entry.path(), &backup) {
                        tracing::warn!(
                            "could not move the stale backup marker for {} back to {} ({err}); \
                             the marker stays at its stale name for the next pass",
                            entry.path().display(),
                            backup.display()
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        "could not restore preserved stale backup {} to {}: {err}",
                        entry.path().display(),
                        backup.display()
                    )
                }
            }
        }
        // `_claim` drops here, releasing the folder claim.
    }
    for entry in entries(sibling_dir(workshop_root, "workshop-backup")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Preserved stale siblings (`.<id>.stale-<pid>-<n>`, see
        // `stale_backup_path`) are not backups of record: restoring or
        // deleting them as if `<name>` were a workshop id would resurrect
        // them under a junk folder name (or delete a sole older copy).
        // Their owning backup's pass cleans them up instead.
        if name.starts_with('.') && name.contains(".stale-") {
            continue;
        }
        let target = workshop_root.join(entry.file_name());
        // Returns whether the backup slot was consumed AND no
        // preserved sibling must be kept for the next pass: the
        // caller cleans up the marker/siblings only then. A failed
        // sibling rename (the invalid backup occupant is already
        // discarded, so the backup path reads free) must return
        // `false` — keying cleanup on the backup path alone deleted
        // the sole preserved sibling the rename had just failed on.
        let recover = |path: &Path| -> bool {
            let mut consumed = false;
            // Occupancy is symlink-aware: a dangling link at the target
            // counts as present (an invalid target to replace below),
            // never as absent-with-a-free-rename.
            let target_present = path_occupies(&target);
            if target_present
                && truongpaper_steam::local_sync::read_item_dir(&target, &name).is_some()
            {
                // Target is a valid item (readable `project.json`): the
                // install completed before the crash, so the backup is
                // superseded and discarded.
                consumed = remove_occupant(path).is_ok();
            } else if target_present && user_deleted(&target, path) {
                consumed = remove_occupant(path).is_ok();
            } else if target_present {
                // Target exists but is not a valid item (no readable
                // object `project.json`): never discard the backup —
                // it may be the last good copy. Replace the invalid
                // target with the backup instead; a failed replace
                // keeps the backup at its path for the next pass.
                // Validate the backup FIRST: deleting the target to
                // restore an unreadable backup would destroy the only
                // (invalid-looking but maybe merely misread) target copy
                // and strand nothing to recover from. An unreadable
                // backup aborts the restore with both copies kept.
                if truongpaper_steam::local_sync::read_item_dir(path, &name).is_none() {
                    tracing::warn!(
                        "backup {} is not a readable item either; keeping both it \
                         and invalid target {} untouched for the next pass",
                        path.display(),
                        target.display()
                    );
                    return false;
                }
                // `remove_occupant`: a dir-link/junction target needs
                // the `remove_dir` fallback, a real dir the tree
                // removal, anything else a plain unlink.
                let removed = remove_occupant(&target);
                match removed {
                    Ok(()) => {
                        // Recheck user-deleted after the removal, before the
                        // rename: a delete that registered/completed while
                        // the invalid target was being removed must not be
                        // undone by resurrecting the backup over it. The
                        // backup stays at its path (kept, not discarded)
                        // for the caller's normal user-deleted handling.
                        if user_deleted(&target, path) {
                            tracing::warn!(
                                "user deleted {} while its invalid target was being \
                                 removed; keeping backup {} instead of restoring it",
                                target.display(),
                                path.display()
                            );
                            return false;
                        }
                        let _ = std::fs::create_dir_all(workshop_root);
                        if let Err(err) = std::fs::rename(path, &target) {
                            tracing::warn!(
                                "could not restore backup {} over invalid target {} \
                                 ({err}); keeping the backup for the next pass",
                                path.display(),
                                target.display()
                            );
                        } else {
                            consumed = true;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            "could not remove invalid target {} to restore backup {} \
                             ({err}); keeping the backup for the next pass",
                            target.display(),
                            path.display()
                        );
                    }
                }
            } else if user_deleted(&target, path) {
                // Rechecked immediately before the rename: a delete that
                // registered or completed between the caller's check above
                // and this restore must not be undone by it — discard the
                // backup instead of resurrecting the deleted folder.
                consumed = remove_occupant(path).is_ok();
            } else {
                // Absent target, not user-deleted. A VALID backup
                // restores as before. An INVALID backup-slot occupant
                // (non-directory, or a directory that is not a readable
                // item) must not be discarded — nor renamed onto the
                // target — before consulting the preserved-stale
                // siblings: one of them may be the sole valid copy
                // left, and the caller's post-recovery sibling cleanup
                // would delete it unread once the backup path is gone.
                let backup_is_dir = std::fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
                let backup_valid = backup_is_dir
                    && truongpaper_steam::local_sync::read_item_dir(path, &name).is_some();
                if backup_valid {
                    let _ = std::fs::create_dir_all(workshop_root);
                    // Replace a dangling link that landed at the target
                    // after the presence check, so the rename installs
                    // the folder itself.
                    remove_dangling_link(&target);
                    consumed = std::fs::rename(path, &target).is_ok();
                } else if let Some(sibling) = valid_stale_sibling(path, &name) {
                    if user_deleted(&target, &sibling) {
                        // The sibling is the deleted item too: discarding
                        // the invalid occupant (and letting the caller's
                        // cleanup take the sibling) is correct here.
                        consumed = remove_occupant(path).is_ok();
                    } else {
                        // Validated sibling in hand FIRST; only now is
                        // the invalid backup occupant discarded, so no
                        // ordering can strand the target with neither
                        // copy. (A sibling rename failure below keeps
                        // the sibling for the next pass, whose pre-scan
                        // restores it to the now-free backup slot.)
                        let _ = remove_occupant(path);
                        if user_deleted(&target, &sibling) {
                            tracing::warn!(
                                "user deleted {} while its invalid backup {} was being \
                                 discarded; keeping stale sibling {} instead of restoring it",
                                target.display(),
                                path.display(),
                                sibling.display()
                            );
                            return false;
                        }
                        let _ = std::fs::create_dir_all(workshop_root);
                        remove_dangling_link(&target);
                        if let Err(err) = std::fs::rename(&sibling, &target) {
                            tracing::warn!(
                                "could not restore stale backup sibling {} to {} ({err}); \
                                 keeping the sibling for the next pass",
                                sibling.display(),
                                target.display()
                            );
                        } else {
                            consumed = true;
                        }
                    }
                } else if backup_is_dir {
                    // Unreadable newest backup and no readable sibling:
                    // do NOT install the unreadable folder onto the
                    // absent target (it would land as a broken workshop
                    // item), and do not consume the slot — returning
                    // `false` keeps the caller's sibling cleanup off,
                    // so the preserved siblings stay untouched too for
                    // the next pass to re-examine as-is.
                    tracing::warn!(
                        "backup {} is not a readable item and no readable stale \
                         sibling exists; keeping it and its siblings untouched \
                         instead of installing it over absent target {}",
                        path.display(),
                        target.display()
                    );
                } else {
                    // A non-directory backup occupant (regular file, link)
                    // can never be a restorable item folder: clear it
                    // instead of renaming it onto the workshop target.
                    consumed = remove_occupant(path).is_ok();
                }
            }
            consumed
        };
        // A backup of a download still running is mid-swap, not a leftover: never touch it.
        if let Some(_claim) = claim_deleting(&name) {
            if user_deleted(&target, &entry.path()) {
                // The user deleted this wallpaper: the backup must not come
                // back (nor may stale siblings of it), marker included.
                // The marker and siblings are only removed once the backup
                // dir is actually gone: a failed removal (locked files)
                // retains the generation marker so the next recovery pass
                // still knows this backup was user-deleted instead of
                // discarding the evidence and guessing.
                if let Err(err) = remove_occupant(&entry.path()) {
                    if std::fs::symlink_metadata(entry.path()).is_ok() {
                        tracing::warn!(
                            "could not remove user-deleted backup {} ({err}); \
                             retaining its generation marker for the next recovery pass",
                            entry.path().display()
                        );
                        // `_claim` drops on `continue`, releasing the claim.
                        continue;
                    }
                }
                remove_backup_generation_marker(&entry.path());
                cleanup_stale_backup_siblings(&entry.path());
            } else {
                let consumed = recover(&entry.path());
                if consumed && std::fs::symlink_metadata(entry.path()).is_err() {
                    // Backup consumed (restored or discarded): its marker
                    // and any stale siblings are superseded too.
                    remove_backup_generation_marker(&entry.path());
                    cleanup_stale_backup_siblings(&entry.path());
                }
            }
            // `_claim` drops at the block end, releasing the claim.
        }
    }
    for entry in entries(sibling_dir(workshop_root, "workshop-staging")) {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `.guest-*` temp folders belong to GGNetwork downloads: a still-
        // running one must never be touched (its name carries no workshop id
        // to check against the active registry), but a killed download's
        // stranded tempdir would otherwise accumulate forever. Sweep only
        // age-stale ones (no content modified within `GUEST_TEMP_STALE_AGE`;
        // an active download keeps its newest mtime fresh), claimed like
        // every other staging entry.
        if name.starts_with(".guest-") {
            // Claimed by a tracked download (recorded at claim time,
            // see `DownloadGuard::record_guest_tempdir`): never sweep,
            // however stale its contents look — a tracked guest
            // download in a long lookup/transfer phase can hold a
            // tempdir whose newest mtime ages past the stale bound.
            // Rechecked after the claim below as well, closing the
            // window where the claim registers during the sweep.
            let guest_claimed =
                |path: &Path| claimed_guest_tempdirs.is_some_and(|set| set.lock().contains(path));
            if !guest_claimed(&entry.path()) && guest_tempdir_is_stale(&entry.path()) {
                if let Some(_claim) = claim_deleting(&name) {
                    if !guest_claimed(&entry.path()) {
                        let _ = remove_occupant(&entry.path());
                    }
                }
            }
            continue;
        }
        if name.starts_with('.') {
            continue;
        }
        if let Some(_claim) = claim_deleting(&name) {
            let _ = remove_occupant(&entry.path());
        }
    }
}

/// Sibling marker file recording the *completed-delete generation* of the
/// install target at the moment its previous copy was moved aside to
/// `backup` (one decimal line). `recover_install_leftovers` compares it
/// against the live generation: a delete completing after the swap bumps
/// the generation, which is how recovery tells "user deleted it" apart
/// from "app stopped mid-swap" even after the tombstone has been cleared.
fn backup_generation_marker_path(backup: &Path) -> PathBuf {
    PathBuf::from(format!("{}.deleted-generation", backup.display()))
}

/// Whether an entry occupies `path` at all, dangling symlink included:
/// `Path::exists` follows the final component, so a dangling link at a
/// workshop target read as "absent" — install/recovery then renamed
/// over (or beside) the link and misclassified the swap state. The
/// `symlink_metadata` probe is the occupancy test those sites need.
fn path_occupies(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Unlinks a symlink itself (never its target): `remove_file` handles
/// file links (and on Unix, links of either target type); on Windows a
/// directory symlink/junction must go through `remove_dir`, which
/// removes the reparse point itself rather than following it.
/// Mirrors `unlink_link_no_follow` in the steam crate. Only attempted
/// on a confirmed symlink — a real directory is never `remove_dir`'d
/// here. Fails closed if both calls fail.
fn unlink_link_no_follow(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
                && std::fs::remove_dir(path).is_ok()
            {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

/// Removes whatever occupies `path` without following a final symlink:
/// a real directory tree via `remove_dir_all`; anything else (regular
/// file, symlink/junction, FIFO, …) via unlink. A missing path is
/// already clear. `remove_dir_all` alone left regular-file and
/// dangling-link occupants in place forever (and failed the staging
/// clear that precedes every download).
fn remove_occupant(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(path)
    } else if meta.file_type().is_symlink() {
        unlink_link_no_follow(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Removes a dangling symlink at `path` (present per
/// `symlink_metadata`, absent per `exists`) so a following rename onto
/// `path` installs the folder itself instead of colliding with the
/// dead link. A live target (symlink or otherwise) is left untouched.
fn remove_dangling_link(path: &Path) {
    if path.exists() {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            let _ = unlink_link_no_follow(path);
        }
    }
}

fn read_backup_completed_generation(backup: &Path) -> Option<u64> {
    std::fs::read_to_string(backup_generation_marker_path(backup))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The completed-delete generation of `target` right now. Captured at swap
/// start and written into the backup marker by [`install_staged`]: a delete
/// completing after the capture bumps the generation beyond the marker, so
/// recovery treats the backup as user-deleted. Capturing at marker-write
/// time (after the target→backup rename) would instead record that delete's
/// bump and make recovery restore the just-deleted folder.
/// Whether a *later* delete completed is compared against this snapshot.
fn capture_completed_generation(target: &Path) -> u64 {
    crate::commands::library::wallpaper_completed_delete_generation(&target.to_string_lossy())
}

/// Writes the generation marker for `backup`. The error is propagated:
/// callers abort the swap before renaming the staged copy in when the marker
/// cannot be recorded — a markerless backup proves nothing about whether a
/// later delete followed it, so recovery could resurrect a deleted folder
/// (or discard the sole copy) on an unprovable guess.
fn write_backup_completed_generation(backup: &Path, generation: u64) -> std::io::Result<()> {
    use std::io::Write as _;
    // Temp+rename+fsync: a direct `fs::write` torn by a crash leaves a
    // partial generation line that parses as "no marker", and recovery
    // then cannot tell a later user delete from a crash (see the fn
    // doc above). Write the whole line to a unique sibling temp,
    // fsync it, rename it over the marker, then fsync the parent dir
    // so the rename itself is durable. The temp name is O_EXCL via
    // `create_new` (never through a pre-planted link).
    static MARKER_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let marker = backup_generation_marker_path(backup);
    let tmp_name = format!(
        "{}.tmp-{}-{}",
        marker.display(),
        std::process::id(),
        MARKER_TMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let tmp = PathBuf::from(tmp_name);
    let write_tmp = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(format!("{generation}\n").as_bytes())?;
        file.sync_all()
    })();
    if let Err(err) = write_tmp {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &marker) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // Durable rename (Unix directory fsync; Windows has no dir sync).
    #[cfg(unix)]
    if let Some(parent) = marker.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Renames `from` to `to` with retries (a locked destination can clear
/// moments later), refusing to rename over an existing `to`.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..3 {
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("rename target {} already exists", to.display()),
            ));
        }
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < 2 => {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.expect("rename loop records an error before exhausting attempts"))
}

fn remove_backup_generation_marker(backup: &Path) {
    let _ = std::fs::remove_file(backup_generation_marker_path(backup));
}

/// Moves a stale sibling's generation marker back to `backup`'s marker
/// name (after the stale folder itself was renamed back there).
/// Failures PROPAGATE: swallowing the rename error left the marker at
/// the stale name while callers proceeded to write a fresh marker at
/// `backup`'s name — overwriting evidence whose folder move had in
/// fact failed, or stranding the only generation record at a path no
/// recovery pass reads for this backup.
fn restore_stale_backup_marker(stale: &Path, backup: &Path) -> std::io::Result<()> {
    let stale_marker = backup_generation_marker_path(stale);
    if std::fs::symlink_metadata(&stale_marker).is_ok() {
        rename_with_retry(&stale_marker, &backup_generation_marker_path(backup))?;
    }
    Ok(())
}

fn remove_stale_backup_marker(stale: &Path) {
    let _ = std::fs::remove_file(backup_generation_marker_path(stale));
}

/// Unique sibling path a pre-existing backup is preserved at while a swap
/// that needs the `backup` path itself is attempted (see [`install_staged`]).
fn stale_backup_path(backup: &Path) -> PathBuf {
    static STALE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = backup
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stale_name = format!(
        ".{name}.stale-{}-{}",
        std::process::id(),
        STALE_COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    match backup.parent() {
        Some(parent) => parent.join(stale_name),
        None => PathBuf::from(stale_name),
    }
}

fn stale_backup_prefix(backup: &Path) -> String {
    let name = backup
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(".{name}.stale-")
}

/// All preserved-stale siblings of `backup` (see [`stale_backup_path`]),
/// sorted for determinism.
fn stale_backup_siblings(backup: &Path) -> Vec<PathBuf> {
    let Some(parent) = backup.parent() else {
        return Vec::new();
    };
    let prefix = stale_backup_prefix(backup);
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut siblings: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    siblings.sort();
    siblings
}

/// The NEWEST preserved-stale sibling (latest directory mtime) of
/// `backup`, but only when it is a READABLE item folder for `name`;
/// `None` otherwise. Recovery's absent-target path consults this
/// BEFORE discarding an invalid backup-slot occupant: the sibling
/// may be the sole valid copy left, and the post-recovery sibling
/// cleanup would otherwise delete it unread. An UNREADABLE newest
/// sibling reads as unknown — `None`, never an older readable
/// sibling: the newest preserved copy supersedes the older ones, so
/// installing an older copy over it would downgrade the item (and
/// the caller's cleanup would then delete the newest copy unread).
/// The next recovery pass re-examines the newest copy as-is.
fn valid_stale_sibling(backup: &Path, name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = stale_backup_siblings(backup)
        .into_iter()
        .filter(|sibling| sibling.is_dir())
        .collect();
    // Newest first: latest mtime, path as a deterministic tie-break.
    let mtime = |path: &Path| {
        std::fs::symlink_metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    };
    dirs.sort_by(|a, b| mtime(a).cmp(&mtime(b)).then_with(|| a.cmp(b)));
    let newest = dirs.last()?;
    truongpaper_steam::local_sync::read_item_dir(newest, name).map(|_| newest.clone())
}

fn cleanup_stale_backup_siblings(backup: &Path) {
    let siblings = stale_backup_siblings(backup);
    // Siblings are preserved folders; their generation-marker files share
    // the prefix. A sibling folder's marker is removed only once the
    // folder itself is actually gone: discarding the marker while a
    // locked folder remains would lose the completed-delete generation
    // evidence recovery needs for that remaining copy.
    let mut remaining_dirs: Vec<PathBuf> = Vec::new();
    for sibling in &siblings {
        if sibling.to_string_lossy().ends_with(".deleted-generation") {
            continue;
        }
        let _ = std::fs::remove_dir_all(sibling);
        if std::fs::symlink_metadata(sibling).is_ok() {
            let _ = std::fs::remove_file(sibling);
        }
        if std::fs::symlink_metadata(sibling).is_ok() {
            tracing::warn!(
                "could not remove stale backup sibling {}; retaining its generation marker",
                sibling.display()
            );
            remaining_dirs.push(sibling.clone());
        }
    }
    for sibling in &siblings {
        let Some(base) = sibling
            .to_string_lossy()
            .strip_suffix(".deleted-generation")
            .map(PathBuf::from)
        else {
            continue;
        };
        if remaining_dirs.contains(&base) {
            continue;
        }
        let _ = std::fs::remove_file(sibling);
    }
}

/// Puts one preserved stale sibling back at `backup` (which must currently
/// be free) and drops any others: used after a verified restore, where the
/// stale copy is again the backup of record for the restored target.
fn restore_first_stale_sibling(backup: &Path) {
    // Only directories are preserved copies: a sibling's generation-marker
    // *file* shares the `.stale-` prefix and must never be renamed onto
    // `backup` (a file where the next pass expects a folder). Marker files
    // of non-restored siblings are still removed in the loop below.
    let siblings = stale_backup_siblings(backup);
    // Newest-readable-or-none (the backup's folder name is the
    // workshop id): restoring the path-sorted FIRST directory (the
    // old pick) could put an older copy back as the backup of record
    // over a newer preserved copy — and the drop loop below then
    // deleted that newer copy unread. When the newest sibling is
    // unreadable, restore nothing and drop nothing: every sibling
    // stays for the next pass to re-examine.
    let name = backup
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let first_dir = valid_stale_sibling(backup, &name);
    if first_dir.is_none()
        && siblings
            .iter()
            .any(|path| path.is_dir() && !path.to_string_lossy().ends_with(".deleted-generation"))
    {
        return;
    }
    if let Some(first) = &first_dir {
        match std::fs::rename(first, backup) {
            Ok(()) => {
                if let Err(err) = restore_stale_backup_marker(first, backup) {
                    tracing::warn!(
                        "could not move the stale backup marker for {} back to {} ({err}); \
                         the marker stays at its stale name for the next pass",
                        first.display(),
                        backup.display()
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    "could not restore the preserved backup {} to {}: {err}",
                    first.display(),
                    backup.display()
                );
            }
        }
    }
    for sibling in siblings {
        // The restored (or, on rename failure, preserved) first directory
        // is never deleted here; everything else goes.
        if Some(&sibling) == first_dir.as_ref() {
            continue;
        }
        // A generation-marker file goes only once its sibling folder is
        // gone (see `cleanup_stale_backup_siblings`).
        if let Some(base) = sibling
            .to_string_lossy()
            .strip_suffix(".deleted-generation")
            .map(PathBuf::from)
        {
            // The preserved first directory (rename onto `backup` failed
            // above) resolves from its marker filename, but must never be
            // deleted through the marker branch: the exact-path skip at the
            // top of this loop only matches the directory's own path, not
            // its marker's. Keep both the preserved copy and its marker.
            if first_dir.as_ref() == Some(&base) {
                continue;
            }
            if std::fs::symlink_metadata(&base).is_ok() {
                let _ = std::fs::remove_dir_all(&base);
                if std::fs::symlink_metadata(&base).is_ok() {
                    tracing::warn!(
                        "could not remove stale backup sibling {}; retaining its generation marker",
                        base.display()
                    );
                    continue;
                }
            }
            let _ = std::fs::remove_file(&sibling);
            continue;
        }
        let _ = std::fs::remove_dir_all(&sibling);
        let _ = std::fs::remove_file(&sibling);
    }
}

/// Replaces `target` with the finished `staged` folder. The old `target` is kept in
/// `backup` across the swap (restored in place if the swap rename itself fails) and
/// deliberately *not* deleted here: the caller deletes it only after its
/// scan/commit succeeds, and restores it on rollback (cancelled/refused commit), so a
/// commit failure after the swap cannot strand the item with no previous copy. A
/// crash in between leaves the backup for `recover_install_leftovers`.
///
/// Backup deletion ordering: a pre-existing `backup` folder is never
/// deleted before the swap succeeds. When the target also exists, the
/// pre-existing backup is first preserved at a unique stale sibling (and
/// put back if the swap fails and the restore verifies), so the sole older
/// copy survives every failure path; it is deleted only once the new copy
/// is in place. When only the backup exists (an earlier attempt already
/// moved the old copy aside but its restore rename failed, or a crash
/// landed mid-swap), that backup *is* the previous copy: the staged folder
/// is swapped in beside it without touching it, and a failed swap tries to
/// restore it — with the restore result checked (propagated/logged, backup
/// preserved) so the caller's retry re-enters this same sole-copy state
/// instead of deleting the only copy of the previous install.
fn install_staged(staged: &Path, target: &Path, backup: &Path) -> std::io::Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.exists()) {
        std::fs::create_dir_all(parent)?;
    }
    // A dangling symlink at the target counts as an old copy present:
    // it is moved aside to `backup` below like any other old target,
    // instead of the staged rename landing on top of the dead link.
    let had_old = path_occupies(target);
    let backup_exists = std::fs::symlink_metadata(backup).is_ok();
    // Generation snapshot at swap start, before any rename below and before
    // the marker write: a delete completing after this capture bumps beyond
    // the marker, so recovery treats the backup as user-deleted.
    let generation_at_swap_start = capture_completed_generation(target);

    if backup_exists && !had_old {
        // Sole-copy state: the previous copy is already aside at `backup`.
        // Never delete it here; swap the staged copy in beside it.
        if read_backup_completed_generation(backup).is_none() {
            // Abort before the rename when the marker cannot be recorded:
            // proceeding markerless would leave recovery unable to tell a
            // later user delete from a crash (see the fn doc above).
            write_backup_completed_generation(backup, generation_at_swap_start)?;
        }
        remove_dangling_link(target);
        return match std::fs::rename(staged, target) {
            Ok(()) => {
                // Swap verified: older preserved siblings are superseded
                // (the aside backup itself stays for the caller's commit).
                cleanup_stale_backup_siblings(backup);
                Ok(())
            }
            Err(err) => {
                match std::fs::rename(backup, target) {
                    Ok(()) => {
                        // Restore verified: target holds the previous copy
                        // again, so this backup (and its marker) are done.
                        remove_backup_generation_marker(backup);
                        restore_first_stale_sibling(backup);
                    }
                    Err(restore_err) => {
                        // Preserve the sole copy for the caller's retry:
                        // the next attempt re-enters this branch.
                        tracing::warn!(
                            "install swap for {} failed ({err}) and restoring the \
                             previous copy {} also failed ({restore_err}); \
                             preserving the backup for retry",
                            target.display(),
                            backup.display()
                        );
                    }
                }
                Err(err)
            }
        };
    }

    // Preserve a pre-existing backup at a stale sibling rather than
    // deleting it before the swap: it may be the sole older copy. Its
    // generation marker moves with it (to the stale path's marker name),
    // so putting the stale copy back on a failure path also puts its
    // marker back; the new backup writes its own marker below.
    let stale_backup = if backup_exists {
        let stale = stale_backup_path(backup);
        std::fs::rename(backup, &stale)?;
        let marker = backup_generation_marker_path(backup);
        if std::fs::symlink_metadata(&marker).is_ok() {
            let stale_marker = backup_generation_marker_path(&stale);
            // Propagate: on failure put the preserved backup back at
            // `backup` and abort BEFORE any later marker write at
            // `backup`'s marker name — overwriting the still-present
            // old marker would destroy the preserved copy's
            // generation evidence while it sits at the stale path.
            if let Err(err) = rename_with_retry(&marker, &stale_marker) {
                let _ = std::fs::rename(&stale, backup);
                return Err(err);
            }
        }
        Some(stale)
    } else {
        None
    };
    if stale_backup.is_none() {
        // A stray marker from a previous backup at this path: the new
        // backup writes its own below. (A marker file is not a copy.)
        remove_backup_generation_marker(backup);
    }

    if had_old {
        if let Some(parent) = backup.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Err(err) = std::fs::rename(target, backup) {
            if let Some(stale) = &stale_backup {
                if let Err(restore_err) = std::fs::rename(stale, backup) {
                    tracing::warn!(
                        "could not move the preserved backup {} back to {}: {restore_err}",
                        stale.display(),
                        backup.display()
                    );
                } else if let Err(marker_err) = restore_stale_backup_marker(stale, backup) {
                    tracing::warn!(
                        "could not move the preserved backup marker for {} back to {} \
                         ({marker_err}); the marker stays at its stale name",
                        stale.display(),
                        backup.display()
                    );
                }
            }
            return Err(err);
        }
        // Record the swap-start generation in the backup marker. On a write
        // failure abort the swap *before* the staged rename: put the previous
        // copy back at `target` (and the preserved older backup back at
        // `backup`) so no rename happens on an unprovable marker.
        if let Err(err) = write_backup_completed_generation(backup, generation_at_swap_start) {
            tracing::warn!(
                "could not record the completed-delete generation for backup {}; \
                 aborting the install swap for {}",
                backup.display(),
                target.display()
            );
            match rename_with_retry(backup, target) {
                Ok(()) => {
                    remove_backup_generation_marker(backup);
                    if let Some(stale) = &stale_backup {
                        if let Err(restore_err) = std::fs::rename(stale, backup) {
                            tracing::warn!(
                                "could not restore the preserved backup {} to {}: {restore_err}",
                                stale.display(),
                                backup.display()
                            );
                        } else if let Err(marker_err) = restore_stale_backup_marker(stale, backup) {
                            tracing::warn!(
                                    "could not move the preserved backup marker for {} back to {} ({marker_err}); the marker stays at its stale name",
                                    stale.display(),
                                    backup.display()
                                );
                        }
                    }
                }
                Err(restore_err) => {
                    // Previous copy stays aside at `backup` for the retry /
                    // `recover_install_leftovers` (sole-copy state).
                    tracing::warn!(
                        "aborting the install swap for {} could not restore the previous \
                         copy {} either ({restore_err}); preserving the backup for retry",
                        target.display(),
                        backup.display()
                    );
                }
            }
            return Err(err);
        }
    }
    remove_dangling_link(target);
    match std::fs::rename(staged, target) {
        Ok(()) => {
            // Swap verified: only now may the preserved older backup go,
            // and its generation marker only once the folder is gone.
            if let Some(stale) = &stale_backup {
                match std::fs::remove_dir_all(stale) {
                    Ok(()) => remove_stale_backup_marker(stale),
                    Err(_err) if std::fs::symlink_metadata(stale).is_err() => {
                        remove_stale_backup_marker(stale)
                    }
                    Err(err) => {
                        tracing::warn!(
                            "could not remove the preserved stale backup {} ({err}); \
                             retaining its generation marker for the next cleanup pass",
                            stale.display()
                        );
                    }
                }
            }
            Ok(())
        }
        Err(err) => {
            if had_old {
                match std::fs::rename(backup, target) {
                    Ok(()) => {
                        // Restore verified: the previous copy is back at
                        // `target`; put the preserved older backup back at
                        // `backup` instead of deleting it.
                        remove_backup_generation_marker(backup);
                        if let Some(stale) = &stale_backup {
                            if let Err(restore_err) = std::fs::rename(stale, backup) {
                                tracing::warn!(
                                    "could not restore the preserved backup {} to {}: {restore_err}",
                                    stale.display(),
                                    backup.display()
                                );
                            } else if let Err(marker_err) =
                                restore_stale_backup_marker(stale, backup)
                            {
                                tracing::warn!(
                                        "could not move the preserved backup marker for {} back to {} ({marker_err}); the marker stays at its stale name",
                                        stale.display(),
                                        backup.display()
                                    );
                            }
                        }
                    }
                    Err(restore_err) => {
                        // Check-and-preserve: leave the sole backup (and any
                        // stale sibling) in place for the caller's retry,
                        // which re-enters the sole-copy branch above.
                        tracing::warn!(
                            "install swap for {} failed ({err}) and restoring the \
                             previous copy {} also failed ({restore_err}); \
                             preserving the backup for retry",
                            target.display(),
                            backup.display()
                        );
                    }
                }
            } else if let Some(stale) = &stale_backup {
                // Unreachable today (a pre-existing backup with no old
                // target takes the sole-copy branch above), but never
                // strand the preserved copy if that changes.
                if let Err(restore_err) = std::fs::rename(stale, backup) {
                    tracing::warn!(
                        "could not restore the preserved backup {} to {}: {restore_err}",
                        stale.display(),
                        backup.display()
                    );
                } else if let Err(marker_err) = restore_stale_backup_marker(stale, backup) {
                    tracing::warn!(
                        "could not move the preserved backup marker for {} back to {} \
                         ({marker_err}); the marker stays at its stale name",
                        stale.display(),
                        backup.display()
                    );
                }
            }
            Err(err)
        }
    }
}

/// Undoes a completed [`install_staged`] swap whose commit was cancelled,
/// refused or failed: removes the new folder at `target` and puts the kept
/// backup (the previous copy) back in its place. Without a backup (first
/// install) the new folder is simply removed.
///
/// The removal is retried (a file the failed swap may still hold can clear
/// moments later) and its failure is *propagated*: when `target` could not
/// be removed the backup is never renamed over the existing folder (that
/// rename would fail or, worse, the caller would believe the previous copy
/// is back when only the new one is). The backup is left untouched for the
/// caller's retry / `recover_install_leftovers`.
fn rollback_installed_target(
    target: &Path,
    backup: &Path,
    restore_blocked: &dyn Fn() -> bool,
) -> Result<(), String> {
    let had_backup = std::fs::symlink_metadata(backup).is_ok();
    let mut last_err: Option<std::io::Error> = None;
    let mut removed = std::fs::symlink_metadata(target).is_err();
    for attempt in 0..3 {
        if removed {
            break;
        }
        match std::fs::remove_dir_all(target) {
            Ok(()) => {
                removed = true;
                last_err = None;
            }
            Err(_) if std::fs::symlink_metadata(target).is_err() => {
                removed = true;
                last_err = None;
            }
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                }
            }
        }
    }
    if !removed {
        let detail = last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "target still exists".to_string());
        tracing::warn!(
            "rollback of {} could not remove the new folder ({detail}); \
             preserving the previous copy at {} for retry",
            target.display(),
            backup.display()
        );
        return Err(format!(
            "could not remove the new folder at {}: {detail}",
            target.display()
        ));
    }
    if had_backup {
        // Recheck deletion ownership immediately before the rename-back:
        // a delete that registered its deleting mark / tombstone (or
        // completed) while this failed/cancelled install was being
        // rolled back owns the folder outright, and renaming the kept
        // backup back would resurrect exactly what the user deleted.
        // Discard the backup instead (the delete's own removal owns the
        // copies; the recovery sweep discards any survivor it finds
        // under the same tombstone check) and report the rollback as
        // refused, so callers never reapply onto a restored folder.
        if restore_blocked() {
            tracing::warn!(
                "rollback of {} withheld: a delete owns the folder; discarding \
                 the previous copy at {} instead of restoring it",
                target.display(),
                backup.display()
            );
            for attempt in 0..3 {
                match std::fs::remove_dir_all(backup) {
                    Ok(()) => break,
                    Err(_) if std::fs::symlink_metadata(backup).is_err() => break,
                    Err(_) if attempt < 2 => {
                        std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                    }
                    Err(_) => {}
                }
            }
            // The discarded backup's generation marker and stale
            // siblings go with it — but only once the backup folder is
            // actually gone (a surviving backup keeps its marker for
            // the next recovery pass, exactly like the discard paths
            // in `recover_install_leftovers`).
            if std::fs::symlink_metadata(backup).is_err() {
                remove_backup_generation_marker(backup);
                cleanup_stale_backup_siblings(backup);
            }
            return Err(
                "This wallpaper is being deleted; the previous copy was not restored".to_string(),
            );
        }
        // Retried like the removal above: a momentarily locked destination
        // must not strand the previous copy aside while the caller believes
        // the rollback failed outright.
        match rename_with_retry(backup, target) {
            Ok(()) => {
                remove_backup_generation_marker(backup);
                cleanup_stale_backup_siblings(backup);
            }
            Err(err) => {
                tracing::warn!(
                    "could not restore the previous copy {} to {}: {err}",
                    backup.display(),
                    target.display()
                );
                return Err(format!(
                    "could not restore the previous copy {} to {}: {err}",
                    backup.display(),
                    target.display()
                ));
            }
        }
    }
    Ok(())
}

/// Whether a restore-from-backup rename-back would resurrect a folder a
/// delete now owns: the deleting-set mark, a completed delete since the
/// import's generation snapshot, or a pending-delete tombstone covering
/// the target. Mirrors the install closure's and the commit's deleting
/// checks, re-run at the rename-back point inside
/// [`rollback_installed_target`] (not merely at install/commit time).
fn restore_blocked_by_delete(
    db: &Arc<Mutex<rusqlite::Connection>>,
    target_str: &str,
    generation_snapshot: u64,
) -> bool {
    if crate::commands::library::wallpaper_deleting_contains(target_str)
        || crate::commands::library::wallpaper_completed_delete_changed_since(
            target_str,
            generation_snapshot,
        )
    {
        return true;
    }
    let conn = db.lock();
    // Fail closed on a read error: an unreadable tombstone list must
    // block the rename-back (the kept backup is discarded instead),
    // never read as "no delete owns this folder" and resurrect it.
    match db::pending_delete_dirs(&conn) {
        Ok(pending) => crate::commands::library::tombstone_covers(&pending, target_str),
        Err(err) => {
            tracing::warn!(
                "could not read the pending deletes before restoring {target_str} ({err}); \
                 treating the restore as blocked by a delete"
            );
            true
        }
    }
}

/// Whether a previous copy is verifiably in place at `target` after a failed
/// or cancelled install: present already, or restorable from the kept
/// `backup` (the restore is attempted here, subject to the deletion
/// recheck in [`restore_blocked_by_delete`]). Used before putting released
/// monitors back on the wallpaper, so they are never reapplied onto a
/// missing folder. `false` also covers "nothing existed and nothing was
/// restored" — callers decide via their own `existed` flag.
async fn verify_or_restore_previous_copy(
    state: &AppState,
    target: &Path,
    backup: &Path,
    generation_snapshot: u64,
) -> bool {
    let (verify_dir, verify_backup) = (target.to_path_buf(), backup.to_path_buf());
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        if std::fs::symlink_metadata(&verify_dir).is_ok() {
            return true;
        }
        if std::fs::symlink_metadata(&verify_backup).is_ok() {
            let target_str = verify_dir.to_string_lossy().into_owned();
            let blocked = move || restore_blocked_by_delete(&db, &target_str, generation_snapshot);
            let _ = rollback_installed_target(&verify_dir, &verify_backup, &blocked);
            return std::fs::symlink_metadata(&verify_dir).is_ok();
        }
        false
    })
    .await
    .unwrap_or(false)
}

/// Rolls an installed swap back and verifies the previous copy is the one at
/// `target` again. `rollback_installed_target` errors are not just logged:
/// on failure the new (cancelled/refused) folder may still be at `target`
/// with the previous copy stranded at `backup`, and callers must not reapply
/// monitors onto that wrong folder. One retry (the removal and rename-back
/// inside already retry), then verification by state: restored iff the
/// backup was consumed by the rename back (`target` present, `backup`
/// gone), or the rollback completed with nothing to restore (first install:
/// both gone, handled by the `Ok` arm).
async fn rollback_and_verify(
    state: &AppState,
    target: &Path,
    backup: &Path,
    generation_snapshot: u64,
) -> bool {
    let (rollback_dir, rollback_backup) = (target.to_path_buf(), backup.to_path_buf());
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let target_str = rollback_dir.to_string_lossy().into_owned();
        let blocked = move || restore_blocked_by_delete(&db, &target_str, generation_snapshot);
        // Track whether a backup ever existed *explicitly*, before any
        // rollback attempt: inferring it afterwards from absence would
        // call a first install whose target removal failed "verified"
        // (backup absent because it never existed, refused copy present),
        // which is exactly the wrong-folder state this check must refuse.
        let had_backup = std::fs::symlink_metadata(&rollback_backup).is_ok();
        match rollback_installed_target(&rollback_dir, &rollback_backup, &blocked) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!("download rollback failed: {err}; retrying once before verifying");
                let _ = rollback_installed_target(&rollback_dir, &rollback_backup, &blocked);
                if had_backup {
                    // Previous copy restored iff the backup was consumed by
                    // the rename back and something is at the target.
                    std::fs::symlink_metadata(&rollback_backup).is_err()
                        && std::fs::symlink_metadata(&rollback_dir).is_ok()
                } else {
                    // First install: verified iff the new copy is gone
                    // (and no backup materialized meanwhile).
                    std::fs::symlink_metadata(&rollback_dir).is_err()
                        && std::fs::symlink_metadata(&rollback_backup).is_err()
                }
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Undoes the install commit's DB effects after a post-commit rollback that
/// removed a first-installed folder entirely (target *and* backup both gone):
/// deletes the upserted row and restores the pending-delete tombstone
/// state exactly as it was before the commit cleared it.
/// `tombstone_before_commit` is that snapshot, taken *before* the
/// commit clear: `Some(true)` — a tombstone existed, so it is restored;
/// `Some(false)` — none existed, so any tombstone covering the target
/// is removed again (the helper must not invent one the user never
/// had); `None` — no snapshot (the commit never reached its clear),
/// so the tombstone state is left exactly as found. The tombstone is
/// only added within the both-copies-gone gate (the current semantics
/// this snapshot now gates): a restored previous copy keeps the
/// cleared state and its row. Mirrors the cancelled-download rollback
/// in `download_and_install_workshop_item`: without this, the row
/// orphaned onto the missing folder and a later rediscovery of any
/// leftover could resurrect it unchecked. When a previous copy was
/// restored (target present) or the rollback could not be verified (a
/// copy may remain for recovery), neither is undone — the restored
/// folder is exactly what the row names, and recovery can still
/// restore a stranded backup.
async fn undo_commit_if_first_install_rolled_back(
    state: &AppState,
    wallpaper_id: &str,
    workshop_id: &str,
    target: &Path,
    backup: &Path,
    tombstone_before_commit: Option<bool>,
) {
    let target_dir = target.to_string_lossy().into_owned();
    let (rollback_dir, rollback_backup) = (target.to_path_buf(), backup.to_path_buf());
    let both_gone = tokio::task::spawn_blocking(move || {
        std::fs::symlink_metadata(&rollback_dir).is_err()
            && std::fs::symlink_metadata(&rollback_backup).is_err()
    })
    .await
    .unwrap_or(false);
    if !both_gone {
        return;
    }
    let conn = state.db.lock();
    if let Err(err) = db::delete_wallpaper(&conn, wallpaper_id) {
        tracing::warn!(
            "rolled-back download for {workshop_id} removed its folder but its \
             synced row could not be removed: {err}"
        );
    }
    match tombstone_before_commit {
        Some(true) => {
            if let Err(err) = db::add_pending_delete_dir(&conn, &target_dir) {
                tracing::warn!(
                    "rolled-back download for {workshop_id} removed its folder but its \
                     pending-delete record could not be restored: {err}"
                );
            }
        }
        Some(false) => {
            // No tombstone existed before the commit clear: restore
            // that absence exactly instead of inventing one.
            if let Err(err) = crate::commands::library::clear_pending_delete_dir(&conn, &target_dir)
            {
                tracing::warn!(
                    "rolled-back download for {workshop_id} removed its folder but its \
                     newly-added pending-delete record could not be removed: {err}"
                );
            }
        }
        None => {}
    }
}

/// After a rollback verifiably restored the *previous* copy at
/// `target`, re-upserts its row from the restored folder's own
/// metadata (a fresh scan, under the DB lock via [`upsert_synced`]'s
/// tombstone/deleting checks). The commit upserted the row from the
/// discarded new copy before the rollback; leaving those values would
/// name the restored folder with the new copy's title/type/preview
/// metadata. No-ops when nothing is at `target` (first-install
/// rollback — the row/tombstone undo above owns that state) or when
/// the rescan fails (warned; the row keeps the new-copy values rather
/// than failing the rollback path).
async fn resync_restored_previous_copy(
    state: &AppState,
    target: &Path,
    own_import: Option<&crate::commands::library::WallpaperImportGuard>,
) {
    if std::fs::symlink_metadata(target).is_err() {
        return;
    }
    match scan_library_roots(state).await {
        Ok((found, local)) => {
            state.library.invalidate_all();
            let conn = state.db.lock();
            // Pass the caller's OWN import guard: the download flow
            // holds its guard (covering `target`) across the whole
            // install/rollback, and `upsert_synced` skips folders a
            // *foreign* import owns — with `None` here its own folder
            // read as foreign-mid-import and the restored copy was
            // never re-upserted.
            if let Err(err) = upsert_synced(&conn, &found, &local, own_import) {
                tracing::warn!(
                    "rolled-back download restored {} but re-upserting its row from the \
                     restored copy failed: {err}",
                    target.display()
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                "rolled-back download restored {} but rescanning it to re-upsert its row \
                 failed: {err}",
                target.display()
            );
        }
    }
}

/// Scans `<app_data>/wallpapers/workshop` + local Steam `431960` folders (blocking work
/// off the async runtime). Split from the upsert so a caller can scan first and then
/// run its deleting-set check, tombstone clear and this sync's upserts under one
/// DB-lock hold (see the Workshop download install commit).
async fn scan_library_roots(
    state: &AppState,
) -> Result<
    (
        Vec<truongpaper_steam::DiscoveredWorkshopWallpaper>,
        Vec<truongpaper_steam::DiscoveredWorkshopWallpaper>,
    ),
    String,
> {
    let root = state.workshop_dir();
    let local_root = crate::commands::library::local_dir(state);
    tokio::task::spawn_blocking(move || {
        (
            scan_workshop_directories(&root),
            truongpaper_steam::local_import::scan_local_root(&local_root),
        )
    })
    .await
    .map_err(|e| e.to_string())
}

/// Upserts scanned folders, respecting pending-delete tombstones and the
/// deleting-set. The caller holds the DB lock, so the tombstone/deleting
/// reads and the upserts are atomic with respect to a delete registering
/// (which registers under the same lock) and to a legit recreate clearing
/// its tombstone under the same lock.
fn upsert_synced(
    conn: &rusqlite::Connection,
    found: &[truongpaper_steam::DiscoveredWorkshopWallpaper],
    local: &[truongpaper_steam::DiscoveredWorkshopWallpaper],
    own_import: Option<&crate::commands::library::WallpaperImportGuard>,
) -> Result<(), String> {
    // An importing folder is skipped only when the import guard is held
    // by *another* task: when the caller itself is the importer (the
    // download commit, holding its guard across this sync), skipping
    // its own folder would leave the just-installed wallpaper without
    // a row. `own_import` is that caller's guard; every other caller
    // passes `None` and keeps the foreign-import skip.
    let importing_skip = |dir: &str| {
        crate::commands::library::wallpaper_importing_contains(dir)
            && !own_import.is_some_and(|guard| guard.covers(dir))
    };
    // Respect pending-delete tombstones: a folder the user deleted (incl. a
    // Steam-managed one whose files remain for Steam) must not be resurrected by
    // re-upserting its row here. Legit recreates clear their tombstone explicitly
    // (local import, Workshop re-download) before syncing.
    let pending = db::pending_delete_dirs(conn)?;
    let mut upserted: Vec<(String, String)> = Vec::new();
    // Canonicalized comparison (verbatim tombstones must still match the row paths).
    for w in found {
        // A folder whose removal is in flight is never resurrected here,
        // even if its tombstone was already cleared by the removal; nor
        // is a folder mid-import upserted over the import's own commit
        // (the post-upsert recheck below already protects its row from
        // the missing-file delete — the pre-upsert check keeps this
        // sync from overwriting/refreshing that row first).
        if !crate::commands::library::tombstone_covers(&pending, &w.install_dir)
            && !crate::commands::library::wallpaper_deleting_contains(&w.install_dir)
            && !importing_skip(&w.install_dir)
        {
            db::upsert_discovered(conn, w)?;
            upserted.push((w.wallpaper_id.clone(), w.install_dir.clone()));
        }
    }
    for w in local {
        if !crate::commands::library::tombstone_covers(&pending, &w.install_dir)
            && !crate::commands::library::wallpaper_deleting_contains(&w.install_dir)
            && !importing_skip(&w.install_dir)
        {
            crate::commands::library::upsert_local(conn, w)?;
            upserted.push((w.wallpaper_id.clone(), w.install_dir.clone()));
        }
    }
    // Recheck inside this same lock scope, after the upserts: the scan that
    // produced `found`/`local` ran before the lock, so a folder deleted on
    // disk meanwhile (Steam update, external removal), or one whose removal
    // registered during the upserts, would otherwise leave an orphan row
    // for a folder that is gone/being deleted. The caller holds the DB
    // lock, so the row deletions are atomic with the upserts above.
    for (wallpaper_id, install_dir) in &upserted {
        // An import in flight for this folder (mid install-swap: the old
        // folder moved aside, `project.json` not yet in place) must not
        // lose its just-upserted row to the missing-file recheck below —
        // the import's own commit owns the row. Skip the delete; the
        // scan that finds the folder gone on a later sync (no import in
        // flight then) still cleans it up.
        if crate::commands::library::wallpaper_importing_contains(install_dir) {
            continue;
        }
        let gone = !Path::new(install_dir).join("project.json").is_file();
        if gone || crate::commands::library::wallpaper_deleting_contains(install_dir) {
            db::delete_wallpaper(conn, wallpaper_id)?;
        }
    }
    Ok(())
}

/// Scans `<app_data>/wallpapers/workshop` + local Steam `431960` folders into the library.
/// Install-leftover recovery pass shared by the download start and
/// `sync_library`: a crash between the install renames can leave the sole
/// copy in `workshop-backup/<id>` with the target missing — hidden from
/// the library until a download of that item happens to run recovery.
/// Running the same pass before a sync scan restores/discards those
/// leftovers first. The pending-delete snapshot is taken under the DB
/// lock here, before the blocking pass; the deleting-set and
/// completed-generation checks inside the pass freshness-cover deletes
/// registering/completing after this snapshot. The live-download
/// recheck is per entry inside the pass.
async fn recover_install_leftovers_before_scan(state: &AppState) -> Result<(), String> {
    let root = state.workshop_dir();
    let session = Arc::clone(&state.steam);
    // Fail closed: a pending-delete read error must abort the recovery
    // pass instead of running it against an empty snapshot — with no
    // tombstones visible, the pass could restore a backup folder whose
    // delete is in flight/pending.
    let pending_snapshot = {
        let conn = state.db.lock();
        db::pending_delete_dirs(&conn).map_err(|e| e.to_string())?
    };
    let _ = tokio::task::spawn_blocking(move || {
        recover_install_leftovers(
            &root,
            |name| session.downloads.lock().contains_key(name),
            Some(&session.downloads),
            Some(&session.deleting_folders),
            Some(&pending_snapshot),
            Some(&session.claimed_guest_tempdirs),
        )
    })
    .await;
    Ok(())
}

pub async fn sync_library(app: &AppHandle, state: &AppState) -> Result<Vec<WallpaperItem>, String> {
    recover_install_leftovers_before_scan(state).await?;
    let (found, local) = scan_library_roots(state).await?;
    // Downloads and Steam updates rewrite project.json files: drop the parsed copies.
    state.library.invalidate_all();
    {
        let conn = state.db.lock();
        upsert_synced(&conn, &found, &local, None)?;
    }
    let items = list_items(Some(app), state).await?;
    // Newly discovered wallpapers are returned to the UI by this sync, so
    // grant their previews here too (the same helper `library_list_wallpapers`
    // uses) — otherwise previews outside the asset scope show broken until a
    // later list/restart.
    crate::commands::library::grant_preview_asset_scope(app, state, &items);
    Ok(items)
}

async fn core_assets_needed(root: &Path) -> bool {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        !core_assets_bootstrapped(&root) && find_local_we_core_assets_dir().is_none()
    })
    .await
    .unwrap_or(false)
}

/// Best-effort core-assets bootstrap trigger for apply paths outside
/// the download flow (the monitor's fallback gate): when a Steam
/// account is signed in, register the tracked, single-flight
/// bootstrap task for it; signed-out / shutting-down sessions are a
/// no-op (`bootstrap_core_assets_if_needed` rechecks the needed-ness,
/// the account, and the shutdown/quiesce gates itself). Tracked via
/// `spawn_bootstrap_task`, so shutdown drains it like every other
/// bootstrap — never a detached spawn.
pub(crate) fn trigger_core_assets_bootstrap_best_effort(state: &AppState) {
    if let Some(username) = state.steam.account() {
        state
            .steam
            .spawn_bootstrap_task(bootstrap_core_assets_if_needed(
                Arc::clone(&state.steam),
                state.core_assets_root(),
                username,
            ));
    }
}

/// First-run Wallpaper Engine core `assets/` bootstrap (skipped when a local WE install exists).
async fn bootstrap_core_assets_if_needed(session: Arc<SteamSession>, root: PathBuf, user: String) {
    if !core_assets_needed(&root).await {
        return;
    }
    // Shutdown *and* a live quiesce gate refuse: a bootstrap that started before
    // a sign-out/sign-in switch must not spawn its sidecar into the token
    // forget/verify window (`quiesce_downloads` also drains bootstrap tasks).
    if session.is_shutting_down() || session.registrations_quiesced() {
        return;
    }
    // Single-flight with joining: concurrent callers queue on the lock instead of returning
    // immediately, then re-check. A winner that succeeded makes waiters exit via the
    // re-check; a winner that failed lets the next waiter retry as leader.
    let _flight = session.core_assets_bootstrap_lock.lock().await;
    // Still-signed-in recheck: `user` was the signed-in account when this
    // bootstrap was registered at download completion; a sign-out (or an
    // account switch) landing while the flight queued must not let the
    // bootstrap spawn a sidecar authenticated as the captured account.
    let still_signed_in = || {
        session
            .account()
            .is_some_and(|account| account.eq_ignore_ascii_case(&user))
    };
    if session.is_shutting_down()
        || session.registrations_quiesced()
        || !still_signed_in()
        || !core_assets_needed(&root).await
    {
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
    // The shutdown flag was checked before the filelist build above; re-check right before
    // the sidecar run (run_sidecar re-checks again immediately before spawn/register).
    // The signed-in account is rechecked here too, at the spawn point:
    // signing out during the filelist build must not spawn a bootstrap
    // for the account that was captured at registration.
    if session.is_shutting_down() || session.registrations_quiesced() || !still_signed_in() {
        return;
    }
    let result = run_sidecar(
        &session,
        args,
        false,
        None,
        SidecarLimits {
            inactivity: Some(DOWNLOAD_INACTIVITY),
            watch_dir: Some(root.clone()),
            cancel: None,
            login_generation: None,
        },
        |_| {},
    )
    .await;
    if let Err(err) = result {
        tracing::warn!("core assets bootstrap failed: {err}");
        return;
    }
    // Successful bootstrap commit: record completion so later launches
    // trust the marker immediately instead of re-scanning file
    // completeness (and re-running the bootstrap whenever the
    // completeness heuristic — nonzero-byte sampling — disagrees).
    // Only mark when the assets actually verify complete. The
    // completeness check scans the assets tree, so it runs on a
    // blocking worker like `core_assets_needed`'s — never inline on
    // this async task.
    let root_for_check = root.clone();
    let verified_complete =
        tokio::task::spawn_blocking(move || core_assets_bootstrapped(&root_for_check))
            .await
            .unwrap_or(false);
    if verified_complete {
        if let Err(err) = mark_core_assets_bootstrapped(&root) {
            tracing::warn!("core assets bootstrap finished but its completion marker could not be written: {err}");
        }
    } else {
        tracing::warn!(
            "core assets bootstrap sidecar finished but the assets do not verify \
             complete; not marking completion (it retries on a later launch)"
        );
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
    let out_dir = state.workshop_dir().join(&workshop_id);
    // A folder removal in flight owns the destination: refuse *before* the
    // username read, the workshop-preview fetch and the download (and its
    // staging recovery) start. The importing registration and the
    // delete-generation snapshot deliberately run right after
    // `track_download`, before the preview fetch below: registered only
    // after it, a delete landing during the fetch was invisible to the
    // post-fetch snapshot (the download then installed over the delete and
    // cleared its tombstone, resurrecting the folder). Registrations
    // landing after this check are caught at the install/sync commits
    // below. The check, the importing registration and the generation
    // snapshot run under one DB-lock hold (a delete registers/bumps under
    // the same lock), and the guard is held for the whole download until
    // after the commit/rollback below: a delete completing during the
    // download (tombstone cleared, deleting-set unregistered) still refuses
    // the commit via the generation.
    let mut _import_guard: Option<crate::commands::library::WallpaperImportGuard> = None;
    let mut import_generation: u64 = 0;
    {
        let refused = {
            let _conn = state.db.lock();
            // Seed persisted completed-delete generations before the
            // snapshot below and before this download's recovery/marker
            // writes: backup generation markers must compare against the
            // persisted counter, not a restarted process's reset zero.
            crate::commands::library::seed_completed_delete_generations(&_conn);
            let out_dir_string = out_dir.to_string_lossy().into_owned();
            if crate::commands::library::wallpaper_deleting_contains(&out_dir_string)
                || crate::commands::library::wallpaper_importing_contains(&out_dir_string)
            {
                true
            } else {
                let (guard, generation) =
                    crate::commands::library::begin_wallpaper_import(&out_dir_string);
                _import_guard = Some(guard);
                import_generation = generation;
                false
            }
        };
        if refused {
            return Err(
                "This wallpaper is being deleted; please try downloading it again in a moment"
                    .to_string(),
            );
        }
    }
    let username = match source.unwrap_or(WorkshopDownloadSource::Steam) {
        WorkshopDownloadSource::Steam => Some(saved_username(&state.steam)?),
        WorkshopDownloadSource::GgNetwork => None,
    };
    // The preview fetch only supplies a cosmetic title: a preview error
    // falls back to the workshop id for GG downloads too (mirroring the
    // Steam path), instead of hard-failing a download the mirror itself
    // could have served. The fetch races the download's sticky cancel
    // signal (biased: a cancel ready in the same poll wins): a cancel
    // requested during the fetch stops the download here instead of
    // being noticed only after the fetch returns and the sidecar /
    // guest download has already been started.
    let title = tokio::select! {
        biased;
        () = download_guard.cancel.wait() => {
            return Err(DOWNLOAD_CANCELLED.to_string());
        }
        preview = fetch_workshop_preview(&state.http, &workshop_id) => match preview {
            Ok(preview) => preview.title,
            Err(_) => workshop_id.clone(),
        },
    };
    // Files land in a staging folder outside the library root and replace `out_dir` only once
    // complete, so a failed or cancelled (re)download never leaves a half-written item.
    let staging_dir = staging_dir_for(&state.workshop_dir(), &workshop_id);
    let backup_dir = backup_dir_for(&state.workshop_dir(), &workshop_id);
    // Tidy what a crash or a locked file left behind before this download looks at the folders.
    // The recovery task re-checks the live download registry per entry (instead of a
    // snapshot taken here, before the blocking task even starts): a download that begins
    // after this call must not have its staging/backup deleted from under it.
    recover_install_leftovers_before_scan(&state).await?;
    // A dangling symlink at the output dir counts as existed: the
    // install below replaces the link rather than treating this as a
    // first download into a free path.
    let existed = path_occupies(&out_dir);
    let staging = staging_dir.clone();
    // A staging folder that cannot be cleared (locked files) must fail the download instead
    // of mixing leftovers into the new install — but an *absent* staging folder (the
    // normal first-download case, and after the recovery pass above) is already clear:
    // `remove_dir_all`'s `NotFound` must not fail every such download.
    // `remove_occupant`: a regular-file (or link) staging occupant
    // clears via unlink instead of failing every download with
    // `remove_dir_all`'s NotADirectory.
    match tokio::task::spawn_blocking(move || remove_occupant(&staging)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
        Ok(Err(err)) => {
            return Err(format!(
                "Could not clear the download staging folder: {err}"
            ));
        }
        Err(err) => return Err(err.to_string()),
    }
    emit_progress(&app, &workshop_id, &title, 0.0, "downloading", None);

    let download = async {
        // Set by the cancel watcher during the install/sync phase (and by the guest
        // branch on cancel), so cancellation is polled past the sidecar/guest download too.
        let download_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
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
                login_generation: None,
            };
            run_sidecar(&state.steam, args, false, None, limits, |ev| match &ev {
                SidecarEvent::ProgressPercent(pct) => {
                    emit_progress(&app, &workshop_id, &title, *pct, "downloading", None);
                }
                other => emit_auth(&app, other),
            })
            .await?;
        } else {
            // The blocking unpack/install phase polls this flag between entries and before
            // the final rename, so cancelling stops it instead of racing the cleanup below.
            // Record this download's guest tempdir path at claim time:
            // snapshot the `.guest-*` dirs already in the staging root,
            // then claim the first new one the guest installer creates
            // as soon as the interval poll below sees it (at creation,
            // not at the first progress tick), so leftover recovery's
            // guest sweep skips it while this download is tracked.
            let guest_scan_root: PathBuf = staging_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let preexisting_guest_tempdirs: HashSet<PathBuf> = std::fs::read_dir(&guest_scan_root)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|entry| {
                            entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with(".guest-")
                        })
                        .map(|entry| entry.path())
                        .collect()
                })
                .unwrap_or_default();
            let guest = truongpaper_steam::guest_download::download_guest_workshop(
                &workshop_id,
                &staging_dir,
                Arc::clone(&download_cancelled),
                |pct| {
                    emit_progress(&app, &workshop_id, &title, pct, "downloading", None);
                },
            );
            let mut guest = Box::pin(guest);
            // Claim this download's guest tempdir at CREATION (see
            // `claim_newest_guest_tempdir`), not at the first progress
            // tick: poll the staging root on a short interval alongside
            // the guest future for the whole download.
            let mut guest_claim_tick = tokio::time::interval(std::time::Duration::from_millis(25));
            // Biased cancel-first (see the sidecar select): a cancel ready
            // in the same poll as guest completion wins instead of racing
            // it, and the sticky signal would survive losing anyway.
            let guest_result = loop {
                tokio::select! {
                    biased;
                    () = download_guard.cancel.wait() => {
                        download_cancelled.store(true, Ordering::SeqCst);
                        // Drain the guest future instead of dropping it: dropping detaches its
                        // `spawn_blocking` unpack/install, which would keep writing into the
                        // staging folder while the cleanup below removes it. The flag makes it
                        // bail at its next poll (per CDN chunk / archive entry / pre-install
                        // check); bounded because the lookup phase does not poll the flag.
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(35),
                            &mut guest,
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(_) => tracing::warn!(
                                "guest download for {workshop_id} did not stop within 35s of \
                                 cancellation; its detached unpack will bail at the next poll"
                            ),
                        }
                        return Err(DOWNLOAD_CANCELLED.to_string());
                    }
                    _ = guest_claim_tick.tick() => {
                        claim_newest_guest_tempdir(
                            &download_guard,
                            &guest_scan_root,
                            &preexisting_guest_tempdirs,
                        );
                    }
                    res = &mut guest => break res,
                }
            };
            guest_result.map_err(|e| e.to_string())?;
        }

        let wallpaper_id = format!("workshop:{workshop_id}");
        let (staged, target, backup) = (staging_dir.clone(), out_dir.clone(), backup_dir.clone());
        let folder = workshop_id.clone();
        // Re-downloading the wallpaper on screen: let go of its files first (Windows cannot
        // rename a folder with open files) and show it again afterwards.
        let showing = if existed {
            crate::commands::library::release_wallpaper_files(&app, &state, &wallpaper_id).await
        } else {
            Vec::new()
        };
        // Poll cancellation through the install/sync phase too: a watcher turns the
        // download's sticky cancel signal into the flag the blocking install closure
        // checks (before the staged install and on every `with_io_retry` attempt).
        // The signal is level-based, so a cancel already requested during the
        // download phase (whose waiter may have lost its poll race there) still
        // sets the flag here instead of being lost with a consumed permit.
        let cancel_watcher = {
            let flag = Arc::clone(&download_cancelled);
            let cancel = Arc::clone(&download_guard.cancel);
            tokio::spawn(async move {
                cancel.wait().await;
                flag.store(true, Ordering::SeqCst);
            })
        };
        let install_flag = Arc::clone(&download_cancelled);
        let generation_snapshot = import_generation;
        // The closure reports whether the swap actually happened (`Ok(true)`): a cancel
        // arriving before `install_staged`'s rename aborts the retries with `Ok(false)`
        // and the previous folder (if any) is untouched, while a cancel arriving during
        // or after the rename completes the swap. The rollback below must remove the new
        // folder only in the swapped case — treating both as "installed" would delete
        // the previous good copy on an early cancel.
        let installed = tokio::task::spawn_blocking(move || -> Result<bool, String> {
            if install_flag.load(Ordering::SeqCst) {
                return Err(DOWNLOAD_CANCELLED.to_string());
            }
            if crate::commands::library::wallpaper_deleting_contains(&target.to_string_lossy())
                || crate::commands::library::wallpaper_completed_delete_changed_since(
                    &target.to_string_lossy(),
                    generation_snapshot,
                )
            {
                return Err(
                    "This wallpaper is being deleted; please try downloading it again in a moment"
                        .to_string(),
                );
            }
            if truongpaper_steam::local_sync::read_item_dir(&staged, &folder).is_none() {
                return Err(
                    "Download finished but the item has no readable project.json".to_string(),
                );
            }
            let swapped = crate::commands::library::with_io_retry(|| {
                if install_flag.load(Ordering::SeqCst) {
                    // Abort remaining retries promptly (no swap performed); the flag
                    // check after the join turns this into the cancelled outcome.
                    return Ok(false);
                }
                install_staged(&staged, &target, &backup).map(|()| true)
            })
            .map_err(|e| e.to_string())?;
            Ok(swapped)
        })
        .await;
        // Join error (the blocking install closure panicked): abort the
        // cancel watcher (it would otherwise leak pending on the download's
        // `Notify` forever) and put the released monitors back on the
        // previous wallpaper before propagating — the early `?` this
        // replaces skipped both, stranding the watcher task and leaving
        // monitors switched to photos.
        let installed: Result<bool, String> = match installed {
            Ok(installed) => installed,
            Err(join_err) => {
                cancel_watcher.abort();
                // Same verify/restore as the install-failure path below: the
                // panicked install may have stranded the previous copy at
                // the backup with the target missing — restore/verify it
                // before putting the released monitors back, and leave them
                // on photos when nothing could be restored.
                let present =
                    verify_or_restore_previous_copy(&state, &out_dir, &backup_dir, import_generation).await;
                if present || !existed {
                    crate::commands::library::reapply_wallpaper(
                        &app,
                        &state,
                        &wallpaper_id,
                        &showing,
                    )
                    .await;
                } else {
                    tracing::warn!(
                        "download for {workshop_id} failed to install (join error) and \
                         its previous copy could not be verified/restored; leaving \
                         the released monitors on photos instead of reapplying onto \
                         a missing folder"
                    );
                }
                return Err(join_err.to_string());
            }
        };
        // Undo a completed swap whenever cancellation is observed at any post-install
        // checkpoint (after the join, after the tombstone clear, after the sync):
        // leaving the new folder (and, after sync, its library row) behind would make a
        // cancelled download succeed anyway. `install_staged` keeps the old folder's
        // backup until the commit succeeds, so the rollback restores the previous
        // copy (`rollback_installed_target`) instead of just dropping the new one.
        let rollback_if_cancelled = |installed: &Result<bool, String>| {
            download_cancelled.load(Ordering::SeqCst) && matches!(installed, Ok(true))
        };
        if download_cancelled.load(Ordering::SeqCst) {
            cancel_watcher.abort();
            let mut should_reapply = true;
            if rollback_if_cancelled(&installed) {
                // Propagate the rollback outcome into the reapply decision:
                // a failed rollback leaves the new (cancelled) folder at the
                // target — monitors go back only once the previous copy is
                // verified restored there.
                should_reapply = rollback_and_verify(&state, &out_dir, &backup_dir, import_generation).await;
                if !should_reapply {
                    tracing::warn!(
                        "download for {workshop_id} was cancelled and rolling back its \
                         swap could not be verified; leaving the released monitors \
                         on photos instead of reapplying onto the wrong folder"
                    );
                }
            } else if (matches!(installed, Ok(false)) || installed.is_err()) && existed {
                // Cancel-aborted retry / failed install: `Ok(false)` claims
                // no swap happened and `Err` claims the install failed, but
                // an earlier `install_staged` attempt may have moved the
                // previous copy aside and failed to restore it (the retry
                // then aborted on the cancel flag instead of completing the
                // restore), stranding the backup with the target missing or
                // holding a partial copy. Verify/restore exactly as for
                // `Ok(false)` before reporting the folder untouched: restore
                // from the kept backup when the target is gone, and reapply
                // the released monitors only if a copy is back.
                let restored =
                    verify_or_restore_previous_copy(&state, &out_dir, &backup_dir, import_generation).await;
                should_reapply = restored;
                if !restored {
                    tracing::warn!(
                        "download for {workshop_id} was cancelled and its previous copy \
                         could not be verified/restored; leaving the released monitors \
                         on photos instead of reapplying onto a missing folder"
                    );
                }
            }
            if should_reapply {
                crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing)
                    .await;
            }
            return Err(DOWNLOAD_CANCELLED.to_string());
        }
        // Atomic install commit. Scan first (outside the lock), then run the
        // deleting-set check, the tombstone clear and the sync upserts under
        // one DB-lock hold: a delete registers in the deleting-set and writes
        // its tombstone under that same lock, so no removal can slip between
        // the check and the clear (which would wipe its tombstone) or between
        // the clear and the upsert (which would resurrect its row). A removal
        // that registered during the swap owns the folder: refuse without
        // clearing or upserting, and roll the swap back below like a
        // cancellation. A successful install is a legit recreate: clearing
        // its tombstone first (same hold) lets the sync upsert it.
        let scanned = scan_library_roots(&state).await;
        let mut refused_deleting = false;
        // Tombstone existence snapshot, taken under the commit's DB
        // lock *before* the clear below: post-commit rollback paths
        // restore exactly this state (existed → re-add, absent →
        // remove) instead of always inventing a tombstone on a
        // first-install rollback. `None` until/unless the clear runs.
        let mut tombstone_before_commit: Option<bool> = None;
        let commit_result: Result<(), String> = match &scanned {
            Ok((found, local)) => {
                state.library.invalidate_all();
                let conn = state.db.lock();
                if installed.is_ok()
                    && (crate::commands::library::wallpaper_deleting_contains(
                        &out_dir.to_string_lossy(),
                    ) || crate::commands::library::wallpaper_completed_delete_changed_since(
                        &out_dir.to_string_lossy(),
                        import_generation,
                    ))
                {
                    refused_deleting = true;
                    Err(
                        "This wallpaper is being deleted; please try downloading it again in a moment"
                            .to_string(),
                    )
                } else {
                    if installed.is_ok() {
                        let target_dir = out_dir.to_string_lossy().into_owned();
                        tombstone_before_commit = db::pending_delete_dirs(&conn)
                            .ok()
                            .map(|pending| {
                                crate::commands::library::tombstone_covers(
                                    &pending,
                                    &target_dir,
                                )
                            });
                        if let Err(err) =
                            crate::commands::library::clear_pending_delete_dir(&conn, &target_dir)
                        {
                            tracing::warn!(
                                "downloaded {target_dir} but could not clear its pending-delete record: {err}"
                            );
                        }
                    }
                    // This caller IS the importer for its download folder
                    // (its guard is held across the commit): its own
                    // folder must not be skipped as "mid-import".
                    upsert_synced(&conn, found, local, _import_guard.as_ref())
                }
            }
            Err(err) => Err(err.clone()),
        };
        if refused_deleting && matches!(installed, Ok(true)) {
            // Like every other exit after the watcher spawned: abort it, or
            // it leaks pending on the download's cancel `Notify`. The delete
            // owns the folder outright, so neither copy is restored — the
            // new folder and the kept backup both go.
            cancel_watcher.abort();
            let (rollback_dir, rollback_backup) = (out_dir.clone(), backup_dir.clone());
            // Bounded-retry removal of the refused copy (the checked
            // rollback path's pattern): a single unchecked
            // `remove_dir_all` left a momentarily locked folder in
            // place, and the unconditional reapply below then put
            // monitors back onto the refused copy — resurrecting the
            // very folder the delete owns. The pending-delete tombstone
            // (never cleared on this path) stays as the guard; when the
            // copy still survives its retries, reapplies are withheld
            // and the failure is logged loudly for the sweep/recovery.
            let refused_removed = tokio::task::spawn_blocking(move || {
                let mut removed = std::fs::symlink_metadata(&rollback_dir).is_err();
                for attempt in 0..3 {
                    if removed {
                        break;
                    }
                    match std::fs::remove_dir_all(&rollback_dir) {
                        Ok(()) => removed = true,
                        Err(_) if std::fs::symlink_metadata(&rollback_dir).is_err() => {
                            removed = true;
                        }
                        Err(err) => {
                            tracing::warn!(
                                "removing the refused download folder {} failed \
                                 (attempt {}): {err}",
                                rollback_dir.display(),
                                attempt + 1
                            );
                            if attempt < 2 {
                                std::thread::sleep(std::time::Duration::from_millis(
                                    50 * (attempt + 1),
                                ));
                            }
                        }
                    }
                }
                // Marker + siblings go only once the backup itself is
                // gone: a failed removal retains the generation evidence
                // for `recover_install_leftovers`.
                let backup_gone = std::fs::remove_dir_all(&rollback_backup).is_ok()
                    || std::fs::symlink_metadata(&rollback_backup).is_err();
                if backup_gone {
                    remove_backup_generation_marker(&rollback_backup);
                    cleanup_stale_backup_siblings(&rollback_backup);
                } else {
                    tracing::warn!(
                        "could not remove the refused download backup {}; \
                         retaining its generation marker and stale siblings",
                        rollback_backup.display()
                    );
                }
                removed
            })
            .await
            .unwrap_or(false);
            if refused_removed {
                crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing)
                    .await;
            } else {
                tracing::error!(
                    "download for {workshop_id} was refused (wallpaper being deleted) and \
                     its folder at {} could not be removed; leaving the released monitors \
                     on photos instead of reapplying onto the refused copy — the \
                     pending-delete tombstone is retained for the sweep",
                    out_dir.display()
                );
            }
            return Err(
                "This wallpaper is being deleted; please try downloading it again in a moment"
                    .to_string(),
            );
        }
        let items = match commit_result {
            Ok(()) => list_items(Some(&app), &state).await,
            Err(err) => Err(err),
        };
        if download_cancelled.load(Ordering::SeqCst) {
            // Cancelled during the sync: roll the swap back (previous copy
            // restored from the kept backup; the synced row then points at
            // the restored folder again) *before* reapplying, so monitors
            // are not restored onto the folder being removed.
            cancel_watcher.abort();
            // Verified-restore state for the reapply gate below: only a
            // rollback that verifiably put the previous copy back (target
            // present, backup consumed) or cleanly removed everything
            // (first install) may put monitors back on this wallpaper.
            let mut rollback_verified = true;
            if rollback_if_cancelled(&installed) {
                // Retrying verified rollback, like the earlier cancel
                // checkpoint above: a single-shot rollback attempt left
                // a momentarily locked folder in place while the
                // monitors were reapplied onto the cancelled copy.
                rollback_verified = rollback_and_verify(&state, &out_dir, &backup_dir, import_generation).await;
                // The commit already upserted this item's row and cleared
                // its pending-delete tombstone; if the rollback removed
                // a first-installed folder entirely (both gone), undo
                // both so the row cannot orphan onto a missing folder
                // (the helper rechecks that state itself and no-ops
                // whenever a copy remains for recovery).
                undo_commit_if_first_install_rolled_back(
                    &state,
                    &wallpaper_id,
                    &workshop_id,
                    &out_dir,
                    &backup_dir,
                    tombstone_before_commit,
                )
                .await;
                if rollback_verified {
                    // Previous copy restored: its row still carries
                    // the discarded new copy's metadata from the
                    // commit upsert — rescan the restored folder.
                    resync_restored_previous_copy(&state, &out_dir, _import_guard.as_ref()).await;
                }
                if !rollback_verified {
                    tracing::warn!(
                        "download for {workshop_id} was cancelled and rolling back its \
                         swap could not be verified; leaving the released monitors \
                         on photos instead of reapplying onto the wrong folder"
                    );
                }
            } else if installed.is_err() && existed {
                // Failed install (same treatment as the earlier cancel
                // checkpoint's `Ok(false)`): the previous copy may be
                // stranded at the backup with the target missing or holding
                // a partial copy — verify/restore it before any reapply
                // instead of defaulting to "verified".
                rollback_verified =
                    verify_or_restore_previous_copy(&state, &out_dir, &backup_dir, import_generation).await;
                if rollback_verified {
                    resync_restored_previous_copy(&state, &out_dir, _import_guard.as_ref()).await;
                }
                if !rollback_verified {
                    tracing::warn!(
                        "download for {workshop_id} was cancelled and its failed \
                         install's previous copy could not be verified/restored; \
                         leaving the released monitors on photos instead of \
                         reapplying onto a missing or partial folder"
                    );
                }
            }
            if rollback_verified {
                crate::commands::library::reapply_wallpaper(
                    &app,
                    &state,
                    &wallpaper_id,
                    &showing,
                )
                .await;
            } else {
                tracing::warn!(
                    "cancelled download for {workshop_id} could not be verified rolled \
                     back; leaving the released monitors on photos instead of \
                     reapplying onto the wrong folder"
                );
            }
            return Err(DOWNLOAD_CANCELLED.to_string());
        }
        // Reapply only now that the commit outcome is known — never before
        // it: reapplying earlier showed the just-swapped folder on the
        // released monitors even when the commit then failed and the swap
        // was rolled back underneath them. On failure the rollback runs
        // first and the monitors are restored onto the previous copy.
        cancel_watcher.abort();
        let was_swapped = matches!(installed, Ok(true));
        if let Err(err) = installed {
            // The swap never committed, but `install_staged`'s own restore
            // can itself fail (it preserves the sole backup for retry), so
            // verify the target: when it is missing and a backup remains,
            // restore the previous copy from that backup *before* putting
            // the released monitors back on it. When nothing could be
            // restored and a copy existed before, leave the monitors on
            // photos rather than reapplying onto a missing folder.
            let present =
                verify_or_restore_previous_copy(&state, &out_dir, &backup_dir, import_generation).await;
            if present {
                resync_restored_previous_copy(&state, &out_dir, _import_guard.as_ref()).await;
            }
            if present || !existed {
                crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing)
                    .await;
            } else {
                tracing::warn!(
                    "download for {workshop_id} failed to install and its previous copy \
                     could not be verified/restored; leaving the released monitors \
                     on photos instead of reapplying onto a missing folder"
                );
            }
            return Err(err);
        }
        let items = match items {
            Ok(items) => items,
            Err(err) => {
                // The scan/commit/listing failed after the swap: restore the
                // previous copy from the backup kept by `install_staged`
                // instead of stranding the uncommitted new folder, and only
                // then reapply (onto the restored previous copy).
                // Reapply only once the rollback is verified: a failed
                // rollback leaves the uncommitted new folder at the target,
                // and reapplying would show exactly that copy.
                let mut rollback_verified = true;
                if was_swapped {
                    rollback_verified =
                        rollback_and_verify(&state, &out_dir, &backup_dir, import_generation).await;
                    if rollback_verified {
                        // The commit upserted this item's row and cleared its
                        // pending-delete tombstone before the listing failed;
                        // a rollback that removed a first-installed folder
                        // must undo both (mirrors the cancelled path), or the
                        // row orphans onto a missing folder.
                        undo_commit_if_first_install_rolled_back(
                            &state,
                            &wallpaper_id,
                            &workshop_id,
                            &out_dir,
                            &backup_dir,
                            tombstone_before_commit,
                        )
                        .await;
                        resync_restored_previous_copy(&state, &out_dir, _import_guard.as_ref()).await;
                    }
                }
                if rollback_verified {
                    crate::commands::library::reapply_wallpaper(
                        &app,
                        &state,
                        &wallpaper_id,
                        &showing,
                    )
                    .await;
                } else {
                    tracing::warn!(
                        "download for {workshop_id} failed after its swap and the \
                         rollback could not be verified; leaving the released \
                         monitors on photos instead of reapplying onto the wrong folder"
                    );
                }
                return Err(err);
            }
        };
        if !items.iter().any(|w| w.wallpaper_id == wallpaper_id) {
            // Not committed (e.g. hidden by a tombstone): restore the
            // previous copy where there was one, else remove the new folder,
            // then put the released monitors back on the restored copy.
            // Reapply only once the rollback is verified (see above): a
            // failed rollback leaves the uncommitted new folder at the target.
            let rollback_verified = rollback_and_verify(&state, &out_dir, &backup_dir, import_generation).await;
            if rollback_verified {
                // The commit cleared this item's pending-delete tombstone
                // (and may have upserted its row) before the listing came
                // back without it; a rollback that removed a first-installed
                // folder must undo both (mirrors the cancelled path), or the
                // row orphans onto a missing folder.
                undo_commit_if_first_install_rolled_back(
                    &state,
                    &wallpaper_id,
                    &workshop_id,
                    &out_dir,
                    &backup_dir,
                    tombstone_before_commit,
                )
                .await;
                resync_restored_previous_copy(&state, &out_dir, _import_guard.as_ref()).await;
                crate::commands::library::reapply_wallpaper(
                    &app,
                    &state,
                    &wallpaper_id,
                    &showing,
                )
                .await;
            } else {
                tracing::warn!(
                    "download for {workshop_id} was not committed and its rollback \
                     could not be verified; leaving the released monitors on \
                     photos instead of reapplying onto the wrong folder"
                );
            }
            return Err("Download finished but the item has no readable project.json".to_string());
        }
        // Committed: the backup `install_staged` kept is finally deletable.
        // A failure here only leaves it for `recover_install_leftovers`.
        let committed_backup = backup_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // Marker + siblings go only once the committed backup is
            // gone; a failed removal leaves them for
            // `recover_install_leftovers` instead of discarding the
            // generation evidence for a copy that is still on disk.
            let backup_gone = std::fs::remove_dir_all(&committed_backup).is_ok()
                || std::fs::symlink_metadata(&committed_backup).is_err();
            if backup_gone {
                remove_backup_generation_marker(&committed_backup);
                cleanup_stale_backup_siblings(&committed_backup);
            } else {
                tracing::warn!(
                    "could not remove the committed backup {}; \
                     retaining its generation marker and stale siblings",
                    committed_backup.display()
                );
            }
        })
        .await;
        // Commit succeeded: only now do the released monitors go back on
        // (the new copy of) the wallpaper.
        crate::commands::library::reapply_wallpaper(&app, &state, &wallpaper_id, &showing).await;
        Ok(wallpaper_id)
    }
    .await;

    match download {
        Ok(wallpaper_id) => {
            emit_progress(&app, &workshop_id, &title, 100.0, "completed", None);
            // Signed-in state, not the download-source username: a GG
            // (guest) download carries no Steam username, but a user
            // who *is* signed in still needs the core-assets bootstrap
            // its signed-in session can run.
            if let Some(username) = state.steam.account() {
                // Tracked (not a detached spawn): `abort_all_and_wait` aborts and awaits
                // bootstrap tasks too, so one cannot spawn a sidecar after shutdown began.
                state
                    .steam
                    .spawn_bootstrap_task(bootstrap_core_assets_if_needed(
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
    // Login-start generation bump, under `login_gate` (mirroring the credentials path):
    // bumping outside the gate let a bump land *during* a concurrent sign-out's
    // gate-held clearing, after the sign-out's own bump — this attempt then looked newer
    // than the sign-out and its delayed save resurrected the account being cleared.
    // Under the gate the bump serializes either strictly before the sign-out (whose bump
    // and clearing then supersede it) or strictly after it completed. The gate is dropped
    // before `run_sidecar`, which takes it again for sign-in registration; a sign-out
    // landing after that bumps again and the save-side re-check rejects this attempt.
    let login_generation = {
        let _gate = state.steam.login_gate.lock().await;
        state
            .steam
            .account_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1
    };
    let mut account = None;
    let run = run_sidecar(
        &state.steam,
        qr_login_args(),
        true,
        None,
        SidecarLimits {
            login_generation: Some(login_generation),
            ..SidecarLimits::default()
        },
        |ev| match &ev {
            SidecarEvent::LoggedInUsername(user) => account = Some(user.clone()),
            other => emit_auth(&app, other),
        },
    );
    let result = match tokio::time::timeout(SIGN_IN_TIMEOUT, run).await {
        Ok(result) => result,
        Err(_) => {
            state.steam.cancel_logins().await;
            return Err(
                "The QR code expired. Close this window and sign in again for a new code.".into(),
            );
        }
    };
    result?;
    let account = match account {
        Some(account) => account,
        None => {
            // DepotDownloader omits the account name on its QR success
            // line when Steam returns no guard data, even though auth
            // succeeded and the token was saved upstream. Fall back to
            // the store's sole login account (fail-closed on ambiguity)
            // instead of failing signed-out after a successful auth.
            let stored = tokio::task::spawn_blocking(
                truongpaper_steam::account_store::sole_stored_login_account,
            )
            .await
            .ok()
            .flatten();
            stored.ok_or_else(|| {
                "Steam signed in, but the downloader did not report the account name. Try Username & 2FA."
                    .to_string()
            })?
        }
    };
    save_signed_in_account(&state, &account, login_generation).await?;
    Ok(account)
}

/// Stops a QR or password sign-in that the user closed.
#[tauri::command]
pub async fn steam_cancel_login(state: State<'_, AppState>) -> Result<(), String> {
    // Bump the account generation (under `login_gate`, before the drain):
    // a sign-in whose sidecar already reported Authenticated is between
    // `run_sidecar` returning Ok and `save_signed_in_account` taking the
    // gate — cancelling its task cannot reach it any more, so without the
    // bump its save would resurrect the login the user just cancelled.
    // The bump serializes under the gate either strictly before that save's
    // generation recheck (which then rejects it, after this drain) or after
    // the save completed.
    {
        let _gate = state.steam.login_gate.lock().await;
        state
            .steam
            .account_generation
            .fetch_add(1, Ordering::SeqCst);
    }
    state.steam.cancel_logins().await;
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
    // Login-start generation bump under `login_gate`, held across the forget-token await
    // below: bumping outside the gate (after that await) let a concurrent sign-out landing
    // in between be overwritten by this attempt's fresh token, resurrecting the account
    // the user just signed out of. The gate is dropped before `run_sidecar` (which takes
    // it again for sign-in registration); a sign-out after that bumps the generation
    // again, and the save-side re-check then rejects this attempt.
    let login_generation = {
        let _gate = state.steam.login_gate.lock().await;
        let signed_in = state
            .steam
            .account()
            .is_some_and(|current| current.eq_ignore_ascii_case(&account));
        let generation = state
            .steam
            .account_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        if !signed_in {
            // Cancel in-flight sign-in tasks first (gate already held, hence
            // the `_inner` form): `quiesce_downloads` deliberately leaves
            // registered login tasks alone, and a still-running login
            // sidecar could rewrite the shared account store's token after
            // the forget was verified, silently turning this password check
            // back into a token check. This attempt's own sidecar has not
            // started yet, so nothing of ours is cancelled.
            state.steam.cancel_logins_inner().await;
            // Quiesce downloads before forgetting/verifying the token
            // (mirroring `save_signed_in_account`/`steam_logout`): a running
            // download sidecar authenticated as this account could rewrite
            // its remembered token after the forget was verified, silently
            // turning this password check back into a token check. The
            // guard is held across the forget+verify and dropped with this
            // block (before `run_sidecar`); a quiesce timeout propagates
            // instead of forgetting against still-registered downloads.
            let _quiesce_guard = state.steam.quiesce_downloads().await?;
            let acc = account.clone();
            let still_present = tokio::task::spawn_blocking(move || {
                truongpaper_steam::account_store::forget_login_token(&acc);
                truongpaper_steam::account_store::has_login_token(&acc)
            })
            .await
            .map_err(|e| e.to_string())?;
            if still_present {
                return Err(format!(
                    "Could not clear the saved Steam login for '{account}'; refusing to check the password against a remembered token"
                ));
            }
        }
        generation
    };
    let run = run_sidecar(
        &state.steam,
        args,
        true,
        Some(password),
        SidecarLimits {
            login_generation: Some(login_generation),
            ..SidecarLimits::default()
        },
        |ev| emit_auth(&app, &ev),
    );
    match tokio::time::timeout(SIGN_IN_TIMEOUT, run).await {
        Ok(result) => result?,
        Err(_) => {
            state.steam.cancel_logins().await;
            return Err("Steam sign-in timed out. Try again.".into());
        }
    }
    let account = username.trim().to_string();
    save_signed_in_account(&state, &account, login_generation).await?;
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
///
/// The whole save phase runs under `login_gate` and re-checks the attempt's
/// `login_generation` token (captured at sign-in start) both before and after the
/// forget-previous await: an earlier sign-in finishing late, or a logout, cannot overwrite
/// the account a newer attempt (or the sign-out) established.
async fn save_signed_in_account(
    state: &AppState,
    account: &str,
    login_generation: u64,
) -> Result<(), String> {
    let _gate = state.steam.login_gate.lock().await;
    let superseded = || {
        "Steam sign-in was superseded by a newer sign-in or signing out; please sign in again"
            .to_string()
    };
    if state.steam.account_generation.load(Ordering::SeqCst) != login_generation {
        return Err(superseded());
    }
    // Held across the forget (and to the end of the save) when switching accounts:
    // quiesce running downloads before forgetting the previous account's token —
    // a still-running download sidecar authenticated as the previous account could
    // rewrite its token after the forget was verified (mirrors `steam_logout`).
    // A quiesce timeout propagates (`?`): forgetting against still-registered
    // downloads is exactly what the quiesce exists to prevent.
    let mut _quiesce_guard = None;
    // Previous accounts whose tokens this save has already forgotten (matched
    // case-insensitively): the account file still names the last one until the
    // final write below, so re-reads must not forget it twice.
    let mut forgotten_previous: Vec<String> = Vec::new();
    'save: loop {
        // Forget every observed previous account, re-reading under the gate after
        // each quiesce/forget: the `previous = None` first read must not skip the
        // verification outright, because a different account can land in the file
        // while this save waits (a legacy migration triggered by a concurrent
        // `account()` read bypasses `login_gate`; it writes under
        // `account_write_lock` without bumping the generation) — its token would
        // otherwise survive the switch we are about to write over it.
        loop {
            // Previous discovery: the account file first, then — when
            // `account()` reports none — a raw vault read. `account()`
            // returns `None` without consulting the vault once the
            // legacy migration is marked checked (the account file is
            // empty/absent), yet the vault can still hold the previous
            // account's name (e.g. its clear failed at sign-out): its
            // DepotDownloader token must be forgotten by that name
            // before the switch overwrites the account file, exactly
            // like the logout path's vault discovery. A vault read
            // error discovers nothing here (the final vault clear
            // below still runs and logs its own failure).
            // Collect BOTH names (account file first, then the vault),
            // like `steam_logout`: the two can disagree after a switch
            // that landed only in the file, and the old
            // `account().or_else(vault)` chain discovered only one —
            // after forgetting the file name, the re-read kept
            // returning that same (already-forgotten) file name, so
            // the vault name's token was never forgotten at all.
            let mut candidates: Vec<String> = Vec::new();
            if let Some(name) = state.steam.account() {
                candidates.push(name);
            }
            if let Ok(Some(raw_name)) = VAULT.get(SECRET_STEAM_USERNAME) {
                let name = raw_name.trim().to_string();
                if !name.is_empty()
                    && !candidates
                        .iter()
                        .any(|seen| seen.eq_ignore_ascii_case(&name))
                {
                    candidates.push(name);
                }
            }
            let Some(previous) = candidates.into_iter().find(|previous| {
                !previous.eq_ignore_ascii_case(account)
                    && !forgotten_previous
                        .iter()
                        .any(|forgotten| forgotten.eq_ignore_ascii_case(previous))
            }) else {
                break;
            };
            // Re-check immediately before the forget: the account read above
            // (file/keychain) is not under any generation guarantee, and a newer
            // attempt's bump must not have its predecessor's token forgotten by
            // this stale save.
            if state.steam.account_generation.load(Ordering::SeqCst) != login_generation {
                return Err(superseded());
            }
            if _quiesce_guard.is_none() {
                _quiesce_guard = Some(state.steam.quiesce_downloads().await?);
            }
            if state.steam.account_generation.load(Ordering::SeqCst) != login_generation {
                return Err(superseded());
            }
            let previous_forget = previous.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let removed = truongpaper_steam::account_store::forget_account(&previous_forget);
                let still_present = truongpaper_steam::account_store::has_login_token_or_guard_data(
                    &previous_forget,
                );
                (removed, still_present)
            })
            .await;
            match outcome {
                Ok((_, true)) => {
                    // Report, but do not strand the new login: the previous account's token
                    // surviving is a cleanup failure, not a reason to lose the sign-in that
                    // just succeeded.
                    tracing::error!(
                        "saved login for '{previous}' could not be removed while switching to '{account}'"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::error!(
                        "forgetting the previous Steam login for '{previous}' failed while switching to '{account}': {err}"
                    );
                }
            }
            forgotten_previous.push(previous);
        }
        if state.steam.account_generation.load(Ordering::SeqCst) != login_generation {
            return Err(superseded());
        }
        // Hold the account write lock across the final recheck + write (see
        // `account()`): a legacy migration racing this save rechecks under the same
        // lock, so its write either lands strictly before this one (and is caught
        // by the on-file check below and forgotten above) or sees the bumped
        // generation / this account name and never writes at all.
        let write_guard = state.steam.account_write_lock.lock();
        if state.steam.account_generation.load(Ordering::SeqCst) != login_generation {
            return Err(superseded());
        }
        // Mirror of the migration's empty-file recheck: an account name that landed
        // in the file after the forget loop's last read (no `login_gate`, no
        // generation bump) must be forgotten first, not silently overwritten.
        let on_file = std::fs::read_to_string(state.steam.account_path())
            .map(|current| current.trim().to_string())
            .unwrap_or_default();
        if !on_file.is_empty()
            && !on_file.eq_ignore_ascii_case(account)
            && !forgotten_previous
                .iter()
                .any(|forgotten| forgotten.eq_ignore_ascii_case(&on_file))
        {
            drop(write_guard);
            continue 'save;
        }
        state.steam.set_account_inner(Some(account))?;
        // The account file is now authoritative: clear the legacy vault
        // username so an account switch cannot leave the previous
        // account's vault copy behind (it would resurrect as the
        // signed-in name on a later launch once the file is cleared,
        // and its token path would survive the switch). A clear failure
        // is logged, not propagated — the file name above already wins
        // every read; marking the legacy check done on success keeps a
        // concurrent migration from writing the old name back.
        match VAULT.put(SECRET_STEAM_USERNAME, None) {
            Ok(()) => {
                state.steam.legacy_checked.store(true, Ordering::SeqCst);
            }
            Err(err) => {
                tracing::warn!(
                    "signed in as '{account}' but clearing the legacy Steam username \
                     from the vault failed: {err}"
                );
            }
        }
        drop(write_guard);
        // A successful login is a live session again: clear any bootstrap-shutdown flag an
        // earlier sign-out abort left set (see `reset_shutdown`).
        state.steam.reset_shutdown();
        return Ok(());
    }
}

#[tauri::command]
pub async fn steam_logout(state: State<'_, AppState>) -> Result<(), String> {
    // Hold `login_gate` through the whole sign-out: generation bump, task abort and the
    // account/token clearing are serialized against `save_signed_in_account`, so a sign-in
    // completing concurrently cannot resurrect the account being cleared (its save either
    // finished before this gate was taken — and is then cleared below — or waits and is
    // rejected by its generation token).
    let _gate = state.steam.login_gate.lock().await;
    // Read-only account/vault check FIRST, before anything destructive: for an older
    // build the name may live only in the keychain, and `account()` migrates it to
    // the account file on first read. (The gate is already held, so no sign-in
    // save can land between this read and the bump/cancel below. A vault *read*
    // failure fails closed here only when no account file names the account
    // either — see the pre-check below.)
    // Every observed account name is forgotten below: the file account and
    // (when it differs) the vault/legacy name. They can disagree after an
    // account switch that landed only in the file, and forgetting only one
    // would strand the other's DepotDownloader token usable.
    let mut accounts: Vec<String> = state.steam.account().into_iter().collect();
    // The vault read is pre-checked in ALL cases (also with a file account)
    // to discover a legacy-only account name. With a file account in hand a
    // read *failure* must not abort the sign-out: `VAULT.clear_all` below
    // deletes the vault item without reading it, so an undecodable entry
    // (decode failure after a successful read) is just as clearable as a
    // readable one, and the vault API collapses its error kinds to a plain
    // string — a transient keychain IO failure is indistinguishable here
    // from a decode failure. Proceed and let the clear itself be the
    // verdict: it still runs after the quiesce and its failure still
    // propagates (`?` below), leaving the account file in place.
    //
    // With *no* account anywhere, though, a failed read fails closed below:
    // the vault may hold the only copy of a legacy account name, and the
    // vault API returns no partial name on error to forget the
    // DepotDownloader token by — clearing the vault and reporting success
    // would strand that token usable while claiming a sign-out that never
    // named its account. (A *successful* read with a name adds it to
    // `accounts` above, and the forget/verify below then runs for it too.)
    let mut vault_read_failed = false;
    match VAULT.get(SECRET_STEAM_USERNAME) {
        Ok(Some(name)) if !name.trim().is_empty() => {
            let vault_name = name.trim().to_string();
            if !accounts.contains(&vault_name) {
                accounts.push(vault_name);
            }
        }
        Ok(_) => {}
        Err(err) => {
            vault_read_failed = true;
            tracing::warn!(
                "could not read the legacy vault entry before signing out ({err}); \
                 proceeding only if an account file names the account to forget"
            );
        }
    }
    if vault_read_failed && accounts.is_empty() {
        return Err(
            "Could not read the saved Steam account before signing out; \
             you are still signed in"
                .to_string(),
        );
    }
    // The check passed: now the destructive steps. Any sign-in completing from here
    // on must not resurrect the account being cleared.
    state
        .steam
        .account_generation
        .fetch_add(1, Ordering::SeqCst);
    // Abort only the sign-in tasks (gate already held, hence the `_inner` form): they are
    // the ones that could rewrite the shared account store while the token is wiped.
    // Unlike `abort_all_and_wait` this does not set `shutting_down` — that flag is for
    // real session shutdown, and setting it here permanently refused core-assets
    // bootstraps until restart.
    state.steam.cancel_logins_inner().await;
    // Download sidecars use the same remembered login and can rewrite the account
    // store (token refresh) after a verify: quiesce them (cancel + abort + bounded
    // registry drain) *before* wiping/verifying the token below, and once more between
    // verify attempts if a download managed to rewrite it. A quiesce timeout aborts
    // the sign-out (propagated `?`) instead of forgetting/verifying against
    // still-registered downloads.
    // Held across the vault clear and the token forget/verify below (and re-acquired
    // once between verify attempts): downloads registering meanwhile are refused at
    // the gate above instead of spawning a sidecar that rewrites the token.
    let mut _quiesce_guard = Some(state.steam.quiesce_downloads().await?);
    // DepotDownloader keeps its own remembered login outside TruongPaper's data: without
    // removing it, the account stayed usable (any password worked) after signing out.
    // Verify, mirroring the credentials path: if a store still holds the token, fail and
    // leave the account name in place instead of claiming a sign-out that did not happen.
    // Every observed name (file account and vault account, when they differ)
    // is forgotten and verified in turn; a failure for any one aborts the
    // sign-out with the account file still in place.
    for account in &accounts {
        for attempt in 0..2 {
            let forget_account = account.clone();
            let (removed, still_present) = tokio::task::spawn_blocking(move || {
                let removed = truongpaper_steam::account_store::forget_account(&forget_account);
                let still_present = truongpaper_steam::account_store::has_login_token_or_guard_data(
                    &forget_account,
                );
                (removed, still_present)
            })
            .await
            .map_err(|e| e.to_string())?;
            if !still_present {
                tracing::info!(
                    "signed out of Steam; removed the saved login from {removed} store(s)"
                );
                break;
            }
            if attempt == 0 {
                // A still-running download sidecar may have rewritten the token after
                // the first forget: quiesce downloads and verify once more (a quiesce
                // timeout aborts the sign-out rather than verifying unverified).
                _quiesce_guard = Some(state.steam.quiesce_downloads().await?);
                continue;
            }
            return Err(format!(
                "Could not remove the saved Steam login for '{account}'; you are still signed in"
            ));
        }
    }
    // Only now that every observed name's token is forgotten and verified
    // may the vault copy left by older builds be cleared (propagated: if the
    // keychain copy survives, the next launch's legacy migration would
    // silently sign the user back in — report failure instead). Clearing it
    // — and marking the legacy check done — *before* the forget/verify
    // would, on a forget failure, strand the vault-only account name: a
    // retry could no longer discover it to forget its token.
    VAULT.clear_all()?;
    state.steam.legacy_checked.store(true, Ordering::SeqCst);
    state.steam.set_account(None)?;
    Ok(())
}

#[tauri::command]
pub async fn steam_sync_local_folders(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<WallpaperItem>, String> {
    sync_library(&app, &state).await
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
        assert_eq!(empty, (0, None, false));
        std::fs::write(dir.join("depot/sub/scene.pkg"), [0u8; 10]).unwrap();
        let first = folder_activity(&dir);
        assert_eq!(first.0, 10);
        assert!(first.1.is_some());
        std::fs::write(dir.join("depot/sub/scene.pkg"), [0u8; 25]).unwrap();
        assert_ne!(folder_activity(&dir), first);
        // A read-dir failure (missing root included) is a walk error:
        // the snapshot is partial, so it reports incomplete instead of
        // a complete "nothing here" a stall check could act on.
        assert_eq!(folder_activity(&dir.join("missing")), (0, None, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_activity_flags_capped_walk_incomplete() {
        use super::folder_activity_capped;
        let dir = std::env::temp_dir().join(format!("tp-activity-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..4 {
            std::fs::write(dir.join(format!("f{i}")), [0u8; 1]).unwrap();
        }
        let (_, _, incomplete) = folder_activity_capped(&dir, 2);
        assert!(
            incomplete,
            "a walk past the entry cap must report incomplete"
        );
        let (_, _, complete) = folder_activity_capped(&dir, 100);
        assert!(!complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_complete_unchanged_walk_proves_a_stall() {
        use super::activity_proves_stall;
        let partial = (10u64, None, true);
        // An unchanged partial (capped) snapshot is unknown, never a stall:
        // both stall-kill and guest-sweep callers fail safe on it.
        assert!(!activity_proves_stall(Some(partial), Some(partial)));
        assert!(!activity_proves_stall(None, Some(partial)));
        // A complete unchanged walk proves the stall; a changed one does not.
        let complete = (10u64, None, false);
        assert!(activity_proves_stall(Some(complete), Some(complete)));
        assert!(!activity_proves_stall(
            Some(complete),
            Some((11, None, false))
        ));
        // No watch folder: silence alone stalls.
        assert!(activity_proves_stall(Some(complete), None));
        assert!(activity_proves_stall(None, None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    #[tokio::test]
    async fn quiesce_drains_bootstrap_tasks() {
        let session = SteamSession::default();
        session.spawn_bootstrap_task(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        // Precondition: the task actually registered (a refused
        // registration would make the drain assertions below pass
        // vacuously without exercising the drain at all).
        assert_eq!(
            session.bootstrap_tasks.lock().len(),
            1,
            "bootstrap task must be registered before quiesce drains it"
        );
        let started = std::time::Instant::now();
        let guard = session.quiesce_downloads().await.unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "quiesce must drain (abort) bootstrap tasks, not wait them out"
        );
        assert!(session.bootstrap_tasks.lock().is_empty());
        // While the guard is held, new bootstrap registrations are refused.
        session.spawn_bootstrap_task(async {});
        assert!(session.bootstrap_tasks.lock().is_empty());
        drop(guard);
    }

    #[test]
    fn track_download_refuses_folders_claimed_by_recovery() {
        let session = SteamSession::default();
        session.deleting_folders.lock().insert("42".to_string(), 1);
        assert!(session.track_download("42").is_err());
        assert!(session.track_download("43").is_ok());
    }

    #[test]
    fn cancel_download_only_hits_running_ids() {
        let session = SteamSession::default();
        assert!(!session.cancel_download("1"));
        let guard = session.track_download("1").unwrap();
        assert!(session.track_download("1").is_err());
        assert!(session.cancel_download("1"));
        drop(guard);
        assert!(!session.cancel_download("1"));
        assert!(session.track_download("1").is_ok());
    }

    #[tokio::test]
    async fn cancel_signal_is_sticky_for_late_waiters() {
        // A cancel requested before any waiter arrives (or whose waiter
        // lost a select poll race) must still release later waiters: a bare
        // `Notify` permit consumed by a losing `select!` branch was gone
        // for the install-phase watcher, which then never set its flag.
        let signal = Arc::new(CancelSignal::new());
        signal.request();
        assert!(signal.is_requested());
        tokio::time::timeout(std::time::Duration::from_secs(1), signal.wait())
            .await
            .expect("sticky cancel releases a late waiter immediately");
        // And a waiter already parked wakes on request.
        let signal2 = Arc::new(CancelSignal::new());
        let waiter = Arc::clone(&signal2);
        let handle = tokio::spawn(async move { waiter.wait().await });
        signal2.request();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("parked waiter wakes on request")
            .unwrap();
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
        // The vanishing item's backup is a readable item folder, so
        // recovery restores it (an UNREADABLE backup over an absent
        // target is kept at its slot instead — see
        // `absent_target_unreadable_backup_is_not_installed_and_siblings_kept`).
        std::fs::write(base.join("workshop-backup/lost/project.json"), "{}").unwrap();
        recover_install_leftovers(&root, |name| name == "live", None, None, None, None);
        assert!(
            root.join("lost").is_dir(),
            "a backup whose item vanished comes back"
        );
        // Both target and backup are empty shells (no readable
        // `project.json` on either side): the backup is validated BEFORE
        // the invalid target is deleted, and an unreadable backup aborts
        // the restore with both copies kept for the next pass.
        assert!(
            base.join("workshop-backup/kept").is_dir(),
            "an unreadable backup is kept rather than restoring over the target"
        );
        assert!(
            root.join("kept").is_dir(),
            "the invalid target is not deleted for an unreadable backup"
        );
        assert!(!base.join("workshop-staging/old").exists());
        assert!(
            base.join("workshop-staging/live").is_dir(),
            "a running download keeps its staging"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leftovers_restore_backup_over_invalid_target() {
        let base = std::env::temp_dir().join(format!("tp-leftover-invalid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        // Target exists but has no readable project.json (crash mid-swap
        // left an empty shell): the backup is the last good copy and
        // must be restored over it, not discarded.
        std::fs::create_dir_all(root.join("99")).unwrap();
        let backup = base.join("workshop-backup").join("99");
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("project.json"), "{}").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            root.join("99").join("project.json").is_file(),
            "the last good backup is restored over the invalid target"
        );
        assert!(!backup.exists(), "the backup is consumed by the restore");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn guest_temp_staleness_uses_newest_activity_age() {
        let now = std::time::SystemTime::now();
        assert!(!guest_temp_is_stale(None));
        assert!(!guest_temp_is_stale(Some(now)));
        assert!(!guest_temp_is_stale(Some(now - GUEST_TEMP_STALE_AGE / 2)));
        assert!(guest_temp_is_stale(Some(
            now - GUEST_TEMP_STALE_AGE - std::time::Duration::from_secs(1)
        )));
        // A future mtime (clock skew) is never stale.
        assert!(!guest_temp_is_stale(Some(
            now + std::time::Duration::from_secs(3600)
        )));
    }

    #[test]
    fn guest_claim_picks_the_mtime_newest_new_tempdir() {
        // Round-54: the claim must pick this download's own (newest)
        // tempdir, not whichever new `.guest-*` dir a scan yields
        // first (a concurrent download's older tempdir).
        let base = std::env::temp_dir().join(format!("tp-guest-newest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let older = base.join(".guest-older");
        let newer = base.join(".guest-newer");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();
        let _ = std::fs::File::open(&older).map(|f| {
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        });
        assert_eq!(
            newest_guest_tempdir(&[older.clone(), newer.clone()]),
            Some(newer.clone())
        );
        assert_eq!(newest_guest_tempdir(&[]), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leftovers_keep_fresh_guest_tempdirs() {
        let base = std::env::temp_dir().join(format!("tp-leftover-guest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        // A just-created `.guest-*` tempdir may belong to a still-running
        // GGNetwork download: recovery must keep it (only age-stale ones
        // are swept — see `guest_temp_staleness_uses_newest_activity_age`).
        let guest = base.join("workshop-staging").join(".guest-abc123");
        std::fs::create_dir_all(&guest).unwrap();
        std::fs::write(guest.join("wallpaper.zip"), "partial").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(guest.is_dir(), "a fresh guest tempdir is never swept");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leftovers_never_sweep_a_claimed_guest_tempdir_however_stale() {
        // Slice-97 guest-claim leg: a tempdir claimed by a tracked
        // download (`DownloadGuard::record_guest_tempdir`) is never
        // swept, however stale its contents look — while an
        // UNCLAIMED stale tempdir beside it is swept.
        let base =
            std::env::temp_dir().join(format!("tp-leftover-guestclaim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let staging = base.join("workshop-staging");
        let claimed = staging.join(".guest-claimed");
        let unclaimed = staging.join(".guest-stray");
        std::fs::create_dir_all(&claimed).unwrap();
        std::fs::create_dir_all(&unclaimed).unwrap();
        std::fs::write(claimed.join("wallpaper.zip"), "partial").unwrap();
        std::fs::write(unclaimed.join("wallpaper.zip"), "partial").unwrap();
        // Backdate both dirs + contents well past the stale age.
        let stale_at = std::time::SystemTime::now()
            - GUEST_TEMP_STALE_AGE
            - std::time::Duration::from_secs(3600);
        for dir in [&claimed, &unclaimed] {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let _ = std::fs::File::open(entry.path()).map(|f| f.set_modified(stale_at));
            }
            let _ = std::fs::File::open(dir).map(|f| f.set_modified(stale_at));
        }
        assert!(guest_tempdir_is_stale(&claimed));
        assert!(guest_tempdir_is_stale(&unclaimed));
        let claimed_set: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::from([claimed.clone()]));
        recover_install_leftovers(&root, |_| false, None, None, None, Some(&claimed_set));
        assert!(
            claimed.is_dir(),
            "a claimed guest tempdir must survive recovery however stale"
        );
        assert!(
            !unclaimed.exists(),
            "an unclaimed stale guest tempdir is swept"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leftovers_skip_stale_sibling_dirs_in_workshop_backup() {
        let base = std::env::temp_dir().join(format!("tp-leftover-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let stale = base.join("workshop-backup").join(".42.stale-99-0");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("project.json"), "stale").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            stale.is_dir(),
            "a preserved stale sibling is not a backup of record"
        );
        assert!(
            !root.join(".42.stale-99-0").exists(),
            "not restored under a junk name"
        );
        assert!(!root.join("42").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn leftovers_restore_stale_sibling_when_the_backup_path_is_missing() {
        // Crash between `install_staged`'s backup→stale rename and the
        // recreate of `workshop-backup/<id>`: the sole older copy sits at a
        // `.stale-` sibling with no backup of record. Recovery must put it
        // back at the backup path (validated folder) and then recover it to
        // the missing target — not orphan it forever.
        let base =
            std::env::temp_dir().join(format!("tp-leftover-stale-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let stale = base.join("workshop-backup").join(".42.stale-99-0");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("project.json"), "{}").unwrap();
        let stale_marker = backup_generation_marker_path(&stale);
        std::fs::write(&stale_marker, "0\n").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            root.join("42").join("project.json").is_file(),
            "the preserved older copy is recovered to the missing target"
        );
        assert!(!stale.exists(), "the stale sibling is consumed");
        assert!(
            !base.join("workshop-backup").join("42").exists(),
            "the restored backup is consumed by the recovery to target"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_first_stale_sibling_skips_marker_files() {
        let base = std::env::temp_dir().join(format!("tp-restore-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let backup_parent = base.join("workshop-backup");
        std::fs::create_dir_all(&backup_parent).unwrap();
        let backup = backup_parent.join("42");
        // A marker *file* whose name sorts before the preserved directory:
        // it must not be renamed onto `backup`.
        let stray_marker = backup_parent.join(".42.stale-1-0.deleted-generation");
        std::fs::write(&stray_marker, "7\n").unwrap();
        let stale_dir = backup_parent.join(".42.stale-1-1");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("project.json"), "{}").unwrap();
        let stale_marker = backup_generation_marker_path(&stale_dir);
        std::fs::write(&stale_marker, "3\n").unwrap();
        restore_first_stale_sibling(&backup);
        assert!(backup.is_dir());
        assert_eq!(
            std::fs::read_to_string(backup.join("project.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(backup_generation_marker_path(&backup))
                .unwrap()
                .trim(),
            "3"
        );
        assert!(!stale_dir.exists());
        assert!(!stray_marker.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn valid_stale_sibling_treats_unreadable_newest_as_unknown() {
        // Round-54: when the NEWEST preserved sibling is unreadable,
        // recovery must not install an older readable one (that
        // would downgrade the item and cleanup-delete the newest
        // copy unread) — the newest reads as unknown (`None`).
        let base = std::env::temp_dir().join(format!("tp-valid-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let backup_parent = base.join("workshop-backup");
        std::fs::create_dir_all(&backup_parent).unwrap();
        let backup = backup_parent.join("42");
        // Older readable sibling (backdated mtime).
        let older = backup_parent.join(".42.stale-99-0");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("project.json"), "{}").unwrap();
        let old_at = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let _ = std::fs::File::open(&older).map(|f| f.set_modified(old_at));
        // Newest sibling: a real directory with no readable project.
        let newest = backup_parent.join(".42.stale-99-1");
        std::fs::create_dir_all(&newest).unwrap();
        assert_eq!(
            valid_stale_sibling(&backup, "42"),
            None,
            "unreadable newest sibling blocks installing the older copy"
        );
        // Newest becomes readable: it (not the older copy) is picked.
        std::fs::write(newest.join("project.json"), "{}").unwrap();
        let new_at = std::time::SystemTime::now();
        let _ = std::fs::File::open(&newest).map(|f| f.set_modified(new_at));
        assert_eq!(valid_stale_sibling(&backup, "42"), Some(newest.clone()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn absent_target_unreadable_backup_is_not_installed_and_siblings_kept() {
        // Slice-97 leg: absent target + unreadable newest backup + no
        // readable sibling — recovery must neither install the
        // unreadable folder onto the target nor consume the slot
        // (which would cleanup-delete the preserved siblings unread).
        let base =
            std::env::temp_dir().join(format!("tp-absent-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let backup_parent = base.join("workshop-backup");
        let backup = backup_parent.join("42");
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("project.json"), "not json").unwrap();
        let sibling = backup_parent.join(".42.stale-99-0");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("project.json"), "also not json").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            !root.join("42").exists(),
            "the unreadable backup is not installed onto the absent target"
        );
        assert!(
            backup.is_dir(),
            "the unreadable backup is kept for the next pass"
        );
        assert!(
            sibling.is_dir(),
            "the preserved sibling is not cleanup-deleted"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn consumed_gate_failed_sibling_rename_keeps_preserved_sibling() {
        // Slice-97 leg (consumed gate): absent target, invalid backup
        // occupant discarded, then the valid stale sibling's rename
        // onto the target FAILS (read-only workshop root) — recover
        // must report not-consumed so the caller does not clean up
        // (delete) the very sibling whose rename just failed, marker
        // included.
        use std::os::unix::fs::PermissionsExt as _;
        let base = std::env::temp_dir().join(format!("tp-consumed-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let backup_parent = base.join("workshop-backup");
        let backup = backup_parent.join("42");
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("project.json"), "not json").unwrap();
        let sibling = backup_parent.join(".42.stale-99-0");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("project.json"), "{}").unwrap();
        let sibling_marker = backup_generation_marker_path(&sibling);
        // Generation 0 (= the fresh test DB's current generation): a
        // higher value would read as a completed user delete of the
        // sibling and legitimately discard everything.
        std::fs::write(&sibling_marker, "0\n").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
        assert!(
            !root.join("42").exists(),
            "the failed sibling rename installs nothing"
        );
        assert!(
            sibling.join("project.json").is_file(),
            "the preserved sibling survives the failed rename (consumed gate)"
        );
        assert!(
            sibling_marker.exists(),
            "the sibling's generation marker survives with it"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stale_prescan_unreadable_newest_blocks_older_restore() {
        // Slice-97 leg: with the backup slot free, the pre-scan must
        // not restore an OLDER readable sibling when the NEWEST
        // preserved sibling is unreadable (newest-readable-or-none);
        // both copies stay put and the target stays absent.
        let base = std::env::temp_dir().join(format!("tp-prescan-block-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let backup_parent = base.join("workshop-backup");
        let older = backup_parent.join(".42.stale-99-0");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("project.json"), "{}").unwrap();
        let old_at = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let _ = std::fs::File::open(&older).map(|f| f.set_modified(old_at));
        let newest = backup_parent.join(".42.stale-99-1");
        std::fs::create_dir_all(&newest).unwrap();
        std::fs::write(newest.join("project.json"), "not json").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            !backup_parent.join("42").exists(),
            "no older copy is restored over the unreadable newest sibling"
        );
        assert!(!root.join("42").exists(), "the target stays absent");
        assert!(older.is_dir(), "the older sibling is kept untouched");
        assert!(
            newest.is_dir(),
            "the unreadable newest sibling is kept untouched"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn recovery_entries_exclude_deleted_generation_tmp_markers() {
        // `<id>.deleted-generation.tmp-*` staging files are marker
        // evidence in flight, never recovery entries: recovery leaves
        // them untouched (a backup-slot temp and a stale-sibling temp).
        let base = std::env::temp_dir().join(format!("tp-tmp-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workshop");
        std::fs::create_dir_all(&root).unwrap();
        let backup_parent = base.join("workshop-backup");
        std::fs::create_dir_all(&backup_parent).unwrap();
        let backup_tmp = backup_parent.join("42.deleted-generation.tmp-123-0");
        std::fs::write(&backup_tmp, "0\n").unwrap();
        let stale_tmp = backup_parent.join(".42.stale-9-0.deleted-generation.tmp-123-1");
        std::fs::write(&stale_tmp, "0\n").unwrap();
        recover_install_leftovers(&root, |_| false, None, None, None, None);
        assert!(
            backup_tmp.exists(),
            "the backup temp marker is not a recovery entry"
        );
        assert!(
            stale_tmp.exists(),
            "the stale temp marker is not a recovery entry"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_first_stale_sibling_preserves_copy_when_rename_fails() {
        let base =
            std::env::temp_dir().join(format!("tp-restore-stale-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let backup_parent = base.join("workshop-backup");
        std::fs::create_dir_all(&backup_parent).unwrap();
        // `backup` is a non-empty directory, so renaming the preserved stale
        // dir onto it fails (the rename is refused over a non-empty target).
        let backup = backup_parent.join("42");
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("project.json"), "occupant").unwrap();
        let stale_dir = backup_parent.join(".42.stale-9-0");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("project.json"), "{}").unwrap();
        let stale_marker = backup_generation_marker_path(&stale_dir);
        std::fs::write(&stale_marker, "4\n").unwrap();
        restore_first_stale_sibling(&backup);
        // The preserved copy and its marker survive: the marker branch must
        // not delete the preserved dir it resolves to.
        assert_eq!(
            std::fs::read_to_string(stale_dir.join("project.json")).unwrap(),
            "{}"
        );
        assert!(stale_marker.exists());
        assert_eq!(
            std::fs::read_to_string(backup.join("project.json")).unwrap(),
            "occupant"
        );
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
        // The previous copy stays in `backup` until the caller commits (the
        // caller deletes it then, or restores it on rollback).
        assert!(!staged.exists());
        assert_eq!(
            std::fs::read_to_string(backup.join("project.json")).unwrap(),
            "old"
        );
        // Rollback restores the previous copy and drops the new one.
        rollback_installed_target(&target, &backup, &|| false).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("project.json")).unwrap(),
            "old"
        );
        assert!(!backup.exists());
        // Re-install the new copy for the failure assertions below.
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("project.json"), "new").unwrap();
        install_staged(&staged, &target, &backup).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("project.json")).unwrap(),
            "new"
        );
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
    fn blocked_rollback_discards_backup_marker_and_stale_siblings() {
        // Slice-97 blocked leg: when a delete owns the folder, the
        // rollback discards the previous copy AND its generation
        // marker + stale siblings once the backup folder is gone.
        let root = std::env::temp_dir().join(format!("tp-rollback-blocked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workshop = root.join("wallpapers").join("workshop");
        let target = workshop.join("42");
        let backup = backup_dir_for(&workshop, "42");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("project.json"), "new").unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("project.json"), "old").unwrap();
        write_backup_completed_generation(&backup, 4).unwrap();
        let stale = stale_backup_path(&backup);
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("project.json"), "stale").unwrap();
        write_backup_completed_generation(&stale, 3).unwrap();

        let err = rollback_installed_target(&target, &backup, &|| true).unwrap_err();
        assert!(err.contains("being deleted"), "{err}");
        assert!(
            std::fs::symlink_metadata(&target).is_err(),
            "new copy removed"
        );
        assert!(
            std::fs::symlink_metadata(&backup).is_err(),
            "backup discarded"
        );
        assert!(
            std::fs::symlink_metadata(backup_generation_marker_path(&backup)).is_err(),
            "generation marker removed with the discarded backup"
        );
        assert!(
            std::fs::symlink_metadata(&stale).is_err(),
            "stale sibling removed with the discarded backup"
        );
        assert!(
            std::fs::symlink_metadata(backup_generation_marker_path(&stale)).is_err(),
            "stale sibling marker removed too"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_at_target_counts_present_for_install() {
        // A dangling link at the workshop target is an occupied path:
        // the install moves it aside to the backup slot and lands the
        // staged folder as a real directory at the target.
        let root = std::env::temp_dir().join(format!("tp-install-dangling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workshop = root.join("wallpapers").join("workshop");
        let target = workshop.join("42");
        let staged = staging_dir_for(&workshop, "42");
        let backup = backup_dir_for(&workshop, "42");
        std::fs::create_dir_all(&workshop).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), &target).unwrap();
        assert!(path_occupies(&target));
        assert!(!target.exists());
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("project.json"), "new").unwrap();
        install_staged(&staged, &target, &backup).unwrap();
        let meta = std::fs::symlink_metadata(&target).unwrap();
        assert!(!meta.file_type().is_symlink(), "target is a real folder");
        assert_eq!(
            std::fs::read_to_string(target.join("project.json")).unwrap(),
            "new"
        );
        assert!(
            std::fs::symlink_metadata(&backup).is_ok(),
            "the dangling link was moved aside as the old copy"
        );
        remove_dangling_link(&target);
        assert!(target.exists(), "live target untouched by the helper");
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

    #[test]
    fn deleting_folder_claim_releases_on_drop_including_panic() {
        let deleting: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
        deleting.lock().insert("w1".to_string(), 7);
        // Normal drop releases only its own token.
        drop(DeletingFolderClaim {
            deleting_folders: Some(&deleting),
            name: "w1".to_string(),
            token: 7,
        });
        assert!(deleting.lock().is_empty(), "drop released the claim");
        // A stale-token claim must not release a newer owner's entry.
        deleting.lock().insert("w1".to_string(), 9);
        drop(DeletingFolderClaim {
            deleting_folders: Some(&deleting),
            name: "w1".to_string(),
            token: 7,
        });
        assert_eq!(deleting.lock().get("w1"), Some(&9));
        // Panic unwind drops the guard too.
        let deleting_ref = &deleting;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _claim = DeletingFolderClaim {
                deleting_folders: Some(deleting_ref),
                name: "w1".to_string(),
                token: 9,
            };
            panic!("simulated recovery failure");
        }));
        assert!(outcome.is_err());
        assert!(
            deleting.lock().is_empty(),
            "panic unwind released the claim"
        );
    }

    #[tokio::test]
    async fn session_tracks_and_aborts_tasks() {
        let session = SteamSession::default();
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok::<(), String>(())
        });
        let (tx, mut rx) = mpsc::channel(1);
        let id = session.register(task, Some(tx)).unwrap();
        assert_eq!(session.running_count(), 1);
        session
            .two_fa_sender()
            .unwrap()
            .send("123".into())
            .await
            .unwrap();
        assert_eq!(rx.recv().await.as_deref(), Some("123"));
        session.abort_all_and_wait().await;
        assert!(session.two_fa_sender().is_none());
        session.unregister(id);
        assert_eq!(session.running_count(), 0);
    }

    /// Sets a flag when dropped: proves a spawned task's future was
    /// actually torn down (aborted), not merely detached.
    struct FlagOnDrop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for FlagOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn reserved_slot_prod_path_admits_task_and_drains() {
        // Slice-97 prod-path leg: reserve → spawn → register_reserved
        // (the production sidecar spawn sequence) admits the task,
        // clears the reservation, and `abort_all_and_wait` drains it.
        let session = Arc::new(SteamSession::default());
        let id = session.reserve_task_slot().expect("slot reserved");
        assert!(session.reserved_tasks.lock().contains(&id));
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok::<(), String>(())
        });
        assert!(
            session.register_reserved(id, task, None).await.is_some(),
            "reserved task admitted"
        );
        assert!(
            !session.reserved_tasks.lock().contains(&id),
            "admission clears the reservation"
        );
        assert_eq!(session.running_count(), 1);
        session.abort_all_and_wait().await;
        assert_eq!(session.running_count(), 0, "drain aborts the admitted task");
        assert!(
            session.reserve_task_slot().is_none(),
            "no reservations after the drain"
        );
    }

    #[tokio::test]
    async fn reserved_slot_refused_after_shutdown_reaper_releases_reservation() {
        // Slice-97 reaper leg: a task reserved before shutdown but
        // registered after it is refused, handed to the detached
        // reaper that aborts AND awaits it, and only then releases
        // the reservation.
        let session = Arc::new(SteamSession::default());
        let id = session.reserve_task_slot().expect("slot reserved");
        session.abort_all();
        assert!(
            session.reserve_task_slot().is_none(),
            "no new reservations once shutting down"
        );
        let torn_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&torn_down);
        let task = tokio::spawn(async move {
            let _flag = FlagOnDrop(flag);
            std::future::pending::<()>().await;
            Ok::<(), String>(())
        });
        let abort_handle = task.abort_handle();
        assert!(
            session.register_reserved(id, task, None).await.is_none(),
            "late registration refused"
        );
        // The reaper owns the kill: reservation releases only after
        // the task actually ended.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if session.reserved_tasks.lock().is_empty() && abort_handle.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            abort_handle.is_finished(),
            "reaper aborted the refused task"
        );
        assert!(
            torn_down.load(Ordering::SeqCst),
            "refused task future actually torn down"
        );
        assert!(
            session.reserved_tasks.lock().is_empty(),
            "reaper released the reservation after teardown"
        );
    }

    #[tokio::test]
    async fn abort_drain_waits_for_outstanding_reservation_to_resolve() {
        // Slice-97 abort-drain leg: `abort_all_and_wait` must not
        // return while a pre-shutdown reservation is still
        // outstanding — it returns only once the refused task's
        // reaper has torn it down and released the reservation.
        let session = Arc::new(SteamSession::default());
        let id = session.reserve_task_slot().expect("slot reserved");
        let torn_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&torn_down);
        let task = tokio::spawn(async move {
            let _flag = FlagOnDrop(flag);
            std::future::pending::<()>().await;
            Ok::<(), String>(())
        });
        let drain_session = Arc::clone(&session);
        let drain = tokio::spawn(async move {
            drain_session.abort_all_and_wait().await;
        });
        // Wait until the drain has latched shutdown (its snapshot can
        // no longer see the not-yet-registered task).
        while !session.is_shutting_down() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(
            !drain.is_finished(),
            "drain waits on the outstanding reservation"
        );
        assert!(
            session.register_reserved(id, task, None).await.is_none(),
            "registration during the drain is refused"
        );
        drain.await.unwrap();
        assert!(
            torn_down.load(Ordering::SeqCst),
            "drain returned only after the refused task died"
        );
        assert!(session.reserved_tasks.lock().is_empty());
    }

    #[tokio::test]
    async fn cancel_logins_stops_sign_in_but_not_downloads() {
        let session = SteamSession::default();
        let sleep = || {
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok::<(), String>(())
            })
        };
        let (download, login) = (sleep(), sleep());
        let (download_h, login_h) = (download.abort_handle(), login.abort_handle());
        session.register(download, None).unwrap();
        let (tx, _rx) = mpsc::channel(1);
        session.register(login, Some(tx)).unwrap();
        session.cancel_logins().await;
        assert!(
            login_h.is_finished(),
            "sign-in task ended before cancel returned"
        );
        assert!(session.two_fa_sender().is_none());
        assert_eq!(session.running_count(), 1);
        assert!(!download_h.is_finished());
        session.abort_all();
    }

    #[tokio::test]
    async fn cancel_logins_inner_leaves_a_successor_past_the_watermark() {
        // Generation/id filter: a successor login whose monotonic id is
        // at/past the snapshot watermark (registered after the
        // watermark load) is never aborted and keeps its 2FA channel,
        // while the snapshotted login is stopped as before.
        let session = SteamSession::default();
        let sleep = || {
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok::<(), String>(())
            })
        };
        let (tx, _rx) = mpsc::channel(1);
        let login = sleep();
        let login_h = login.abort_handle();
        session.register(login, Some(tx)).unwrap();
        // A successor registered "after" the watermark: its id (999) is
        // past `next_id`'s current value, with its own task + channel.
        let successor = sleep();
        let successor_h = successor.abort_handle();
        let (succ_tx, _succ_rx) = mpsc::channel(1);
        session.tasks.lock().insert(999, successor);
        session.logins.lock().insert(999);
        *session.two_fa_tx.lock() = Some((999, succ_tx));
        session.cancel_logins_inner().await;
        assert!(login_h.is_finished(), "snapshotted login was stopped");
        assert!(
            !successor_h.is_finished(),
            "successor past the watermark must stay untouched"
        );
        assert!(
            session
                .two_fa_tx
                .lock()
                .as_ref()
                .is_some_and(|(owner, _)| *owner == 999),
            "successor's 2FA channel stays live"
        );
        assert!(session.logins.lock().contains(&999));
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
