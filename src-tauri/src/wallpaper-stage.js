(() => {
  // Native timer/frame references captured at script load (round-50):
  // this stage script runs BEFORE the playback preload's init script,
  // which replaces `window.setTimeout`/`requestAnimationFrame` with
  // host-freeze-aware wraps. The ready handshake below is host
  // plumbing, not page animation/timer work, so it must not ride
  // those wraps (a frozen timer/frame while paused would strand the
  // handshake) — it arms through these captured natives instead.
  // Captured as bare globals (the stage tests provide them only
  // there; in a browser they are the window's own), invoked below
  // with `window` as receiver, as the natives require.
  let nativeSetTimeout;
  try { nativeSetTimeout = typeof setTimeout === 'function' ? setTimeout : undefined; } catch { nativeSetTimeout = undefined; }
  let nativeRequestAnimationFrame;
  try { nativeRequestAnimationFrame = typeof requestAnimationFrame === 'function' ? requestAnimationFrame : undefined; } catch { nativeRequestAnimationFrame = undefined; }
  // Top-frame gate (round-39): conceal ONLY the top frame. This init
  // script also runs in subframes, but the host reveals only the top
  // document — a subframe concealed at opacity 0 would never be
  // revealed and stay invisible forever. `window.parent !== window`
  // means subframe (same-origin subframe's parent is the embedding
  // window; a cross-origin parent access that throws is treated the
  // same fail-safe way: skip conceal rather than risk an unrevealed
  // forever-hidden frame). A missing `parent` (exotic fake with no
  // parent info) cannot prove a subframe, so it is treated as top —
  // real browsers always expose `parent` (self-referential at top).
  let isSubframe = false;
  try {
    const parentWin = window.parent;
    isSubframe = parentWin != null && parentWin !== window;
  } catch {
    isSubframe = true;
  }
  // Entry points FIRST (round-41): `__truongpaper_signal_ready` and
  // `__truongpaper_reveal` are defined below BEFORE any conceal work
  // (`document.createElement('style')` or the initial append). Those
  // used to run first and unguarded, so a throwing `createElement`/
  // `append` aborted the whole IIFE with no handshake defined at
  // all — the host could never signal ready or reveal the page.
  // The conceal init now runs last, under its own guard (bottom of
  // this IIFE); the definitions read `cover` live at call time, so
  // defining them first costs nothing. While the cover
  // (`:root{opacity:0!important}`) is in the document,
  // `getComputedStyle(root).opacity` is always 0, so the reveal fade
  // target cannot be read naively under the cover — nor reused from a
  // conceal-time capture, which predates author CSS and goes stale if
  // the root's opacity changes before reveal (round-28). Reveal reads
  // the live computed opacity with the cover temporarily neutralized
  // (the style sheet disabled, synchronously, so no paint intervenes);
  // see `__truongpaper_reveal`.
  let cover = null;
  let scheduled = false;
  // Shared across attempts (round-32): a retry after a throwing rAF
  // request arms a second fallback timer, and both timers (and any
  // late frame) must still send exactly once.
  let sent = false;
  const sendReady = () => {
    if (sent) return;
    // Latch only AFTER the assignment succeeds (round-33, item 10):
    // setting `sent` first meant a throwing `location.href` setter
    // consumed the one send — every retry (timer, frame, host
    // re-signal) no-opped behind the latch and ready never fired.
    window.location.href = 'wpe://localhost/__truongpaper_ready__';
    sent = true;
  };
  // Armed send attempts not yet exhausted (round-40): each armed leg
  // (fallback timer / double-rAF) is one attempt. `scheduled` is
  // cleared only once every armed attempt has run and none sent, so
  // a host re-signal can re-arm — previously `scheduled` stayed
  // latched after both legs' `href` writes threw, and every retry
  // no-opped behind it with `sent` still false. A failure still
  // propagates to the leg's caller exactly as before.
  let pendingAttempts = 0;
  const noteAttemptExhausted = () => {
    pendingAttempts = Math.max(0, pendingAttempts - 1);
    if (!sent && pendingAttempts === 0) scheduled = false;
  };
  const attemptSendReady = () => {
    if (sent) {
      noteAttemptExhausted();
      return;
    }
    try {
      sendReady();
    } catch (err) {
      noteAttemptExhausted();
      throw err;
    }
    noteAttemptExhausted();
  };
  window.__truongpaper_signal_ready = () => {
    if (scheduled) return;
    // Each leg attempted independently (round-33, item 9): a throwing
    // fallback `setTimeout` must not skip the double-rAF request (and
    // vice versa) — previously the timer ran unguarded FIRST, so its
    // throw left the frame path unarmed (and, with no latch, every
    // host retry re-threw at the timer and never armed a frame).
    let firstError;
    let hasError = false;
    let armed = false;
    pendingAttempts += 1;
    try {
      // Captured-at-load native (round-50, see the top of this IIFE):
      // never the preload's later `window.setTimeout` wrap.
      if (typeof nativeSetTimeout !== 'function') throw new TypeError('setTimeout unavailable');
      nativeSetTimeout.call(window, attemptSendReady, 200);
      armed = true;
    } catch (err) {
      pendingAttempts = Math.max(0, pendingAttempts - 1);
      if (!hasError) { firstError = err; hasError = true; }
    }
    pendingAttempts += 1;
    try {
      if (typeof nativeRequestAnimationFrame !== 'function') throw new TypeError('requestAnimationFrame unavailable');
      nativeRequestAnimationFrame.call(window, () => {
        // The inner request is this leg's send attempt: if it throws,
        // the leg is exhausted unsent (round-40, via
        // `noteAttemptExhausted` in the catch) and the error still
        // propagates to the frame caller.
        try {
          nativeRequestAnimationFrame.call(window, attemptSendReady);
        } catch (err) {
          noteAttemptExhausted();
          throw err;
        }
      });
      armed = true;
    } catch (err) {
      pendingAttempts = Math.max(0, pendingAttempts - 1);
      if (!hasError) { firstError = err; hasError = true; }
    }
    // Latch only after BOTH legs were attempted, and only when at
    // least one actually armed: with a leg armed the handshake will
    // complete without a retry; with neither armed there is nothing
    // to latch behind, so the error propagates and the host's retry
    // re-runs both legs. The latch is also cleared again once every
    // armed attempt has run unsent (see `noteAttemptExhausted`), so
    // that exhausted state stays re-armable with `sent` false.
    if (!armed) throw firstError;
    scheduled = sent || pendingAttempts > 0;
  };
  // Once per document (like `__truongpaper_signal_ready`'s `scheduled`):
  // the host has several reveal paths, and dispatching twice restarted
  // the fade (a visible flash) and re-fired `truongpaper:revealed`. The
  // guard is keyed to the document (and its root) identity, so a new
  // document resets it and reveals again even if this closure somehow
  // outlives the navigation that created it.
  let revealedFor = null;
  // Re-entrancy guard (round-33, item 11): the latch is recorded only
  // AFTER the `revealed` dispatch succeeds, so a listener that calls
  // reveal synchronously from inside the dispatch must be turned away
  // by this flag instead of recursing (double fade, double dispatch).
  let revealInProgress = false;
  window.__truongpaper_reveal = () => {
    if (revealInProgress) return;
    // Arm the re-entrancy guard BEFORE reading `documentElement`
    // (round-48): that read can run an exotic accessor that calls
    // reveal again, and an unarmed guard let the inner call run a
    // whole second reveal (double fade/dispatch) before the outer
    // one resumed. Every early return/throw below disarms it again,
    // so a failed reveal stays retryable exactly as before.
    revealInProgress = true;
    let root;
    try {
      root = document.documentElement;
    } catch (err) {
      revealInProgress = false;
      throw err;
    }
    if (revealedFor && revealedFor.document === document && revealedFor.root === root) {
      revealInProgress = false;
      return;
    }
    // A null root must never latch or dispatch (round-26): under
    // prefers-reduced-motion the fade is skipped, so the old null-root
    // throw never fired and `{ root: null }` latched + dispatched —
    // the conceal observer then appended the cover to the arriving
    // root, leaving it at opacity 0 forever. Treat it like every other
    // retryable throw instead, regardless of motion preference.
    if (!root) {
      revealInProgress = false;
      throw new TypeError('Cannot reveal wallpaper: documentElement is null');
    }
    // Latch only AFTER the fallible sequence below succeeds: setting it
    // first meant a throw (a null root's `animate`, a throwing
    // `matchMedia`/`cover.remove`) skipped the `revealed` dispatch yet
    // blocked every retry for this document/root, leaving the page
    // concealed. A throw here propagates with no latch recorded, so
    // the host's retry re-runs the whole reveal and dispatches once.
    // The fallible reads and `cover.remove()` run under one guard
    // (round-26/28): removing the cover first meant a throwing
    // `matchMedia`/`getComputedStyle`/`animate` left the page uncovered
    // at full opacity with no retry able to restore the conceal. The
    // cover removes only once the reveal can proceed.
    let reducedMotion;
    try {
      reducedMotion = matchMedia('(prefers-reduced-motion: reduce)').matches;
    } catch (err) {
      revealInProgress = false;
      throw err;
    }
    // Live fade target: temporarily neutralize the cover and read the
    // root's current computed opacity — a conceal-time capture is stale
    // when author CSS (applied after the document-start conceal) sets
    // the root opacity or it changes pre-reveal, and reading under the
    // active cover yields 0 (0→0, then a pop on removal). This is all
    // synchronous, so no paint can intervene while unneutralized. Any
    // throw below (the probe read, `animate`, even `cover.remove`)
    // restores the cover's prior display/`disabled` state and
    // propagates, keeping the page concealed for the host's retry.
    // Neutralizing a `<style>` element takes `disabled = true` on the
    // element itself (round-29): `display:none` on the style element
    // does NOT deactivate its sheet — the `!important` rule stays in
    // the cascade and a live read under the cover still yields 0.
    // `display:none` is still set as well (harmless, and what simple
    // fakes key on), but `disabled` is the load-bearing neutralization
    // for a real sheet. Style-less fakes (no `style` object, no
    // `disabled` accessor) are guarded: reads/writes go through
    // try/catch so a fake that refuses them cannot break the reveal —
    // the remaining mechanism still applies.
    // Captures are guarded (round-30): a throwing `style`/`display`
    // accessor on an exotic fake must not abort the reveal before the
    // load-bearing `disabled` leg can run — each neutralization leg is
    // guarded independently below so one refusing leg cannot block the
    // other (the sheet `disabled` is the one that deactivates the CSS).
    let coverStyle;
    let priorCoverDisplay;
    let coverDisplayCaptured = false;
    try { coverStyle = cover ? cover.style : undefined; } catch { coverStyle = undefined; }
    try {
      if (coverStyle) { priorCoverDisplay = coverStyle.display; coverDisplayCaptured = true; }
    } catch {}
    let priorCoverDisabled;
    let coverDisabledCaptured = false;
    try {
      priorCoverDisabled = cover ? cover.disabled : undefined;
      coverDisabledCaptured = true;
    } catch {}
    const restoreCoverDisabled = () => {
      try {
        if (cover) cover.disabled = coverDisabledCaptured && priorCoverDisabled !== undefined
          ? priorCoverDisabled : false;
      } catch {}
    };
    // Cover re-append state (round-39): `cover.remove()` runs BEFORE the
    // `truongpaper:revealed` dispatch inside the guarded region, so a
    // throwing dispatch (or Event construction) left the cover detached
    // even though the catch restored its display/disabled — the page was
    // uncovered at full opacity with nothing for the retry to restore
    // concealment around. Capture the cover's parent/next sibling just
    // before removal (guarded: a throwing accessor or a style-less fake
    // falls back to appending to the reveal root) and re-append in the
    // catch when — and only when — the removal actually landed, so a
    // remove-throw (cover still in place) never double-appends.
    let coverParent = null;
    let coverNextSibling = null;
    let coverRemoved = false;
    const reappendCover = () => {
      if (!coverRemoved) return;
      try {
        if (coverParent && typeof coverParent.insertBefore === 'function') {
          coverParent.insertBefore(cover, coverNextSibling ?? null);
        } else if (coverParent && typeof coverParent.append === 'function') {
          coverParent.append(cover);
        } else if (root && typeof root.insertBefore === 'function') {
          root.insertBefore(cover, coverNextSibling ?? null);
        } else if (root && typeof root.append === 'function') {
          root.append(cover);
        }
      } catch {
        try { if (root && typeof root.append === 'function') root.append(cover); } catch {}
      }
    };
    try {
      if (!reducedMotion) {
        // `disabled` first (the load-bearing sheet deactivation), then
        // `display:none` — each guarded so a refusing setter on one leg
        // cannot block the other leg or the live read (round-30).
        try { if (cover) cover.disabled = true; } catch {}
        try { if (coverStyle) coverStyle.display = 'none'; } catch {}
        const targetOpacity = getComputedStyle(root).opacity;
        root.animate([{ opacity: 0 }, { opacity: targetOpacity }], {
          id: 'truongpaper-reveal',
          duration: 180,
          easing: 'ease-out',
        });
        // The read is done: re-enable the sheet before the cover node
        // is removed below (removal would make the state moot, but a
        // disabled sheet left on a kept-alive node — `remove()` threw
        // or is a no-op fake — must not stay off if the catch path
        // below restores concealment around it).
        restoreCoverDisabled();
      }
      try { coverParent = cover ? (cover.parentNode ?? null) : null; } catch { coverParent = null; }
      try { coverNextSibling = cover ? (cover.nextSibling ?? null) : null; } catch { coverNextSibling = null; }
      // Guarded (round-41): a null cover (conceal init failed before
      // creation — the page was never concealed) must not abort the
      // reveal/dispatch below.
      if (cover) {
        cover.remove();
        coverRemoved = true;
      }
      // Dispatch INSIDE the guarded region (round-33, item 11): the
      // `Event` construction / `dispatchEvent` used to run after the
      // latch was recorded and outside any guard, so a throw there
      // left the reveal latched with no dispatch ever delivered and
      // every retry a no-op. Inside, a throw restores the cover and
      // propagates with no latch, so the host retry re-runs the whole
      // reveal and dispatches exactly once.
      window.dispatchEvent(new Event('truongpaper:revealed'));
    } catch (err) {
      if (coverStyle) {
        try { coverStyle.display = coverDisplayCaptured ? priorCoverDisplay : ''; } catch {}
      }
      restoreCoverDisabled();
      // Re-append the cover when the dispatch (or anything after a
      // landed removal) threw, restoring the concealed-for-retry state
      // (round-39): display/disabled alone do nothing on a detached node.
      if (!isSubframe) reappendCover();
      revealInProgress = false;
      throw err;
    }
    // Latch only after the dispatch above succeeded.
    revealedFor = { document, root };
    revealInProgress = false;
  };
  // Conceal init LAST (round-41, see the entry-points-first note at
  // the top): `__truongpaper_signal_ready`/`__truongpaper_reveal`
  // above are already defined no matter what throws here. The whole
  // init is guarded — a throwing `createElement`, `textContent`
  // setter, `append`, or observer install only skips the conceal
  // (page simply starts unconcealed, the failure mode the host's
  // reveal/signal paths already tolerate), never the handshake.
  try {
    try {
      cover = document.createElement('style');
    } catch {
      cover = null;
    }
    if (cover) {
      try { cover.textContent = ':root { opacity: 0 !important; }'; } catch {}
    }
    const conceal = () => {
      if (isSubframe || !cover) return;
      const rootEl = document.documentElement;
      if (!rootEl) return;
      rootEl.append(cover);
    };
    try { conceal(); } catch {}
    try {
      if (!isSubframe && !document.documentElement) {
        const observer = new MutationObserver(() => {
          if (!document.documentElement) return;
          conceal();
          observer.disconnect();
        });
        observer.observe(document, { childList: true });
      }
    } catch {}
  } catch {}
})();
