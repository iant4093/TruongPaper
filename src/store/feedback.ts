// src/store/feedback.ts
// One place for "something happened" feedback: toasts (bottom center, auto-dismiss, optional
// Undo) and a promise-based confirm dialog for destructive actions.
import { create } from 'zustand';

export type ToastTone = 'info' | 'success' | 'error';

export interface Toast {
  id: number;
  message: string;
  tone: ToastTone;
  /** Shows an Undo button; the toast closes once it is pressed. */
  undo?: () => void | Promise<void>;
}

export interface ConfirmRequest {
  id: number;
  title: string;
  message?: string;
  confirmLabel: string;
  resolve: (ok: boolean) => void;
}

/** How long a toast stays: errors get longer so they can be read. */
export const TOAST_MS = 4000;
export const TOAST_ERROR_MS = 8000;

interface FeedbackState {
  toasts: Toast[];
  confirm: ConfirmRequest | null;
  /** Questions waiting for the visible confirm, in arrival order (store state so an
   *  external `setState` reset cannot orphan them outside zustand). */
  confirmQueue: ConfirmRequest[];
  push: (toast: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone }) => number;
  dismiss: (id: number) => void;
  ask: (request: Omit<ConfirmRequest, 'id' | 'resolve'>) => Promise<boolean>;
  /** `id` is required: an answer aimed at a specific prompt must never resolve another. */
  answer: (ok: boolean, id: number) => void;
}

let nextId = 1;
const MAX_TOASTS = 3;
/** Hard bound so protecting Undo toasts can never grow the list without limit. */
const HARD_MAX_TOASTS = MAX_TOASTS * 3;

/** Confirm ids whose promise has already been settled by the store itself. */
const settledConfirmIds = new Set<number>();
/** Raw promise resolvers keyed by confirm id, captured at `ask()` creation. Settling
 *  goes ONLY through this map (never through `entry.resolve`), so a foreign mutation
 *  of a published/cloned entry cannot throw into — or hijack — the settle path.
 *  Entries are deleted as soon as their id settles. */
const rawResolversById = new Map<number, (ok: boolean) => void>();

/** Resilience guards: zustand applies state before notifying subscribers, so a throwing
 *  subscriber (or null/foreign entries seeded by an external `setState`, including
 *  entries whose getters throw) must never cascade into the store action that
 *  published it.
 *  RESIDUAL: a throwing EXTERNAL subscriber aborts the rest of that notification
 *  pass and the already-applied state cannot be un-applied — `safeSet` only keeps
 *  the throw from reaching our caller. Our own transitions are single-set where
 *  possible and every entry dereference below is individually guarded, so our
 *  actions and our own reset subscriber never throw. */
const safeSet = (fn: () => void): void => {
  try { fn(); } catch { /* state was already applied before notification */ }
};

/** A confirm/toast entry's id, or null for null/non-object entries and for entries
 *  whose `id` getter throws (skipped, never propagated). */
const safeEntryId = (entry: unknown): number | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const id = (entry as { id?: unknown }).id;
    return typeof id === 'number' && Number.isFinite(id) ? id : null;
  } catch { return null; }
};

/** The entry itself when it is a non-null object whose id is readable, else null. */
const safeEntry = <T extends object>(entry: unknown): T | null =>
  safeEntryId(entry) !== null ? (entry as T) : null;

/** Settled ids are recorded BEFORE any publication; the raw resolver is removed
 *  from the map first, then invoked guarded. Never touches `entry.resolve`. */
const settleConfirmById = (id: number | null, ok: boolean): boolean => {
  if (id === null || settledConfirmIds.has(id)) return false;
  settledConfirmIds.add(id);
  const raw = rawResolversById.get(id);
  rawResolversById.delete(id);
  if (!raw) return false;
  try { raw(ok); } catch { /* the raw promise resolver cannot throw in practice */ }
  return true;
};

/** Non-array toasts (external partial reset) read as an empty list. */
const safeToastsOf = (state: FeedbackState): Toast[] => {
  try { return Array.isArray(state.toasts) ? state.toasts : []; }
  catch { return []; }
};

/** A toast entry that survives filtering: non-null object with readable id/message/
 *  tone/undo. One whose getters throw is skipped entirely. */
