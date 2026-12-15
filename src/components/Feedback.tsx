// Toast stack and confirm dialog. Mount <FeedbackHost /> once per window.
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { useModalFocus } from '../lib/useModalFocus';
import { CancelledError, TOAST_ERROR_MS, TOAST_MS, toast, useFeedback, type ConfirmRequest, type Toast } from '../store/feedback';
import { useAppStore, type PendingUntrustedApplication } from '../store/useAppStore';
import type { WallpaperSource } from '../types/ipc';

/** At most this many toasts on screen; the rest wait their turn in the queue below. */
const MAX_VISIBLE_TOASTS = 3;

/** Hard iteration bound for foreign-list walks in this file, aligned
 *  with the store's MAX_ARRAY_SNAPSHOT_ITEMS: a seeded list with a
 *  hostile/infinite iterator (or a huge length) must never freeze a
 *  render/effect — walks truncate at the cap, and presence proofs
 *  based on a truncated walk skip/fail closed instead. */
const MAX_FOREIGN_LIST_ITEMS = 10_000;

/** Short re-check grace when the auto-dismiss timer fires while the toast /
 *  banner is hovered or focused: re-arming the FULL duration (the old
 *  behaviour) kept a just-unhovered toast alive for another whole
 *  TOAST_MS, contradicting the stated "short grace period" intent. */
const TOAST_REARM_GRACE_MS = 500;

/** Stable empty-list fallback for selectors: a fresh `[]` per render reads
 *  as a changed value on every check, so a throwing `state.toasts` getter
 *  (fallback on every render) rerendered forever. One module-level array
 *  keeps the fallback identity stable. */
const EMPTY_TOASTS: Toast[] = [];

/** Safe entry guards for store-seeded values: external setState can publish
 *  non-arrays, null/foreign entries, throwing getters, or NaN ids. Every
 *  render path below validates before dereferencing, and invalid entries
 *  are skipped (never rendered, never thrown over). */
const safeToastId = (entry: unknown): number | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const id = (entry as { id?: unknown }).id;
    return typeof id === 'number' && Number.isFinite(id) ? id : null;
  } catch { return null; }
};
// Snapshot-at-validation: every field is read ONCE into a plain copy of
// primitives, so a foreign entry whose getters return different (or
// throwing) values on re-read cannot pass validation and then change shape
// at render. Render paths only ever see these plain copies.
const snapshotToast = (entry: unknown): Toast | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const t = entry as Toast;
    const id = t.id;
    if (typeof id !== 'number' || !Number.isFinite(id)) return null;
    const message = t.message;
    if (typeof message !== 'string') return null;
    const tone = t.tone;
    if (tone !== 'info' && tone !== 'success' && tone !== 'error') return null;
    // Undo is OPTIONAL: read it in its own guarded pass so a throwing undo
    // getter degrades to a plain toast without Undo instead of nulling the
    // whole (otherwise valid) toast via the outer catch.
    let undo: unknown;
    try { undo = t.undo; } catch { undo = undefined; }
    if (undo !== undefined && typeof undo !== 'function') return null;
    return undo !== undefined ? { id, message, tone, undo: undo as NonNullable<Toast['undo']> } : { id, message, tone };
  } catch { return null; }
};
const isValidToast = (entry: unknown): entry is Toast => snapshotToast(entry) !== null;
// (The banner's deduped display list is derived from
// safeToastSnapshotsWithBirth below — the SAME single walk that
// carries each snapshot's birth — so there is no second walk.)
// Birth identity for seen/shown sets (round-51): bare numeric ids collide
// when a foreign store REUSES an id for a new toast (a fresh object with a
// previously-seen id read as already-seen and was silently dropped). The
// birth token is keyed by the STORE OBJECT (pre-snapshot identity) via a
// WeakMap: the same object always resolves to the same seq, a different
// object reusing the id gets a fresh seq. Snapshots alone cannot carry
// this (safeToasts mints a fresh plain copy per call), so snapshot+birth
// pairing happens here over the raw entries.
let toastBirthSeqCounter = 0;
const toastBirthSeqByEntry = new WeakMap<object, number>();
// Single-read (round-52): the caller passes the SNAPSHOT's id (read
// once by snapshotToast in the same pass) — re-reading `entry.id` here
// via safeToastId let a per-read-varying getter pair this birth key
// with a DIFFERENT id than the snapshot it travels with.
const toastBirthKeyForEntry = (entry: unknown, snapshotId: number): string | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    if (typeof snapshotId !== 'number' || !Number.isFinite(snapshotId)) return null;
    const id = snapshotId;
    let seq = toastBirthSeqByEntry.get(entry);
    if (seq === undefined) {
      seq = ++toastBirthSeqCounter;
      toastBirthSeqByEntry.set(entry, seq);
    }
    return `${id}#${seq}`;
  } catch { return null; }
};
/** safeToasts parity (batch dedupe by id, first wins) paired with each
 *  surviving snapshot's birth key. */
const safeToastSnapshotsWithBirth = (list: unknown): Array<{ snap: Toast; birth: string }> =>
  safeToastWalkWithBirth(list).entries;
/** ONE walk carrying every derivation the banner needs (round-55): the
 *  deduped display entries, the FULL present-birth set (duplicate-id
 *  successors and invalid-but-id-carrying entries included — the
 *  locally-dismissed prune judges presence against this), and whether
 *  the walk COMPLETED (a throwing iterator or the examination cap
 *  leaves a prefix only, which must never license pruning). The banner
 *  derives display list and prune presence from this single pass
 *  instead of a second walk whose per-read-varying getters could pair
 *  different births than the render walk saw. */
const safeToastWalkWithBirth = (list: unknown): { entries: Array<{ snap: Toast; birth: string }>; presentBirths: Set<string>; complete: boolean } => {
  const out: Array<{ snap: Toast; birth: string }> = [];
  const presentBirths = new Set<string>();
  const seenIds = new Set<number>();
  let complete = false;
  try {
    if (!Array.isArray(list)) return { entries: out, presentBirths, complete };
    let examined = 0;
    for (const entry of list) {
      examined += 1;
      if (examined > MAX_FOREIGN_LIST_ITEMS) break;
      const snap = snapshotToast(entry);
      const presentId = snap ? snap.id : safeToastId(entry);
      if (presentId !== null) {
        const presentBirth = toastBirthKeyForEntry(entry, presentId);
        if (presentBirth !== null) presentBirths.add(presentBirth);
      }
      if (!snap || seenIds.has(snap.id)) continue;
      seenIds.add(snap.id);
      const birth = toastBirthKeyForEntry(entry, snap.id);
      if (birth === null) continue;
      out.push({ snap, birth });
    }
    complete = examined <= MAX_FOREIGN_LIST_ITEMS;
  } catch { /* preserve the yielded prefix; the walk is incomplete */ }
  return { entries: out, presentBirths, complete };
};
/** Single-read confirm snapshot: the id and the render shape are decided by
 *  ONE pass over the entry, so a malformed entry's authoritative id (used
 *  for eviction) can never be a different read than the validation that
 *  rejected it (a per-read-varying getter could otherwise pair one read's
 *  id with another read's fields). */
const snapshotConfirmEntry = (entry: unknown): { snapshot: ConfirmRequest | null; id: number | null } => {
  // The id is read in its OWN guarded pass and preserved even when a LATER
  // field getter throws (mirroring the store's safeConfirmSnapshot): losing
  // it made eviction skip `answer(id)` promotion and identity-clear the
  // entry instead, settling queued confirms `false` rather than promoting
  // the queue head. A later-field throw yields the preserved id with a
  // null snapshot so eviction can still answer by that id.
  let r: ConfirmRequest;
  let id: number;
  try {
    if (!entry || typeof entry !== 'object') return { snapshot: null, id: null };
    r = entry as ConfirmRequest;
    const readId = r.id;
    if (typeof readId !== 'number' || !Number.isFinite(readId)) return { snapshot: null, id: null };
    id = readId;
  } catch { return { snapshot: null, id: null }; }
  try {
    const title = r.title;
    const confirmLabel = r.confirmLabel;
    if (typeof title !== 'string' || typeof confirmLabel !== 'string') return { snapshot: null, id };
    const message = r.message;
    if (message !== undefined && typeof message !== 'string') return { snapshot: null, id };
    // resolve is read in its OWN guarded pass: a throwing resolve getter
    // must not null an otherwise-valid confirm (the store ignores
    // entry.resolve) — unreadable reads as missing, like a non-function.
    let resolve: unknown;
    try { resolve = r.resolve; } catch { resolve = undefined; }
    return { snapshot: { id, title, message, confirmLabel, resolve: typeof resolve === 'function' ? (resolve as (ok: boolean) => void) : () => {} }, id };
  } catch { return { snapshot: null, id }; }
};
// Strict pending validation, snapshotted: non-empty ids, and a
// kind-specific source id (workshop sources must name THIS wallpaper;
// playlist sources must name a playlist; photo_api carries no id).
const snapshotPending = (entry: unknown): PendingUntrustedApplication | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const p = entry as PendingUntrustedApplication;
    const wallpaperId = p.wallpaperId;
    const monitorId = p.monitorId;
    if (typeof wallpaperId !== 'string' || !wallpaperId.trim() || typeof monitorId !== 'string' || !monitorId.trim()) return null;
    const sourceRaw = p.source as { kind?: unknown; wallpaperId?: unknown; playlistId?: unknown } | null | undefined;
    if (!sourceRaw || typeof sourceRaw !== 'object') return null;
    // Read kind ONCE: a varying getter must not validate one kind and
    // snapshot another (workshop branch taken, playlist fields read).
    const kind = sourceRaw.kind;
    let source: WallpaperSource;
    if (kind === 'workshop') {
      const sid = sourceRaw.wallpaperId;
      if (typeof sid !== 'string' || !sid.trim() || sid !== wallpaperId) return null;
      source = { kind: 'workshop', wallpaperId: sid };
    } else if (kind === 'playlist') {
      const sid = sourceRaw.playlistId;
      if (typeof sid !== 'string' || !sid.trim()) return null;
      source = { kind: 'playlist', playlistId: sid };
    } else if (kind === 'photo_api') {
      source = { kind: 'photo_api' };
    } else {
      return null;
    }
    // Fingerprints read in their OWN guarded passes (like applySeq
    // below): a throwing getter defaults to undefined instead of
    // nulling the whole entry via the outer catch — an evicted park
    // silently cleared a prompt that should have rendered without
    // its (unreadable) fingerprint.
    let fingerprint: PendingUntrustedApplication['fingerprint'];
    try { fingerprint = p.fingerprint; } catch { fingerprint = undefined; }
    if (fingerprint !== undefined && fingerprint !== null && typeof fingerprint !== 'string') return null;
    let expectedFingerprint: PendingUntrustedApplication['expectedFingerprint'];
    try { expectedFingerprint = p.expectedFingerprint; } catch { expectedFingerprint = undefined; }
    if (expectedFingerprint !== undefined && expectedFingerprint !== null && typeof expectedFingerprint !== 'string') return null;
    // Optional fields read in their OWN guarded passes: a throwing getter
    // must default them to undefined, not null the whole (otherwise valid)
    // entry via the outer catch — losing it made eviction clear the prompt
    // silently instead of rendering it without the optionals.
    let applySeq: unknown;
    try { applySeq = p.applySeq; } catch { applySeq = undefined; }
    let probeParked: unknown;
    try { probeParked = p.probeParked; } catch { probeParked = undefined; }
    return {
      wallpaperId, monitorId, source, fingerprint, expectedFingerprint,
      ...(typeof applySeq === 'number' && Number.isFinite(applySeq) ? { applySeq } : {}),
      ...(typeof probeParked === 'boolean' ? { probeParked } : {}),
    };
  } catch { return null; }
};
/** Title lookup with own-property reads only: an inherited title (or a
 *  throwing getter) never poses as this wallpaper's title. */
const safeWallpaperTitle = (list: unknown, wallpaperId: string): string | undefined => {
  try {
    if (!Array.isArray(list)) return undefined;
    let examined = 0;
    for (const w of list) {
      examined += 1;
      if (examined > MAX_FOREIGN_LIST_ITEMS) break;
      try {
        if (!w || typeof w !== 'object') continue;
        if (!Object.hasOwn(w, 'wallpaperId')) continue;
        if ((w as { wallpaperId?: unknown }).wallpaperId !== wallpaperId) continue;
        if (!Object.hasOwn(w, 'title')) return undefined;
        const title = (w as { title?: unknown }).title;
        return typeof title === 'string' && title.length > 0 ? title : undefined;
      } catch { continue; }
    }
  } catch { /* foreign list: no title */ }
  return undefined;
};

/** Seeded-store dispatch guards: a foreign store replacement (non-function
 *  or throwing `push`/`dismiss`/`answer`, a throwing slot getter, a revoked
 *  proxy error) must degrade silently instead of escaping into click/timer/
 *  async handlers and crashing the host. */
const safeToastSuccess = (message: string): void => {
  try { toast.success(message); } catch { /* toast dispatch guarded */ }
};
const safeToastError = (err: unknown, prefix?: string): void => {
  try { toast.error(err, prefix); } catch { /* toast dispatch guarded */ }
};
const isCancelledError = (err: unknown): boolean => {
  try { return err instanceof CancelledError; } catch { return false; }
};
const safeErrorText = (err: unknown): string => {
  try {
    if (err instanceof Error) {
      try {
        const message: unknown = err.message;
        return typeof message === 'string' ? message : 'Unknown error';
      } catch { return 'Unknown error'; }
    }
  } catch { return 'Unknown error'; }
  try { return String(err); } catch { return 'Unknown error'; }
};
/** Slot-identity comparison for eviction (round-56): `===` plus NaN —
 *  a NaN occupant is identical to itself for identity-verified clearing
 *  (plain `!==` reads it as forever-different, so the clear never lands
 *  and the "cleared" verdict lies), while 0/''/false occupants compare
 *  by value like any other slot entry. */
