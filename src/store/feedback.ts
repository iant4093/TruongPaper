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
  push: (toast: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone }) => number;
  dismiss: (id: number) => void;
  ask: (request: Omit<ConfirmRequest, 'id' | 'resolve'>) => Promise<boolean>;
  answer: (ok: boolean, id?: number) => void;
}

let nextId = 1;
const MAX_TOASTS = 3;

export const useFeedback = create<FeedbackState>((set, get) => {
  // Questions waiting for the visible confirm to be answered, in arrival order.
  const confirmQueue: ConfirmRequest[] = [];
  return {
  toasts: [],
  confirm: null,
  push: (toast) => {
    const id = nextId++;
    set((state) => {
      const toasts = [...state.toasts, { ...toast, tone: toast.tone ?? 'info', id }];
      // Evict the oldest plain toasts first. A toast carrying an Undo is never evicted to
      // make room: in production (`floatingToasts={false}`) the status banner is the only
      // surface, and an evicted Undo could never be pressed again.
      while (toasts.length > MAX_TOASTS) {
        const at = toasts.findIndex((t) => !t.undo);
        if (at === -1) break;
        toasts.splice(at, 1);
      }
      return { toasts };
    });
    return id;
  },
  dismiss: (id) => set((state) => ({ toasts: state.toasts.filter((t) => t.id !== id) })),
  ask: (request) => new Promise<boolean>((resolve) => {
    const entry: ConfirmRequest = { ...request, id: nextId++, resolve };
    // Never replace the visible question: it resolves false today, and a click or Enter
    // aimed at it could land on the replacement. Queue behind it instead.
    if (get().confirm) confirmQueue.push(entry);
    else set({ confirm: entry });
  }),
  answer: (ok, id) => {
    const current = get().confirm;
    if (!current) return;
    // An answer aimed at a specific prompt must not resolve a different (newer) one.
    if (id !== undefined && id !== current.id) return;
    set({ confirm: confirmQueue.shift() ?? null });
    current.resolve(ok);
  },
  };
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