const safeToast = (entry: unknown): Toast | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const toast = entry as Toast;
    if (typeof toast.id !== 'number' || !Number.isFinite(toast.id)) return null;
    void toast.message; void toast.tone; void toast.undo;
    return toast;
  } catch { return null; }
};

/** Live (non-null, unsettled, readable-id) queue entries; everything else is dropped. */
const liveQueueOf = (queue: unknown): ConfirmRequest[] => {
  const out: ConfirmRequest[] = [];
  let list: unknown[];
  try { list = Array.isArray(queue) ? queue : []; } catch { return out; }
  for (const entry of list) {
    try {
      const request = safeEntry<ConfirmRequest>(entry);
      if (!request) continue;
      const id = safeEntryId(request);
      if (id === null || settledConfirmIds.has(id)) continue;
      out.push(request);
    } catch { /* one throwing entry cannot abort the rest */ }
  }
  return out;
};

const safeQueueOf = (state: FeedbackState): unknown => {
  try { return state.confirmQueue; } catch { return []; }
};

const safeConfirmOf = (state: FeedbackState): ConfirmRequest | null => {
  try { return safeEntry<ConfirmRequest>(state.confirm); } catch { return null; }
};

const safeGetState = (): FeedbackState | null => {
  try { return useFeedback.getState(); } catch { return null; }
};

export const useFeedback = create<FeedbackState>((set, get) => ({
  toasts: [],
  confirm: null,
  confirmQueue: [],
  push: (toast) => {
    const id = nextId++;
    // Build the entry OUTSIDE the set: a throwing getter on the input (message/tone/
    // undo) aborts here and nothing is stored — the caller then gets no id (0)
    // instead of a phantom id for a toast that never landed.
    let entry: Toast;
    try {
      if (!toast || typeof toast !== 'object') return 0;
      entry = { ...toast, tone: toast.tone ?? 'info', id };
    } catch { return 0; }
    // Guarded: a throwing subscriber must not reject the push (state was applied
    // before notification). Foreign null/throwing entries already in the list are
    // filtered per entry so the eviction scan never dereferences one.
    safeSet(() => set((state) => {
      const existing: Toast[] = [];
      for (const candidate of safeToastsOf(state)) {
        const kept = safeToast(candidate);
        if (kept) existing.push(kept);
      }
      const toasts = [...existing, entry];
      // Evict the oldest plain toasts first, but never the toast just pushed: it is the
      // newest entry and evicting it would return a phantom id the caller cannot dismiss.
      // An Undo toast is skipped while any older plain toast is evictable; when every
      // older toast carries Undo the list may exceed MAX_TOASTS (the new toast stays),
      // up to a hard cap where the oldest toast overall is evicted, Undo or not.
      while (toasts.length > MAX_TOASTS) {
        const at = toasts.findIndex((t, i) => {
          if (i >= toasts.length - 1) return false;
          try { return !t.undo; } catch { return false; }
        });
        if (at === -1) break;
        toasts.splice(at, 1);
      }
      while (toasts.length > HARD_MAX_TOASTS) toasts.splice(0, 1);
      return { toasts };
    }));
    // The id is returned only when the entry actually landed in state.
    const landed = safeGetState();
    if (landed) {
      for (const candidate of safeToastsOf(landed)) {
        if (safeEntryId(candidate) === id) return id;
      }
    }
    return 0;
  },
  // Guarded + shape-tolerant like push: a non-array `toasts` (external partial
  // reset) is reset to `[]` instead of throwing on `.filter`, null/throwing
  // entries are skipped, and one throwing subscriber cannot break the rest.
  dismiss: (id) => {
    safeSet(() => set((state) => {
      let raw: unknown;
      try { raw = state.toasts; } catch { return { toasts: [] }; }
      if (!Array.isArray(raw)) return { toasts: [] };
      const toasts: Toast[] = [];
      for (const candidate of raw) {
        const kept = safeToast(candidate);
        if (kept && kept.id !== id) toasts.push(kept);
      }
      return { toasts };
    }));
  },
  ask: (request) => new Promise<boolean>((rawResolve) => {
    let id: number | null = null;
    try {
      // A null/non-object request can never be published: resolve false.
      if (!request || typeof request !== 'object') { rawResolve(false); return; }
      id = nextId++;
      const entryId = id;
      // The entry's `resolve` is only the published shape (external readers may
      // hold it); internal settling never calls it — it settles via the raw map,
      // so a foreign replacement of this function cannot hijack the promise.
      const entry: ConfirmRequest = {
        ...request,
        id: entryId,
        resolve: (ok) => { settleConfirmById(entryId, ok); },
      };
      rawResolversById.set(entryId, rawResolve);
      // Never replace the visible question: it resolves false today, and a click or Enter
      // aimed at it could land on the replacement. Queue behind it instead.
      // `confirmQueue`/`confirm` are guarded: an external partial reset may have
      // dropped them or seeded throwing getters. Settled questions (resolved by a
      // reset) are dropped here too: promoting a settled head would show a phantom
      // prompt whose answer can never settle its promise again.
      const state = get();
      const queue = liveQueueOf(safeQueueOf(state));
      // A visible confirm that has already settled is a phantom: queueing behind
      // it would strand this question (and the already-queued ones) behind a
      // prompt nobody can answer. Treat it as no visible confirm and promote the
      // oldest queued question instead.
      const visibleEntry = safeConfirmOf(state);
      const visibleId = safeEntryId(visibleEntry);
      const visible = visibleEntry && visibleId !== null && !settledConfirmIds.has(visibleId)
        ? visibleEntry : null;
      // Every publishing set is guarded: a throwing subscriber must not reject this
      // promise (the executor throwing would). Zustand applied the state before
      // notifying, so the dialog still shows and `answer` still resolves it.
      if (visible) safeSet(() => set({ confirmQueue: [...queue, entry] }));
      else if (queue.length > 0) {
        // A partial external reset cleared `confirm` but left the queue: promote the
        // oldest queued question rather than stranding it behind this new one.
        const [head, ...rest] = queue;
        safeSet(() => set({ confirm: head, confirmQueue: [...rest, entry] }));
      } else safeSet(() => set({ confirm: entry, confirmQueue: queue }));
    } catch {
      // Throwing getters on the request, a throwing `get()`, etc.: the executor
      // must never reject this promise — settle it false and clean the map up.
      if (id !== null) rawResolversById.delete(id);
      try { rawResolve(false); } catch { /* ignore */ }
    }
  }),
  answer: (ok, id) => {
    try {
      const state = safeGetState();
      if (!state) return;
      const current = safeConfirmOf(state);
      const currentId = safeEntryId(current);
      if (!current || currentId === null || id !== currentId) return;
      // Compute the promotion BEFORE settling/publishing, then settle via the raw
      // map FIRST (before the single publishing set): a subscriber throwing during
      // `set`, a null queue entry, or a throwing foreign `resolve` must not hang
      // the caller — promise callbacks still run after this synchronous block, so
      // the reset-detection subscription below (which sees the id already settled)
      // cannot resolve this one `false` first. Settled heads a reset left queued
      // are dropped by `liveQueueOf`, never promoted.
      const queue = liveQueueOf(safeQueueOf(state));
      settleConfirmById(currentId, ok);
      safeSet(() => set({ confirm: queue[0] ?? null, confirmQueue: queue.slice(1) }));
    } catch { /* an answer never throws to its caller (click / Enter / Escape) */ }
  },
}));