const sameSlotOccupant = (a: unknown, b: unknown): boolean =>
  a === b || (typeof a === 'number' && typeof b === 'number' && Number.isNaN(a) && Number.isNaN(b));
const safePendingSlot = (): PendingUntrustedApplication | null => {
  try { return snapshotPending(useAppStore.getState().pendingUntrustedApplication); } catch { return null; }
};
const safeFeedbackState = (): ReturnType<typeof useFeedback.getState> | null => {
  try { return useFeedback.getState(); } catch { return null; }
};
const safeAppState = (): ReturnType<typeof useAppStore.getState> | null => {
  try { return useAppStore.getState(); } catch { return null; }
};
/** Guarded zustand selectors: the slot read itself happens inside try, so a
 *  throwing getter on the store state (foreign seeded state) degrades to
 *  the fallback instead of crashing render — render must never throw on a
 *  malformed store, and every slot read in this file routes through here
 *  (or through the guarded getState() helpers above for dispatches). */
const selectFeedback = <T,>(pick: (s: ReturnType<typeof useFeedback.getState>) => T, fallback: T) =>
  (s: ReturnType<typeof useFeedback.getState>): T => { try { return pick(s); } catch { return fallback; } };
const selectApp = <T,>(pick: (s: ReturnType<typeof useAppStore.getState>) => T, fallback: T) =>
  (s: ReturnType<typeof useAppStore.getState>): T => { try { return pick(s); } catch { return fallback; } };

/** Last known pointer position, tracked from module load so a toast/banner
 *  mounting under a stationary cursor (promotion from the queue, replacement
 *  in the same slot) can tell it is already hovered without a mouseenter. */
let lastKnownPointer: { x: number; y: number } | null = null;
try {
  if (typeof window !== 'undefined') {
    window.addEventListener('mousemove', (event) => { lastKnownPointer = { x: event.clientX, y: event.clientY }; }, { passive: true });
  }
} catch { /* pointer tracking unavailable */ }

/** Whether the last pointer is over `el`: elementFromPoint decides first
 *  (inside → true, a definitive outside hit → false); only a null/html/body
 *  or ancestor-of-el hit is inconclusive and falls through to bounds. The
 *  bounds fallback requires the point inside the rect on ALL edges, with
 *  rounded corners approximated by radius: an ancestor hit in a corner
 *  cutout (inside the rect, outside the painted corner) is NOT hover, and
 *  an ancestor hit with the point outside the rect is false — neither may
 *  leave a stale hover record stuck true. */
function pointerInsideElement(el: HTMLElement, point: { x: number; y: number } | null, fallback: boolean): boolean {
  if (!point) return fallback;
  const { x, y } = point;
  try {
    const at = document.elementFromPoint?.(x, y);
    if (at && el.contains(at)) return true;
    if (at && at !== document.documentElement && at !== document.body && !at.contains(el)) return false;
    // null / html / body / ancestor of el: inconclusive, bounds decide.
  } catch { /* elementFromPoint unavailable: bounds decide */ }
  // Guarded rect read: a throwing getBoundingClientRect (revoked/hostile
  // element) must not escape into hover sampling — treat as not inside.
  let rect: ReturnType<HTMLElement['getBoundingClientRect']> | undefined;
  try { rect = el.getBoundingClientRect?.(); } catch { return false; }
  if (!rect || !(rect.width > 0 || rect.height > 0)) return fallback;
  if (x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom) return false;
  let radius = 8;
  try {
    const parsed = parseFloat(getComputedStyle(el).borderRadius);
    if (Number.isFinite(parsed)) radius = parsed;
  } catch { /* keep the approx radius */ }
  radius = Math.max(0, Math.min(radius, rect.width / 2, rect.height / 2));
  if (radius > 0) {
    const corner = (cx: number, cy: number) => (x - cx) ** 2 + (y - cy) ** 2 > radius ** 2;
    if (x < rect.left + radius && y < rect.top + radius && corner(rect.left + radius, rect.top + radius)) return false;
    if (x >= rect.right - radius && y < rect.top + radius && corner(rect.right - radius, rect.top + radius)) return false;
    if (x < rect.left + radius && y >= rect.bottom - radius && corner(rect.left + radius, rect.bottom - radius)) return false;
    if (x >= rect.right - radius && y >= rect.bottom - radius && corner(rect.right - radius, rect.bottom - radius)) return false;
  }
  return true;
}

const ToastItem: React.FC<{ toast: Toast; onDismiss: (id: number, birth?: string) => void; stackSignature?: string; birthKey?: string }> = ({ toast, onDismiss: dismissAtRaw, stackSignature, birthKey }) => {
  // Snapshot ONCE: every field read below (effect deps/arm, render, Undo)
  // uses this plain copy, so a foreign entry whose getters throw or change
  // shape on re-read can never crash a hook or handler after validation.
  const snap = snapshotToast(toast);
  // Safe-call wrapper: a foreign/non-function dismiss (or one that throws)
  // must never escape into timer/click handlers.
  // Birth identity rides a REF (round-52): the host passes its STABLE
  // dismiss callback + this instance's birthKey prop, so this wrapper
  // keeps identity across host re-renders — an inline per-item arrow
  // changed identity on every render and re-armed the auto-dismiss
  // effect below (deps include dismissSelf) on every queue change.
  const birthKeyRef = useRef(birthKey);
  birthKeyRef.current = birthKey;
  const dismissAt = useCallback((id: number) => {
    try { if (typeof dismissAtRaw === 'function') dismissAtRaw(id, birthKeyRef.current); } catch { /* dismiss guarded */ }
  }, [dismissAtRaw]);
  // Dismiss by this toast's ID (via ref, so the auto-dismiss timer never
  // re-arms on a shift): an index captured at render goes stale when an
  // earlier toast is dismissed first, and two timers expiring in the same
  // tick would splice by pre-removal indexes — removing the WRONG toast
  // while the expired one stayed mounted with its timer already consumed.
  const idRef = useRef<number | null>(snap?.id ?? null);
  idRef.current = snap?.id ?? null;
  const dismissSelf = useCallback(() => {
    const id = idRef.current;
    if (id !== null) dismissAt(id);
  }, [dismissAt]);
  const hovered = useRef(false);
  const focused = useRef(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const undoRef = useRef<HTMLButtonElement>(null);
  const [undoing, setUndoing] = useState(false);
  const undoingRef = useRef(false);
  // Away during the undo flight (pointer/wheel/focus outside the toast)
  // cancels the failure refocus below.
  const undoAwayRef = useRef(false);
  // Successor-mount stamp (StatusBanner parity): this instance's mount
  // seq/time, restamped if the slot is REUSED for a different toast id
  // (same key, new snap) — see toastActionBlocked below.
  const mountSeqRef = useRef(0);
  const mountedAtRef = useRef(0);
  useEffect(() => {
    toastItemMountSeq += 1;
    mountSeqRef.current = toastItemMountSeq;
    mountedAtRef.current = Date.now();
    lastToastItemMountAt = mountedAtRef.current;
  }, []);
  const prevSnapIdRef = useRef<number | null>(null);
  useEffect(() => {
    const curId = snap?.id ?? null;
    if (prevSnapIdRef.current !== null && curId !== null && prevSnapIdRef.current !== curId) {
      mountedAtRef.current = Date.now();
      lastToastItemMountAt = mountedAtRef.current;
    }
    prevSnapIdRef.current = curId;
  }, [snap?.id]);
  const toastActionBlocked = (detail = 0): boolean => {
    if (toastActionGuarded(detail)) return true;
    return detail >= 2 && mountSeqRef.current > 0 && mountSeqRef.current === toastItemMountSeq
      && Date.now() - lastToastItemMountAt < 600;
  };
  useEffect(() => {
    if (!undoing) return;
    const onAway = (event: Event) => {
      const target = event.target;
      const away = !(target instanceof Node && rootRef.current?.contains(target));
      undoAwayRef.current = away;
      // Clear the focus record too: leaving it stale-true would re-arm the
      // auto-dismiss forever (hover/focus pause) and block queue promotion.
      if (away) focused.current = false;
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onAway, true);
    document.addEventListener('focusin', onAway, true);
    return () => {
      document.removeEventListener('pointerdown', onAway, true);
      document.removeEventListener('wheel', onAway, true);
      document.removeEventListener('focusin', onAway, true);
    };
  }, [undoing]);
  // Mount/promotion under a stationary cursor fires no mouseenter: recompute
  // hover from the last known pointer (elementFromPoint/bounds) on mount.
  useEffect(() => {
    const sample = () => {
      if (rootRef.current) hovered.current = pointerInsideElement(rootRef.current, lastKnownPointer, hovered.current);
    };
    sample();
    // The entrance animation (toast-in, 140ms) still has the toast shifted
    // at mount, so a stationary cursor over its settled spot can miss the
    // first sample: re-sample once the entrance has settled.
    const timer = window.setTimeout(sample, 140);
    // Pointer moves re-sample against the live point (elementFromPoint
    // under the cursor): the mouseenter/leave pair alone misses moves
    // where the STACK shifts under a cursor that is already inside,
    // stale-true hover pinning the toast forever (or stale-false
    // dismissing it while hovered).
    const onPointerMove = (event: PointerEvent) => {
      lastKnownPointer = { x: event.clientX, y: event.clientY };
      if (rootRef.current) hovered.current = pointerInsideElement(rootRef.current, lastKnownPointer, hovered.current);
    };
    document.addEventListener('pointermove', onPointerMove, { passive: true });
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('pointermove', onPointerMove);
    };
    // stackSignature changes whenever the visible stack's ids change
    // (a dismissal above shifts this toast under a stationary cursor):
    // re-sample on mount AND on every stack layout change.
  }, [stackSignature]);
  useEffect(() => {
    // Pause auto-dismiss while an Undo is in flight: the timer must not take the
    // toast away underneath the pending undo.
    if (undoing) return;
    let timer: number;
    const arm = (delay: number = snap?.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS) => {
      timer = window.setTimeout(() => {
        // Keep it while the pointer is over it (or keyboard focus is inside it —
        // focus sits on Undo while operating it), re-checking after a short
        // grace period rather than re-arming the full duration.
        if (hovered.current || focused.current) arm(TOAST_REARM_GRACE_MS); else dismissSelf();
      }, delay);
    };
    arm();
    return () => window.clearTimeout(timer);
  }, [snap?.id, snap?.tone, dismissSelf, undoing]);
  // Belt-and-braces shape guard (the host already filters): an invalid
  // entry never renders controls that could throw over its fields.
  if (!snap) return null;
  return (
    <div ref={rootRef} className={`toast toast-${snap.tone}`} role={snap.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => { hovered.current = true; }} onMouseLeave={() => { hovered.current = false; }}
      onFocusCapture={() => { focused.current = true; }}
      onBlurCapture={(event) => {
        // The undo-disable blur is our own: keeping the focus record lets
        // the failure path's recapture check it (away cancels separately).
        if (undoingRef.current) return;
        // relatedTarget can be a non-Node (Window) or null: guard before contains.
        if (!(event.relatedTarget instanceof Node) || !event.currentTarget.contains(event.relatedTarget)) focused.current = false;
      }}>
      <span className="toast-text">{snap.message}</span>
      {snap.undo && (
        <button type="button" ref={undoRef} className="button toast-undo" disabled={undoing} aria-busy={undoing}
          onClick={async (event) => {
            // Await the undo before dismissing: on failure keep the toast (and say so)
            // instead of silently losing both the action and the chance to retry.
            const undoFn = snap.undo;
            // Synchronous ref check (not the `undoing` state closure): a
            // rapid second click lands before the disable re-render, when
            // the state still reads false but undoingRef is already true.
            // The shared cross-mount double-click guard (see
            // toastActionGuarded below) then stops the second landing of
            // a physical double-click on a SUCCESSOR toast's Undo.
            if (typeof undoFn !== 'function' || undoing || undoingRef.current) return;
            if (toastActionBlocked(event.detail)) return;
            const hadFocus = document.activeElement === undoRef.current;
            undoAwayRef.current = false;
            undoingRef.current = true;
            setUndoing(true);
            try { await undoFn(); dismissSelf(); }
            catch (err) {
              undoingRef.current = false;
              setUndoing(false);
              safeToastError(err, 'Undo failed');
              // Disabling Undo dropped its focus to <body>; a failure leaves
              // the toast here to retry, so give the button its focus back.
              // The failure toast may have superseded this one, so fall back
              // to a stable query for the successor Undo (or its dismiss).
              if (hadFocus) requestAnimationFrame(() => {
                // Shared-record check: only recapture when focus was in this
                // toast and the user has not since moved away during the flight.
                if (!focused.current || undoAwayRef.current) return;
                if (document.activeElement !== document.body) return;
                const mine = undoRef.current?.isConnected ? undoRef.current : null;
                const successor = document.querySelector<HTMLButtonElement>('.toast-stack .toast-undo:not(:disabled)')
                  ?? document.querySelector<HTMLButtonElement>('.toast-stack .toast-close:not(:disabled)');
                (mine ?? successor)?.focus();
              });
            }
          }}>
          {undoing ? 'Undoing…' : 'Undo'}
        </button>
      )}
      <button type="button" className="icon-button toast-close" aria-label="Dismiss message" disabled={undoing} onClick={(event) => {
        // Shared with Undo (toastActionGuarded): a double-click's second
        // landing must not dismiss the successor toast promoted into
        // this slot, and the synchronous undoingRef check covers the
        // pre-disable-render window (disabled={undoing} lags it).
        if (undoingRef.current) return;
        if (toastActionBlocked(event.detail)) return;
        dismissSelf();
      }}><X size={14} /></button>
    </div>
  );
};

/** Promotion for the local setState fallbacks below (mirror the store's
 *  foreign-head eviction): when the visible confirm is cleared locally, the
 *  oldest VALID queued confirm becomes visible instead of a bare
 *  `confirm: null` — the bare clear orphan-settled every queued confirm
 *  `false` via the store's reset subscription. Original entry objects are
 *  promoted (identity/token preserved), malformed entries dropped. */
