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
  // Exactly-once: an update already recorded closed is never closed again,
  // whichever path (immediate replace, post-download gate, install-finally
  // deferred close) asks — a second close double-releases plugin resources.
  try {
    if (closedUpdates.has(u)) return;
    closedUpdates.add(u);
  } catch { /* non-object test double: nothing to track */ }
  try {
    // Promise-normalized through the shared swallow pattern: a close()
    // returning a rejecting promise/thenable (or a non-promise) degrades
    // to a swallowed settlement instead of an unhandled rejection or a
    // `.catch`-access throw on a non-promise result.
    swallowAsyncResult(Promise.resolve(u.close?.()));
  } catch {
    // Already released or a test double without close(): nothing to clean up.
  }
}
const listeners = new Set<(u: AvailableUpdate | null) => void>();
/** The last value actually notified to listeners (`undefined` = never
 *  notified): the check publish tail consults it to suppress a DUPLICATE
 *  `null` when an install gate already dropped the pending update (and
 *  notified `null`) while this check was in flight. */
let lastNotifiedUpdate: AvailableUpdate | null | undefined = undefined;
/** Replay deliveries keyed by listener (weak): the info/pending a listener
 *  was replayed at subscribe time, tagged with the in-flight check-landing
 *  token when the subscribe happened inside that landing's `close()` window.
 *  The landing's publish `notify` consults it to skip a listener it would
 *  otherwise call a SECOND time with the same value (replay + publish). */
const replayRecords = new WeakMap<
  (u: AvailableUpdate | null) => void,
  { token: object | null; pending: Update | null; info: AvailableUpdate | null }
>();
/** Token of the check landing currently inside its synchronous close/publish
 *  window (`null` outside one): a subscribe replay fired from a `close()`
 *  callback during that window records this token. */
let replayLandingTokenInProgress: object | null = null;

const sameAvailableUpdate = (a: AvailableUpdate | null, b: AvailableUpdate | null): boolean => {
  try {
    if (a === b) return true;
    if (!a || !b) return false;
    return a.version === b.version && a.currentVersion === b.currentVersion && a.date === b.date && a.notes === b.notes;
  } catch { return false; }
};

/** One guarded field read: a throwing getter, a revoked proxy, or a value
 *  whose stringification throws degrades to the fallback instead of
 *  escaping. Non-string primitives stringify (the shapes a test double or a
 *  plugin version drift might hand back); nullish reads the fallback. */
const stringField = (read: () => unknown, fallback: string | null): string | null => {
  try {
    const value = read();
    if (typeof value === 'string') return value;
    // Only string/number/boolean PRIMITIVES stringify: objects, functions
    // and symbols (whose String() is a debug rep, a source dump, or a
    // throw risk) degrade to the fallback instead of posing as field text.
    if (typeof value === 'number' || typeof value === 'boolean') {
      // Finite-only for numbers: NaN/Infinity must not pose as field text.
      if (typeof value === 'number' && !Number.isFinite(value)) return fallback;
      try { return String(value); } catch { return fallback; }
    }
    return fallback;
  } catch { return fallback; }
};

/** Never throws: every field is read through `stringField`, so a poisoned
 *  Update (throwing getters) summarizes to fallbacks instead of crashing
 *  `availableUpdate()` — and poisoning `pending` with it is harmless. */
const summarize = (u: Update): AvailableUpdate => ({
  version: stringField(() => u.version, '') ?? '',
  currentVersion: stringField(() => u.currentVersion, '') ?? '',
  date: stringField(() => u.date, null),
  notes: stringField(() => u.body, null),
});

/** Guarded error text: `instanceof`/message/String reads are each isolated,
 *  so a revoked proxy, a throwing `message` getter, a null-prototype throw,
 *  or a throwing `toString` degrades to the fallback instead of masking the
 *  original install error. */
