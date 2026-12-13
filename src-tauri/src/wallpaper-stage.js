(() => {
  const cover = document.createElement('style');
  cover.textContent = ':root { opacity: 0 !important; }';
  // While the cover (`:root{opacity:0!important}`) is in the document,
  // `getComputedStyle(root).opacity` is always 0, so the reveal fade
  // target cannot be read naively under the cover — nor reused from a
  // conceal-time capture, which predates author CSS and goes stale if
  // the root's opacity changes before reveal (round-28). Reveal reads
  // the live computed opacity with the cover temporarily neutralized
  // (the style sheet disabled, synchronously, so no paint intervenes);
  // see `__truongpaper_reveal`.
  const conceal = () => {
    const rootEl = document.documentElement;
    if (!rootEl) return;
    rootEl.append(cover);
  };
  conceal();
  if (!document.documentElement) {
    const observer = new MutationObserver(() => {
      if (!document.documentElement) return;
      conceal();
      observer.disconnect();
    });
    observer.observe(document, { childList: true });
  }
  let scheduled = false;
  // Shared across attempts (round-32): a retry after a throwing rAF
  // request arms a second fallback timer, and both timers (and any
  // late frame) must still send exactly once.
  let sent = false;
  const sendReady = () => {
    if (sent) return;
    sent = true;
    window.location.href = 'wpe://localhost/__truongpaper_ready__';
  };
  window.__truongpaper_signal_ready = () => {
    if (scheduled) return;
    // Fallback FIRST (round-32): a covered desktop may have throttled
    // animation callbacks, and a throwing `requestAnimationFrame`
    // must not leave this call with no fallback armed — previously the
    // latch was set before the rAF call, so the throw skipped the
    // timer below and blocked every retry behind the latch.
    setTimeout(sendReady, 200);
    requestAnimationFrame(() => requestAnimationFrame(sendReady));
    // Latch only AFTER both requests succeeded (mirrors reveal's
    // latch-after-success): a throw above propagates with no latch, so
    // the host's retry re-runs the whole handshake.
    scheduled = true;
  };
  // Once per document (like `__truongpaper_signal_ready`'s `scheduled`):
  // the host has several reveal paths, and dispatching twice restarted
  // the fade (a visible flash) and re-fired `truongpaper:revealed`. The
  // guard is keyed to the document (and its root) identity, so a new
  // document resets it and reveals again even if this closure somehow
  // outlives the navigation that created it.
  let revealedFor = null;
  window.__truongpaper_reveal = () => {
    const root = document.documentElement;
    if (revealedFor && revealedFor.document === document && revealedFor.root === root) return;
    // A null root must never latch or dispatch (round-26): under
    // prefers-reduced-motion the fade is skipped, so the old null-root
    // throw never fired and `{ root: null }` latched + dispatched —
    // the conceal observer then appended the cover to the arriving
    // root, leaving it at opacity 0 forever. Treat it like every other
    // retryable throw instead, regardless of motion preference.
    if (!root) throw new TypeError('Cannot reveal wallpaper: documentElement is null');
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
    const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)').matches;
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
      cover.remove();
    } catch (err) {
      if (coverStyle) {
        try { coverStyle.display = coverDisplayCaptured ? priorCoverDisplay : ''; } catch {}
      }
      restoreCoverDisabled();
      throw err;
    }
    revealedFor = { document, root };
    window.dispatchEvent(new Event('truongpaper:revealed'));
  };
})();
