// Toast stack and confirm dialog. Mount <FeedbackHost /> once per window.
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { useModalFocus } from '../lib/useModalFocus';
import { TOAST_ERROR_MS, TOAST_MS, toast, useFeedback, type ConfirmRequest, type Toast } from '../store/feedback';
import { useAppStore, type PendingUntrustedApplication } from '../store/useAppStore';

/** At most this many toasts on screen; the rest wait their turn in the queue below. */
const MAX_VISIBLE_TOASTS = 3;

const ToastItem: React.FC<{ toast: Toast; onDismiss: (id: number) => void }> = ({ toast, onDismiss: dismiss }) => {
  const hovered = useRef(false);
  useEffect(() => {
    let timer: number;
    const arm = () => {
      timer = window.setTimeout(() => {
        // Keep it while the pointer is over it, then give a short grace period.
        if (hovered.current) arm(); else dismiss(toast.id);
      }, toast.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
    };
    arm();
    return () => window.clearTimeout(timer);
  }, [toast.id, toast.tone, dismiss]);
  return (
    <div className={`toast toast-${toast.tone}`} role={toast.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => { hovered.current = true; }} onMouseLeave={() => { hovered.current = false; }}>
      <span className="toast-text">{toast.message}</span>
      {toast.undo && (
        <button type="button" className="button toast-undo"
          onClick={() => { const undo = toast.undo; dismiss(toast.id); void Promise.resolve(undo?.()).catch(() => {}); }}>
          Undo
        </button>
      )}
      <button type="button" className="icon-button toast-close" aria-label="Dismiss message" onClick={() => dismiss(toast.id)}><X size={14} /></button>
    </div>
  );
};

const ConfirmDialogContent: React.FC<{ request: ConfirmRequest }> = ({ request }) => {
  const answer = useFeedback((s) => s.answer);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  // Shared modal behaviour: focus moves to Cancel, Tab stays inside, Escape cancels, focus returns.
  useModalFocus(true, dialogRef, () => answer(false), cancelRef);
  return (
    <div className="modal-backdrop" onClick={() => answer(false)}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="confirm-title"
        aria-describedby={request.message ? 'confirm-message' : undefined} onClick={(e) => e.stopPropagation()}>
        <h3 id="confirm-title">{request.title}</h3>
        {request.message && <p id="confirm-message">{request.message}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" onClick={() => answer(false)}>Cancel</button>
          <button type="button" className="button button-danger" onClick={() => answer(true)}>{request.confirmLabel}</button>
        </div>
      </div>
    </div>
  );
};

/** Keyed by request identity, so a replaced confirm dialog remounts and refocuses Cancel. */
const ConfirmDialog: React.FC = () => {
  const request = useFeedback((s) => s.confirm);
  if (!request) return null;
  return <ConfirmDialogContent key={request.id} request={request} />;
};

/**
 * Consent prompt for an Application wallpaper the store parked in
 * `pendingUntrustedApplication` (a direct apply the backend refused until trusted).
 * "Trust and run" records trust through the store and replays the apply; Cancel drops it.
 */
const trustIdentity = (p: PendingUntrustedApplication): string =>
  `${p.wallpaperId}|${p.monitorId}|${p.source.kind}|${'wallpaperId' in p.source ? p.source.wallpaperId : 'playlistId' in p.source ? p.source.playlistId : ''}`;

const UntrustedApplicationPromptContent: React.FC<{
  pending: PendingUntrustedApplication;
  externalConfirming: boolean;
  errorText: string | null;
  onConfirmingChange: (pending: PendingUntrustedApplication | null) => void;
  onError: (identity: string, message: string) => void;
}> = ({ pending, externalConfirming, errorText, onConfirmingChange, onError }) => {
  const confirmTrust = useAppStore((s) => s.confirmApplicationTrust);
  const dismiss = useAppStore((s) => s.dismissUntrustedApplication);
  const title = useAppStore((s) => s.wallpapers.find((w) => w.wallpaperId === pending.wallpaperId)?.title);
  const [confirming, setConfirming] = useState(false);
  const busy = confirming || externalConfirming;
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  // Modal focus stays armed while confirming: the prompt must not vanish or lose its
  // place before the backend work it started has settled.
  useModalFocus(true, dialogRef, () => { if (!busy) dismiss(); }, cancelRef);
  const name = title ?? 'Application wallpaper';
  const run = () => {
    if (busy) return;
    setConfirming(true);
    // The store clears the pending slot as soon as confirming starts; reporting the
    // pending apply up lets the wrapper keep this prompt mounted until it settles.
    onConfirmingChange(pending);
    void confirmTrust(pending.wallpaperId)
      .then(() => toast.success(`Now showing ${name}`))
      .catch((err) => {
        // Inline error too: the tray popover has no toast host, so a toast alone is invisible there.
        onError(trustIdentity(pending), err instanceof Error ? err.message : String(err));
        toast.error(err, `Could not run ${name}`);
      })
      .finally(() => { setConfirming(false); onConfirmingChange(null); });
  };
  return (
    <div className="modal-backdrop" onClick={() => { if (!busy) dismiss(); }}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="trust-title"
        aria-describedby="trust-message" onClick={(e) => e.stopPropagation()}>
        <h3 id="trust-title">Run “{name}”?</h3>
        <p id="trust-message">
          This Application wallpaper is a program and runs with your account’s access to your files.
          Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.
        </p>
        {errorText && <p role="alert" style={{ color: 'var(--danger-text)', fontSize: 12 }}>{errorText}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" disabled={busy} onClick={() => dismiss()}>Cancel</button>
          <button type="button" className="button button-primary" disabled={busy} onClick={run}>
            {busy ? 'Running…' : 'Trust and run'}
          </button>
        </div>
      </div>
    </div>
  );
};

export const UntrustedApplicationPrompt: React.FC = () => {
  const pending = useAppStore((s) => s.pendingUntrustedApplication);
  const confirmOpen = useFeedback((s) => !!s.confirm);
  // Kept while a confirm is in flight (the store clears its slot immediately), and the
  // inline error outlives the prompt's unmount/remount across that gap.
  const [confirmingPending, setConfirmingPending] = useState<PendingUntrustedApplication | null>(null);
  const [error, setError] = useState<{ identity: string; message: string } | null>(null);
  const displayed = pending ?? confirmingPending;
  // One modal at a time: a generic confirm dialog takes priority and this prompt waits.
  if (!displayed || confirmOpen) return null;
  const identity = trustIdentity(displayed);
  return (
    <UntrustedApplicationPromptContent
      key={identity}
      pending={displayed}
      externalConfirming={!!confirmingPending && trustIdentity(confirmingPending) === identity}
      errorText={error?.identity === identity ? error.message : null}
      onConfirmingChange={(next) => { setConfirmingPending(next); if (next) setError(null); }}
      onError={(id, message) => setError({ identity: id, message })}
    />
  );
};

export const FeedbackHost: React.FC<{ floatingToasts?: boolean }> = ({ floatingToasts = true }) => {
  // The store keeps only the newest few toasts, so a burst would lose the older ones before
  // they are seen. The host therefore keeps its own queue: it subscribes to the store and
  // remembers every toast it has seen, showing at most MAX_VISIBLE_TOASTS at a time. A toast
  // leaves the queue (and the store) only when it is dismissed on screen.
  const [initialToasts] = useState(() => useFeedback.getState().toasts.slice());
  const [queued, setQueued] = useState<Toast[]>(initialToasts);
  const seenRef = useRef(new Set(initialToasts.map((t) => t.id)));
  const dismissToast = useCallback((id: number) => {
    useFeedback.getState().dismiss(id);
    setQueued((prev) => prev.filter((t) => t.id !== id));
  }, []);
  useEffect(() => {
    if (!floatingToasts) return;
    const sync = (state: { toasts: Toast[] }) => {
      const fresh = state.toasts.filter((t) => !seenRef.current.has(t.id));
      if (fresh.length === 0) return;
      fresh.forEach((t) => seenRef.current.add(t.id));
      setQueued((prev) => [...prev, ...fresh]);
    };
    sync(useFeedback.getState());
    return useFeedback.subscribe(sync);
  }, [floatingToasts]);
  return (
    <>
      {floatingToasts && (
        <div className="toast-stack" aria-live="polite">
          {queued.slice(0, MAX_VISIBLE_TOASTS).map((t) => <ToastItem key={t.id} toast={t} onDismiss={dismissToast} />)}
        </div>
      )}
      <ConfirmDialog />
      <UntrustedApplicationPrompt />
    </>
  );
};

/**
 * A quiet one-line status in the sidebar, above RAM and storage. Only the newest message
 * shows; it fades on its own (errors stay a little longer).
 */
export const StatusBanner: React.FC = () => {
  const latest = useFeedback((s) => s.toasts[s.toasts.length - 1]);
  const dismiss = useFeedback((s) => s.dismiss);
  // Each toast is shown here at most once: only an id newer than every id already shown
  // may become the banner. When the newest is dismissed, its (older) predecessors in the
  // store list must not resurrect with a fresh timer.
  const maxShownRef = useRef(latest?.id ?? 0);
  const [shownId, setShownId] = useState<number | null>(latest?.id ?? null);
  useEffect(() => {
    if (!latest) { setShownId(null); return; }
    if (latest.id > maxShownRef.current) {
      maxShownRef.current = latest.id;
      setShownId(latest.id);
    } else if (latest.id !== shownId) {
      setShownId(null);
    }
  }, [latest, shownId]);
  const shown = latest && latest.id === shownId ? latest : null;
  useEffect(() => {
    if (!shown) return;
    const timer = window.setTimeout(() => dismiss(shown.id),
      shown.tone === 'error' ? TOAST_ERROR_MS : shown.undo ? TOAST_MS : STATUS_MS);
    return () => window.clearTimeout(timer);
  }, [shown, dismiss]);
  return (
    <div className="status-banner-slot" aria-live="polite">
      {shown && (
        <div key={shown.id} className={`status-banner status-${shown.tone}`} role={shown.tone === 'error' ? 'alert' : 'status'}
          title={shown.message}>
          <span className="status-banner-text">{shown.message}</span>
          {shown.undo && (
            <button type="button" className="status-banner-undo"
              onClick={() => { const undo = shown.undo; dismiss(shown.id); void Promise.resolve(undo?.()).catch(() => {}); }}>
              Undo
            </button>
          )}
          <button type="button" className="status-banner-close" aria-label="Dismiss message" onClick={() => dismiss(shown.id)}><X size={12} /></button>
        </div>
      )}
    </div>
  );
};

/** Plain confirmations ("Saved") leave quickly. */
const STATUS_MS = 2500;
