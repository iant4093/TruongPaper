import { useEffect, useState, type RefObject } from 'react';

/** Press "/" on the bare page to jump to a search box. */
export function useSlashToFocus(ref: RefObject<HTMLInputElement | null>) {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== '/' || event.metaKey || event.ctrlKey || event.altKey) return;
      const el = document.activeElement;
      if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || (el instanceof HTMLElement && el.isContentEditable)) return;
      // Only from <body>: inside a modal/dropdown (or with any control focused) "/" is
      // that surface's key, and stealing focus to the search box behind it is wrong.
      if (el !== document.body) return;
      if (document.querySelector('dialog[open], [role="dialog"], [aria-modal="true"], [role="listbox"], [role="menu"]')) return;
      if (!ref.current) return;
      event.preventDefault();
      ref.current.focus();
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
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
    try { document.addEventListener('visibilitychange', onChange); } catch { /* no document events */ }
    return () => {
      try { document.removeEventListener('visibilitychange', onChange); } catch { /* already gone */ }
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  return visible;
}
