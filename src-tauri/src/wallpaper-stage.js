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
    // Latch only AFTER the fallible sequence below succeeds: setting it
    // first meant a throw (a null root's `animate`, a throwing
    // `matchMedia`/`cover.remove`) skipped the `revealed` dispatch yet
    // blocked every retry for this document/root, leaving the page
    // concealed. A throw here propagates with no latch recorded, so
    // the host's retry re-runs the whole reveal and dispatches once.
    cover.remove();
    if (!matchMedia('(prefers-reduced-motion: reduce)').matches) {
      root.animate([{ opacity: 0 }, { opacity: getComputedStyle(root).opacity }], {
        id: 'truongpaper-reveal',
        duration: 180,
        easing: 'ease-out',
      });
    }
    revealedFor = { document, root };
    window.dispatchEvent(new Event('truongpaper:revealed'));
  };
})();
