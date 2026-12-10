// Toast stack and confirm dialog. Mount <FeedbackHost /> once per window.
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import { useModalFocus } from '../lib/useModalFocus';
import { CancelledError, TOAST_ERROR_MS, TOAST_MS, toast, useFeedback, type ConfirmRequest, type Toast } from '../store/feedback';
import { toast as feedbackToast } from '../store/feedback';
import { useAppStore, type PendingUntrustedApplication } from '../store/useAppStore';

/** At most this many toasts on screen; the rest wait their turn in the queue below. */
const MAX_VISIBLE_TOASTS = 3;

const ToastItem: React.FC<{ toast: Toast; onDismiss: (id: number) => void }> = ({ toast, onDismiss: dismiss }) => {
  const hovered = useRef(false);
  const focused = useRef(false);
  const undoRef = useRef<HTMLButtonElement>(null);
  const [undoing, setUndoing] = useState(false);
  useEffect(() => {
    // Pause auto-dismiss while an Undo is in flight: the timer must not take the
    // toast away underneath the pending undo.
    if (undoing) return;
    let timer: number;
    const arm = () => {
      timer = window.setTimeout(() => {
        // Keep it while the pointer is over it (or keyboard focus is inside it —
        // focus sits on Undo while operating it), then give a short grace period.
        if (hovered.current || focused.current) arm(); else dismiss(toast.id);
      }, toast.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
    };
    arm();
    return () => window.clearTimeout(timer);
  }, [toast.id, toast.tone, dismiss, undoing]);
  return (
    <div className={`toast toast-${toast.tone}`} role={toast.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => { hovered.current = true; }} onMouseLeave={() => { hovered.current = false; }}
      onFocusCapture={() => { focused.current = true; }}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node)) focused.current = false;
      }}>
      <span className="toast-text">{toast.message}</span>
      {toast.undo && (
        <button type="button" ref={undoRef} className="button toast-undo" disabled={undoing} aria-busy={undoing}
          onClick={async () => {
            // Await the undo before dismissing: on failure keep the toast (and say so)
            // instead of silently losing both the action and the chance to retry.
            if (!toast.undo || undoing) return;
            const hadFocus = document.activeElement === undoRef.current;
            setUndoing(true);
            try { await toast.undo(); dismiss(toast.id); }
            catch (err) {
              setUndoing(false);
              feedbackToast.error(err, 'Undo failed');
              // Disabling Undo dropped its focus to <body>; a failure leaves
              // the toast here to retry, so give the button its focus back.
              // The failure toast may have superseded this one, so fall back
              // to a stable query for the successor Undo (or its dismiss).
              if (hadFocus) requestAnimationFrame(() => {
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
      <button type="button" className="icon-button toast-close" aria-label="Dismiss message" disabled={undoing} onClick={() => dismiss(toast.id)}><X size={14} /></button>
    </div>
  );
};

const ConfirmDialogContent: React.FC<{ request: ConfirmRequest }> = ({ request }) => {
  const answer = useFeedback((s) => s.answer);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  // Shared modal behaviour: focus moves to Cancel, Tab stays inside, Escape cancels, focus returns.
  // Every answer carries this prompt's id, so it can never resolve a different (newer) prompt.
  useModalFocus(true, dialogRef, () => answer(false, request.id), cancelRef);
  return (
    <div className="modal-backdrop" onClick={() => answer(false, request.id)}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="confirm-title"
        aria-describedby={request.message ? 'confirm-message' : undefined} onClick={(e) => e.stopPropagation()}>
        <h3 id="confirm-title">{request.title}</h3>
        {request.message && <p id="confirm-message">{request.message}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" onClick={() => answer(false, request.id)}>Cancel</button>
          <button type="button" className="button button-danger" onClick={() => answer(true, request.id)}>{request.confirmLabel}</button>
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
  `${p.wallpaperId}|${p.monitorId}|${p.source.kind}|${'wallpaperId' in p.source ? p.source.wallpaperId : 'playlistId' in p.source ? p.source.playlistId : ''}|${p.fingerprint ?? p.expectedFingerprint ?? ''}`;

/** Identity without the fingerprint: same item re-parked / fingerprint-refreshed. */
const trustCoreIdentity = (p: PendingUntrustedApplication): string =>
  trustIdentity(p).replace(/\|[^|]*$/, '');

const UntrustedApplicationPromptContent: React.FC<{
  pending: PendingUntrustedApplication;
  externalConfirming: boolean;
  errorText: string | null;
  onConfirmingChange: (pending: PendingUntrustedApplication | null) => void;
  onHeldClear: () => void;
  onError: (identity: string, message: string) => void;
}> = ({ pending, externalConfirming, errorText, onConfirmingChange, onHeldClear, onError }) => {
  const confirmTrust = useAppStore((s) => s.confirmApplicationTrust);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const dismiss = useAppStore((s) => s.dismissUntrustedApplication);
  const title = useAppStore((s) => s.wallpapers.find((w) => w.wallpaperId === pending.wallpaperId)?.title);
  const [confirming, setConfirming] = useState(false);
  // A failed attempt keeps this prompt (wrapper-held) with its inline error so it can be
  // retried; that retained state is not "busy" — the error text is how a remount after a
  // generic-confirm interruption knows the attempt already settled as failed.
  const [failed, setFailed] = useState(false);
  const busy = confirming || (externalConfirming && !failed && !errorText);
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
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
  // Dismiss only this prompt: clear the wrapper-held copy, and clear the store slot only
  // when it still holds this item (a newer park must not be dropped by an old cancel).
  const handleDismiss = () => {
    if (busy) return;
    onHeldClear();
    const slot = useAppStore.getState().pendingUntrustedApplication;
    if (!slot || trustIdentity(slot) === trustIdentity(pending)) dismiss();
  };
  // Modal focus stays armed while confirming: the prompt must not vanish or lose its
  // place before the backend work it started has settled.
  useModalFocus(true, dialogRef, handleDismiss, initialFocusProxy);
  const name = title ?? 'Application wallpaper';
  const run = () => {
    if (busy) return;
    // Don't direct-replay over a waiting park for a different item: that park is
    // queued behind this held prompt, and a direct apply could re-park (fingerprint
    // changed) and overwrite it. Keep this prompt held with an explanation; cancelling
    // it surfaces the waiting park.
    const slotBefore = useAppStore.getState().pendingUntrustedApplication;
    if (slotBefore && trustIdentity(slotBefore) !== trustIdentity(pending)) {
      setFailed(true);
      onError(trustIdentity(pending), 'Another wallpaper is waiting to be trusted first. Cancel this prompt to deal with it, then try this one again.');
      return;
    }
    setConfirming(true);
    setFailed(false);
    // The store clears the pending slot as soon as confirming starts; reporting the
    // pending apply up lets the wrapper keep this prompt mounted until it settles.
    onConfirmingChange(pending);
    // Trust-record failures come back through the store (it restores its slot); an
    // apply-phase failure after trust succeeded leaves the slot empty, so a retry
    // replays the apply directly instead of asking the store to confirm a gone slot.
    const slot = useAppStore.getState().pendingUntrustedApplication;
    const attempt = slot && trustIdentity(slot) === trustIdentity(pending)
      ? confirmTrust(pending.wallpaperId)
      : applyMonitorSource(pending.monitorId, pending.source);
    void attempt
      .then(() => { toast.success(`Now showing ${name}`); onConfirmingChange(null); })
      .catch((err) => {
        // A direct replay that re-parks (the store refused and parked again, e.g.
        // the fingerprint is no longer trusted) throws CancelledError: never show
        // that verbatim inline. Drop the held copy so the store slot's fresh
        // prompt surfaces instead of dead-ending on this held one.
        if (err instanceof CancelledError) {
          onHeldClear();
          return;
        }
        // Fingerprint changed under this prompt: the store refreshes the parked
        // fingerprint on a mismatch and re-parks the SAME item with the new one.
        // The wrapper-held copy (old fingerprint) would win over that slot and
        // dead-end every retry against the stale fingerprint, so clear the held
        // copy and let the refreshed slot prompt (new identity, see
        // trustIdentity) take over with a fresh review of the new bytes.
        const slotNow = useAppStore.getState().pendingUntrustedApplication;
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
        onError(trustIdentity(pending), err instanceof Error ? err.message : String(err));
        toast.error(err, `Could not run ${name}`);
      })
      .finally(() => {
        setConfirming(false);
        // Re-enabling the buttons drops focus to <body> if the pressed button held it:
        // land on the first enabled button in the dialog instead.
        requestAnimationFrame(() => {
          if (document.activeElement === document.body) {
            dialogRef.current?.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
          }
        });
      });
  };
  return (
    <div className="modal-backdrop" onClick={handleDismiss}>
      <div ref={dialogRef} className="panel confirm-dialog" role="alertdialog" aria-modal="true" aria-labelledby="trust-title"
        aria-describedby="trust-message" onClick={(e) => e.stopPropagation()}>
        <h3 id="trust-title">Run “{name}”?</h3>
        <p id="trust-message">
          This Application wallpaper is a program and runs with your account’s access to your files.
          Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.
        </p>
        {errorText && <p role="alert" style={{ color: 'var(--danger-text)', fontSize: 12 }}>{errorText}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" disabled={busy} onClick={handleDismiss}>Cancel</button>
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
  // The wrapper-held item wins over a newly parked slot: while a confirm/retry is in
  // flight (or held after a failure for retry), a new park must not retarget this prompt.
  // The new park waits in the store slot and surfaces once the held item settles/cancels.
  const displayed = confirmingPending ?? pending;
  const displayedIdentity = displayed ? trustIdentity(displayed) : null;
  // A stale inline error belongs to a settled prompt only: clear it when the prompt
  // goes away (cancel/success) or a different park takes over, not just at run start.
  useEffect(() => {
    if (!displayedIdentity) setError(null);
    else setError((prev) => (prev && prev.identity !== displayedIdentity ? null : prev));
  }, [displayedIdentity]);
  // One modal at a time: a generic confirm dialog takes priority and this prompt waits.
  if (!displayed || confirmOpen) return null;
  const identity = displayedIdentity;
  return (
    <UntrustedApplicationPromptContent
      key={identity!}
      pending={displayed}
      externalConfirming={!!confirmingPending && trustIdentity(confirmingPending) === identity}
      errorText={error?.identity === identity ? error.message : null}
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
  const toasts = useFeedback((s) => s.toasts);
  const latest = toasts[toasts.length - 1];
  const dismiss = useFeedback((s) => s.dismiss);
  // Undoing is keyed by toast id: a single boolean reset on shownId change (or a
  // stale catch from the previous toast) must not clear the new toast's state.
  const [undoingId, setUndoingId] = useState<number | null>(null);
  // Hover and focus pause independently: one shared flag let a mouse-leave
  // unpause dismissal while keyboard focus was still inside (and vice versa).
  const hoverPausedRef = useRef(false);
  const focusPausedRef = useRef(false);
  const bannerUndoRef = useRef<HTMLButtonElement>(null);
  const bannerElRef = useRef<HTMLDivElement>(null);
  // Last known pointer position (window-level, so a cursor already resting
  // over the banner slot when a replacement mounts is still known) plus
  // whether pointer enter/leave last said it was inside the banner.
  const lastPointerRef = useRef<{ x: number; y: number } | null>(null);
  const pointerInsideBannerRef = useRef(false);
  useEffect(() => {
    const track = (event: MouseEvent) => { lastPointerRef.current = { x: event.clientX, y: event.clientY }; };
    window.addEventListener('mousemove', track, { passive: true });
    return () => window.removeEventListener('mousemove', track);
  }, []);
  // Each plain toast is shown here at most once: only an id newer than every id already
  // shown may become the banner, and a superseded plain predecessor must not resurrect
  // with a fresh timer when its successor is dismissed. A retained Undo toast is the
  // exception: its action is still available in the store, so when the successors above
  // it are gone the newest retained Undo resurfaces — even if a superseded plain toast
  // (invisible here, so nothing dismisses it) still sits above it in the store list.
  const maxShownRef = useRef(latest?.id ?? 0);
  const [shownId, setShownId] = useState<number | null>(latest?.id ?? null);
  useEffect(() => {
    if (!latest) { setShownId(null); return; }
    if (latest.id > maxShownRef.current) {
      maxShownRef.current = latest.id;
      setShownId(latest.id);
    } else if (shownId === null || !toasts.some((t) => t.id === shownId)) {
      const undo = [...toasts].reverse().find((t) => t.undo);
      setShownId(undo ? undo.id : null);
    }
  }, [toasts, latest, shownId]);
  const shown = shownId !== null ? (toasts.find((t) => t.id === shownId) ?? null) : null;
  const undoing = shown !== null && undoingId === shown.id;
  // A new banner message gets fresh pause state — but recomputed, not
  // blanket-reset: under a stationary cursor the replacement banner mounts
  // beneath the pointer without any mouseenter, and clearing hover would
  // let the timer dismiss a banner the pointer is still over. Recompute
  // from the last pointer position (elementFromPoint / bounds) and the
  // enter/leave record, and likewise for focus actually inside the new
  // banner, instead of losing a still-valid pause.
  useEffect(() => {
    const el = bannerElRef.current;
    let hover = pointerInsideBannerRef.current;
    if (el && lastPointerRef.current) {
      // Validate the enter/leave record against the last pointer position
      // instead of trusting it: a prior banner's mouseleave may never have
      // fired, leaving a stale "inside" for a banner the pointer is not over.
      const { x, y } = lastPointerRef.current;
      let decided = false;
      try {
        const at = document.elementFromPoint?.(x, y);
        if (at && el.contains(at)) { hover = true; decided = true; }
        else if (at && at !== document.documentElement && at !== document.body && !at.contains(el)) {
          // A definitive hit on an outside occluder: the pointer is not over
          // the banner even when it sits within the banner's rect underneath.
          hover = false; decided = true;
        }
        // null / html / body / an ancestor slot is inconclusive: fall through.
      } catch { /* elementFromPoint unavailable: bounds check below */ }
      if (!decided) {
        const rect = el.getBoundingClientRect?.();
        // Bounds are evidence only with a real rect: a zero rect (no layout)
        // is inconclusive and keeps the enter/leave record, while a point
        // outside a real rect invalidates a stale "inside".
        if (rect && (rect.width > 0 || rect.height > 0)) {
          hover = x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom;
        }
      }
      pointerInsideBannerRef.current = hover;
    }
    hoverPausedRef.current = hover;
    focusPausedRef.current = !!(el && document.activeElement && el.contains(document.activeElement));
  }, [shown?.id]);
  useEffect(() => {
    // Pause dismissal while an Undo is in flight (see ToastItem), while hovered,
    // or while keyboard focus is inside the banner (focus sits on Undo/Dismiss).
    if (!shown || undoing) return;
    const shownIdNow = shown.id;
    const duration = shown.tone === 'error' ? TOAST_ERROR_MS : shown.undo ? TOAST_MS : STATUS_MS;
    let timer: number;
    const arm = () => {
      timer = window.setTimeout(() => {
        if (hoverPausedRef.current || focusPausedRef.current) arm(); else dismiss(shownIdNow);
      }, duration);
    };
    arm();
    return () => window.clearTimeout(timer);
  }, [shown, dismiss, undoing]);
  return (
    <div className="status-banner-slot" aria-live="polite">
      {shown && (
        <div key={shown.id} ref={bannerElRef} className={`status-banner status-${shown.tone}`} role={shown.tone === 'error' ? 'alert' : 'status'}
          title={shown.message}
          onMouseMove={(event) => { lastPointerRef.current = { x: event.clientX, y: event.clientY }; }}
          onMouseEnter={() => { hoverPausedRef.current = true; pointerInsideBannerRef.current = true; }}
          onMouseLeave={() => { hoverPausedRef.current = false; pointerInsideBannerRef.current = false; }}
          onFocusCapture={() => { focusPausedRef.current = true; }}
          onBlurCapture={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget as Node)) focusPausedRef.current = false;
          }}>
          <span className="status-banner-text">{shown.message}</span>
          {shown.undo && (
            <button type="button" ref={bannerUndoRef} className="status-banner-undo" disabled={undoing} aria-busy={undoing}
              onClick={async () => {
                // Await first; dismiss only on success so a failed undo stays retryable.
                // Keyed by this toast's id: a stale catch (shown changed meanwhile)
                // must not clear the new toast's undoing state.
                if (!shown.undo || undoing) return;
                const myId = shown.id;
                const hadFocus = document.activeElement === bannerUndoRef.current;
                setUndoingId(myId);
                try { await shown.undo(); dismiss(myId); }
                catch (err) {
                  setUndoingId((cur) => (cur === myId ? null : cur));
                  feedbackToast.error(err, 'Undo failed');
                  // Re-enabling Undo must hand its dropped focus back, so the
                  // failure stays keyboard-retryable in place. The failure
                  // toast supersedes this banner (newest toast wins), which
                  // unmounts this Undo button — refocusing the stale ref
                  // would no-op, so query the successor banner stably for
                  // its Undo (or Close) and focus that instead.
                  if (hadFocus) requestAnimationFrame(() => {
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
          <button type="button" className="status-banner-close" aria-label="Dismiss message" disabled={undoing} onClick={() => dismiss(shown.id)}><X size={12} /></button>
        </div>
      )}
    </div>
  );
};

/** Plain confirmations ("Saved") leave quickly. */
const STATUS_MS = 2500;
