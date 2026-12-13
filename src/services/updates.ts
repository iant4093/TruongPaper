// src/services/updates.ts
import { getVersion } from '@tauri-apps/api/app';
import { invoke } from '@tauri-apps/api/core';
import { message } from '@tauri-apps/plugin-dialog';
import { check, type Update } from '@tauri-apps/plugin-updater';

export interface AvailableUpdate {
  version: string;
  currentVersion: string;
  date: string | null;
  notes: string | null;
}

let pending: Update | null = null;
/** The one in-flight check, if any; concurrent callers share it instead of racing. */
let checking: Promise<AvailableUpdate | null> | null = null;
/** The one in-flight install, if any; concurrent callers share it instead of racing. */
let installing: Promise<void> | null = null;
/** Update object an in-flight install is running against; closing it mid-install would break the install. */
let installingUpdate: Update | null = null;
/** Replaced updates whose close() is deferred until the install using them settles. */
const deferredClose = new Set<Update>();
/** Updates whose close() has actually been issued (immediate-replace or
 *  install-finally): a later check resolving the SAME object again must not
 *  resurrect it as the live pending update — its plugin resources are gone.
 *  Identity-keyed and weak: membership only needs `has`/`add`, and a closed
 *  object the plugin never re-offers is collectable. */
const closedUpdates = new WeakSet<Update>();
/**
 * Latched when macOS reports it could not restore the previous app after a
 * failed install. At that point the updater shutdown latch is already set,
 * the scheduler is stopped and the wallpaper hosts are torn down, and the
 * app bundle is gone from its original location — the process is wedged and
 * any install retry would run against the missing bundle. The restore-failure
 * path exits the process (via the restart command, whose relaunch attempt
 * fails against the missing bundle and exits) after telling the user to move
 * the kept app back; this latch blocks any retry in the meantime (and if the
 * exit invoke somehow returns) with a clear manual-recovery message. It is
 * process-lifetime: only a relaunch after the manual move clears it.
 */
let installBlockedAfterRestoreFailure = false;

/** Release a plugin Update's resources; a missing/throwing close() must not break checking.
 *  The object is recorded closed FIRST (before any close() re-entrancy), so a
 *  check resolving it again afterwards is recognised as closed wherever the
 *  close was issued from — immediate replace or install-finally alike. */
function closeUpdate(u: Update): void {
  try { closedUpdates.add(u); } catch { /* non-object test double: nothing to track */ }
  try {
    void u.close?.()?.catch(() => {});
  } catch {
    // Already released or a test double without close(): nothing to clean up.
  }
}
const listeners = new Set<(u: AvailableUpdate | null) => void>();

const summarize = (u: Update): AvailableUpdate => ({
  version: u.version,
  currentVersion: u.currentVersion,
  date: u.date ?? null,
  notes: u.body ?? null,
});

export const appVersion = () => getVersion();

export function availableUpdate(): AvailableUpdate | null {
  return pending ? summarize(pending) : null;
}

export function onUpdateChange(fn: (u: AvailableUpdate | null) => void) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

/** Notify a snapshot of the listeners with the one summary object the check returned. */
function notify(info: AvailableUpdate | null): void {
  for (const fn of [...listeners]) {
    try {
      fn(info);
    } catch {
      // One broken listener must not break the check or the other listeners.
    }
  }
}

async function checkWithDiagnosis(): Promise<Update | null> {
  try {
    return await check({ timeout: 20000 });
  } catch (first) {
    await new Promise((r) => setTimeout(r, 1500));
    try {
      return await check({ timeout: 20000 });
    } catch (e) {
      const status = await invoke<string>('update_feed_status').catch(() => '');
      if (status === 'feed_not_found') {
        throw new Error('No update feed is available yet. In-app updates start when a release is published.');
      }
      if (status && status !== 'ok') throw new Error(`${status}. Try again in a few minutes.`);
      throw e ?? first;
    }
  }
}

/** Single in-flight: overlapping calls await the same check rather than racing `pending`. */
export function checkForUpdate(): Promise<AvailableUpdate | null> {
  if (checking) return checking;
  const run = (async () => {
    const previous = pending;
    const resolved = await checkWithDiagnosis();
    // A check that was in flight while an install's `finally` (or an
    // immediate replace) closed this very object must not resurrect it:
    // skip the offer entirely — keep the previous pending update (or
    // none), close nothing, and notify nobody (listeners already hold
    // the kept pending state). The caller still receives that kept
    // summary. (`resolved === previous` cannot normally be closed while
    // still pending; if it somehow is, drop it rather than offering it.)
    if (resolved && closedUpdates.has(resolved)) {
      if (previous === resolved) pending = null;
      return availableUpdate();
    }
    pending = resolved;
    // Release the replaced Update instead of leaking its plugin resources. While an
    // install is running against it, defer the close until that install settles.
    if (previous && previous !== pending) {
      if (installingUpdate === previous) deferredClose.add(previous);
      else closeUpdate(previous);
    }
    // A check RE-OFFERED the very object an in-flight install deferred a
    // close for: it is the live pending update again, so the deferred
    // close is spent — keeping it would let the install's `finally`
    // close the now-pending update out from under the next install.
    if (pending) deferredClose.delete(pending);
    const info = availableUpdate();
    notify(info);
    return info;
  })();
  checking = run;
  const clear = () => { if (checking === run) checking = null; };
  run.then(clear, clear);
  return run;
}

