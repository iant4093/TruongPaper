(() => {
  const cover = document.createElement('style');
  cover.textContent = ':root { opacity: 0 !important; }';
  const conceal = () => document.documentElement?.append(cover);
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
    // The fallible reads and the fade setup run BEFORE `cover.remove()`
    // (round-26): removing the cover first meant a throwing
    // `matchMedia`/`getComputedStyle`/`animate` left the page uncovered
    // at full opacity with no retry able to restore the conceal. The
    // cover removes only once the reveal can proceed; a throw before
    // it keeps the page concealed for the host's retry.
    const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)').matches;
    if (!reducedMotion) {
      const targetOpacity = getComputedStyle(root).opacity;
      root.animate([{ opacity: 0 }, { opacity: targetOpacity }], {
        id: 'truongpaper-reveal',
        duration: 180,
        easing: 'ease-out',
      });
    }
    cover.remove();
    revealedFor = { document, root };
    window.dispatchEvent(new Event('truongpaper:revealed'));
  };
})();
