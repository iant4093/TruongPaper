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
/** Raw promise resolvers, kept off the request so `answer` can settle after publishing
 *  the next queued confirm without a reset subscription resolving it `false` first. */
const rawConfirmResolvers = new WeakMap<ConfirmRequest, (ok: boolean) => void>();

export const useFeedback = create<FeedbackState>((set, get) => ({
  toasts: [],
  confirm: null,
  confirmQueue: [],
  push: (toast) => {
    const id = nextId++;
    set((state) => {
      const toasts = [...(state.toasts ?? []), { ...toast, tone: toast.tone ?? 'info', id }];
      // Evict the oldest plain toasts first, but never the toast just pushed: it is the
      // newest entry and evicting it would return a phantom id the caller cannot dismiss.
      // An Undo toast is skipped while any older plain toast is evictable; when every
      // older toast carries Undo the list may exceed MAX_TOASTS (the new toast stays),
      // up to a hard cap where the oldest toast overall is evicted, Undo or not.
      while (toasts.length > MAX_TOASTS) {
        const at = toasts.findIndex((t, i) => i < toasts.length - 1 && !t.undo);
        if (at === -1) break;
        toasts.splice(at, 1);
      }
      while (toasts.length > HARD_MAX_TOASTS) toasts.splice(0, 1);
      return { toasts };
    });
    return id;
  },
  dismiss: (id) => set((state) => ({ toasts: (state.toasts ?? []).filter((t) => t.id !== id) })),
  ask: (request) => new Promise<boolean>((rawResolve) => {
    const id = nextId++;
    const entry: ConfirmRequest = {
      ...request,
      id,
      resolve: (ok) => {
        if (settledConfirmIds.has(id)) return;
        settledConfirmIds.add(id);
        rawResolve(ok);
      },
    };
    rawConfirmResolvers.set(entry, rawResolve);
    // Never replace the visible question: it resolves false today, and a click or Enter
    // aimed at it could land on the replacement. Queue behind it instead.
    // `confirmQueue` is guarded: an external partial reset may have dropped it.
    // Settled questions (resolved by a reset) are dropped here too: promoting a settled
    // head would show a phantom prompt whose answer can never settle its promise again.
    const { confirm, confirmQueue } = get();
    const queue = (confirmQueue ?? []).filter((queued) => !settledConfirmIds.has(queued.id));
    // A visible confirm that has already settled is a phantom: queueing behind
    // it would strand this question (and the already-queued ones) behind a
    // prompt nobody can answer. Treat it as no visible confirm and promote the
    // oldest queued question instead.
    const visible = confirm && !settledConfirmIds.has(confirm.id) ? confirm : null;
    if (visible) set({ confirmQueue: [...queue, entry] });
    else if (queue.length > 0) {
      // A partial external reset cleared `confirm` but left the queue: promote the
      // oldest queued question rather than stranding it behind this new one.
      const [head, ...rest] = queue;
      set({ confirm: head, confirmQueue: [...rest, entry] });
    } else set({ confirm: entry, confirmQueue: queue });
  }),
  answer: (ok, id) => {
    const current = get().confirm;
    if (!current || id !== current.id) return;
    // Mark settled before dereferencing the queue or publishing the next confirm, so a
    // reset-detection subscription firing during `set` does not resolve this one
    // `false` ahead of the real answer (and a reset-dropped queue cannot throw here).
    settledConfirmIds.add(current.id);
    // Skip (and drop) any settled heads a reset left queued: they must never be promoted.
    const queue = (get().confirmQueue ?? []).filter((queued) => !settledConfirmIds.has(queued.id));
    // Resolve the answered promise BEFORE publishing the promotion: a subscriber
    // throwing during `set` must not hang the caller (promise callbacks still run
    // after this synchronous block, so the reset-detection subscription below —
    // which sees the id already settled — cannot resolve this one `false` first).
    const rawResolver = rawConfirmResolvers.get(current);
    if (rawResolver) {
      rawResolver(ok);
    } else {
      // A cloned entry (external setState) has no raw resolver: its `resolve` wrapper
      // early-returns on the id just pre-added above, so bypass that check by removing
      // the id first — the wrapper then records it settled and resolves the promise.
      settledConfirmIds.delete(current.id);
      current.resolve?.(ok);
    }
    try {
      set({ confirm: queue[0] ?? null, confirmQueue: queue.slice(1) });
    } catch { /* the answered promise has already settled; zustand applied the state before notifying */ }
  },
}));

// An external `setState` reset (tests, a future reset action) can drop the visible or
// queued confirm without going through `answer`; resolve any such orphan `false`
// instead of leaving its promise pending forever. Requests still present in the new
// state, and ones `answer` already settled, are left alone.
useFeedback.subscribe((state, prev) => {
  const present = new Set<number>();
  if (state.confirm) present.add(state.confirm.id);
  for (const queued of state.confirmQueue ?? []) present.add(queued.id);
  // Capture the partial-reset shape BEFORE the orphan loop below settles the
  // dropped visible request (which would make this check see it as settled):
  // visible cleared, queue left behind, no promotion — see the branch below.
  const clearedWithoutPromotion = !state.confirm && !!prev.confirm && !settledConfirmIds.has(prev.confirm.id);
  // A cleared visible confirm that had ALREADY settled (its answer landed, but
  // the promotion was dropped by the same reset) is also a clear without
  // promotion — except its queued questions must be PROMOTED, not resolved
  // false: the visible answer already settled the head of the line.
  const clearedSettledWithoutPromotion = !state.confirm && !!prev.confirm && settledConfirmIds.has(prev.confirm.id);
  for (const request of [prev.confirm, ...(prev.confirmQueue ?? [])]) {
    if (request && !settledConfirmIds.has(request.id) && !present.has(request.id)) {
      request.resolve(false);
    }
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
    const liveQueue = (state.confirmQueue ?? []).filter((queued) => !settledConfirmIds.has(queued.id));
    if (liveQueue.length > 0) {
      useFeedback.setState({ confirm: liveQueue[0], confirmQueue: liveQueue.slice(1) });
    } else if (liveQueue.length !== (state.confirmQueue ?? []).length) {
      useFeedback.setState({ confirmQueue: liveQueue });
    }
  }
  if (clearedWithoutPromotion) {
    for (const queued of state.confirmQueue ?? []) {
      if (!settledConfirmIds.has(queued.id)) queued.resolve(false);
    }
    // Remove the just-settled questions from the queue instead of leaving resolved
    // entries behind for a later `ask`/`answer` promotion to resurrect as phantoms.
    // (The nested `set` re-runs this subscription with `prev.confirm` already null, so
    // `clearedWithoutPromotion` is false there and this cannot loop.)
    const remaining = (state.confirmQueue ?? []).filter((queued) => !settledConfirmIds.has(queued.id));
    if (remaining.length !== (state.confirmQueue ?? []).length) {
      useFeedback.setState({ confirmQueue: remaining });
    }
  }
  // Prune settled ids that are no longer visible or queued so the set stays bounded
  // by the questions actually in flight.
  for (const id of [...settledConfirmIds]) {
    if (!present.has(id)) settledConfirmIds.delete(id);
  }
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