/** Single in-flight: overlapping calls share the first install (and its progress callback). */
export function installUpdate(onProgress: (downloaded: number, total: number | null) => void): Promise<void> {
  if (installing) return installing;
  // Reserve the single-flight slot SYNCHRONOUSLY at function entry, before
  // `installSnapshot` runs at all: `installSnapshot` synchronously enters
  // `update.download(...)`, whose progress callback can fire (and re-enter
  // `installUpdate`) before an `installing = run` placed after the call would
  // have landed — the reentrant call would see `null` and start a duplicate
  // download. The deferred promise is installed first; the snapshot's
  // outcome is wired into it afterwards.
  let resolveRun!: () => void;
  let rejectRun!: (error: unknown) => void;
  const run = new Promise<void>((resolve, reject) => {
    resolveRun = resolve;
    rejectRun = reject;
  });
  installing = run;
  const clear = () => { if (installing === run) installing = null; };
  run.then(clear, clear);
  installSnapshot(onProgress).then(resolveRun, rejectRun);
  return run;
}

async function installSnapshot(onProgress: (downloaded: number, total: number | null) => void) {
  // A previous install that failed while macOS restored the previous app
  // wedged this process (shutdown latch set, hosts torn down, bundle moved):
  // never retry against the missing bundle — say how to recover manually.
  if (installBlockedAfterRestoreFailure) {
    throw new Error('Update install is blocked after a failed restore: quit TruongPaper and move the kept app back to its original location, then relaunch it and try again.');
  }
  // Snapshot the Update now: a check landing mid-install must not swap the object whose
  // download/install/restart sequence is running (its plugin events belong to the old one).
  const update = pending;
  if (!update) throw new Error('No update available');
  installingUpdate = update;
  try {
  let downloaded = 0;
  let total: number | null = null;
  // Download (and verify) first: a failed download must not leave the desktop without wallpapers.
  // The plugin stores the check timeout on the Update and reuses it as the download's
  // TOTAL request timeout unless overridden (plugin-updater 2.14.1 `commands::download`),
  // so the 20s check timeout would abort any real download — pass a minutes-scale
  // download timeout explicitly. The check keeps its own 20s.
  await update.download((event) => {
    if (event.event === 'Started') total = event.data.contentLength ?? null;
    else if (event.event === 'Progress') downloaded += event.data.chunkLength;
    // Guard like `notify()`: a throwing progress callback must never escape
    // into the plugin Channel (which would abort/reject every remaining chunk).
    try {
      onProgress(downloaded, total);
    } catch {
      // Isolated: progress reporting is best-effort, the install continues.
    }
  }, { timeout: 30 * 60 * 1000 });
  // Detach the desktop wallpaper hosts before the installer replaces the executable.
  await invoke('runtime_shutdown_for_update').catch(() => {});
  try {
    await update.install();
  } catch (error) {
    const text = error instanceof Error ? error.message : String(error);
    // macOS moved the old app away and could not put it back: there is nothing to relaunch,
    // and the message says where the app was kept. The updater shutdown latch is already
    // set, the scheduler stopped and the hosts torn down, so this process is wedged —
    // it must EXIT (not linger with a retryable-looking install error): block retries,
    // tell the user to quit and move the kept app back, then exit via the restart
    // command (its relaunch attempt against the missing bundle exits the process;
    // the user relaunches manually after restoring the bundle).
    if (/restore the previous app/i.test(text)) {
      installBlockedAfterRestoreFailure = true;
      await message(`The update could not be installed: ${text}

TruongPaper will now quit. Move the kept app back to its original location (see above), then relaunch it — your wallpapers and settings are preserved in your library data folder.`, {
        title: 'Update failed',
        kind: 'error',
      }).catch(() => {});
      await invoke('restart_app_after_update').catch(() => {});
      throw error;
    }
    // The wallpaper hosts are already shut down: say why, then restart so the desktop is not
    // left without wallpapers (for example when the macOS admin prompt was cancelled).
    // Relaunching exits this process, so the message has to come first.
    await message(`The update could not be installed: ${text}

TruongPaper will restart so your wallpapers come back.`, {
      title: 'Update failed',
      kind: 'error',
    }).catch(() => {});
    await invoke('restart_app_after_update').catch(() => {});
    throw error;
  }
  await invoke('restart_app_after_update');
  } finally {
    if (installingUpdate === update) installingUpdate = null;
    // Only close a deferred update that a later check has not
    // RE-OFFERED as the live pending one: identity against `pending`
    // (the object `availableUpdate()` summarizes), never a stale
    // deferred-close entry. A re-offered same object stays open so a
    // subsequent install against it still works.
    if (deferredClose.delete(update) && pending !== update) closeUpdate(update);
  }
}
