// Toast stack and confirm dialog. Mount <FeedbackHost /> once per window.
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { useModalFocus } from '../lib/useModalFocus';
import { TOAST_ERROR_MS, TOAST_MS, toast, useFeedback, type Toast } from '../store/feedback';
import { useAppStore } from '../store/useAppStore';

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

const ConfirmDialog: React.FC = () => {
  const request = useFeedback((s) => s.confirm);
  const answer = useFeedback((s) => s.answer);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  // Shared modal behaviour: focus moves to Cancel, Tab stays inside, Escape cancels, focus returns.
  useModalFocus(!!request, dialogRef, () => answer(false), cancelRef);
  if (!request) return null;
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

/**
 * Consent prompt for an Application wallpaper the store parked in
 * `pendingUntrustedApplication` (a direct apply the backend refused until trusted).
 * "Trust and run" records trust through the store and replays the apply; Cancel drops it.
 */
export const UntrustedApplicationPrompt: React.FC = () => {
  const pending = useAppStore((s) => s.pendingUntrustedApplication);
  const confirmTrust = useAppStore((s) => s.confirmApplicationTrust);
  const dismiss = useAppStore((s) => s.dismissUntrustedApplication);
  const title = useAppStore((s) => {
    const p = s.pendingUntrustedApplication;
    return p ? s.wallpapers.find((w) => w.wallpaperId === p.wallpaperId)?.title : undefined;
  });
  const [confirming, setConfirming] = useState(false);
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  useEffect(() => { setConfirming(false); }, [pending?.wallpaperId]);
  useModalFocus(!!pending && !confirming, dialogRef, () => { if (!confirming) dismiss(); }, cancelRef);
  if (!pending) return null;
  const name = title ?? 'Application wallpaper';
  const run = () => {
    if (confirming) return;
    setConfirming(true);
    void confirmTrust(pending.wallpaperId)
      .then(() => toast.success(`Now showing ${name}`))
      .catch((err) => toast.error(err, `Could not run ${name}`))
      .finally(() => setConfirming(false));
  };
  return (
    <div className="modal-backdrop" onClick={() => { if (!confirming) dismiss(); }}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="trust-title"
        aria-describedby="trust-message" onClick={(e) => e.stopPropagation()}>
        <h3 id="trust-title">Run “{name}”?</h3>
        <p id="trust-message">
          This Application wallpaper is a program and runs with your account’s access to your files.
          Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.
        </p>
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" disabled={confirming} onClick={() => dismiss()}>Cancel</button>
          <button type="button" className="button button-primary" disabled={confirming} onClick={run}>
            {confirming ? 'Running…' : 'Trust and run'}
          </button>
        </div>
      </div>
    </div>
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
  useEffect(() => {
    if (!latest) return;
    const timer = window.setTimeout(() => dismiss(latest.id),
      latest.tone === 'error' ? TOAST_ERROR_MS : latest.undo ? TOAST_MS : STATUS_MS);
    return () => window.clearTimeout(timer);
  }, [latest, dismiss]);
  return (
    <div className="status-banner-slot" aria-live="polite">
      {latest && (
        <div key={latest.id} className={`status-banner status-${latest.tone}`} role={latest.tone === 'error' ? 'alert' : 'status'}
          title={latest.message}>
          <span className="status-banner-text">{latest.message}</span>
          {latest.undo && (
            <button type="button" className="status-banner-undo"
              onClick={() => { const undo = latest.undo; dismiss(latest.id); void Promise.resolve(undo?.()).catch(() => {}); }}>
              Undo
            </button>
          )}
          <button type="button" className="status-banner-close" aria-label="Dismiss message" onClick={() => dismiss(latest.id)}><X size={12} /></button>
        </div>
      )}
    </div>
  );
};

/** Plain confirmations ("Saved") leave quickly. */
const STATUS_MS = 2500;
