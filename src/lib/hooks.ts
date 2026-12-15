import { useEffect, useState, type RefObject } from 'react';

/** Press "/" on the bare page to jump to a search box. */
export function useSlashToFocus(ref: RefObject<HTMLInputElement | null>) {
  useEffect(() => {
    // Fully guarded: every DOM/ref/event read is isolated so a throwing
    // `activeElement`/`body`/`querySelector`, a hostile ref proxy, or a
    // throwing focus() degrades to "do nothing" instead of escaping the
    // keydown listener (which would surface in the host view's boundary).
    const onKey = (event: KeyboardEvent) => {
      try {
        if (event.key !== '/' || event.metaKey || event.ctrlKey || event.altKey) return;
        let el: Element | null;
        try { el = document.activeElement; } catch { return; }
        let inEditable = false;
        try {
          inEditable = el instanceof HTMLInputElement
            || el instanceof HTMLTextAreaElement
            || (el instanceof HTMLElement && el.isContentEditable);
        } catch { return; }
        if (inEditable) return;
        // Only from <body>: inside a modal/dropdown (or with any control focused) "/" is
        // that surface's key, and stealing focus to the search box behind it is wrong.
        let body: HTMLElement | null;
        try { body = document.body; } catch { return; }
        if (el !== body) return;
        let modalOpen = false;
        try {
          modalOpen = !!document.querySelector('dialog[open], [role="dialog"], [aria-modal="true"], [role="listbox"], [role="menu"]');
        } catch { return; }
        if (modalOpen) return;
        // An OPEN inspector drawer is a modal-like surface too: "/" pressed
        // with focus on <body> behind it must not steal focus to the search
        // box under the drawer. The real drawer is always in the DOM (inert
        // + aria-hidden while closed), so presence alone is not "open": it
        // counts only outside an inert/aria-hidden subtree, in a
        // `.with-inspector` workspace, or via its open-only scrim/slot.
        try {
          modalOpen = !!document.querySelector(
            '.with-inspector .inspector-slot, .with-inspector .inspector-drawer, .inspector-scrim, .inspector-slot:not([inert]):not([aria-hidden="true"])',
          );
          if (!modalOpen) {
            const drawer: unknown = document.querySelector('.inspector-drawer');
            if (drawer && (typeof drawer === 'object' || typeof drawer === 'function')) {
              const drawerEl = drawer as Element;
              let hiddenDrawer = false;
              try {
                hiddenDrawer = typeof drawerEl.closest === 'function'
                  && !!drawerEl.closest('[inert], [aria-hidden="true"]');
              } catch { hiddenDrawer = false; }
              modalOpen = !hiddenDrawer;
            }
          }
        } catch { return; }
        if (modalOpen) return;
        // Single ref read: the element checked is the element focused.
        let target: HTMLInputElement | null;
        try { target = ref.current; } catch { return; }
        if (!target) return;
        try { event.preventDefault(); } catch { /* focus below is still attempted */ }
        try { target.focus(); } catch { /* focus is best-effort */ }
      } catch { /* a hostile event shape never escapes the listener */ }
    };
    try { document.addEventListener('keydown', onKey); } catch { /* no document events */ }
    return () => {
      try { document.removeEventListener('keydown', onKey); } catch { /* already gone */ }
    };
  }, [ref]);
}

/** False while the window is hidden (for example Studio closed to the tray). */
export function usePageVisible(): boolean {
  // Guarded reads throughout: a throwing `document.hidden` getter (or a
  // missing/throwing `document`) degrades to "visible" instead of escaping
  // the initializer/effect into render, and add/remove are each tried so a
  // throwing listener registration cannot strand the cleanup.
  const readVisible = (): boolean => {
    try { return typeof document === 'undefined' || !document.hidden; } catch { return true; }
  };
  const [visible, setVisible] = useState(readVisible);
  useEffect(() => {
    const onChange = () => setVisible(readVisible());
    // Re-read on mount: a visibility toggle between the initializer above
    // and this effect would otherwise be missed until the next change.
    onChange();
    try { document.addEventListener('visibilitychange', onChange); } catch { /* no document events */ }
    return () => {
      try { document.removeEventListener('visibilitychange', onChange); } catch { /* already gone */ }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  return visible;
}