const confirmPromotionFromQueue = (queue: unknown): { confirm: ConfirmRequest; confirmQueue: ConfirmRequest[] } | null => {
  // Per-index guarded reads (never a whole-array filter): a throwing index
  // read AFTER a valid head must not discard the head (the filter throw
  // returned null and stranded the whole queue). The head is promoted as
  // soon as it is found; the tail is the valid entries after it
  // (`valid.slice(1)` semantics), collected index-by-index so a throwing
  // later entry cannot discard the valid prefix/tail already read.
  let len: number;
  try {
    if (!Array.isArray(queue)) return null;
    len = queue.length;
  } catch { return null; }
  if (!Number.isFinite(len) || len <= 0) return null;
  len = Math.min(len, MAX_FOREIGN_LIST_ITEMS);
  let head: unknown;
  let headIndex = -1;
  for (let i = 0; i < len; i += 1) {
    let entry: unknown;
    try { entry = queue[i]; } catch { continue; }
    let snap: ReturnType<typeof snapshotConfirmEntry> | null = null;
    try { snap = snapshotConfirmEntry(entry); } catch { snap = null; }
    if (snap?.snapshot) { head = entry; headIndex = i; break; }
  }
  if (headIndex < 0) return null;
  const rest: ConfirmRequest[] = [];
  for (let i = headIndex + 1; i < len; i += 1) {
    let entry: unknown;
    try { entry = queue[i]; } catch { continue; }
    let snap: ReturnType<typeof snapshotConfirmEntry> | null = null;
    try { snap = snapshotConfirmEntry(entry); } catch { snap = null; }
    if (snap?.snapshot) rest.push(entry as ConfirmRequest);
  }
  return { confirm: head as ConfirmRequest, confirmQueue: rest };
};
/** Queue/occupant snapshots captured BEFORE a setState attempt, guarded:
 *  a fallback catch inside the zustand updater must never re-read the
 *  throwing state (a throwing `confirmQueue` getter would escape the
 *  updater and strand the malformed occupant) — it promotes from these. */
const capturedConfirmQueue = (): unknown => {
  try { return safeFeedbackState()?.confirmQueue; } catch { return undefined; }
};
const capturedConfirmOccupant = (): unknown => {
  try { return safeFeedbackState()?.confirm; } catch { return undefined; }
};

/** Cross-mount double-click guard factory (confirm + trust twins): a
 *  double-click's second click lands on the SUCCESSOR dialog/prompt
 *  (remounted per token at the same position) and would answer it
 *  unseen. A per-mount latch alone resets on that successor, so the
 *  window is module-level — but a pure timestamp window also blocks
 *  DELIBERATE sequential answers (measured 4–13ms apart in tests, and a
 *  human can legitimately re-click a fresh prompt quickly), so within
 *  the 600ms sliding window the guard only fires on double-click EVIDENCE: the
 *  click's `detail >= 2` (a real double-click's second landing), or a
 *  same-task re-click (no microtask boundary since the last answer —
 *  the same-tick synthetic double-click). A deliberate click after any
 *  await/task boundary with detail 1 always lands. */
const makeDoubleClickGuard = () => {
  // Sliding window anchored at the last attempt (allowed OR blocked):
  // a blocked attempt refreshes the anchor, so a stream of fast
  // double-click landings keeps blocking instead of the window
  // expiring mid-stream 350ms after the one allowed answer (the OS
  // double-click interval is ~500ms, so the >=600ms detail>=2 window
  // covers a full slow double-click plus its successor landing).
  // Evidence-gated as before: detail>=2 blocks anywhere inside the
  // window; detail<2 blocks only same-task (no microtask boundary
  // since the last attempt) — deliberate sequential detail-0/1 answers
  // after any await/task boundary always land.
  let lastAt = 0;
  let lastTaskSeq = -1;
  let taskSeq = 0;
  const bumpTaskSoon = (): void => {
    const bumpTask = () => { taskSeq += 1; };
    if (typeof queueMicrotask === 'function') queueMicrotask(bumpTask);
    else void Promise.resolve().then(bumpTask);
  };
  return (detail = 0): boolean => {
    const now = Date.now();
    const withinWindow = now - lastAt < 600;
    const sameTask = lastTaskSeq === taskSeq;
    if (withinWindow && (detail >= 2 || sameTask)) {
      // Blocked attempts refresh the anchor (sliding window) so the
      // NEXT landing of the same physical double-click stream is
      // still inside the window measured from this blocked attempt.
      lastAt = now;
      lastTaskSeq = taskSeq;
      bumpTaskSoon();
      return true;
    }
    lastAt = now;
    lastTaskSeq = taskSeq;
    bumpTaskSoon();
    return false;
  };
};
const confirmAnswerGuarded = makeDoubleClickGuard();
/** Shared ToastItem Undo/Close guard: one instance for BOTH buttons (and
 *  every toast), so a double-click on Undo-or-Close whose second landing
 *  hits the successor toast promoted into the same slot — on either
 *  button — is blocked, while a deliberate retry/click after any
 *  await/task boundary (detail < 2) always lands. The auto-dismiss
 *  timer deliberately bypasses it (it is not a click). */
const toastActionGuarded = makeDoubleClickGuard();
/** Successor-mount stamp state (StatusBanner parity, round-51): every
 *  ToastItem mount (a promotion into a freed slot mounts a NEW instance)
 *  stamps the module mount seq + time; a detail>=2 Undo/Close landing on
 *  the LATEST mount within 600ms is the second landing of the physical
 *  double-click that dismissed/ran its predecessor — even when that first
 *  click never reached toastActionGuarded (the predecessor left by timer). */
let toastItemMountSeq = 0;
let lastToastItemMountAt = 0;