// An external `setState` reset (tests, a future reset action) can drop the visible or
// queued confirm without going through `answer`; resolve any such orphan `false`
// instead of leaving its promise pending forever — via the raw map only, per entry,
// so one foreign/throwing entry cannot abort orphan settling for the rest (nor the
// promotion/prune below). Requests still present in the new state, and ones `answer`
// already settled, are left alone.
useFeedback.subscribe((state, prev) => {
  try {
    const present = new Set<number>();
    const addPresent = (entry: unknown) => {
      const presentId = safeEntryId(entry);
      if (presentId !== null) present.add(presentId);
    };
    try { addPresent(state.confirm); } catch { /* unreadable visible entry: not present */ }
    let stateQueue: unknown[] = [];
    try { stateQueue = Array.isArray(state.confirmQueue) ? state.confirmQueue : []; } catch { stateQueue = []; }
    for (const queued of stateQueue) addPresent(queued);

    const prevConfirm = (() => { try { return safeEntry<ConfirmRequest>(prev.confirm); } catch { return null; } })();
    const prevConfirmId = safeEntryId(prevConfirm);
    let prevQueue: unknown[] = [];
    try { prevQueue = Array.isArray(prev.confirmQueue) ? prev.confirmQueue : []; } catch { prevQueue = []; }
    const stateConfirmMissing = (() => { try { return !safeEntry<ConfirmRequest>(state.confirm); } catch { return true; } })();
    // Capture the partial-reset shape BEFORE the orphan loop below settles the
    // dropped visible request (which would make this check see it as settled):
    // visible cleared, queue left behind, no promotion — see the branch below.
    const clearedWithoutPromotion = stateConfirmMissing && prevConfirmId !== null && !settledConfirmIds.has(prevConfirmId);
    // A cleared visible confirm that had ALREADY settled (its answer landed, but
    // the promotion was dropped by the same reset) is also a clear without
    // promotion — except its queued questions must be PROMOTED, not resolved
    // false: the visible answer already settled the head of the line.
    const clearedSettledWithoutPromotion = stateConfirmMissing && prevConfirmId !== null && settledConfirmIds.has(prevConfirmId);
    for (const request of [prevConfirm, ...prevQueue]) {
      try {
        const requestId = safeEntryId(request);
        if (requestId !== null && !settledConfirmIds.has(requestId) && !present.has(requestId)) {
          settleConfirmById(requestId, false);
        }
      } catch { /* per-entry isolation: keep settling the rest */ }
    }
    // A partial external reset (`confirm` cleared, queue left behind, no promotion):
    // the queued questions are now invisible with nothing to promote them, so resolve
    // them `false` instead of leaving their promises pending forever. A promotion
    // (new `confirm` present) or a genuine `answer` (visible id already settled, and
    // the next question promoted) must not trigger this.
    if (clearedSettledWithoutPromotion) {
      // Promote the oldest unsettled queued question (dropping any settled heads
      // a reset left queued) so the queue keeps moving instead of stranding
      // behind the cleared, already-settled visible confirm. The nested `set`
      // re-runs this subscription with `prev.confirm` already null, so this
      // cannot loop.
      const liveQueue = liveQueueOf(stateQueue);
      if (liveQueue.length > 0) {
        safeSet(() => useFeedback.setState({ confirm: liveQueue[0], confirmQueue: liveQueue.slice(1) }));
      } else if (liveQueue.length !== stateQueue.length) {
        safeSet(() => useFeedback.setState({ confirmQueue: liveQueue }));
      }
    }
    if (clearedWithoutPromotion) {
      for (const queued of stateQueue) {
        try {
          const queuedId = safeEntryId(queued);
          if (queuedId !== null) settleConfirmById(queuedId, false);
        } catch { /* per-entry isolation */ }
      }
      // Remove the just-settled questions from the queue instead of leaving resolved
      // entries behind for a later `ask`/`answer` promotion to resurrect as phantoms.
      // (The nested `set` re-runs this subscription with `prev.confirm` already null, so
      // `clearedWithoutPromotion` is false there and this cannot loop.)
      const remaining = liveQueueOf(stateQueue);
      if (remaining.length !== stateQueue.length) {
        safeSet(() => useFeedback.setState({ confirmQueue: remaining }));
      }
    }
    // Prune settled ids that are no longer visible or queued so the set stays bounded
    // by the questions actually in flight.
    for (const settledId of [...settledConfirmIds]) {
      if (!present.has(settledId)) settledConfirmIds.delete(settledId);
    }
  } catch { /* last resort: this subscription must never throw into a publisher */ }
});

const errorText = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** Thrown when the user declines a confirmation; callers' error toasts ignore it. */
export class CancelledError extends Error {
  constructor() {
    super('Cancelled');
    this.name = 'CancelledError';
  }
}

/** Imperative helpers usable from event handlers and store actions. */
export const toast = {
  info: (message: string, undo?: Toast['undo']) => useFeedback.getState().push({ message, tone: 'info', undo }),
  success: (message: string, undo?: Toast['undo']) => useFeedback.getState().push({ message, tone: 'success', undo }),
  error: (err: unknown, prefix?: string) =>
    err instanceof CancelledError
      ? undefined
      : useFeedback.getState().push({ message: prefix ? `${prefix}: ${errorText(err)}` : errorText(err), tone: 'error' }),
};

/** Ask before a destructive action. Resolves false when the user cancels. */
export const confirmAction = (title: string, confirmLabel: string, message?: string) =>
  useFeedback.getState().ask({ title, confirmLabel, message });
