(() => {
  const cover = document.createElement('style');
  cover.textContent = ':root { opacity: 0 !important; }';
  // While the cover (`:root{opacity:0!important}`) is in the document,
  // `getComputedStyle(root).opacity` is always 0, so the reveal fade
  // target cannot be read naively under the cover — nor reused from a
  // conceal-time capture, which predates author CSS and goes stale if
  // the root's opacity changes before reveal (round-28). Reveal reads
  // the live computed opacity with the cover temporarily neutralized
  // (`display:none`, synchronously, so no paint intervenes); see
  // `__truongpaper_reveal`.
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
  window.__truongpaper_signal_ready = () => {
    if (scheduled) return;
    scheduled = true;
    let sent = false;
    const send = () => {
      if (sent) return;
      sent = true;
      window.location.href = 'wpe://localhost/__truongpaper_ready__';
    };
    requestAnimationFrame(() => requestAnimationFrame(send));
    // A covered desktop may have throttled animation callbacks.
    setTimeout(send, 200);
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
    // Live fade target: temporarily neutralize the cover (`display:
    // none,` its `!important` rule inactive) and read the root's
    // current computed opacity — a conceal-time capture is stale when
    // author CSS (applied after the document-start conceal) sets the
    // root opacity or it changes pre-reveal, and reading under the
    // active cover yields 0 (0→0, then a pop on removal). This is all
    // synchronous, so no paint can intervene while unneutralized. Any
    // throw below (the probe read, `animate`, even `cover.remove`)
    // restores the cover's prior display and propagates, keeping the
    // page concealed for the host's retry.
    const coverStyle = cover.style;
    const priorCoverDisplay = coverStyle ? coverStyle.display : undefined;
    try {
      if (!reducedMotion) {
        if (coverStyle) coverStyle.display = 'none';
        const targetOpacity = getComputedStyle(root).opacity;
        root.animate([{ opacity: 0 }, { opacity: targetOpacity }], {
          id: 'truongpaper-reveal',
          duration: 180,
          easing: 'ease-out',
        });
      }
      cover.remove();
    } catch (err) {
      if (coverStyle) coverStyle.display = priorCoverDisplay;
      throw err;
    }
    revealedFor = { document, root };
    window.dispatchEvent(new Event('truongpaper:revealed'));
  };
})();