const ConfirmDialogContent: React.FC<{ request: ConfirmRequest }> = ({ request }) => {
  // Seeded-store guard: read `answer` fresh through guarded getState() (never
  // a direct selector deref of a possibly-throwing slot), and never let a
  // non-function/throwing/foreign no-op `answer` escape into click/Escape
  // handlers (Escape goes through useModalFocus) — or strand an unclosable
  // focus-trapped modal: after a failed dispatch, fall back to a local
  // setState dismissal of THIS prompt (id-matched, like ToastItem's splice).
  const requestRef = useRef(request);
  requestRef.current = request;
  // Per-mount latch: this mount answers at most once (a second click
  // before the re-render/unmount lands is ignored outright).
  const answeredRef = useRef(false);
  // Latch reset on occupant-token change: a successor reusing the same
  // numeric id (same parent key when its resolve token reads as 0/missing,
  // so this instance is REUSED, not remounted) must not inherit the
  // previous prompt's answered latch — its token (id + resolve identity)
  // differs, so clear the latch when the snapshot token changes. The
  // first sighting only seeds the ref (no reset).
  const latchTokenRef = useRef<{ id: number; resolve: unknown } | null>(null);
  useEffect(() => {
    let token: { id: number; resolve: unknown };
    try { token = { id: request.id, resolve: request.resolve }; } catch { return; }
    const prev = latchTokenRef.current;
    if (prev && (prev.id !== token.id || prev.resolve !== token.resolve)) {
      answeredRef.current = false;
    }
    latchTokenRef.current = token;
  }, [request.id, request.resolve]);
  const answer = useCallback((ok: boolean, id: number, detail = 0) => {
    if (answeredRef.current) return;
    // Cross-mount double-click window (see makeDoubleClickGuard): the
    // successor this answer promotes must not be answered by the same
    // physical double-click's second landing within the guard window.
    if (confirmAnswerGuarded(detail)) return;
    answeredRef.current = true;
    // Token captured BEFORE dispatch: the raw occupant object and the
    // rendered request's resolve function identify THIS ask. A foreign
    // answer that evicts it and promotes a successor reusing the same
    // numeric id must not let the fallback below settle (or clear) that
    // unseen successor by bare id — only a token match may.
    let tokenResolveAtStart: unknown;
    try { tokenResolveAtStart = requestRef.current?.resolve; } catch { tokenResolveAtStart = undefined; }
    const occupantAtStart = capturedConfirmOccupant();
    const matchesStartToken = (raw: unknown, snapId: number | null, snapResolve: unknown): boolean => {
      if (snapId !== id) return false;
      try { if (occupantAtStart !== undefined && raw != null && raw === occupantAtStart) return true; } catch { /* keep checking resolve */ }
      try { return typeof snapResolve === 'function' && snapResolve === tokenResolveAtStart; } catch { return false; }
    };
    let dispatched = false;
    try {
      const fresh = safeFeedbackState()?.answer;
      if (typeof fresh === 'function') { fresh(ok, id); dispatched = true; }
    } catch { dispatched = false; }
    if (dispatched) {
      // Verify the prompt actually left via the ANSWER path: success is an
      // EMPTY slot, or a different VALID occupant (a successor promoted by
      // a settling answer). Any other occupant change — a malformed
      // replacement (e.g. a NaN-id entry, whose snapshot id is null), a
      // same-id entry, or the original still parked after a foreign no-op
      // answer — is NOT success: the old `snapshot.id !== id` check read a
      // malformed occupant's null id as "gone", skipped the token settle
      // below, and left the ask hanging forever. Fall through instead so
      // the original occupant's token is resolved with this answer.
      // UNKNOWN state (getState threw / returned null, or the confirm read
      // threw) is likewise NOT success — fall through.
      let verifiedGone = false;
      try {
        const state = safeFeedbackState();
        if (state) {
          const rawConfirm = state.confirm;
          if (rawConfirm == null) {
            verifiedGone = true;
          } else {
            const occupantSnap = snapshotConfirmEntry(rawConfirm);
            verifiedGone = occupantSnap.snapshot !== null && occupantSnap.id !== id;
          }
        }
      } catch { verifiedGone = false; }
      if (verifiedGone) return;
    }
    const capturedQueue = capturedConfirmQueue();
    const capturedOccupant = capturedConfirmOccupant();
    // Settle THIS prompt's promise with the user's answer BEFORE the local
    // clear below: a bare clear/promotion removes the occupant, and the
    // store's reset subscription then orphan-settles its ask `false` — so a
    // confirmed (ok=true) prompt would resolve false and abort the action
    // it just approved. The captured occupant's resolve is the token-bound
    // settle for this prompt; the render-time request snapshot (same id) is
    // the fallback when the occupant could not be re-read here.
    let settledViaOccupant = false;
    try {
      const occupantSnapshot = snapshotConfirmEntry(capturedOccupant);
      if (occupantSnapshot.id === id && occupantSnapshot.snapshot
        && matchesStartToken(capturedOccupant, occupantSnapshot.id, occupantSnapshot.snapshot.resolve)) {
        occupantSnapshot.snapshot.resolve(ok);
        settledViaOccupant = true;
      }
    } catch { /* resolve guarded: fall through to the request snapshot */ }
    if (!settledViaOccupant) {
      // The occupant captured BEFORE dispatch is the original again: a
      // non-settling answer may have replaced it (malformed NaN-id entry,
      // same-id successor) before the re-read above, so the post-dispatch
      // occupant no longer names this prompt — resolve the ORIGINAL
      // occupant token directly (token-matched, so a successor reusing
      // the id is never settled through it).
      try {
        const startSnapshot = snapshotConfirmEntry(occupantAtStart);
        if (startSnapshot.id === id && startSnapshot.snapshot
          && matchesStartToken(occupantAtStart, startSnapshot.id, startSnapshot.snapshot.resolve)) {
          startSnapshot.snapshot.resolve(ok);
          settledViaOccupant = true;
        }
      } catch { /* resolve guarded: fall through to the request snapshot */ }
    }
    if (!settledViaOccupant) {
      try {
        const req = requestRef.current;
        if (req && req.id === id && typeof req.resolve === 'function') {
          // Settle only the prompt this click started on: a rerender that
          // already swapped in a successor (different resolve token) must
          // not be settled through the ref either.
          let reqResolve: unknown;
          try { reqResolve = req.resolve; } catch { reqResolve = undefined; }
          if (tokenResolveAtStart === undefined || reqResolve === tokenResolveAtStart) req.resolve(ok);
        }
      } catch { /* resolve guarded */ }
    }
    try {
      useFeedback.setState((state) => {
        try {
          const curSnap = snapshotConfirmEntry(state.confirm);
          if (curSnap.id !== id) return state;
          // Token check (see matchesStartToken): a same-id successor
          // promoted during dispatch is not this prompt to clear.
          let curRaw: unknown;
          try { curRaw = state.confirm; } catch { curRaw = undefined; }
          if (!matchesStartToken(curRaw, curSnap.id, curSnap.snapshot?.resolve)) return state;
          let queue: unknown;
          try { queue = state.confirmQueue; } catch { queue = capturedQueue; }
          return confirmPromotionFromQueue(queue) ?? { confirm: null };
        }
        catch {
          // Never re-read the throwing state: only the captured occupant
          // (taken before the attempt) decides whether this prompt is
          // still the occupant, and the captured queue drives promotion.
          if (capturedOccupant !== undefined && snapshotConfirmEntry(capturedOccupant).id !== id) return state;
          try {
            const capSnap = snapshotConfirmEntry(capturedOccupant);
            if (occupantAtStart !== undefined && capturedOccupant !== undefined && capSnap.id === id
              && !matchesStartToken(capturedOccupant, capSnap.id, capSnap.snapshot?.resolve)) return state;
          } catch { /* token recheck guarded: legacy captured-id path stands */ }
          return confirmPromotionFromQueue(capturedQueue) ?? { confirm: null };
        }
      });
    } catch { /* fallback dismissal guarded */ }
    // Latch reset when the dialog is STILL mounted on the same occupant
    // after a failed dispatch+fallback (occupant unchanged): without
    // this, `answeredRef` stayed latched forever and every later click
    // on the still-visible prompt silently no-opped — the user could
    // never answer a prompt whose first answer failed to clear it.
    // A cleared occupant or a different-token successor keeps the
    // latch (this instance unmounts/remounts for it). The cross-mount
    // guard above still blocks a same-tick double-click retry.
    try {
      const stillOccupant = capturedConfirmOccupant();
      const stillSnap = snapshotConfirmEntry(stillOccupant);
      if (stillSnap.id === id && matchesStartToken(stillOccupant, stillSnap.id, stillSnap.snapshot?.resolve)) {
        answeredRef.current = false;
      }
    } catch { /* keep the latch: occupant unreadable */ }
  }, []);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  // Backdrop-cancel press origin: a press starting IN the panel and
  // released on the backdrop delivers the click to the backdrop —
  // that straddle must not cancel. Only a press that started on the
  // backdrop itself cancels (no recorded press = a bare/synthetic
  // click, which keeps cancelling as before).
  const backdropPressRef = useRef<boolean | null>(null);
  // Shared modal behaviour: focus moves to Cancel, Tab stays inside, Escape cancels, focus returns.
  // Every answer carries this prompt's id, so it can never resolve a different (newer) prompt.
  useModalFocus(true, dialogRef, () => answer(false, request.id), cancelRef);
  return (
    <div className="modal-backdrop"
      onPointerDown={(e) => { backdropPressRef.current = e.target === e.currentTarget; }}
      onMouseDown={(e) => { backdropPressRef.current = e.target === e.currentTarget; }}
      onClick={(e) => {
        const onBackdrop = backdropPressRef.current;
        backdropPressRef.current = null;
        if (onBackdrop !== false) answer(false, request.id, e.detail);
      }}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="confirm-title"
        aria-describedby={request.message ? 'confirm-message' : undefined} onClick={(e) => { backdropPressRef.current = null; e.stopPropagation(); }}>
        <h3 id="confirm-title">{request.title}</h3>
        {request.message && <p id="confirm-message">{request.message}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" onClick={(e) => answer(false, request.id, e.detail)}>Cancel</button>
          <button type="button" className="button button-danger" onClick={(e) => answer(true, request.id, e.detail)}>{request.confirmLabel}</button>
        </div>
      </div>
    </div>
  );
};

/** Token identity for confirm requests, keyed by id + resolve/raw-occupant
 *  identity: a successor reusing the same numeric id with a different
 *  resolve token must REMOUNT the dialog content (refocusing Cancel,
 *  recapturing its opener, resetting its backdrop-press record) instead
 *  of reconciling into the stale instance whose focus/backdrop state
 *  still belongs to the previous ask. The raw occupant's resolve is the
 *  token (the snapshot fabricates a fresh no-op when it is missing, so
 *  fall back to the raw object identity then). */
const confirmTokenIds = new WeakMap<object, number>();
let nextConfirmTokenId = 1;
const confirmTokenIdFor = (raw: unknown): number => {
  let tokenObj: unknown;
  try { tokenObj = (raw as { resolve?: unknown } | null)?.resolve; } catch { tokenObj = undefined; }
  if (typeof tokenObj !== 'function') tokenObj = raw;
  if (!tokenObj || (typeof tokenObj !== 'object' && typeof tokenObj !== 'function')) return 0;
  try {
    const existing = confirmTokenIds.get(tokenObj as object);
    if (existing !== undefined) return existing;
    const assigned = nextConfirmTokenId;
    nextConfirmTokenId += 1;
    confirmTokenIds.set(tokenObj as object, assigned);
    return assigned;
  } catch { return 0; }
};

/** Keyed by request identity, so a replaced confirm dialog remounts and refocuses Cancel. */
const ConfirmDialog: React.FC = () => {
  const request = useFeedback(selectFeedback((s) => s.confirm, null));
  // Validate finite id + render shape before render (snapshotted): a
  // foreign/malformed entry (NaN id, non-string title/label) is never
  // rendered — and is ANSWERED/EVICTED via the store helper below instead
  // of squatting in `confirm` forever (an unrendered malformed entry would
  // otherwise block every later confirm and the untrusted prompt).
  const { snapshot, id: snapshotId } = snapshotConfirmEntry(request);
  const evictedRef = useRef<unknown>(null);
  // Reset the evicted mark when the slot identity clears or changes: the
  // SAME malformed object re-seeded later must be evictable again instead
  // of being guard-blocked by a stale mark and squatting forever.
  useEffect(() => {
    // Nullish-only empty check (round-56): a falsy occupant (0/''/false)
    // or NaN is a real slot entry to evict, not an empty slot — and its
    // identity compares via sameSlotOccupant (NaN !== NaN would reset
    // the mark every render).
    if (request === null || request === undefined || !sameSlotOccupant(request, evictedRef.current)) evictedRef.current = null;
  }, [request]);
  useEffect(() => {
    // Nullish-only empty check (round-56): falsy occupants (0/''/false)
    // and NaN snapshot to null like any malformed entry and must evict
    // below instead of squatting behind a truthiness guard.
    if (request === null || request === undefined || snapshot || sameSlotOccupant(evictedRef.current, request)) return;
    // Retry-safe eviction: the authoritative id is the one from the render
    // snapshot above (never a re-read that can mismatch), and the evicted
    // mark is set only AFTER the entry is verified gone. A missing/throwing
    // `answer` (or a foreign no-op) falls back to a local setState clear of
    // this exact entry, so a malformed confirm can never squat forever.
    let cleared = false;
    try {
      if (snapshotId !== null) {
        const answer = safeFeedbackState()?.answer;
        if (typeof answer === 'function') answer(false, snapshotId);
      }
    } catch { /* fall through to the setState fallback */ }
    // Unknown state (throwing/null getState) is NOT cleared: `undefined
    // !== request` used to skip the setState fallback below and mark the
    // malformed entry evicted, squatting in the slot forever.
    try { const state = safeFeedbackState(); cleared = state ? !sameSlotOccupant(state.confirm, request) : false; } catch { cleared = false; }
    if (!cleared) {
      // Capture the queue (and occupant) BEFORE the setState attempt: the
      // updater catch must not re-read a throwing `state.confirmQueue`
      // getter — that re-read escaped the updater, skipped eviction, and
      // blocked the queue/trust prompts behind the malformed occupant.
      const capturedQueue = capturedConfirmQueue();
      const capturedOccupant = capturedConfirmOccupant();
      try {
        useFeedback.setState((state) => {
          try {
            if (!sameSlotOccupant(state.confirm, request)) return state;
            let queue: unknown;
            try { queue = state.confirmQueue; } catch { queue = capturedQueue; }
            return confirmPromotionFromQueue(queue) ?? { confirm: null };
          }
          catch {
            if (capturedOccupant !== undefined && !sameSlotOccupant(capturedOccupant, request)) return state;
            return confirmPromotionFromQueue(capturedQueue) ?? { confirm: null };
          }
        });
      } catch { /* fallback guarded */ }
      try { const state = safeFeedbackState(); cleared = state ? !sameSlotOccupant(state.confirm, request) : false; } catch { cleared = false; }
    }
    if (cleared) evictedRef.current = request;
  }, [request, snapshot, snapshotId]);
  if (!snapshot) return null;
  return <ConfirmDialogContent key={`${snapshot.id}:${confirmTokenIdFor(request)}`} request={snapshot} />;
};

/**
 * Consent prompt for an Application wallpaper the store parked in
 * `pendingUntrustedApplication` (a direct apply the backend refused until trusted).
 * "Trust and run" records trust through the store and replays the apply; Cancel drops it.
 */
/** Cross-mount double-click guard for trust actions (the ConfirmDialog
 *  twin, see makeDoubleClickGuard): a double-click's second click lands
 *  on the successor prompt (the next queued park remounts at the same
 *  position) and would trust or dismiss it unseen — within the 600ms sliding
 *  window, ignore a second trust/dismiss carrying double-click
 *  evidence (detail >= 2 or same-task), module-wide.
 *  ONE shared module guard object serves both dialogs: a double-click
 *  answered on a confirm must also block its second landing on a trust
 *  successor (and vice versa) — separate instances let the landing
 *  through on whichever dialog did not record the first click. */
const trustActionGuarded = confirmAnswerGuarded;

const trustIdentity = (p: PendingUntrustedApplication): string => {
  // Safe reads: a foreign slot entry (null source, throwing getters) must
  // never throw into the prompt's identity comparisons.
  try {
    const source = (p?.source ?? {}) as { kind?: unknown; wallpaperId?: unknown; playlistId?: unknown };
    const extra = 'wallpaperId' in source ? source.wallpaperId : 'playlistId' in source ? source.playlistId : '';
    return `${p?.wallpaperId ?? ''}|${p?.monitorId ?? ''}|${String(source.kind ?? '')}|${String(extra ?? '')}|${p?.fingerprint ?? p?.expectedFingerprint ?? ''}`;
  } catch { return 'invalid'; }
};

/** Identity without ANY fingerprint segment: same wallpaper/monitor/source
 *  re-parked after a fingerprint refresh. The backend fingerprint format is
 *  `<canon path>|lib:<companions>|sha256:<hex>` (monitor.rs), so stripping
 *  only `|lib:`/`|sha256:` still left the exe PATH in the core — a refreshed
 *  fingerprint after the exe was renamed/moved (same wallpaper, same bytes)
 *  read as a different item and the held prompt was never cleared, dead-
 *  ending every retry against the stale fingerprint. The core is therefore
 *  wallpaper+monitor+source only; the full identity (with fingerprint)
 *  still distinguishes the refreshed prompt for a fresh review. */
const trustCoreIdentity = (p: PendingUntrustedApplication): string => {
  try {
    const source = (p?.source ?? {}) as { kind?: unknown; wallpaperId?: unknown; playlistId?: unknown };
    const extra = 'wallpaperId' in source ? source.wallpaperId : 'playlistId' in source ? source.playlistId : '';
    return `${p?.wallpaperId ?? ''}|${p?.monitorId ?? ''}|${String(source.kind ?? '')}|${String(extra ?? '')}`;
  } catch { return 'invalid'; }
};
/** Queue-head promotion for the trust fallbacks: first valid queued entry
 *  (identity different from `excludeIdentity` when given) becomes the slot
 *  and is spliced out of the queue. Never throws — a foreign/throwing
 *  queue degrades to null so the caller clears the slot instead. */
const trustPromotionFromQueue = (rawQueue: unknown, excludeIdentity: string | null): { pendingUntrustedApplication: PendingUntrustedApplication; queuedUntrustedApplications: unknown[] } | null => {
  // Per-index guarded reads (never a whole-array filter for the post-head
  // splice): a throwing index read after the found head must not discard
  // the head (the filter throw returned null and the caller cleared the
  // slot to null, stranding the promoted item). The rest queue is built
  // index-by-index excluding the head — a guarded splice preserving the
  // entries before and after it — so later throwing entries cannot lose it.
  let len: number;
  try {
    if (!Array.isArray(rawQueue)) return null;
    len = rawQueue.length;
  } catch { return null; }
  if (!Number.isFinite(len) || len <= 0) return null;
  len = Math.min(len, MAX_FOREIGN_LIST_ITEMS);
  for (let qi = 0; qi < len; qi += 1) {
    let head: PendingUntrustedApplication | null = null;
    try {
      const entry = rawQueue[qi] as { pending?: unknown } | null;
      head = snapshotPending(entry && typeof entry === 'object' && 'pending' in entry ? entry.pending : entry);
    } catch { continue; }
    if (!head) continue;
    if (excludeIdentity !== null && trustIdentity(head) === excludeIdentity) continue;
    const rest: unknown[] = [];
    for (let i = 0; i < len; i += 1) {
      if (i === qi) continue;
      try { rest.push(rawQueue[i]); } catch { continue; }
    }
    return {
      pendingUntrustedApplication: head,
      queuedUntrustedApplications: rest,
    };
  }
  return null;
};
/** Guarded queue/occupant snapshots captured BEFORE a setState attempt, so
 *  a fallback catch never re-reads the throwing state and never clears a
 *  slot whose occupant changed underneath it. */
const capturedTrustQueue = (): unknown => {
  try {
    const s = safeAppState() as unknown as { queuedUntrustedApplications?: unknown } | null;
    return s ? s.queuedUntrustedApplications : undefined;
  } catch { return undefined; }
};
const capturedTrustOccupant = (): unknown => {
  try { return safeAppState()?.pendingUntrustedApplication; } catch { return undefined; }
};

const UntrustedApplicationPromptContent: React.FC<{
  pending: PendingUntrustedApplication;
  externalConfirming: boolean;
  errorText: string | null;
  /** Whether an attempt has SETTLED as failed for this prompt — tracked as a
   *  boolean, not by error-text truthiness: `safeErrorText` can return ''
   *  (an Error with an empty message), and `!errorText` read that settled
   *  failure as still-busy, deadlocking a remounted prompt (external
   *  confirming + no buttons) forever. */
  errorSettled: boolean;
  onConfirmingChange: (pending: PendingUntrustedApplication | null) => void;
  onHeldClear: () => void;
  onError: (identity: string, message: string) => void;
}> = ({ pending, externalConfirming, errorText, errorSettled, onConfirmingChange, onHeldClear, onError }) => {
  // Guarded selector: a throwing `wallpapers` slot getter degrades to no
  // title instead of crashing render. Dispatches (confirm/apply/dismiss)
  // are read fresh through guarded getState() at call time below.
  const wallpapersRaw = useAppStore(selectApp((s) => s.wallpapers, undefined));
  const title = safeWallpaperTitle(wallpapersRaw, pending.wallpaperId);
  const [confirming, setConfirming] = useState(false);
  // Synchronous busy ref (round-53): the state-derived `busy` lags a
  // same-tick second activation (the first run's setConfirming has
  // not rendered yet) — this ref is set synchronously at run entry
  // and cleared only when the attempt settles in the finally below.
  const runBusyRef = useRef(false);
  // A failed attempt keeps this prompt (wrapper-held) with its inline error so it can be
  // retried; that retained state is not "busy" — the error text is how a remount after a
  // generic-confirm interruption knows the attempt already settled as failed.
  const [failed, setFailed] = useState(false);
  const busy = confirming || (externalConfirming && !failed && !errorSettled);
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  // Backdrop-cancel press origin (ConfirmDialogContent parity): a
  // panel-start press released on the backdrop must not dismiss.
  const backdropPressRef = useRef<boolean | null>(null);
  // Initial focus must never target the disabled Cancel button (busy prompts have both
  // buttons disabled, e.g. when a generic confirm interrupted and this prompt remounts):
  // hand the shared hook a proxy that is empty while busy, so it skips straight to the
  // first enabled control — or leaves focus with the opener when none is enabled.
  const initialFocusProxy = useRef<HTMLButtonElement | null>(null);
  useEffect(() => {
    initialFocusProxy.current = busy
      ? (dialogRef.current?.querySelector<HTMLButtonElement>('button:not(:disabled)') ?? null)
      : cancelRef.current;
  }, [busy]);
  // A busy prompt remounted after a generic-confirm interruption settles
  // through the WRAPPER's externalConfirming flag, not through this (new)
  // instance's run() finally — that finally belonged to the unmounted
  // instance and its dialogRef is detached. So when busy clears here, if
  // focus was stranded on <body>, land it on the dialog's primary button.
  const prevBusyRef = useRef(busy);
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = busy;
    if (!wasBusy || busy) return;
    // Rescue not only focus stranded on <body>: after a generic-confirm
    // interruption the confirm's cleanup returns focus to ITS opener, which
    // sits OUTSIDE this dialog — so any focus not inside the dialog counts
    // as stranded here and lands on the primary button.
    const activeEl = document.activeElement;
    if (activeEl && dialogRef.current?.contains(activeEl)) return;
    (dialogRef.current?.querySelector<HTMLButtonElement>('.button-primary:not(:disabled)')
      ?? dialogRef.current?.querySelector<HTMLButtonElement>('button:not(:disabled)'))?.focus();
  }, [busy]);
  // Dismiss only this prompt: clear the wrapper-held copy, and clear the store slot only
  // when it still holds this item (a newer park must not be dropped by an old cancel).
  const handleDismiss = (detail = 0) => {
    if (busy || runBusyRef.current) return;
    if (trustActionGuarded(detail)) return;
    onHeldClear();
    const slot = safePendingSlot();
    if (slot && trustIdentity(slot) !== trustIdentity(pending)) return;
    // Seeded-store guard: a non-function or throwing `dismiss` must never
    // escape into click/Escape handlers — and must not strand an unclosable
    // focus-trapped modal: verify the slot cleared, else fall back to a
    // local setState dismissal of this prompt (identity-matched).
    let dispatched = false;
    try {
      const fresh = safeAppState()?.dismissUntrustedApplication;
      if (typeof fresh === 'function') { fresh(); dispatched = true; }
    } catch { dispatched = false; }
    if (dispatched) {
      // Only a DIFFERENT occupant proves the dispatch landed (or a newer
      // park took the slot): a legitimately null slot (this prompt is
      // wrapper-held after its slot cleared) must still run the fallback
      // below — a no-op dispatch there would otherwise skip the queue
      // promotion and strand the next parked item behind an empty slot.
      let landedElsewhere = false;
      try {
        const cur = safePendingSlot();
        if (cur && trustIdentity(cur) !== trustIdentity(pending)) landedElsewhere = true;
      } catch { /* unverified: treat as not landed and run the fallback */ }
      if (landedElsewhere) return;
    }
    // Capture slot + queue BEFORE the setState attempt: on a transient
    // throw inside the updater, re-derive from these guarded snapshots —
    // only clear when the captured occupant is still this prompt, then
    // promote the queue head instead of stranding it behind an empty slot.
    const capturedQueue = capturedTrustQueue();
    const capturedSlot = safePendingSlot();
    const myIdentity = trustIdentity(pending);
    try {
      useAppStore.setState((state) => {
        try {
          const cur = snapshotPending(state.pendingUntrustedApplication);
          if (cur && trustIdentity(cur) !== myIdentity) return state;
          // Mirror the store's dismiss promotion: clearing the slot must
          // surface the next QUEUED park, not strand it behind an empty
          // slot until some unrelated landing promotes it. The queue is
          // module-local to the store, so when it is exposed in state (the
          // seeded-store shape) replicate the queue-head promotion here:
          // first valid entry for a DIFFERENT identity becomes the slot,
          // and the queue splices it out. When no queue is exposed there
          // is nothing reachable to promote, so the slot simply clears.
          let rawQueue: unknown;
          try { rawQueue = (state as unknown as { queuedUntrustedApplications?: unknown }).queuedUntrustedApplications; }
          catch { rawQueue = capturedQueue; }
          const promotion = trustPromotionFromQueue(rawQueue, myIdentity);
          return (promotion ?? { pendingUntrustedApplication: null }) as unknown as typeof state;
        } catch {
          if (capturedSlot && trustIdentity(capturedSlot) !== myIdentity) return state;
          const promotion = trustPromotionFromQueue(capturedQueue, myIdentity);
          return (promotion ?? { pendingUntrustedApplication: null }) as unknown as typeof state;
        }
      });
    } catch { /* fallback dismissal guarded */ }
  };
  // Modal focus stays armed while confirming: the prompt must not vanish or lose its
  // place before the backend work it started has settled.
  useModalFocus(true, dialogRef, handleDismiss, initialFocusProxy);
  const name = title ?? 'Application wallpaper';
  const run = (detail = 0) => {
    if (busy || runBusyRef.current) return;
    if (trustActionGuarded(detail)) return;
    // Don't direct-replay over a waiting park for a different item: that park is
    // queued behind this held prompt, and a direct apply could re-park (fingerprint
    // changed) and overwrite it. Keep this prompt held with an explanation; cancelling
    // it surfaces the waiting park.
    const slotBefore = safePendingSlot();
    if (slotBefore && trustIdentity(slotBefore) !== trustIdentity(pending)) {
      setFailed(true);
      onError(trustIdentity(pending), 'Another wallpaper is waiting to be trusted first. Cancel this prompt to deal with it, then try this one again.');
      return;
    }
    runBusyRef.current = true;
    setConfirming(true);
    setFailed(false);
    // The whole attempt runs inside try/catch/finally: a non-function or
    // synchronously throwing store call (foreign state) must land in the
    // same failure path and ALWAYS clear the busy flag below — never strand
    // the prompt on "Running…" with disabled buttons.
    void (async () => {
      try {
        // The store clears the pending slot as soon as confirming starts;
        // reporting the pending apply up lets the wrapper keep this prompt
        // mounted until it settles.
        onConfirmingChange(pending);
        // Trust-record failures come back through the store (it restores
        // its slot); an apply-phase failure after trust succeeded leaves
        // the slot empty, so a retry replays the apply directly instead of
        // asking the store to confirm a gone slot.
        const slot = safePendingSlot();
        if (slot && trustIdentity(slot) === trustIdentity(pending)) {
          const confirmTrust = safeAppState()?.confirmApplicationTrust;
          if (typeof confirmTrust !== 'function') throw new Error('Trust confirmation is unavailable');
          await confirmTrust(pending.wallpaperId);
        } else {
          const applyMonitorSource = safeAppState()?.applyMonitorSource;
          if (typeof applyMonitorSource !== 'function') throw new Error('Apply is unavailable');
          await applyMonitorSource(pending.monitorId, pending.source);
        }
        // Re-read the slot after success: a no-op/foreign confirm-or-apply
        // leaves the SAME pending item parked, and toasting "Now showing"
        // then clearing the held copy would resurface this very prompt
        // behind a success message for an apply that never landed. Treat a
        // still-parked same item as the failure it is (the catch below keeps
        // the prompt held with its inline error for a retry).
        // Verify the slot REALLY emptied (or changed to a different item):
        // a null snapshot alone proves nothing — it also results from a
        // malformed occupant still squatting in the slot or an unreadable
        // slot getter — and a same-core re-park with a refreshed
        // fingerprint differs in full identity while still being this
        // wallpaper waiting again. Both remain failure; only a verified
        // empty slot (raw null) or a different-core occupant is success.
        let slotVerifiedGone = false;
        try {
          const stateAfter = safeAppState();
          if (stateAfter) {
            const rawAfter = stateAfter.pendingUntrustedApplication;
            if (rawAfter == null) {
              slotVerifiedGone = true;
            } else {
              const occupantAfter = snapshotPending(rawAfter);
              if (occupantAfter && trustCoreIdentity(occupantAfter) !== trustCoreIdentity(pending)) {
                slotVerifiedGone = true;
              }
            }
          }
        } catch { slotVerifiedGone = false; }
        if (!slotVerifiedGone) {
          throw new Error('This wallpaper is still waiting to be trusted — it was not run.');
        }
        safeToastSuccess(`Now showing ${name}`);
        onConfirmingChange(null);
      } catch (err) {
        // A direct replay that re-parks (the store refused and parked again, e.g.
        // the fingerprint is no longer trusted) throws CancelledError: never show
        // that verbatim inline. Drop the held copy so the store slot's fresh
        // prompt surfaces instead of dead-ending on this held one.
        if (isCancelledError(err)) {
          onHeldClear();
          return;
        }
        // Fingerprint changed under this prompt: the store refreshes the parked
        // fingerprint on a mismatch and re-parks the SAME item with the new one.
        // The wrapper-held copy (old fingerprint) would win over that slot and
        // dead-end every retry against the stale fingerprint, so clear the held
        // copy and let the refreshed slot prompt (new identity, see
        // trustIdentity) take over with a fresh review of the new bytes.
        const slotNow = safePendingSlot();
        if (slotNow && trustIdentity(slotNow) !== trustIdentity(pending)
          && trustCoreIdentity(slotNow) === trustCoreIdentity(pending)) {
          onHeldClear();
          return;
        }
        // Keep the prompt with its inline error + retry (the wrapper keeps holding this
        // item): clearing the held copy here would strand the user with no way to retry
        // an apply-phase failure, which the store does not restore. Inline error too:
        // the tray popover has no toast host, so a toast alone is invisible there.
        setFailed(true);
        onError(trustIdentity(pending), safeErrorText(err));
        safeToastError(err, `Could not run ${name}`);
      } finally {
        runBusyRef.current = false;
        setConfirming(false);
        // Re-enabling the buttons drops focus to <body> if the pressed button held it:
        // land on the first enabled button in the dialog instead.
        requestAnimationFrame(() => {
          if (document.activeElement === document.body) {
            dialogRef.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
          }
        });
      }
    })();
  };
  return (
    <div className="modal-backdrop"
      onPointerDown={(e) => { backdropPressRef.current = e.target === e.currentTarget; }}
      onMouseDown={(e) => { backdropPressRef.current = e.target === e.currentTarget; }}
      onClick={(e) => {
        const onBackdrop = backdropPressRef.current;
        backdropPressRef.current = null;
        if (onBackdrop !== false) handleDismiss(e.detail);
      }}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="trust-title"
        aria-describedby="trust-message" onClick={(e) => { backdropPressRef.current = null; e.stopPropagation(); }}>
        <h3 id="trust-title">Run “{name}”?</h3>
        <p id="trust-message">
          This Application wallpaper is a program and runs with your account’s access to your files.
          Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.
        </p>
        {errorText && <p role="alert" style={{ color: 'var(--danger-text)', fontSize: 12 }}>{errorText}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" disabled={busy} onClick={(e) => handleDismiss(e.detail)}>Cancel</button>
          <button type="button" className="button button-primary" disabled={busy} onClick={(e) => run(e.detail)}>
            {busy ? 'Running…' : 'Trust and run'}
          </button>
        </div>
      </div>
    </div>
  );
};

