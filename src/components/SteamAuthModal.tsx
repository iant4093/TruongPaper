// src/components/SteamAuthModal.tsx
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { useAppStore } from '../store/useAppStore';
import { useModalFocus } from '../lib/useModalFocus';

/** Guarded error text: a throwing `message` getter or `toString` on the
 *  caught value must never escape the attempt catches. */
const safeErrorText = (error: unknown): string => {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};

/** Largest renderable QR dimension (rows and columns alike). A real QR
 *  tops out around version 40 (~177 modules, ~200 with quiet zone), so
 *  512 leaves generous headroom while bounding the canvas allocation and
 *  the draw loop against a corrupt/huge foreign matrix. */
const MAX_QR_DIMENSION = 512;

/** Whether a QR matrix is actually renderable: a non-empty list of array
 *  rows with at least one column and at least one dark (truthy) cell.
 *  An empty/all-light/corrupt matrix must show the retry (Show/New QR)
 *  state, not a blank canvas announced as "QR code ready". */
const usableQrMatrix = (matrix: unknown): matrix is boolean[][] => {
  try {
    if (!Array.isArray(matrix) || matrix.length === 0 || matrix.length > MAX_QR_DIMENSION) return false;
    let cols = 0;
    let hasDark = false;
    for (const row of matrix) {
      if (!Array.isArray(row) || row.length === 0 || row.length > MAX_QR_DIMENSION) return false;
      // Rectangular requirement: every row must have exactly the first
      // row's column count (the max). A ragged/corrupt matrix is not a
      // renderable QR — accepting it would draw a distorted code over
      // the max-cols canvas and announce it ready.
      if (cols === 0) cols = row.length;
      else if (row.length !== cols) return false;
      if (cols > MAX_QR_DIMENSION) return false;
      for (const cell of row) {
        try { if (cell) hasDark = true; } catch { return false; }
      }
    }
    return cols > 0 && cols <= MAX_QR_DIMENSION && hasDark;
  } catch { return false; }
};

/** Single-snapshot copy of a QR matrix: every row and cell is read ONCE
 *  (whole-body guarded — any throwing read, non-array row, or oversized
 *  dimension yields null) into plain booleans. The render decision and
 *  the canvas draw both consume this ONE snapshot, so a matrix whose
 *  getters change or throw between reads can neither crash the draw nor
 *  draw a different matrix than the one that was judged usable. */
const snapshotQrMatrix = (matrix: unknown): boolean[][] | null => {
  try {
    if (!Array.isArray(matrix)) return null;
    const rowCount = matrix.length;
    if (rowCount === 0 || rowCount > MAX_QR_DIMENSION) return null;
    const out: boolean[][] = [];
    for (let r = 0; r < rowCount; r += 1) {
      const row: unknown = matrix[r];
      if (!Array.isArray(row)) return null;
      const colCount = row.length;
      if (colCount === 0 || colCount > MAX_QR_DIMENSION) return null;
      const outRow: boolean[] = [];
      for (let c = 0; c < colCount; c += 1) outRow.push(!!row[c]);
      out.push(outRow);
    }
    return out;
  } catch { return null; }
};