const safeErrorText = (error: unknown): string => {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  // Plain-object throws (plugin/test-double rejections are not always
  // `Error` instances): a guarded `.message` read surfaces their text
  // instead of the useless `[object Object]` String() fallback. A
  // throwing getter degrades to that fallback, never escapes.
  try {
    // Functions count too: a thrown function carrying a `message` property
    // (plugin/test-double rejections are not always Error instances or plain
    // objects) surfaces that text instead of its source dump.
    if (error && (typeof error === 'object' || typeof error === 'function')) {
      try {
        const message: unknown = (error as { message?: unknown }).message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};

/** Sync-throw-safe invoke: a throwing `invoke` (not just a rejecting one)
 *  degrades to `undefined` instead of escaping into the caller. */
const safeInvoke = async (command: string): Promise<unknown> => {
  try { return await invoke(command); } catch { return undefined; }
};

/** Sync-throw-safe dialog: whether `message()` throws synchronously or
 *  rejects, the recovery path continues to its restart attempt. */
const safeMessage = async (...args: Parameters<typeof message>): Promise<void> => {
  try { await message(...args); } catch { /* the restart attempt still follows */ }
};

// Promise-normalized: a SYNCHRONOUS throw from `getVersion()` becomes a
// rejected promise the caller's `.catch` handles (null version), instead
// of escaping the call site before any `.then` chain exists. A non-string
// RESOLUTION (plugin drift / test double resolving a number, object, or
// null) likewise rejects, so the caller's `.catch` degrades to a null
// version instead of rendering garbage as the version string.
export const appVersion = (): Promise<string> => {
  try {
    return Promise.resolve(getVersion()).then((value) => {
      if (typeof value !== 'string') {
        throw new Error('Invalid app version');
      }
      return value;
    });
  } catch (error) { return Promise.reject(error); }
};

export function availableUpdate(): AvailableUpdate | null {
  return pending ? summarize(pending) : null;
}

/** `availableUpdate()` revalidated AFTER summarizing: `summarize` reads
 *  plugin getters, whose side effects can supersede `pending` (land a newer
 *  update, drop it via an install gate, close it) while the summary is being
 *  built — returning that summary verbatim would hand the caller a stale
 *  update that is no longer pending. Re-read `pending` after computing: if
 *  it changed, recompute against the new pending (bounded); if the SAME
 *  pending is now closed, drop it (telling listeners `null` unless they
 *  were just told) and return `null`. */
const availableUpdateRevalidated = (): AvailableUpdate | null => {
  let lastCurrent: AvailableUpdate | null = null;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    let pendingBefore: Update | null = null;
    try { pendingBefore = pending; } catch { pendingBefore = null; }
    let current: AvailableUpdate | null = null;
    try { current = availableUpdate(); } catch { current = null; }
    lastCurrent = current;
    let pendingAfter: Update | null = null;
    try { pendingAfter = pending; } catch { pendingAfter = null; }
    if (pendingAfter !== pendingBefore) continue;
    let isClosed = false;
    try { isClosed = !!pendingBefore && closedUpdates.has(pendingBefore); } catch { isClosed = false; }
    if (isClosed) {
      try { pending = null; } catch { /* plain module state */ }
      let lastNow: AvailableUpdate | null | undefined;
      try { lastNow = lastNotifiedUpdate; } catch { lastNow = null; }
      if (lastNow !== null) {
        try { notify(null); } catch { /* listener isolation is notify's own job */ }
      }
      return null;
    }
    return current ? { ...current } : null;
  }
  return lastCurrent ? { ...lastCurrent } : null;
};

export function onUpdateChange(fn: (u: AvailableUpdate | null) => void) {
  listeners.add(fn);
  // Replay the current value on subscribe when there IS one to replay (a live
  // pending update, or a value already notified before this subscription):
  // a subscriber that mounted after a check landed (or between the check's
  // publish and its own effect) must not miss that landed state until the
  // next check. A fresh module that has never notified has no current value
  // beyond the implicit null every subscriber already starts from, so no
  // replay fires then. The replay is this listener's own clone/summary,
  // sync-throw and async-rejection guarded exactly like `notify`.
  let shouldReplay = false;
  try { shouldReplay = pending !== null || lastNotifiedUpdate !== undefined; } catch { shouldReplay = false; }
  if (shouldReplay) {
    // Recheck AFTER computing `current`: `availableUpdate()` reads plugin
    // getters, whose side effects can unsubscribe this listener or supersede
    // `pending` (a nested landing/gate notify) while the summary is built.
    // Delivering the computed value blindly would be a null-then-stale (or
    // newer-then-stale) replay. So: capture pending/last-notified before
    // computing, recheck subscription + both identities after — if a nested
    // notify already delivered the newer value to this listener, suppress
    // the replay entirely; if pending changed silently (its notify was
    // suppressed as a duplicate), recompute against the new pending.
    for (let attempt = 0; attempt < 3; attempt += 1) {
      try {
        let stillSubscribed = false;
        try { stillSubscribed = listeners.has(fn); } catch { stillSubscribed = false; }
        if (!stillSubscribed) break;
        let pendingBefore: Update | null = null;
        try { pendingBefore = pending; } catch { pendingBefore = null; }
        let lastBefore: AvailableUpdate | null | undefined;
        try { lastBefore = lastNotifiedUpdate; } catch { lastBefore = undefined; }
        let current: AvailableUpdate | null = null;
        try { current = availableUpdate(); } catch { current = null; }
        let stillSubscribedAfter = false;
        try { stillSubscribedAfter = listeners.has(fn); } catch { stillSubscribedAfter = false; }
        if (!stillSubscribedAfter) break;
        let pendingAfter: Update | null = null;
        try { pendingAfter = pending; } catch { pendingAfter = null; }
        let lastAfter: AvailableUpdate | null | undefined;
        try { lastAfter = lastNotifiedUpdate; } catch { lastAfter = undefined; }
        if (pendingAfter !== pendingBefore || lastAfter !== lastBefore) {
          if (lastAfter !== lastBefore) break;
          continue;
        }
        const replayInfo: AvailableUpdate | null = current ? { ...current } : null;
        try {
          let token: object | null = null;
          try { token = replayLandingTokenInProgress; } catch { token = null; }
          replayRecords.set(fn, { token, pending: pendingBefore, info: replayInfo ? { ...replayInfo } : null });
        } catch { /* dedupe tracking is best-effort */ }
        swallowAsyncResult(fn(replayInfo ? { ...replayInfo } : null));
        break;
      } catch { /* one broken listener must not break subscribing */ }
    }
  }
  return () => listeners.delete(fn);
}

/** Swallow an async callback's rejection: a listener/progress callback that
 *  returns a rejecting promise (or a rejecting thenable) must never surface
 *  as an unhandled rejection out of `notify`/the plugin progress channel. */
const swallowAsyncResult = (result: unknown): void => {
  try {
    if (result && (typeof result === 'object' || typeof result === 'function')) {
      void Promise.resolve(result as PromiseLike<unknown>).catch(() => {});
    }
  } catch { /* thenable normalization never escapes */ }
};

/** Notify a snapshot of the listeners, each with its OWN clone of the
 *  summary: a listener mutating the object it received must not poison
 *  the object the next listener (or the check caller) receives. */
function notify(info: AvailableUpdate | null, excludeReplayToken: object | null = null): void {
  // Track the last notified value (a clone, so a listener mutating its
  // copy cannot rewrite history) before any listener runs.
  lastNotifiedUpdate = info ? { ...info } : null;
  // Pending identity at notify entry: when a listener synchronously
  // supersedes this value (an install gate dropping `pending`, a reentrant
  // landing replacing it — its own nested `notify` already delivered the
  // newer value to every listener), the OUTER loop must stop instead of
  // delivering this now-stale summary to the remaining listeners after
  // the newer one.
  let pendingAtNotify: Update | null = null;
  try { pendingAtNotify = pending; } catch { pendingAtNotify = null; }
  // The exact clone object this notify recorded: a nested notify (even for
  // the SAME pending object) replaces it, marking this loop superseded.
  const notifiedCloneAtEntry = lastNotifiedUpdate;
  let superseded = false;
  for (const fn of [...listeners]) {
    if (superseded) break;
    try {
      // Membership recheck per listener: a listener removed (by an earlier
      // listener in this same notify, or by itself) before its turn must
      // not be called from this snapshot — unsubscribing is immediate.
      let stillSubscribed = false;
      try { stillSubscribed = listeners.has(fn); } catch { stillSubscribed = false; }
      if (!stillSubscribed) continue;
      // Supersession recheck per listener (identity against `pending`, the
      // object `availableUpdate()` summarizes — never its summary text): a
      // newer pending landed during an earlier listener's synchronous turn.
      let currentPending: Update | null = null;
      let pendingReadOk = true;
      try { currentPending = pending; } catch { pendingReadOk = false; }
      let lastNotifiedNow: AvailableUpdate | null | undefined;
      let lastNotifiedReadOk = true;
      try { lastNotifiedNow = lastNotifiedUpdate; } catch { lastNotifiedReadOk = false; }
      if ((pendingReadOk && currentPending !== pendingAtNotify)
        || (lastNotifiedReadOk && lastNotifiedNow !== notifiedCloneAtEntry)) { superseded = true; break; }
      // Replay dedupe (check publish only): a listener that SUBSCRIBED during
      // this landing's `close()` window already received this exact value as
      // its subscribe replay (same landing token, same pending, same info) —
      // calling it again from this publish snapshot would double-notify it.
      // Consume the record and skip only that duplicate.
      let skipAsReplayDuplicate = false;
      try {
        if (excludeReplayToken) {
          const record = replayRecords.get(fn);
          if (record && record.token === excludeReplayToken
            && record.pending === pendingAtNotify
            && sameAvailableUpdate(record.info, info)) {
            skipAsReplayDuplicate = true;
          }
          try { replayRecords.delete(fn); } catch { /* best-effort */ }
        }
      } catch { skipAsReplayDuplicate = false; }
      if (skipAsReplayDuplicate) continue;
      // A genuine delivery spends any stale replay record for this listener.
      try { replayRecords.delete(fn); } catch { /* best-effort */ }
      swallowAsyncResult(fn(info ? { ...info } : null));
    } catch {
      // One broken listener must not break the check or the other listeners.
    }
  }
}

/** Whether a check result is a usable `Update`: the install path drives
 *  `update.download(...)` AND THEN `update.install()`, so a result missing
 *  EITHER callable method can never be installed — offering it as
 *  `pending` would only surface a cryptic "not a function" failure at
 *  install time. Guarded reads: a throwing getter reads as unusable.
 *  `version` is not required: `summarize` already degrades a missing or
 *  unreadable version to `''`, and nothing on the install path reads it. */
const captureUpdateMethods = (u: Update): {
  download: Update['download'];
  install: Update['install'];
} | null => {
  let download: unknown;
  try { download = u.download; } catch { return null; }
  if (typeof download !== 'function') return null;
  let install: unknown;
  try { install = u.install; } catch { return null; }
  if (typeof install !== 'function') return null;
  return {
    download: download as Update['download'],
    install: install as Update['install'],
  };
};

const hasUsableUpdateMethods = (u: Update): boolean => captureUpdateMethods(u) !== null;

async function checkWithDiagnosis(): Promise<Update | null> {
  try {
    return await check({ timeout: 20000 });
  } catch (first) {
    // Guarded delay: a throwing `setTimeout` must not mask `first` or skip
    // the retry/diagnosis below — proceed immediately to them instead.
    try { await new Promise((r) => setTimeout(r, 1500)); } catch { /* proceed now */ }
    try {
      return await check({ timeout: 20000 });
    } catch (e) {
      // Guarded diagnosis: a sync-throwing `invoke` degrades to an empty
      // status, and a non-string status stringifies under a guard — a
      // throwing `toString` must never mask the original check error.
      const rawStatus = await safeInvoke('update_feed_status');
      const status = stringField(() => rawStatus, '') ?? '';
      if (status === 'feed_not_found') {
        throw new Error('No update feed is available yet. In-app updates start when a release is published.');
      }
      if (status && status !== 'ok') throw new Error(`${status}. Try again in a few minutes.`);
      // Truthiness, not nullishness: a falsy-but-present retry error
      // (`''`/`0`/`false`) must not mask the first error or the fallback.
      throw e || first || new Error('Update check failed');
    }
  }
}

async function checkForUpdateSnapshot(): Promise<AvailableUpdate | null> {
  const previous = pending;
  const checked = await checkWithDiagnosis();
  // Reject method-less results: a truthy check result without BOTH a
  // callable `download` and a callable `install` can never be installed,
  // so it is treated as no update (the usual null path below — previous
  // pending is replaced/closed and listeners are notified `null`) instead
  // of poisoning `pending` with an unusable object.
  const resolved = checked && hasUsableUpdateMethods(checked) ? checked : null;
  // Landing token for subscribe-replay dedupe (see `replayRecords`): a
  // listener subscribing from inside a `close()` callback below records
  // this token with its replay, and the publish `notify` at the tail skips
  // re-delivering the same value to it.
  const landingReplayToken: object = {};
  const closeWithReplayToken = (u: Update): void => {
    let prevToken: object | null = null;
    try { prevToken = replayLandingTokenInProgress; } catch { prevToken = null; }
    try { replayLandingTokenInProgress = landingReplayToken; } catch { /* plain module state */ }
    try { closeUpdate(u); } finally {
      try { replayLandingTokenInProgress = prevToken; } catch { /* plain module state */ }
    }
  };
  // Release a dropped method-less result instead of leaking its plugin
  // resources — but only when it is DISTINCT from the previous pending
  // update: the same object is closed (or deferred while installing) by
  // the replaced-pending handling below, and closing it here too would
  // double-close it.
  // Closed re-offer guard: a method-less result that is ALREADY in
  // `closedUpdates` (the plugin re-offered an object an earlier replace /
  // install-finally already closed) must not be closed again or have its
  // close deferred — a second close (or a deferred close landing in an
  // install's finally) double-releases plugin resources.
  let checkedAlreadyClosed = false;
  try { checkedAlreadyClosed = !!checked && closedUpdates.has(checked as Update); } catch { checkedAlreadyClosed = false; }
  if (checked && !resolved && checked !== previous && !checkedAlreadyClosed) {
    if (installingUpdate === checked) deferredClose.add(checked);
    else closeWithReplayToken(checked);
  }
  // A check that was in flight while an install's `finally` (or an
  // immediate replace) closed this very object must not resurrect it:
  // skip the offer entirely — keep the previous pending update (or
  // none), close nothing, and notify nobody (listeners already hold
  // the kept pending state). The caller still receives that kept
  // summary. (`resolved === previous` cannot normally be closed while
  // still pending; if it somehow is, drop it rather than offering it.)
  if (resolved && closedUpdates.has(resolved)) {
    if (previous === resolved) {
      // Notify `null` only when a pending update was actually set: if the
      // install gate already dropped this update (`pending = null` +
      // `notify(null)`) while this check was in flight, a second `null`
      // here would be a duplicate notification. When it is still set, the
      // live pending update just went away: listeners holding its summary
      // must be told (null), not left showing a closed update.
      const hadPending = pending !== null;
      pending = null;
      if (hadPending) notify(null);
    }
    // Revalidated return: summarizing the kept pending update reads plugin
    // getters that can themselves supersede pending — never hand back a
    // summary computed against an object that is no longer pending.
    return availableUpdateRevalidated();
  }
  // Summarize BEFORE assigning `pending`: `pending` is only ever set once
  // its summary succeeded, so even a hypothetically throwing summarize
  // leaves the previous pending update (and its listeners' state) intact
  // instead of poisoning every later `availableUpdate()`.
  const info = resolved ? summarize(resolved) : null;
  pending = resolved;
  // Release the replaced Update instead of leaking its plugin resources. While an
  // install is running against it, defer the close until that install settles.
  if (previous && previous !== pending) {
    // A check that was in flight while a NEWER gate (the install's
    // post-download usable-methods gate) already closed this previous
    // pending update must not close/defer it again here — guard on
    // `closedUpdates` before either the deferred add or the close.
    let previousAlreadyClosed = false;
    try { previousAlreadyClosed = closedUpdates.has(previous); } catch { previousAlreadyClosed = false; }
    if (!previousAlreadyClosed) {
      if (installingUpdate === previous) deferredClose.add(previous);
      else closeWithReplayToken(previous);
    }
  }
  // Publish-tail revalidation after a possible `closeUpdate` reentrancy: the
  // replaced update's `close()` runs user/plugin code synchronously and can
  // supersede this check before it publishes (an install gate dropping
  // `pending`, a reentrant landing replacing it). This check's `info` is
  // then stale — publishing it would revert listeners to a superseded
  // update, and returning it would hand the caller a value that is no
  // longer pending. Return the CURRENT pending summary instead, exactly
  // like the closed-re-offer path above, and spend nothing on its behalf.
  {
    let pendingNow: Update | null = null;
    let pendingNowReadOk = true;
    try { pendingNow = pending; } catch { pendingNowReadOk = false; }
    if (pendingNowReadOk && pendingNow !== resolved) {
      const current = availableUpdate();
      return current ? { ...current } : null;
    }
    // Still the live pending object, but a reentrant close closed it: drop
    // it (telling listeners `null` only if it was actually set — it is,
    // by the identity check above — and they have not just been told).
    let resolvedNowClosed = false;
    try { resolvedNowClosed = !!resolved && closedUpdates.has(resolved); } catch { resolvedNowClosed = false; }
    if (resolvedNowClosed) {
      pending = null;
      const current = availableUpdate();
      if (lastNotifiedUpdate !== null) notify(null);
      return current ? { ...current } : null;
    }
  }
  // A check RE-OFFERED the very object an in-flight install deferred a
  // close for: it is the live pending update again, so the deferred
  // close is spent — keeping it would let the install's `finally`
  // close the now-pending update out from under the next install.
  if (pending) deferredClose.delete(pending);
  // Publish tail: suppress a DUPLICATE null when the pending update this
  // check started with was already dropped (by an install gate) while the
  // check was in flight and listeners were already told `null` then —
  // `previous !== null` distinguishes that dropped-during-flight case from
  // an ordinary recheck-to-null (whose listeners have not heard `null`
  // for this pending update and must still be told).
  if (!(info === null && previous !== null && lastNotifiedUpdate === null)) {
    notify(info, landingReplayToken);
  }
  // Revalidate AFTER notify: a listener's synchronous turn can supersede
  // this check (an install gate dropping `pending`, a reentrant landing
  // replacing it — those nested notifies already told every listener the
  // newer value) while `info` was being delivered. Only when pending still
  // IS this check's resolved object (and it was not closed during notify)
  // is `info` still current; otherwise return the CURRENT pending summary,
  // never the stale `info` this check published with.
  {
    let pendingNow: Update | null = null;
    let pendingNowReadOk = true;
    try { pendingNow = pending; } catch { pendingNowReadOk = false; }
    let resolvedClosedNow = false;
    try { resolvedClosedNow = !!resolved && closedUpdates.has(resolved); } catch { resolvedClosedNow = false; }
    if (pendingNowReadOk && pendingNow === resolved && !resolvedClosedNow) {
      return info ? { ...info } : null;
    }
  }
  return availableUpdateRevalidated();
}

/** Per-caller clone of a check result: concurrent callers sharing the
 *  single-flight check must each receive their OWN summary object — one
 *  caller mutating its result must not poison another caller's (or a
 *  later `availableUpdate()`-derived) view. */
const cloneForCaller = (info: AvailableUpdate | null): AvailableUpdate | null =>
  (info ? { ...info } : null);

/** Single in-flight: overlapping calls await the same check rather than racing `pending`. */
export function checkForUpdate(): Promise<AvailableUpdate | null> {
  if (checking) return checking.then(cloneForCaller);
  // Reserve the single-flight slot SYNCHRONOUSLY at function entry, BEFORE
  // the check implementation runs at all: the implementation synchronously
  // enters the plugin `check()` call, whose synchronous re-entry into
  // `checkForUpdate` (a plugin/test double) would otherwise see a still-
  // null slot (an assignment placed after invoking the IIFE lands too
  // late) and start a second racing check. The deferred promise is
  // installed first; the snapshot's outcome is wired into it afterwards
  // (mirroring `installUpdate`).
  let resolveRun!: (info: AvailableUpdate | null) => void;
  let rejectRun!: (error: unknown) => void;
  const run = new Promise<AvailableUpdate | null>((resolve, reject) => {
    resolveRun = resolve;
    rejectRun = reject;
  });
  checking = run;
  const clear = () => { if (checking === run) checking = null; };
  run.then(clear, clear);
  checkForUpdateSnapshot().then(resolveRun, rejectRun);
  return run.then(cloneForCaller);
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
  // Re-run the usable-methods gate at install time: the pending Update's
  // methods could have been removed/replaced (or its getters turned
  // hostile) since the check that offered it. An unusable update can
  // never download/install, so drop it from `pending` (listeners told
  // `null`) and error BEFORE any download — and therefore before the
  // `runtime_shutdown_for_update` invoke below. The method references
  // are captured ONCE here (single guarded reads) and the captured
  // download reference is invoked below — no per-read-varying getter
  // can pair this gate's verdict with a different function at invoke
  // time.
  const gatedMethods = captureUpdateMethods(update);
  if (!gatedMethods) {
    if (pending === update) {
      pending = null;
      notify(null);
    }
    closeUpdate(update);
    throw new Error('No update available');
  }
  const downloadFn = gatedMethods.download;
  installingUpdate = update;
  try {
  let downloaded = 0;
  let total: number | null = null;
  // Download (and verify) first: a failed download must not leave the desktop without wallpapers.
  // The plugin stores the check timeout on the Update and reuses it as the download's
  // TOTAL request timeout unless overridden (plugin-updater 2.14.1 `commands::download`),
  // so the 20s check timeout would abort any real download — pass a minutes-scale
  // download timeout explicitly. The check keeps its own 20s.
  // Settled gate: once the download promise settles (resolve OR reject),
  // late plugin progress events must not reach the caller's callback —
  // reporting progress for a finished/failed download (or during the
  // install that follows) would mislead the UI.
  let downloadSettled = false;
  try {
  // Invoke the reference captured at the gate above (never a re-read of
  // `update.download`), with `update` as the receiver: the real plugin
  // methods read `this.rid`/`this.downloadedBytes`.
  await downloadFn.call(update, (event) => {
    if (downloadSettled) return;
    // Parse the event under a guard: a null/throwing `event`/`data` read
    // (or a throwing `event` getter) skips the event instead of escaping
    // into the plugin Channel and aborting the download. The chunk length
    // is finite-or-0, so a NaN/Infinity/garbage chunk can never poison the
    // accumulated total.
    try {
      if (!event || typeof event !== 'object') return;
      const kind = event.event;
      if (kind === 'Started') {
        const data = event.data;
        if (!data || typeof data !== 'object') return;
        const contentLength: unknown = data.contentLength;
        // Clamp to finite ≥ 0: a negative/overflow length can never be a
        // real total, and reporting it would poison the progress bar.
        total = typeof contentLength === 'number' && Number.isFinite(contentLength) && contentLength >= 0
          ? contentLength : null;
        // Never reset `downloaded` down to a newly learned total: reported
        // progress is monotonic, so a late/smaller total must not drag an
        // already-reported byte count back down only for later chunks to
        // climb again.
      } else if (kind === 'Progress') {
        const data = event.data;
        if (!data || typeof data !== 'object') return;
        const chunkLength: unknown = data.chunkLength;
        const chunk = typeof chunkLength === 'number' && Number.isFinite(chunkLength) && chunkLength >= 0
          ? chunkLength : 0;
        // Saturating monotonic accumulation: cap at MAX_SAFE_INTEGER
        // instead of overflowing to Infinity (or resetting down/up
        // against a known total) — `downloaded` never decreases and
        // never exceeds the cap, however many huge chunks arrive.
        downloaded = Math.min(downloaded + chunk, Number.MAX_SAFE_INTEGER);
      }
    } catch {
      return;
    }
    // Guard like `notify()`: a throwing (or asynchronously rejecting)
    // progress callback must never escape into the plugin Channel (which
    // would abort/reject every remaining chunk).
    try {
      swallowAsyncResult(onProgress(downloaded, total));
    } catch {
      // Isolated: progress reporting is best-effort, the install continues.
    }
  }, { timeout: 30 * 60 * 1000 });
  } finally {
    downloadSettled = true;
  }
  // Re-run the usable-methods gate immediately before install/shutdown:
  // the methods could have been removed during the download (a progress
  // callback or plugin mutation). If unusable now, drop the pending
  // update and error BEFORE the shutdown invoke — the desktop hosts
  // must not be torn down for an install that cannot run. The method
  // references are captured ONCE here and the captured install
  // reference is invoked below — no re-read at invoke time.
  const postDownloadMethods = captureUpdateMethods(update);
  if (!postDownloadMethods) {
    if (pending === update) {
      pending = null;
      notify(null);
    }
    // Release the dropped update exactly once (`closeUpdate` is
    // closedUpdates-idempotent, so the install-finally deferred close
    // below cannot double-close it): dropping `pending` without closing
    // would leak its plugin resources.
    closeUpdate(update);
    throw new Error('No update available');
  }
  const installFn = postDownloadMethods.install;
  // Detach the desktop wallpaper hosts before the installer replaces the executable.
  await safeInvoke('runtime_shutdown_for_update');
  try {
    // Re-gate install usability AFTER the shutdown invoke and BEFORE the
    // install call, using ONLY the CAPTURED `installFn` from the
    // post-download gate above: the shutdown await is a window in which
    // fresh `update.download`/`update.install` reads could have been
    // removed/replaced (or their getters turned hostile), and a fresh
    // BOTH-method re-read would spuriously fail on a `download` getter
    // this install never calls again while the captured install
    // reference is still perfectly usable. `typeof` on the captured
    // local involves no getter read at all.
    // A failure HERE is inside this try (not a bare throw): the hosts
    // are already torn down by the shutdown invoke, so it routes
    // through the install-failure recovery below (dialog + restart)
    // instead of stranding the desktop without wallpapers.
    if (typeof installFn !== 'function') {
      if (pending === update) {
        pending = null;
        notify(null);
      }
      closeUpdate(update);
      throw new Error('No update available');
    }
    // Invoke the reference captured at the post-download gate (never a
    // re-read of `update.install`), with `update` as the receiver.
    await installFn.call(update);
  } catch (error) {
    // Recovery is fully guarded, in this order: the error text is computed
    // guarded FIRST (a throwing message/toString/instanceof read degrades
    // to a fallback instead of masking the install error), the
    // restore-failure latch is set BEFORE any further throwing read, the
    // dialog is attempted through a sync-throw-safe wrapper, and the
    // restart invoke is attempted through another — so no sync throw in
    // the first step can skip the restart, and the ORIGINAL install error
    // is always what propagates.
    const text = safeErrorText(error);
    const restoreFailed = /restore the previous app/i.test(text);
    if (restoreFailed) {
      // macOS moved the old app away and could not put it back: there is nothing to relaunch,
      // and the message says where the app was kept. The updater shutdown latch is already
      // set, the scheduler stopped and the hosts torn down, so this process is wedged —
      // it must EXIT (not linger with a retryable-looking install error): block retries,
      // tell the user to quit and move the kept app back, then exit via the restart
      // command (its relaunch attempt against the missing bundle exits the process;
      // the user relaunches manually after restoring the bundle).
      installBlockedAfterRestoreFailure = true;
    }
    try {
      if (restoreFailed) {
        await safeMessage(`The update could not be installed: ${text}

TruongPaper will now quit. Move the kept app back to its original location (see above), then relaunch it — your wallpapers and settings are preserved in your library data folder.`, {
          title: 'Update failed',
          kind: 'error',
        });
      } else {
        // The wallpaper hosts are already shut down: say why, then restart so the desktop is not
        // left without wallpapers (for example when the macOS admin prompt was cancelled).
        // Relaunching exits this process, so the message has to come first.
        await safeMessage(`The update could not be installed: ${text}

TruongPaper will restart so your wallpapers come back.`, {
          title: 'Update failed',
          kind: 'error',
        });
      }
    } catch {
      // `safeMessage` already swallows dialog failures; this belt keeps the
      // restart attempt below unconditional even if that ever changes.
    }
    await safeInvoke('restart_app_after_update');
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