export const UntrustedApplicationPrompt: React.FC = () => {
  const pendingRaw = useAppStore(selectApp((s) => s.pendingUntrustedApplication, null));
  const pending = snapshotPending(pendingRaw);
  const confirmOpen = useFeedback(selectFeedback((s) => !!s.confirm, false));
  // Kept while a confirm is in flight (the store clears its slot immediately), and the
  // inline error outlives the prompt's unmount/remount across that gap.
  const [confirmingPending, setConfirmingPending] = useState<PendingUntrustedApplication | null>(null);
  const [error, setError] = useState<{ identity: string; message: string } | null>(null);
  // The wrapper-held item wins over a newly parked slot: while a confirm/retry is in
  // flight (or held after a failure for retry), a new park must not retarget this prompt.
  // The new park waits in the store slot and surfaces once the held item settles/cancels.
  const displayed = snapshotPending(confirmingPending) ?? pending;
  const displayedIdentity = displayed ? trustIdentity(displayed) : null;
  // A stale inline error belongs to a settled prompt only: clear it when the prompt
  // goes away (cancel/success) or a different park takes over, not just at run start.
  useEffect(() => {
    if (!displayedIdentity) setError(null);
    else setError((prev) => (prev && prev.identity !== displayedIdentity ? null : prev));
  }, [displayedIdentity]);
  // Malformed occupant eviction: a non-null raw slot that snapshots to
  // null renders NOTHING above (displayed is null) and would squat in the
  // slot forever, blocking every queued park behind it — the confirm
  // dialog evicts its malformed entries, and this prompt must do the
  // same: identity-clear the exact raw entry and promote the queue head
  // (the trust-dismiss fallback shape), guarded so a throwing/foreign
  // store can never crash render or loop.
  const malformedEvictedRef = useRef<unknown>(null);
  // Reset the evicted mark when the slot identity clears or changes: the
  // SAME malformed object re-seeded later must be evictable again instead
  // of being guard-blocked by a stale mark and squatting forever.
  useEffect(() => {
    // Nullish-only empty check + NaN-aware identity (round-56, confirm parity).
    if (pendingRaw === null || pendingRaw === undefined || !sameSlotOccupant(pendingRaw, malformedEvictedRef.current)) malformedEvictedRef.current = null;
  }, [pendingRaw]);
  useEffect(() => {
    // Nullish-only empty check (round-56): falsy occupants (0/''/false)
    // and NaN snapshot to null like any malformed entry and must evict.
    if (pendingRaw === null || pendingRaw === undefined || pending || sameSlotOccupant(malformedEvictedRef.current, pendingRaw)) return;
    let cleared = false;
    // Capture queue + occupant BEFORE the setState attempt: on a transient
    // throw, only clear when the captured occupant is still this exact raw
    // entry, then promote the captured queue head (never a bare null that
    // strands the next queued park behind an empty slot).
    const capturedQueue = capturedTrustQueue();
    const capturedOccupant = capturedTrustOccupant();
    try {
      useAppStore.setState((state) => {
        try {
          if (!sameSlotOccupant(state.pendingUntrustedApplication, pendingRaw)) return state;
          let rawQueue: unknown;
          try { rawQueue = (state as unknown as { queuedUntrustedApplications?: unknown }).queuedUntrustedApplications; }
          catch { rawQueue = capturedQueue; }
          const promotion = trustPromotionFromQueue(rawQueue, null);
          return (promotion ?? { pendingUntrustedApplication: null }) as unknown as typeof state;
        } catch {
          if (capturedOccupant !== undefined && !sameSlotOccupant(capturedOccupant, pendingRaw)) return state;
          const promotion = trustPromotionFromQueue(capturedQueue, null);
          return (promotion ?? { pendingUntrustedApplication: null }) as unknown as typeof state;
        }
      });
    } catch { /* guarded below */ }
    // Unknown state (null/throwing getState) is NOT cleared — mirror ConfirmDialog:
    // `undefined !== pendingRaw` would mark the entry evicted while it still squats.
    try { const state = safeAppState(); cleared = state ? !sameSlotOccupant(state.pendingUntrustedApplication, pendingRaw) : false; } catch { cleared = false; }
    if (cleared) malformedEvictedRef.current = pendingRaw;
  }, [pendingRaw, pending]);
  // One modal at a time: a generic confirm dialog takes priority and this prompt waits.
  if (!displayed || confirmOpen) return null;
  const identity = displayedIdentity;
  return (
    <UntrustedApplicationPromptContent
      key={identity!}
      pending={displayed}
      externalConfirming={!!confirmingPending && trustIdentity(confirmingPending) === identity}
      errorText={error?.identity === identity ? error.message : null}
      errorSettled={error?.identity === identity}
      onConfirmingChange={(next) => { setConfirmingPending(next); if (next) setError(null); }}
      onHeldClear={() => { setConfirmingPending(null); setError(null); }}
      onError={(id, message) => setError({ identity: id, message })}
    />
  );
};