export const SteamAuthModal: React.FC = () => {
  const authModalOpen = useAppStore((s) => s.authModalOpen);
  const qrMatrix = useAppStore((s) => s.qrMatrix);
  const need2Fa = useAppStore((s) => s.need2Fa);
  const steamAuthError = useAppStore((s) => s.steamAuthError);
  const steamSigningIn = useAppStore((s) => s.steamSigningIn);
  const closeSteamAuthModal = useAppStore((s) => s.closeSteamAuthModal);
  const startSteamQrLogin = useAppStore((s) => s.startSteamQrLogin);
  const submitSteamCredentials = useAppStore((s) => s.submitSteamCredentials);
  const submitSteam2FaCode = useAppStore((s) => s.submitSteam2FaCode);

  const [tab, setTab] = useState<'qr' | 'password'>('qr');
  // Error-tab scoping: the store error is global with no origin tag, so a
  // failure that lands AFTER a tab switch (or a switch whose clear did not
  // take) must not show on the wrong tab. Stamp the error with the tab it
  // was first seen on AND the sign-in attempt token that produced it
  // (bumped by every runSignInAttempt / 2FA submit below): string identity
  // alone cannot tell a NEW attempt on the other tab failing with the SAME
  // message from the stale error it follows — the attempt token can, so a
  // same-string failure from a newer attempt re-stamps to its own tab.
  const seenErrorRef = useRef<{ error: string; tab: 'qr' | 'password'; attempt: number } | null>(null);
  const authAttemptRef = useRef(0);
  // Tab switch clears the shared auth error: `steamAuthError` carries no
  // origin, so a password failure left visible on the QR tab (or a QR
  // failure on the password tab) misattributes the failure. Switching
  // tabs is the user turning to a fresh method — the stale error goes.
  const switchTab = (next: 'qr' | 'password') => {
    // Only an ACTUAL tab change turns to a fresh method: re-clicking the
    // active tab must not clear (this tab's own) error.
    if (next === tab) return;
    setTab(next);
    // RETAIN the stamp with the switch: even if the store clear below does
    // not take, the stale error keeps its old-tab stamp (and attempt), so
    // it stays hidden on the new tab — dropping the stamp would re-stamp
    // the sighting onto the new tab and misattribute it. A NEW failure on
    // the new tab re-stamps via the attempt bump in runSignInAttempt (the
    // render sighting below restamps only on new error identity/attempt).
    try { useAppStore.setState({ steamAuthError: null }); } catch { /* guarded */ }
  };
  if (steamAuthError) {
    const seen = seenErrorRef.current;
    if (!seen || seen.error !== steamAuthError || seen.attempt !== authAttemptRef.current) {
      seenErrorRef.current = { error: steamAuthError, tab, attempt: authAttemptRef.current };
    }
  } else {
    seenErrorRef.current = null;
  }
  const showSteamAuthError = !!steamAuthError && seenErrorRef.current?.tab === tab;
  // Whether a QR code has actually been generated in this modal session:
  // the QR button's label keys off THIS, not any auth error (a password
  // failure must not relabel the never-generated QR button "New QR code").
  const [qrGenerated, setQrGenerated] = useState(false);
  useEffect(() => { if (qrMatrix) setQrGenerated(true); }, [qrMatrix]);
  // The label flips to "New QR code" only once an attempt has actually
  // settled (signing-in ends) or a matrix arrived — NOT at click time:
  // while an attempt is still unpublished (awaiting cancel settlement)
  // the same button is the supersede affordance and must keep reading
  // "Show QR code" so a second click can supersede it.
  const prevSigningInRef = useRef(steamSigningIn);
  useEffect(() => {
    const prev = prevSigningInRef.current;
    prevSigningInRef.current = steamSigningIn;
    if (prev && !steamSigningIn && tab === 'qr') setQrGenerated(true);
  }, [steamSigningIn, tab]);
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [verifying, setVerifying] = useState(false);
  const [twoFaCode, setTwoFaCode] = useState('');
  // A superseding sign-in attempt first awaits the previous attempt's backend
  // cancellation, during which the store reports steamSigningIn=false — the
  // tabs must stay disabled for that window too, not just while signing in.
  // Track attempts started from this modal (the only supersede source) locally.
  const [startingAttempt, setStartingAttempt] = useState(false);
  const startAttemptRef = useRef(0);
  const runSignInAttempt = (start: () => Promise<void>, focusTarget?: () => HTMLElement | null) => {
    const attempt = ++startAttemptRef.current;
    // Stamp token for the error-tab scoping above: this attempt's failure
    // (even a same-string one) belongs to the tab it started on.
    authAttemptRef.current += 1;
    setStartingAttempt(true);
    // Normalize a synchronous throw from start() into a rejected promise
    // so it still reaches the finally below (clearing startingAttempt)
    // instead of escaping before any finally attaches and stranding the
    // latch. start() itself must stay synchronous here: the heading-park
    // effects key off the store's signing-in publish that its synchronous
    // prefix drives (deferring a tick broke the mid-flight heading park).
    let startPromise: Promise<void>;
    try { startPromise = Promise.resolve(start()); } catch (err) { startPromise = Promise.reject(err); }
    // Publish a sync-throw/rejection that the store action did not already
    // surface as `steamAuthError` BEFORE the finally clears the latch: a
    // click must never silently no-op (the finally alone swallowed the
    // rejection as an unhandled void). Guarded text + guarded publish —
    // a throwing setState must not break the settle either. A superseded
    // attempt's late rejection must not overwrite the newer attempt.
    void startPromise
      .catch((err) => {
        if (attempt !== startAttemptRef.current) return;
        try { useAppStore.setState({ steamAuthError: safeErrorText(err) }); } catch { /* guarded */ }
      })
      .finally(() => {
      if (attempt !== startAttemptRef.current) return;
      setStartingAttempt(false);
      // Mirror the 2FA settle: disabling the controls drops focus to
      // <body>, so hand it back to this attempt's primary control — or,
      // when that control no longer exists (the QR button unmounts once
      // signing in / the code lands), to the modal heading/close. Never
      // steal focus the user has since put on a real control.
      if (focusTarget) window.setTimeout(() => {
        if (attempt !== startAttemptRef.current) return;
        // Recheck at fire time: a modal closed since scheduling must not be
        // refocused into (the close bump above usually catches this first).
        if (!useAppStore.getState().authModalOpen) return;
        // Heading-landed counts as stranded like <body>: the mid-flight
        // heading fallbacks below park focus on the title, and the settle
        // must still fire from there to the primary control. Any other
        // real focus placement ends the heading record without stealing.
        const headingLanded = headingLandedRef.current && document.activeElement === titleRef.current;
        if (document.activeElement !== document.body && !headingLanded) { headingLandedRef.current = false; return; }
        headingLandedRef.current = false;
        const target = focusTarget();
        // A disabled target (e.g. the password input mid-sign-in) cannot
        // take focus: fall back to the heading instead of a silent no-op.
        // The heading fallback ARMS `headingLandedRef` (like every other
        // heading park): focus actually landed on the title, so a later
        // settle must still treat the heading as stranded and refocus
        // from there instead of bailing on a "real" focus placement.
        if (target?.isConnected && !(target as HTMLInputElement).disabled) target.focus();
        else {
          const titleEl = titleRef.current;
          if (titleEl) headingLandedRef.current = true;
          (titleEl ?? closeBtnRef.current)?.focus();
        }
      }, 0);
    });
  };
  const tabsDisabled = steamSigningIn || startingAttempt || verifying;
  const qrCanvasRef = useRef<HTMLCanvasElement | null>(null);
  // 2FA submit attempts: a settling attempt may only clear verifying/refocus
  // when it is still the latest attempt (a newer submit supersedes it).
  const twoFaAttemptRef = useRef(0);

  const dialogRef = useRef<HTMLDivElement | null>(null);
  const twoFaInputRef = useRef<HTMLInputElement | null>(null);
  const passwordInputRef = useRef<HTMLInputElement | null>(null);
  const qrButtonRef = useRef<HTMLButtonElement | null>(null);
  const firstRef = useRef<HTMLButtonElement | null>(null);
  const titleRef = useRef<HTMLHeadingElement | null>(null);
  // Set when a mid-flight heading fallback lands focus on the title: the
  // settle refocus must fire from the heading too, not only from <body>.
  const headingLandedRef = useRef(false);
  const closeBtnRef = useRef<HTMLButtonElement | null>(null);
  const qrButtonHadFocusRef = useRef(false);
  const passwordHadFocusRef = useRef(false);
  // Whether focus was inside the 2FA form: when the prompt is ACKED the whole
  // form unmounts (focus drops to <body>), and the settle refocus below used
  // to bail on the now-null prompt — stranding focus outside the dialog.
  const twoFaHadFocusRef = useRef(false);
  // Whether the Verify button itself held focus: submitting from it
  // disables it at verifying start (drop to <body>), which needs its own
  // heading park — the form-level record above also covers the input,
  // whose focus verifying does not drop (readOnly only).
  const verifyButtonHadFocusRef = useRef(false);
  const prevNeed2FaRef = useRef(need2Fa);

  // Every close path also drops the local "verifying" latch, so reopening (or a new
  // 2FA prompt) never starts stuck on Verifying… from an abandoned attempt. The
  // in-flight submit still settles into the store; this only resets the local spinner.
  const close = () => {
    // Bump the sign-in attempt token: a settle/timeout from the abandoned
    // attempt must not clear the starting flag or refocus a reopened modal.
    startAttemptRef.current += 1;
    // Bump the 2FA attempt token too: an abandoned verify's settle/timeout
    // must not clear `verifying` or refocus a reopened modal (the timeout
    // rechecks this token at fire time).
    twoFaAttemptRef.current += 1;
    headingLandedRef.current = false;
    verifyButtonHadFocusRef.current = false;
    setStartingAttempt(false);
    setVerifying(false);
    // Guarded store close: a synchronous throw must not escape the click /
    // backdrop / Escape path — the local close above already completed.
    try { closeSteamAuthModal(); } catch { /* guarded: local close stands */ }
  };

  // Nothing starts on its own: the QR session begins when the user asks for it.
  useModalFocus(authModalOpen, dialogRef, close, firstRef);

  // Nothing typed here outlives the window: the component stays mounted after it closes.
  useEffect(() => {
    if (!authModalOpen) {
      // Any close path (not only close() above) abandons every in-flight
      // attempt — mirror close(): bump BOTH attempt tokens so a late
      // sign-in/2FA settle/timeout cannot clear flags or refocus a reopened
      // modal, drop the starting latch and the heading-landed record, and
      // clear the typed fields with the verifying latch.
      startAttemptRef.current += 1;
      twoFaAttemptRef.current += 1;
      headingLandedRef.current = false;
      verifyButtonHadFocusRef.current = false;
      setStartingAttempt(false);
      setUsername(''); setPassword(''); setTwoFaCode(''); setVerifying(false); setQrGenerated(false);
    }
  }, [authModalOpen]);
  // QR ready: announce via the live region (below) and keep focus on the
  // heading — the canvas swap unmounts the focused QR button, and the
  // canvas itself is not tabbable, so the heading park (not a canvas
  // focus) is the landing for a stranded focus.
  const prevQrMatrixRef = useRef(qrMatrix);
  useEffect(() => {
    const prev = prevQrMatrixRef.current;
    prevQrMatrixRef.current = qrMatrix;
    if (prev || !qrMatrix || !authModalOpen || tab !== 'qr') return;
    if (document.activeElement === document.body || document.activeElement === titleRef.current) {
      headingLandedRef.current = true;
      titleRef.current?.focus();
    }
  }, [qrMatrix, authModalOpen, tab]);
  // A new 2FA prompt (or its disappearance) is a new attempt: reset verifying with it.
  // Clear the typed code on EVERY prompt identity change, not only on
  // disappearance: a consecutive re-prompt (backend consumed the prior code
  // but rejected its format and asked again, possibly with the same text)
  // would otherwise keep the submitted code, so the next typed digit
  // appends to it and loops forever. Prompt arrival implies the backend
  // already consumed whatever was submitted for the previous prompt.
  useEffect(() => { setVerifying(false); setTwoFaCode(''); }, [need2Fa]);
  // Prompt arrival moves focus into the code field. The password→2FA form
  // swap can reuse the password input's DOM node (same type/position), so
  // React's mount-only `autoFocus` never fires there; focus explicitly
  // after the prompt commits.
  useEffect(() => {
    if (!need2Fa) return;
    // Only take focus when it is stranded (body / heading park / the token
    // fields themselves): a deliberately focused enabled control (Close,
    // focused mid-flight) must not be stolen from when the prompt lands.
    const activeEl = document.activeElement;
    if (activeEl === document.body || activeEl === titleRef.current
      || activeEl === twoFaInputRef.current || activeEl === passwordInputRef.current) {
      twoFaInputRef.current?.focus();
    }
  }, [need2Fa]);
  // The local starting flag only needs to cover the window until the store
  // publishes steamSigningIn (which then disables the tabs itself); clearing
  // it there keeps it from outliving the attempt (e.g. tabs re-enabled after
  // a mid-attempt close/reopen, where the old attempt is still pending).
  useEffect(() => { if (steamSigningIn) setStartingAttempt(false); }, [steamSigningIn]);
  // QR unmount focus fallback: starting a QR sign-in unmounts the focused
  // QR button (replaced by the generating message / the code canvas),
  // dropping focus to <body> mid-sign-in. Land on the modal heading while
  // signing in so keyboard users keep their place inside the dialog.
  useEffect(() => {
    // Park whenever the tab control's disabling drops focus to <body> at
    // signing-in start while the dialog is open — not only when the Show
    // QR button had keyboard focus (a WKWebView mouse click never focuses
    // it, so the had-focus gate left focus stranded on <body>).
    if (authModalOpen && tab === 'qr' && tabsDisabled && !qrMatrix && document.activeElement === document.body) {
      qrButtonHadFocusRef.current = false;
      headingLandedRef.current = true;
      titleRef.current?.focus();
    }
  }, [steamSigningIn, startingAttempt, qrMatrix, tab, authModalOpen]);
  // Password mid-flight heading fallback (mirror of the QR effect above):
  // submitting disables the password form at signing-in START, dropping
  // its focused control to <body> for the whole flight — land on the
  // heading at start, not only at settle.
  useEffect(() => {
    // Same unconditional park as the QR effect (autofilled credentials +
    // mouse submit never focus a form control, so a had-focus gate missed
    // exactly that flight): focus on <body> at signing-in start → heading.
    if (authModalOpen && tab === 'password' && tabsDisabled && !need2Fa && document.activeElement === document.body) {
      passwordHadFocusRef.current = false;
      headingLandedRef.current = true;
      titleRef.current?.focus();
    }
  }, [steamSigningIn, startingAttempt, need2Fa, tab, authModalOpen]);
  // 2FA acked/cleared while the dialog stays open: the 2FA form unmounts,
  // dropping its focused input to <body>. Re-park on the heading (and keep
  // the heading record armed) when focus was in that form — or already
  // heading-parked from the credentials submit — instead of stranding it.
  useEffect(() => {
    const prev = prevNeed2FaRef.current;
    prevNeed2FaRef.current = need2Fa;
    if (!prev || need2Fa || !authModalOpen) return;
    const headingParked = headingLandedRef.current && document.activeElement === titleRef.current;
    const hadTwoFaFocus = twoFaHadFocusRef.current;
    twoFaHadFocusRef.current = false;
    if (document.activeElement !== document.body && !headingParked) return;
    if (!hadTwoFaFocus && !headingParked && !headingLandedRef.current) return;
    headingLandedRef.current = true;
    (titleRef.current ?? closeBtnRef.current)?.focus();
  }, [need2Fa, authModalOpen]);
  // Verifying-start heading park: submitting the 2FA form disables the
  // Verify button; when THAT button held focus the disable drops focus to
  // <body> for the whole flight — park on the heading at start (and arm
  // headingLanded so the settle refocus can fire from the heading), like
  // the QR/password start parks above. The park is UNCONDITIONAL on
  // verifying-start (subject only to focus actually stranded on <body>):
  // a WKWebView mouse submit never focuses the Verify button, so the old
  // had-focus gate missed exactly that flight. The input keeps focus
  // under verifying (readOnly), so an input-focused submit never parks
  // (its activeElement is the input, not <body>).
  useEffect(() => {
    if (!verifying || !authModalOpen || !need2Fa) return;
    if (document.activeElement !== document.body) return;
    verifyButtonHadFocusRef.current = false;
    headingLandedRef.current = true;
    (titleRef.current ?? closeBtnRef.current)?.focus();
  }, [verifying, authModalOpen, need2Fa]);

  // Tab-switch refocus: a WKWebView mouse switch does not focus the
  // clicked tab, and the outgoing panel's focused control unmounts,
  // dropping focus to <body>. On a genuine tab change with focus stranded
  // on <body>, land on the new panel's first control (or the heading when
  // the QR panel has no button to take it).
  const prevTabRef = useRef(tab);
  useEffect(() => {
    const prevTab = prevTabRef.current;
    prevTabRef.current = tab;
    if (prevTab === tab || !authModalOpen) return;
    if (document.activeElement !== document.body) return;
    const target = tab === 'qr'
      ? (twoFaInputRef.current ?? qrButtonRef.current)
      : dialogRef.current?.querySelector<HTMLElement>('input:not(:disabled)');
    const titleEl = titleRef.current;
    const el = target && !(target as HTMLInputElement).disabled ? target : titleEl;
    // Heading fallback arms the landed record (see the settle fallback
    // above): focus on the title counts as stranded for the next settle.
    if (el && el === titleEl) headingLandedRef.current = true;
    el?.focus();
  }, [tab, authModalOpen]);

  // ONE snapshot per matrix identity, shared by the render decision below
  // and the canvas draw: usable is rechecked ON the snapshot, and the draw
  // reads only snapshot booleans — the live matrix (rows/cells/getters) is
  // never re-read after this memo.
  const qrSnapshot = useMemo(() => snapshotQrMatrix(qrMatrix), [qrMatrix]);
  // Draw-failure retry state: a null 2d context or a throwing draw flips
  // this so the render falls back to the retry button instead of a blank
  // canvas posing as a ready QR. A new matrix snapshot resets it (below),
  // and the draw effect also depends on it so the remounted canvas redraws.
  const [qrDrawFailed, setQrDrawFailed] = useState(false);
  useEffect(() => { setQrDrawFailed(false); }, [qrSnapshot]);
  useEffect(() => {
    // Whole-body guarded: any throw from the canvas/2d context aborts the
    // draw instead of escaping the effect mid-QR.
    try {
      const canvas = qrCanvasRef.current;
      if (!canvas || !qrSnapshot || !usableQrMatrix(qrSnapshot)) return;
      const ctx = canvas.getContext('2d');
      if (!ctx) { setQrDrawFailed(true); return; }

      const rows = qrSnapshot.length;
      const cols = qrSnapshot.reduce((max, row) => Math.max(max, row.length), 0);
      // Draw bound (usableQrMatrix parity, rechecked on the snapshot): an
      // oversized matrix never resizes the canvas or enters the draw loop.
      if (cols <= 0 || rows > MAX_QR_DIMENSION || cols > MAX_QR_DIMENSION) return;
      const quietZone = 4;
      const modulePx = 5;
      canvas.width = (cols + quietZone * 2) * modulePx;
      canvas.height = (rows + quietZone * 2) * modulePx;

      ctx.fillStyle = '#ffffff';
      ctx.fillRect(0, 0, canvas.width, canvas.height);

      ctx.fillStyle = '#090b12';
      for (let r = 0; r < rows; r++) {
        const row = qrSnapshot[r];
        for (let c = 0; c < cols; c++) {
          if (row[c]) {
            ctx.fillRect(
              (c + quietZone) * modulePx,
              (r + quietZone) * modulePx,
              modulePx,
              modulePx
            );
          }
        }
      }
      setQrDrawFailed(false);
    } catch { setQrDrawFailed(true); /* guarded whole-body: a failed draw leaves the retry state */ }
  }, [qrSnapshot, tab, authModalOpen, need2Fa, qrDrawFailed]);

  if (!authModalOpen) return null;

  // QR render priority: a draw failure or a corrupt/unusable matrix
  // outranks the signing-in "Generating…" state — while either stands the
  // user gets the retry button, never a stuck generating message over a
  // code that can never draw. (No matrix at all while signing in is the
  // legit generating window and keeps it.)
  const qrUsable = qrSnapshot ? usableQrMatrix(qrSnapshot) : false;
  const qrCorrupt = !qrUsable && !!qrMatrix;
  const showQrCanvas = !!qrSnapshot && qrUsable && !qrDrawFailed;
  const showQrGenerating = !showQrCanvas && steamSigningIn && !qrDrawFailed && !qrCorrupt;

  return (
    <div className="modal-backdrop" style={{ zIndex: 100 }}
      onMouseDown={(event) => { if (event.button === 0 && event.target === event.currentTarget) close(); }}>
      <div className="panel" ref={dialogRef} role="dialog" aria-modal="true" aria-labelledby="steam-auth-title"
        style={{ width: 'min(420px, calc(100vw - 32px))', maxHeight: 'calc(100vh - 32px)', overflowY: 'auto', padding: 24 }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 16 }}>
          <h3 id="steam-auth-title" ref={titleRef} tabIndex={-1} style={{ margin: 0, fontSize: 18 }}>Sign in to Steam</h3>
          <button type="button" ref={closeBtnRef} className="button" onClick={close}>
            Close
          </button>
        </div>

        <div style={{ display: 'flex', gap: 8, marginBottom: 18 }}>
          <button
            type="button"
            ref={firstRef}
            className={`button ${tab === 'qr' ? 'button-primary' : ''}`}
            aria-pressed={tab === 'qr'}
            disabled={tabsDisabled}
            style={{ flex: 1 }}
            onClick={() => switchTab('qr')}
          >
            Steam app (QR)
          </button>
          <button
            type="button"
            className={`button ${tab === 'password' ? 'button-primary' : ''}`}
            aria-pressed={tab === 'password'}
            disabled={tabsDisabled}
            style={{ flex: 1 }}
            onClick={() => switchTab('password')}
          >
            Username and code
          </button>
        </div>

        {showSteamAuthError && (
          <div role="alert" style={{ fontSize: 12, color: 'var(--danger-text)', marginBottom: 12 }}>
            {steamAuthError}
          </div>
        )}

        {/* A 2FA prompt landing during a QR attempt renders HERE too: the
            code form is the else-branch below whenever `need2Fa` stands,
            regardless of tab, so the prompt-arrival focus effect always
            has a mounted input to land on. */}
        {tab === 'qr' && !need2Fa ? (
          <div style={{ textAlign: 'center' }}>
            <p style={{ fontSize: 13, color: 'var(--text-secondary)', marginBottom: 14 }}>
              Sign in with the Steam mobile app. Steam remembers you on this computer, so you only need to sign in once.
            </p>
            {showQrCanvas ? (
              <>
                <div role="status" aria-live="polite" style={{ position: 'absolute', width: 1, height: 1, overflow: 'hidden', clip: 'rect(0 0 0 0)', clipPath: 'inset(50%)', whiteSpace: 'nowrap' }}>
                  QR code ready
                </div>
                <canvas
                  ref={qrCanvasRef}
                  role="img"
                  aria-label="Steam sign-in QR code"
                  style={{
                    borderRadius: 14,
                    boxShadow: '0 12px 32px rgba(0, 0, 0, 0.45)',
                    maxWidth: '100%',
                  }}
                />
                <p style={{ fontSize: 12, color: 'var(--text-muted)', marginTop: 10 }}>
                  Scan it with the QR scanner in the Steam app, not the camera. The code refreshes about every 20 seconds.
                </p>
              </>
            ) : showQrGenerating ? (
              <div role="status" aria-live="polite" style={{ padding: '48px 0', color: 'var(--text-muted)', fontSize: 13 }}>
                Generating Steam QR session...
              </div>
            ) : (
              <button type="button" ref={qrButtonRef} className="button button-primary"
                onFocus={() => { qrButtonHadFocusRef.current = true; }}
                onBlur={(event) => { if (event.relatedTarget instanceof Node) qrButtonHadFocusRef.current = false; }}
                onClick={() => { runSignInAttempt(() => startSteamQrLogin(), () => qrButtonRef.current); }}>
                {qrGenerated ? 'New QR code' : 'Show QR code'}
              </button>
            )}
          </div>
        ) : (
          <div>
            {!need2Fa ? (
              <form
                onFocusCapture={() => { passwordHadFocusRef.current = true; }}
                onBlurCapture={(e) => {
                  // The disable-blur at signing-in start must keep the record
                  // (the heading-fallback effect above consumes it) —
                  // including the cancel-await window (startingAttempt).
                  if (steamSigningIn || startingAttempt) return;
                  const next = e.relatedTarget as Node | null;
                  if (!(next instanceof Node && e.currentTarget.contains(next))) passwordHadFocusRef.current = false;
                }}
                onSubmit={(e) => {
                  e.preventDefault();
                  const typed = password;
                  setPassword('');
                  runSignInAttempt(() => submitSteamCredentials(username, typed), () => passwordInputRef.current ?? twoFaInputRef.current);
                }}
                style={{ display: 'flex', flexDirection: 'column', gap: 12 }}
              >
                <input
                  type="text"
                  placeholder="Steam Username"
                  aria-label="Steam username"
                  autoComplete="username"
                  disabled={tabsDisabled}
                  value={username}
                  onChange={(e) => setUsername(e.target.value)}
                  className="button"
                  style={{ width: '100%', textAlign: 'left', cursor: 'text' }}
                  required
                />
                <input
                  ref={passwordInputRef}
                  type="password"
                  placeholder="Steam Password"
                  aria-label="Steam password"
                  autoComplete="current-password"
                  disabled={tabsDisabled}
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  className="button"
                  style={{ width: '100%', textAlign: 'left', cursor: 'text' }}
                  required
                />
                <button type="submit" className="button button-primary" disabled={tabsDisabled}>
                  {steamSigningIn ? 'Signing in…' : 'Sign In'}
                </button>
              </form>
            ) : (
              <form
                onFocusCapture={() => { twoFaHadFocusRef.current = true; }}
                onBlurCapture={(e) => {
                  const next = e.relatedTarget as Node | null;
                  // Keep the record when focus strands on <body>/nowhere: the
                  // ack effect needs it to re-park the heading when the 2FA
                  // form unmounts. Only a landing on another element clears it.
                  if (next instanceof Node && next !== document.body && !(e.currentTarget.contains(next))) twoFaHadFocusRef.current = false;
                }}
                onSubmit={(e) => {
                  e.preventDefault();
                  try { useAppStore.setState({ steamAuthError: null }); } catch { /* guarded */ }
                  if (verifying) return;
                  const attempt = ++twoFaAttemptRef.current;
                  authAttemptRef.current += 1;
                  setVerifying(true);
                  void Promise.resolve().then(() => submitSteam2FaCode(twoFaCode))
                    // Publish a sync-throw/rejection the store action did
                    // not already surface, BEFORE the finally clears
                    // `verifying`: the submit must never silently no-op.
                    .catch((err) => {
                      if (attempt !== twoFaAttemptRef.current) return;
                      try { useAppStore.setState({ steamAuthError: safeErrorText(err) }); } catch { /* guarded */ }
                    })
                    .finally(() => {
                    // A newer attempt owns verifying/focus now: don't touch either.
                    if (attempt !== twoFaAttemptRef.current) return;
                    setVerifying(false);
                    window.setTimeout(() => {
                      // Recheck at fire time: a newer attempt, a closed modal,
                      // or a deliberate focus move since scheduling must not
                      // be overridden. A CLEARED prompt (acked) unmounted the
                      // form this settle belonged to: park on the heading
                      // instead of bailing with focus stranded on <body>.
                      if (attempt !== twoFaAttemptRef.current) return;
                      if (!useAppStore.getState().authModalOpen) return;
                      const headingLanded = headingLandedRef.current && document.activeElement === titleRef.current;
                      if (document.activeElement !== document.body && !headingLanded) return;
                      headingLandedRef.current = false;
                      if (useAppStore.getState().need2Fa) {
                        twoFaInputRef.current?.focus();
                      } else {
                        headingLandedRef.current = true;
                        (titleRef.current ?? closeBtnRef.current)?.focus();
                      }
                    }, 0);
                  });
                }}
                style={{ display: 'flex', flexDirection: 'column', gap: 12 }}
              >
                <div style={{ fontSize: 13, color: 'var(--info-text)' }}>{need2Fa.prompt}</div>
                <input
                  type="text"
                  placeholder={need2Fa.kind === 'email' ? 'Email Steam Guard Code' : 'Authenticator 2FA Code'}
                  aria-label={need2Fa.kind === 'email' ? 'Email Steam Guard code' : 'Authenticator code'}
                  autoComplete="one-time-code"
                  value={twoFaCode}
                  onChange={(e) => setTwoFaCode(e.target.value)}
                  className="button"
                  style={{ width: '100%', textAlign: 'center', fontFamily: 'var(--font-mono)', fontSize: 16 }}
                  ref={twoFaInputRef}
                  autoFocus
                  required
                  readOnly={verifying}
                  aria-busy={verifying}
                />
                <button type="submit" className="button button-primary" disabled={verifying}
                  onFocus={() => { verifyButtonHadFocusRef.current = true; }}
                  onBlur={(event) => { if (event.relatedTarget instanceof Node) verifyButtonHadFocusRef.current = false; }}>
                  {verifying ? 'Verifying…' : 'Verify code'}
                </button>
              </form>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