export const FeedbackHost: React.FC<{ floatingToasts?: boolean }> = ({ floatingToasts = true }) => {
  // The store keeps only the newest few toasts, so a burst would lose the older ones before
  // they are seen. The host therefore keeps its own queue: it subscribes to the store and
  // remembers every toast it has seen, showing at most MAX_VISIBLE_TOASTS at a time. A toast
  // leaves the queue (and the store) only when it is dismissed on screen.
  const [initialEntries] = useState(() => {
    try { return safeToastSnapshotsWithBirth(useFeedback.getState().toasts); } catch { return [] as Array<{ snap: Toast; birth: string }>; }
  });
  // Queued entries carry their BIRTH key (round-52): the render key is
  // `id#birthSeq` and dismiss filters by that birth identity, so a
  // foreign store REUSING a numeric id for a new toast can neither
  // collide keys (React reusing the old ToastItem instance/timer for
  // the new toast) nor dismiss the wrong birth when both are queued.
  const [queuedEntries, setQueuedEntries] = useState<Array<{ snap: Toast; birth: string }>>(initialEntries);
  // Seen by BIRTH key (id#birthSeq, round-51), not bare id: a foreign
  // store reusing a seen numeric id for a NEW toast object must queue the
  // new toast instead of dropping it as already-seen.
  const seenRef = useRef(new Set(initialEntries.map((e) => e.birth)));
  const queuedRef = useRef(queuedEntries);
  queuedRef.current = queuedEntries;
  // Birth-based dismiss: every queued entry carries its birth key (the
  // per-item onDismiss below binds it), and splicing/filtering by a
  // bare ID (or a render-time INDEX) removed the wrong toast when two
  // dismissals landed before a re-render — or when the id was reused.
  // Filtering by birth removes exactly the intended entry regardless
  // of dismissal order within the batch. The store dismiss still
  // receives the numeric id. A birthless call falls back to id.
  const dismissAt = useCallback((id: number, birth?: string) => {
    if (typeof id === 'number' && Number.isFinite(id)) {
      try { useFeedback.getState().dismiss(id); } catch { /* store dismiss guarded */ }
    }
    setQueuedEntries((prev) => prev.filter((e) => (birth !== undefined ? e.birth !== birth : safeToastId(e.snap) !== id)));
  }, []);
  useEffect(() => {
    if (!floatingToasts) return;
    const sync = (state: { toasts: Toast[] }) => {
      let freshEntries: Array<{ snap: Toast; birth: string }> = [];
      let storeBirths: string[] = [];
      try {
        const storeEntries = safeToastSnapshotsWithBirth(state?.toasts);
        storeBirths = storeEntries.map((e) => e.birth);
        freshEntries = storeEntries.filter((e) => !seenRef.current.has(e.birth));
      } catch { return; }
      const freshBirths = freshEntries.map((e) => e.birth);
      // Bounded seen-set (shownIds parity): the set otherwise retains every
      // toast birth ever seen for the host's lifetime. Prune oldest-first
      // (insertion order) past the cap, but only births that are neither
      // queued nor still in the store — evicting a live birth would let a
      // re-sync re-queue a toast that is already on screen / still listed.
      const pruneSeen = (extraLiveBirths: Iterable<string>) => {
        const liveBirths = new Set<string>(extraLiveBirths);
        try {
          for (const e of queuedRef.current) liveBirths.add(e.birth);
        } catch { /* queued births unreadable: store births still guard */ }
        for (const birth of storeBirths) liveBirths.add(birth);
        while (seenRef.current.size > 200) {
          let evicted = false;
          for (const birth of seenRef.current) {
            if (!liveBirths.has(birth)) { seenRef.current.delete(birth); evicted = true; break; }
          }
          if (!evicted) break;
        }
      };
      if (freshEntries.length === 0) { pruneSeen([]); return; }
      for (const birth of freshBirths) seenRef.current.add(birth);
      pruneSeen(freshBirths);
      setQueuedEntries((prev) => [...prev, ...freshEntries]);
    };
    // Subscribe FIRST, then sync: a reentrant push while the snapshot
    // reads are in flight (a getter that pushes) would otherwise be
    // missed by both the pre-subscribe sync and the later subscription.
    // Events arriving during the sync are deduped by seenRef, and the
    // second sync pass closes any remaining gap.
    let unsubscribe: (() => void) | undefined;
    try { unsubscribe = useFeedback.subscribe(sync); } catch { unsubscribe = undefined; }
    try { sync(useFeedback.getState()); } catch { /* safe accessor above already guards */ }
    try { sync(useFeedback.getState()); } catch { /* safe accessor above already guards */ }
    return unsubscribe;
  }, [floatingToasts]);
  return (
    <>
      {floatingToasts && (
        <div className="toast-stack" aria-live="polite">
          {queuedEntries.slice(0, MAX_VISIBLE_TOASTS).map((e) => (isValidToast(e.snap)
            ? <ToastItem key={e.birth} toast={e.snap} onDismiss={dismissAt} birthKey={e.birth} stackSignature={queuedEntries.slice(0, MAX_VISIBLE_TOASTS).map((q) => safeToastId(q.snap)).join(',')} />
            : null))}
        </div>
      )}
      <ConfirmDialog />
      <UntrustedApplicationPrompt />
    </>
  );
};

/** Cross-mount double-click guard for StatusBanner Close/Undo (the
 *  confirm/trust mirror, see makeDoubleClickGuard): a double-click's
 *  second landing hits the SUCCESSOR banner's button at the same spot
 *  and would dismiss/run it unseen — within the 600ms sliding window,
 *  ignore a second Close/Undo carrying double-click evidence. Shared
 *  by both buttons so a Close→Undo (or Undo→Close) landing is blocked
 *  too; the successor-mount clause in the component covers a landing
 *  whose first click never passed through this guard. */
const statusBannerActionGuarded = makeDoubleClickGuard();

/**
 * A quiet one-line status in the sidebar, above RAM and storage. Only the newest message
 * shows; it fades on its own (errors stay a little longer).
 */
export const StatusBanner: React.FC = () => {
  // Track readability explicitly: the EMPTY_TOASTS fallback sentinel is
  // indistinguishable from a legitimately empty list by shape alone, and
  // treating it as readable-empty pruned every locally-dismissed id
  // (resurrecting dismissed toasts when the getter recovered).
  const toastsReadFailedRef = useRef(false);
  const toastsRaw = useFeedback((s) => {
    try {
      const value = s.toasts;
      toastsReadFailedRef.current = false;
      return value;
    } catch {
      toastsReadFailedRef.current = true;
      return EMPTY_TOASTS;
    }
  });
  // Locally dismissed ids (identity fallback when the store dismiss is
  // missing/throws/no-ops): filtered out of every derived list below so a
  // banner the store refuses to drop still leaves, its timer re-arms
  // against the successor instead of firing into the void forever.
  // Local dismissal is BIRTH-keyed (round-52): the set holds
  // id#birthSeq keys, so a store dismissing-by-id no-op leaves THIS
  // toast hidden while a NEW toast reusing the same numeric id (new
  // store object, new birth) still shows — an id-keyed set hid the
  // successor forever.
  const [locallyDismissedBirths, setLocallyDismissedBirths] = useState<ReadonlySet<string>>(new Set());
  // Snapshot+birth pairs from the RAW list (snapshots minted by
  // safeToasts carry no birth identity): one derivation drives both
  // the locally-filtered toast list and the birth-by-id map below.
  // Single walk (round-55): display entries, present births and walk
  // completeness all derive from THIS pass — the prune effect below
  // judges presence against the same births the render saw.
  const toastWalk = useMemo(
    () => safeToastWalkWithBirth(toastsRaw),
    [toastsRaw],
  );
  const toastEntriesWithBirth = toastWalk.entries;
  // Birth keys by toast id (round-51): the shown-set below keys by
  // id#birthSeq (store-object identity) so a foreign store reusing a shown
  // numeric id for a NEW toast still shows it, instead of reading it as an
  // already-shown predecessor; the bare-id fallback only covers a snap
  // whose raw entry vanished between derivations.
  const birthByToastId = useMemo(() => {
    const byId = new Map<number, string>();
    for (const e of toastEntriesWithBirth) byId.set(e.snap.id, e.birth);
    return byId;
  }, [toastEntriesWithBirth]);
  const birthKeyOfToast = (t: { id: number }): string => birthByToastId.get(t.id) ?? `${t.id}`;
  // SAME single walk (round-53): the display list derives from the
  // very snapshot+birth pairs above — a second safeToasts() walk
  // re-read the raw entries, so a per-read-varying getter could pair
  // a birth from one read with a different display snapshot from
  // the next. One walk drives births, filtering and display alike.
  const visibleToastEntries = useMemo(
    () => toastEntriesWithBirth.filter((e) => !locallyDismissedBirths.has(e.birth)),
    [toastEntriesWithBirth, locallyDismissedBirths],
  );
  const toasts = useMemo(
    () => visibleToastEntries.map((e) => e.snap),
    [visibleToastEntries],
  );
  // Prune locally-dismissed births once their toast leaves the store list:
  // the set is only the local fallback for a store that refused to drop
  // the toast, so a birth no longer present needs no record — keeping it
  // would grow the set for the host's whole session. Runs on toasts
  // changes only, and only for a readable array (an unreadable/non-array
  // list proves nothing about presence, so prune nothing then).
  useEffect(() => {
    // Skip when the list is the unreadable fallback sentinel (getter
    // threw): an empty present-set would prune every dismissed id.
    if (toastsReadFailedRef.current || toastsRaw === EMPTY_TOASTS) return;
    // Array.isArray itself throws on a revoked proxy: unreadable
    // means skip the prune (presence unprovable), never escape the
    // effect and unmount the banner/root.
    let isArray = false;
    try { isArray = Array.isArray(toastsRaw); } catch { return; }
    if (!isArray) return;
    // Completeness gate (round-52 birth parity): a throwing iterator
    // (foreign array/proxy whose next() throws mid-walk) must skip the
    // prune entirely — unguarded, it escaped the effect and unmounted
    // the banner/root, and a partially-walked present-set would prune
    // births still in the list. Past the iteration cap the walk is
    // likewise incomplete, so skip. Only a FULL walk licenses pruning.
    // Present births from the SAME single walk as the render
    // derivation (round-55): captured in that one pass (no dedupe — a
    // duplicate-id successor's birth counts as present too), instead
    // of pruning against a second derivation whose reads could pair
    // different births.
    // Single walk (round-55): present births + completeness come from
    // the render derivation's one pass (toastWalk), not a second walk
    // here whose per-read-varying getters could mint different births
    // than the render walk minted for the dismissal.
    if (!toastWalk.complete) return;
    const presentBirths = toastWalk.presentBirths;
    setLocallyDismissedBirths((prev) => {
      if (prev.size === 0) return prev;
      let pruned = false;
      const next = new Set<string>();
      for (const birth of prev) {
        if (presentBirths.has(birth)) next.add(birth);
        else pruned = true;
      }
      return pruned ? next : prev;
    });
  }, [toastWalk]);
  const latest = toasts[toasts.length - 1];
  // A non-array `toasts` slot (foreign seeded state) is UNREADABLE, not a
  // readable empty list: safeToasts derives [] from it either way, so
  // without this the selection/empty-slot effects below treated it as
  // genuinely empty and cleared shownId/shownIds/focus records that the
  // prune effect (correctly) refuses to touch for an unreadable list.
  const toastsUnreadable = ((): boolean => {
    try {
      return toastsReadFailedRef.current || toastsRaw === EMPTY_TOASTS || !Array.isArray(toastsRaw);
    } catch { return true; }
  })();
  // Whether focus was inside the banner when it last had focus, shared across
  // a supersession remount: the keyed inner div unmounts the focused
  // Undo/Close (focus drops to <body>), so the successor banner must refocus
  // its own Undo/Close. Tracked on focusin/pointerdown only — neither a
  // remount's focus drop to <body> nor its blur clears it, while a real
  // focus/pointer move elsewhere does. It IS cleared on user dismiss /
  // successful undo (below, via dismiss) and expires when the slot empties,
  // so a later unrelated toast never steals focus through a stale record.
  const bannerFocusHeldRef = useRef(false);
  // Which banner generation the held-focus record belongs to: a STALE
  // successful Undo dismissing its old id must not clear the record when a
  // successor banner has since taken focus during the flight (its focusin
  // re-tags the record to the successor) — clearing it unconditionally left
  // the NEXT supersession with no refocus and focus stranded on <body>.
  const bannerFocusHeldForRef = useRef<string | null>(null);
  // Live mirror of the shown banner's BIRTH (round-55): dismiss and the
  // focusin tagger read the birth through this ref — the very birth
  // the display derivation minted — instead of re-deriving a birth by
  // rescanning the store (a per-read-varying entry could mint a
  // different birth on the rescan than the one on screen).
  const shownBirthRef = useRef<string | null>(null);
  const shownIdRef = useRef<number | null>(null);
  // Safe-call wrapper: read `dismiss` fresh through guarded getState(); a
  // foreign/non-function dismiss (or one that throws) must never escape
  // into timer/click handlers.
  // Returns whether the banner is actually GONE afterwards (store removed
  // it, or the local identity fallback dismissed it): Undo success only
  // clears its in-flight latch then, so a banner that somehow remains
  // stays disabled against a double-run instead of re-enabling Undo.
  const dismiss = useCallback((id: number, birthHint?: string | null): boolean => {
    // Shown-birth-first (round-55): the banner's own birth — the
    // caller's shownBirth hint, else the live shownBirthRef for the
    // currently shown id — is the dismissal identity. No re-derive
    // scan and NO bare-id fallback: a bare `${id}` never matches the
    // derived list's id#birth filter, so recording it only pretended
    // the banner was gone while it stayed on screen.
    let dismissBirth: string | null = birthHint ?? (shownIdRef.current === id ? shownBirthRef.current : null);
    let dismissBirthCaptured = dismissBirth !== null;
    // Only clear the held-focus record if it is still held for THIS
    // banner birth (round-55): the record is birth-tagged, so a stale
    // dismiss for a predecessor sharing the numeric id must not clear
    // a successor's record (and vice versa below when the birth is
    // captured during the scan).
    const clearHeldFocusFor = (birth: string | null): void => {
      if (birth !== null && bannerFocusHeldForRef.current === birth) {
        bannerFocusHeldRef.current = false;
        bannerFocusHeldForRef.current = null;
      }
    };
    clearHeldFocusFor(dismissBirth);
    try {
      const fresh = safeFeedbackState()?.dismiss;
      if (typeof fresh === 'function') fresh(id);
    } catch { /* dismiss guarded: fall through to the local fallback */ }
    let gone = false;
    try {
      // Unknown state (getState threw → null, a non-array list, a throwing
      // iterator, or ANY unreadable/invalid entry) is NOT gone: the old
      // `safeToasts(...)` verify read those as an empty list, reported
      // gone=true, skipped the local-dismissal fallback below, and cleared
      // the Undo latch while the banner might still be on screen. Only a
      // fully readable list with no trace of this id proves it left.
      const state = safeFeedbackState();
      const raw = state ? state.toasts : undefined;
      if (Array.isArray(raw)) {
        gone = true;
        let examined = 0;
        for (const entry of raw) {
          // Past the iteration cap the list is unreadable-in-full: the
          // id may still lurk beyond it, so gone cannot be proven.
          examined += 1;
          if (examined > MAX_FOREIGN_LIST_ITEMS) { gone = false; break; }
          // Single snapshot: id AND validity come from the SAME read, so a
          // per-read-varying entry cannot falsely read as gone (skipping
          // the local dismissal while its timer/undo latch already ran).
          // Scan ALL entries (round-53): an invalid entry (or the match
          // itself) must not break the walk before the matching entry's
          // birth is captured — a later entry may carry it, and the
          // bare `${id}` fallback would never match the derived list's
          // id#birth filter, resurrecting the banner. Invalid + match
          // both prove only "not gone"; the walk continues for the birth.
          const snap = snapshotToast(entry);
          if (!snap) { gone = false; continue; }
          if (snap.id === id) {
            gone = false;
            // DISPLAYED (first-wins) birth (round-54): the first
            // matching entry in walk order is the displayed banner's
            // incarnation — a later duplicate reusing this id (a
            // successor appended while the banner was up) must not
            // overwrite the captured birth, or the local fallback
            // would dismiss the successor and resurrect this banner.
            if (!dismissBirthCaptured) {
              const birth = toastBirthKeyForEntry(entry, snap.id);
              if (birth !== null) { dismissBirth = birth; dismissBirthCaptured = true; clearHeldFocusFor(birth); }
            }
          }
        }
      }
    } catch { gone = false; }
    if (!gone && dismissBirth !== null) {
      // Local fallback dismissal (birth-keyed, round-52): record THIS
      // toast's birth so the derived list drops it even when the store
      // dismiss never fires — without hiding a successor that reuses
      // the same numeric id under a new birth. No birth captured (no
      // shown birth, no readable matching entry): the local fallback
      // cannot identify the incarnation, so gone honestly stays false
      // (the banner remains, Undo stays latched) instead of recording
      // a bare id that never matches the derived filter (round-55).
      const localBirth: string = dismissBirth;
      try {
        setLocallyDismissedBirths((prev) => {
          if (prev.has(localBirth)) return prev;
          const next = new Set(prev);
          next.add(localBirth);
          return next;
        });
        gone = true;
      } catch { gone = false; }
    }
    return gone;
  }, []);
  // Undoing is keyed by the shown banner's BIRTH (round-54): a single
  // boolean reset on shownId change (or a stale catch from the previous
  // toast) must not clear the new toast's state, and a successor banner
  // reusing the same numeric id must not read as still-undoing (or stay
  // Close-blocked) from its predecessor's flight.
  const [undoingId, setUndoingId] = useState<string | null>(null);
  // Live mirror of the Undo-flight latch for the document wheel listener
  // below (registered once, so it cannot read the state closure): the
  // wheel-away record only counts while an Undo flight is active
  // (ToastItem parity — its away listeners install only under `undoing`).
  const undoingIdRef = useRef<string | null>(null);
  useEffect(() => { undoingIdRef.current = undoingId; }, [undoingId]);
  // Synchronous action-busy ref (round-53, ToastItem undoingRef
  // parity): keyed by the shown banner's BIRTH. Set synchronously by
  // the first Undo/Close activation, so a same-tick second landing
  // (before the undoing/disabled state renders) is refused instead
  // of double-running Undo or dismissing twice. A successor banner
  // (new birth) is never blocked by its predecessor's latch.
  const bannerActionBusyRef = useRef<string | null>(null);
  // Hover and focus pause independently: one shared flag let a mouse-leave
  // unpause dismissal while keyboard focus was still inside (and vice versa).
  const hoverPausedRef = useRef(false);
  const focusPausedRef = useRef(false);
  const bannerUndoRef = useRef<HTMLButtonElement>(null);
  const bannerElRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const slot = () => document.querySelector('.status-banner-slot');
    const onFocusIn = (event: FocusEvent) => {
      const inside = !!(event.target instanceof Node && slot()?.contains(event.target));
      bannerFocusHeldRef.current = inside;
      // Tag the record with the banner generation that now holds focus, so
      // a stale dismiss for an older id cannot clear a successor's record.
      bannerFocusHeldForRef.current = inside ? shownBirthRef.current : null;
    };
    const onPointerDown = (event: Event) => {
      if (!(event.target instanceof Node && slot()?.contains(event.target))) {
        bannerFocusHeldRef.current = false;
        bannerFocusHeldForRef.current = null;
      }
    };
    // Wheel-away (ToastItem parity): scrolling away during an Undo flight
    // (focus stranded on <body> by the disable, a wheel move fires no
    // focusin/pointerdown outside) must cancel the failure refocus below.
    // Gated to an ACTIVE Undo flight (ToastItem installs its away
    // listeners only while undoing): outside a flight, a wheel scroll
    // elsewhere on the page must not clear the held-focus record — that
    // record is what lets a superseding banner reclaim focus, and a
    // stray scroll during ordinary reading would strand it on <body>.
    const onWheel = (event: Event) => {
      if (undoingIdRef.current === null) return;
      if (!(event.target instanceof Node && slot()?.contains(event.target))) {
        bannerFocusHeldRef.current = false;
        bannerFocusHeldForRef.current = null;
      }
    };
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('wheel', onWheel, true);
    return () => {
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('wheel', onWheel, true);
    };
  }, []);
  // Last known pointer position (window-level, so a cursor already resting
  // over the banner slot when a replacement mounts is still known) plus
  // whether pointer enter/leave last said it was inside the banner.
  const lastPointerRef = useRef<{ x: number; y: number } | null>(null);
  const pointerInsideBannerRef = useRef(false);
  useEffect(() => {
    const track = (event: MouseEvent) => {
      lastPointerRef.current = { x: event.clientX, y: event.clientY };
      // Re-sample on move (see the pointermove effect below for the
      // PointerEvent twin): a layout-shifted banner must not keep a
      // stale hover record alive through every grace re-arm.
      const el = bannerElRef.current;
      if (el) {
        const hover = pointerInsideElement(el, lastPointerRef.current, pointerInsideBannerRef.current);
        pointerInsideBannerRef.current = hover;
        hoverPausedRef.current = hover;
      }
    };
    window.addEventListener('mousemove', track, { passive: true });
    return () => window.removeEventListener('mousemove', track);
  }, []);
  // Each plain toast is shown here at most once, tracked by a shown-id SET
  // (not a high-water mark): an id already shown may not become the banner
  // again, and a superseded plain predecessor must not resurrect with a
  // fresh timer when its successor is dismissed. A retained Undo toast is
  // the exception: its action is still available in the store, so when the
  // successors above it are gone the newest retained Undo resurfaces — even
  // if a superseded plain toast (invisible here, so nothing dismisses it)
  // still sits above it in the store list.
  const shownIdsRef = useRef<Set<string>>(new Set(toasts.filter((t) => !t.undo).map((t) => birthKeyOfToast(t))));
  const [shownId, setShownId] = useState<number | null>(latest?.id ?? null);
  // Shown banner keyed by BIRTH (round-53): a successor reusing the
  // numeric id gets a new birth, so the shown derivation, the DOM
  // key and the dismiss-timer effect (below) all turn over with it
  // instead of reusing the predecessor's id-keyed timer/node.
  const [shownBirth, setShownBirth] = useState<string | null>(() => (latest ? birthKeyOfToast(latest) : null));
  // Set while renders are unreadable (throwing getter → EMPTY fallback):
  // the selection effect below keeps `shownId` through those renders
  // instead of clearing it, and the first readable render after them is a
  // RECOVERY, where a plain latest is reselected (see the fallback below).
  const bannerUnreadableRef = useRef(false);
  useEffect(() => {
    // Unreadable list: keep shownId. Clearing it here (latest missing on
    // the EMPTY fallback) lost the selection, and on recovery the
    // already-shown plain latest fell into the undo-only fallback below —
    // setShownId(null) — so the banner never reselected it and no timer
    // ever re-armed.
    if (toastsUnreadable) {
      bannerUnreadableRef.current = true;
      return;
    }
    const recovering = bannerUnreadableRef.current;
    bannerUnreadableRef.current = false;
    if (!latest) { setShownId(null); setShownBirth(null); return; }
    // Was this latest already shown BEFORE this list arrived? Captured
    // BEFORE the batch marking below: a batch (or a pre-present list) of
    // plain toasts must ALL be marked shown when first rendered — not
    // only the latest — or a predecessor that was never the banner still
    // resurrects with a fresh STATUS_MS timer when its successor is
    // dismissed. A genuinely new latest (not previously marked) shows.
    const wasShown = shownIdsRef.current.has(birthKeyOfToast(latest));
    for (const t of toasts) if (!t.undo) shownIdsRef.current.add(birthKeyOfToast(t));
    // Bounded: ids are monotonic in the real store, so this set otherwise
    // grows forever. Prune oldest-first (insertion order) past the cap —
    // the store only ever holds a handful of toasts, so ~200 retained
    // predecessors is far more than any live list can resurrect.
    // Prune only ids NOT in the live toasts first: evicting a still-live
    // predecessor would let it resurrect with a fresh timer once its
    // successors are removed. Capacity fallback must never evict a live id.
    const liveShownIds = new Set(toasts.map((t) => birthKeyOfToast(t)));
    while (shownIdsRef.current.size > 200) {
      let evicted = false;
      for (const id of shownIdsRef.current) {
        if (!liveShownIds.has(id)) { shownIdsRef.current.delete(id); evicted = true; break; }
      }
      if (!evicted) break;
    }
    if (!wasShown) {
      setShownId(latest.id);
      setShownBirth(birthKeyOfToast(latest));
    } else if (shownBirth === null || !visibleToastEntries.some((e) => e.birth === shownBirth)) {
      // Reselection judged by BIRTH (round-55): a successor reusing the
      // shown numeric id read as "still shown" under the old id check,
      // stranding the predecessor's selection (and its timer) on the
      // successor's incarnation.
      const undo = [...toasts].reverse().find((t) => t.undo);
      // On RECOVERY from an unreadable stretch the latest plain toast is
      // reselected (it is the toast that was on screen when the getter
      // failed, not a superseded predecessor resurrecting): without this
      // the undo-only fallback left shownId null and no timer re-armed.
      // Outside recovery the undo-only fallback stands (a dismissed
      // successor's plain predecessor must not resurrect).
      const nextShown = undo ?? (recovering ? latest : null);
      setShownId(nextShown ? nextShown.id : null);
      setShownBirth(nextShown ? birthKeyOfToast(nextShown) : null);
    }
  }, [toasts, latest, shownId, shownBirth, visibleToastEntries]);
  const shownEntry = shownBirth !== null ? (visibleToastEntries.find((e) => e.birth === shownBirth) ?? null) : null;
  const shown = shownEntry?.snap ?? null;
  shownIdRef.current = shownId;
  shownBirthRef.current = shownBirth;
  // Successor-mount stamp for the Close/Undo double-click guard below:
  // when the shown banner REPLACES a previous one, a detail>=2 click
  // landing within the guard window after that mount is the second
  // landing of the physical double-click that dismissed/ran the
  // predecessor, even if that first click never reached the guard
  // (e.g. the predecessor left by timer). The initial mount is not a
  // successor; a transient null (successor selection in flight) does
  // not clear the last-present id, so the replacement still stamps.
  const bannerPrevShownIdRef = useRef<string | null>(null);
  const bannerSuccessorMountedAtRef = useRef(0);
  useEffect(() => {
    const curBirth = shown ? (shownBirth ?? `${shown.id}`) : null;
    if (curBirth === null) return;
    if (bannerPrevShownIdRef.current !== null && bannerPrevShownIdRef.current !== curBirth) {
      bannerSuccessorMountedAtRef.current = Date.now();
    }
    bannerPrevShownIdRef.current = curBirth;
  }, [shownBirth, shown?.id]);
  const bannerActionBlocked = (detail = 0): boolean => {
    if (statusBannerActionGuarded(detail)) return true;
    return detail >= 2 && Date.now() - bannerSuccessorMountedAtRef.current < 600;
  };
  const undoing = shown !== null && undoingId === (shownBirth ?? `${shown.id}`);
  // Expire the shared focus-held record when the slot is empty (no toasts
  // at all): the next toast is a fresh episode, not a supersession, and
  // must not inherit focus through the stale record. A transient shown=null
  // with toasts still present (successor selection in flight) keeps it.
  useEffect(() => {
    // Unreadable list (EMPTY fallback after a throwing getter) is NOT an
    // empty slot: clearing shownIds / the focus-held record there would
    // resurrect dismissed predecessors and strand successor refocus when
    // the getter recovers. Skip the clear until the list reads empty for
    // real.
    if (toastsUnreadable) return;
    if (toasts.length === 0) {
      bannerFocusHeldRef.current = false;
      bannerFocusHeldForRef.current = null;
      // Slot empty: no predecessor can resurrect, so the shown-id record
      // resets instead of growing across every toast ever shown.
      shownIdsRef.current.clear();
    }
  }, [toasts.length, toastsRaw]);
  // A new banner message gets fresh pause state — but recomputed, not
  // blanket-reset: under a stationary cursor the replacement banner mounts
  // beneath the pointer without any mouseenter, and clearing hover would
  // let the timer dismiss a banner the pointer is still over. Recompute
  // from the last pointer position (elementFromPoint / bounds) and the
  // enter/leave record, and likewise for focus actually inside the new
  // banner, instead of losing a still-valid pause.
  // Hover re-sample shared by the shown-effect and the banner's
  // animationend handler: validates the enter/leave record against the
  // last pointer position instead of trusting it (a prior banner's
  // mouseleave may never have fired, leaving a stale "inside" for a
  // banner the pointer is not over). pointerInsideElement decides via
  // elementFromPoint first, and only null/html/body/ancestor hits fall
  // through to the all-edges bounds check (rounded corners included),
  // so a corner/ancestor hit cannot leave a stale "inside" stuck true.
  const resampleBannerHover = useCallback(() => {
    const el = bannerElRef.current;
    if (!el || !(lastPointerRef.current ?? lastKnownPointer)) return;
    const hover = pointerInsideElement(el, lastPointerRef.current ?? lastKnownPointer, pointerInsideBannerRef.current);
    pointerInsideBannerRef.current = hover;
    hoverPausedRef.current = hover;
  }, []);
  // Pointer moves re-sample hover against the live point (ToastItem
  // parity): the mousemove tracker above only records position, so a
  // banner that layout-shifted out from under a stale hover record kept
  // grace-rearming forever on every timer fire even as the pointer moved
  // on — the enter/leave pair alone never re-judges a shifted element.
  useEffect(() => {
    const onPointerMove = (event: PointerEvent) => {
      lastPointerRef.current = { x: event.clientX, y: event.clientY };
      resampleBannerHover();
    };
    document.addEventListener('pointermove', onPointerMove, { passive: true });
    return () => document.removeEventListener('pointermove', onPointerMove);
  }, [resampleBannerHover]);
  useEffect(() => {
    const el = bannerElRef.current;
    let hover = pointerInsideBannerRef.current;
    if (el && (lastPointerRef.current ?? lastKnownPointer)) {
      hover = pointerInsideElement(el, lastPointerRef.current ?? lastKnownPointer, hover);
      pointerInsideBannerRef.current = hover;
    }
    hoverPausedRef.current = hover;
    // The entrance animation (status-in, 140ms) still has the banner
    // shifted at mount, so a stationary cursor over its settled spot
    // misses the first sample above: re-sample once it has settled
    // (ToastItem parity). The element's animationend handler does the
    // same when the animation actually runs.
    const settleTimer = window.setTimeout(resampleBannerHover, 140);
    focusPausedRef.current = !!(el && document.activeElement && el.contains(document.activeElement));
    // Supersession remount: if the predecessor held focus (shared ref above),
    // its Undo/Close unmounted and focus fell to <body> — hand focus to the
    // successor's Undo (or Close), only from that stranded <body> state.
    if (bannerFocusHeldRef.current) {
      if (el && document.activeElement === document.body) {
        const successor = el.querySelector<HTMLButtonElement>('.status-banner-undo:not(:disabled)')
          ?? el.querySelector<HTMLButtonElement>('.status-banner-close:not(:disabled)');
        successor?.focus();
        focusPausedRef.current = !!successor;
      }
      // No `!el` clear here: shown=null is often transient (predecessor
      // dismissed, successor not yet selected by the effect above), and
      // clearing the held-focus record there would strand the successor's
      // refocus. The record ends on a real focus/pointer move outside
      // (listeners above), on dismiss/undo (the dismiss wrapper), or when
      // the slot empties entirely (effect below).
    }
    return () => window.clearTimeout(settleTimer);
  }, [shownBirth, shown?.id, resampleBannerHover]);
  // Primitive deps (ToastItem parity): depending on the whole `shown`
  // object re-armed the FULL dismiss duration on every store churn that
  // recreated the object, so a busy store could keep a banner alive (or
  // postpone it) indefinitely. id/tone/undo primitives re-arm only for a
  // genuinely new banner (or a real tone/undo change).
  const shownBannerId = shown?.id;
  const shownBannerBirth = shown ? shownBirth : null;
  const shownBannerTone = shown?.tone;
  const shownBannerUndo = shown?.undo;
  useEffect(() => {
    // Pause dismissal while an Undo is in flight (see ToastItem), while hovered,
    // or while keyboard focus is inside the banner (focus sits on Undo/Dismiss).
    if (shownBannerId === undefined || shownBannerId === null || undoing) return;
    const shownIdNow = shownBannerId;
    const duration = shownBannerTone === 'error' ? TOAST_ERROR_MS : shownBannerUndo ? TOAST_MS : STATUS_MS;
    let timer: number;
    const arm = (delay: number = duration) => {
      timer = window.setTimeout(() => {
        // Hovered/focused at fire time: re-check after a short grace, not
        // another full duration (a just-unhovered banner would otherwise
        // linger a whole TOAST_MS past the pointer leaving).
        if (hoverPausedRef.current || focusPausedRef.current) arm(TOAST_REARM_GRACE_MS); else dismiss(shownIdNow, shownBannerBirth);
      }, delay);
    };
    arm();
    return () => window.clearTimeout(timer);
    // Birth in the deps (round-53): a successor reusing the numeric
    // id/tone/undo shape re-arms a FULL fresh timer instead of
    // inheriting the predecessor's already-burning one.
  }, [shownBannerBirth, shownBannerId, shownBannerTone, shownBannerUndo, dismiss, undoing]);
  return (
    <div className="status-banner-slot" aria-live="polite">
      {shown && (
        <div key={shownBirth ?? shown.id} ref={bannerElRef} className={`status-banner status-${shown.tone}`} role={shown.tone === 'error' ? 'alert' : 'status'}
          title={shown.message}
          onMouseMove={(event) => { lastPointerRef.current = { x: event.clientX, y: event.clientY }; resampleBannerHover(); }}
          onAnimationEnd={(event) => {
            // Entrance (status-in) settled: re-sample hover for a
            // stationary cursor the mount-time sample missed (140ms
            // timer in the shown-effect covers the no-animation case).
            if (event.animationName && !event.animationName.includes('status-in')) return;
            if (event.target !== event.currentTarget) return;
            resampleBannerHover();
          }}
          onMouseEnter={() => { hoverPausedRef.current = true; pointerInsideBannerRef.current = true; }}
          onMouseLeave={() => { hoverPausedRef.current = false; pointerInsideBannerRef.current = false; }}
          onFocusCapture={() => { focusPausedRef.current = true; }}
          onBlurCapture={(event) => {
            // relatedTarget can be a non-Node (Window) or null: guard before contains.
            if (!(event.relatedTarget instanceof Node) || !event.currentTarget.contains(event.relatedTarget)) focusPausedRef.current = false;
          }}>
          <span className="status-banner-text">{shown.message}</span>
          {shown.undo && (
            <button type="button" ref={bannerUndoRef} className="status-banner-undo" disabled={undoing} aria-busy={undoing}
              onClick={async (e) => {
                // Await first; dismiss only on success so a failed undo stays retryable.
                // Keyed by this toast's id: a stale catch (shown changed meanwhile)
                // must not clear the new toast's undoing state.
                const myBirthKey = shownBirth;
                // Synchronous busy refs (round-53): undoingIdRef is set
                // synchronously below (the `undoing` state closure lags
                // a same-tick second click), and bannerActionBusyRef
                // (birth-keyed) blocks a Close→Undo same-tick landing.
                if (typeof shown.undo !== 'function' || undoing || undoingIdRef.current === myBirthKey
                  || bannerActionBusyRef.current === myBirthKey) return;
                // Successor double-click guard (see bannerActionBlocked):
                // a detail>=2 second landing on this Undo within the
                // window would run THIS banner's undo unseen.
                if (bannerActionBlocked(e.detail)) return;
                const myId = shown.id;
                const hadFocus = document.activeElement === bannerUndoRef.current;
                undoingIdRef.current = myBirthKey;
                bannerActionBusyRef.current = myBirthKey;
                setUndoingId(myBirthKey);
                try {
                  await shown.undo();
                  // Clear the undoing latch ONLY when the banner actually
                  // dismissed: clearing it while the (still failing to
                  // dismiss) banner remains would re-enable Undo for a
                  // double-run of an already-applied undo.
                  if (dismiss(myId, myBirthKey)) { if (undoingIdRef.current === myBirthKey) undoingIdRef.current = null; if (bannerActionBusyRef.current === myBirthKey) bannerActionBusyRef.current = null; setUndoingId((cur) => (cur === myBirthKey ? null : cur)); }
                }
                catch (err) {
                  if (undoingIdRef.current === myBirthKey) undoingIdRef.current = null;
                  if (bannerActionBusyRef.current === myBirthKey) bannerActionBusyRef.current = null;
                  setUndoingId((cur) => (cur === myBirthKey ? null : cur));
                  safeToastError(err, 'Undo failed');
                  // Re-enabling Undo must hand its dropped focus back, so the
                  // failure stays keyboard-retryable in place. The failure
                  // toast supersedes this banner (newest toast wins), which
                  // unmounts this Undo button — refocusing the stale ref
                  // would no-op, so query the successor banner stably for
                  // its Undo (or Close) and focus that instead.
                  if (hadFocus) requestAnimationFrame(() => {
                    // Shared-ref check: recapture only while the banner still
                    // holds the focus record (a move away during the flight
                    // clears it via the focusin/pointer listeners above).
                    if (!bannerFocusHeldRef.current) return;
                    if (document.activeElement !== document.body) return;
                    const mine = bannerUndoRef.current?.isConnected ? bannerUndoRef.current : null;
                    const slot = document.querySelector('.status-banner-slot');
                    const successor = slot?.querySelector<HTMLButtonElement>('.status-banner-undo:not(:disabled)')
                      ?? slot?.querySelector<HTMLButtonElement>('.status-banner-close:not(:disabled)');
                    (mine ?? successor)?.focus();
                  });
                }
              }}>
              {undoing ? 'Undoing…' : 'Undo'}
            </button>
          )}
          <button type="button" className="status-banner-close" aria-label="Dismiss message" disabled={undoing} onClick={(e) => {
            const myBirthKey = shownBirth;
            // Synchronous busy refs (round-53): an Undo flight in
            // progress (undoingIdRef set synchronously at its entry,
            // before state renders) or a first Close landing this
            // tick blocks a second dismissal of this same banner.
            if (undoingIdRef.current === myBirthKey || bannerActionBusyRef.current === myBirthKey) return;
            if (bannerActionBlocked(e.detail)) return;
            bannerActionBusyRef.current = myBirthKey;
            if (!dismiss(shown.id, myBirthKey) && bannerActionBusyRef.current === myBirthKey) bannerActionBusyRef.current = null;
          }}><X size={12} /></button>
        </div>
      )}
    </div>
  );
};

/** Plain confirmations ("Saved") leave quickly. */
const STATUS_MS = 2500;
