// "Import from computer…": copies a Wallpaper Engine item folder or a video file into the
// library through `library_import_local`, then selects the new item. The two choices live in a
// small menu so opening it never shifts the page layout.
import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { FolderInput } from 'lucide-react';
import { open } from '@tauri-apps/plugin-dialog';
import { useAppStore } from '../store/useAppStore';
import type { WallpaperItem } from '../types/ipc';

const VIDEO_FILTER = [{ name: 'Video', extensions: ['mp4', 'webm', 'mov', 'mkv'] }];

/** Busy is shared by every LocalImport instance (the Library shows two at once in its
 *  empty state): one import makes all of them inert, however they were started. */
let sharedBusy = false;
const busyListeners = new Set<() => void>();
const setSharedBusy = (value: boolean) => {
  if (sharedBusy === value) return;
  sharedBusy = value;
  busyListeners.forEach((listener) => listener());
};
const subscribeBusy = (listener: () => void) => {
  busyListeners.add(listener);
  return () => { busyListeners.delete(listener); };
};
const useSharedBusy = () => useSyncExternalStore(subscribeBusy, () => sharedBusy, () => sharedBusy);

export const LocalImport: React.FC<{
  onStatus?: (message: string | null) => void;
  /** Error channel: when given, failures go here instead of through onStatus. */
  onError?: (message: string) => void;
  /** Called with the imported item after a successful import. */
  onImported?: (item: WallpaperItem) => void;
  label?: string;
}> = ({ onStatus, onError, onImported, label = 'Import from computer…' }) => {
  const importLocalWallpaper = useAppStore((s) => s.importLocalWallpaper);
  const [choosing, setChoosing] = useState(false);
  const busy = useSharedBusy();
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const root = useRef<HTMLSpanElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  // WebKit does not focus a button on mousedown, so pressing a menu item first
  // blurs the previously focused control with relatedTarget null — before the
  // click that picks. Record pointerdowns inside the menu so that blur is
  // treated as internal instead of unmounting the menu under the press.
  const menuPointerDownRef = useRef(false);
  // Press that started inside the popover itself (vs on the trigger): a
  // drag-off release or a pointercancel after such a press closes the menu.
  const menuItemPressRef = useRef(false);

  const reportError = (message: string) => { if (onError) onError(message); else onStatus?.(message); };
  // Focus only once the trigger is enabled again (the busy render disables it),
  // and only reclaim focus that is still unsettled on <body> (or was on the
  // trigger when the import started and has not since landed on a real
  // control): an unconditional refocus would steal focus mid-interaction
  // from wherever the user has put it while the import ran.
  const refocusTrigger = (hadTriggerFocusAtStart = false) => {
    const focus = () => {
      if (document.activeElement === document.body || (hadTriggerFocusAtStart && document.activeElement === document.body)) {
        triggerRef.current?.focus();
      }
    };
    if (document.activeElement !== document.body && !hadTriggerFocusAtStart) return;
    if (typeof requestAnimationFrame === 'function') requestAnimationFrame(focus);
    else window.setTimeout(focus, 0);
  };

  useEffect(() => {
    if (!choosing) return;
    const away = (event: Event) => { if (!root.current?.contains(event.target as Node)) setChoosing(false); };
    const key = (event: KeyboardEvent) => {
      if (event.key === 'Escape') { event.stopPropagation(); setChoosing(false); triggerRef.current?.focus(); }
    };
    const pointerDown = (event: Event) => {
      const target = event.target;
      // Internal includes the TRIGGER: with focus inside the menu, a trigger
      // press blurts the focused item to null before the click — treating it
      // as internal lets that click toggle the menu closed on the first try
      // instead of closing on blur and reopening on click.
      menuPointerDownRef.current = !!(target instanceof Node && root.current?.contains(target));
      menuItemPressRef.current = !!(target instanceof Node && root.current?.querySelector('.menu-popover')?.contains(target));
    };
    const pointerUp = (event: Event) => {
      // Drag-off release: pressed in the menu, released outside it — no click
      // will land on an item, so close (and clear the flag) rather than leave
      // a stale open menu / stuck internal-blur record.
      const target = event.target;
      if (menuItemPressRef.current && target instanceof Node && !root.current?.querySelector('.menu-popover')?.contains(target)) {
        menuItemPressRef.current = false;
        menuPointerDownRef.current = false;
        setChoosing(false);
        return;
      }
      window.setTimeout(() => { menuPointerDownRef.current = false; menuItemPressRef.current = false; }, 0);
    };
    const pointerCancel = () => {
      menuPointerDownRef.current = false;
      menuItemPressRef.current = false;
      setChoosing(false);
    };
    const focusOut = (event: FocusEvent) => {
      // Tabbing past the last item (or focus leaving the popover any other way) closes it,
      // so aria-expanded never reports an open menu that focus has already left.
      // A null-relatedTarget blur caused by a pointerdown on a menu item is
      // internal (WebKit menuitem press, see menuPointerDownRef): ignore it so
      // the click still lands and picks instead of unmounting the menu first.
      if (!event.relatedTarget && menuPointerDownRef.current) return;
      if (root.current && !(event.relatedTarget instanceof Node && root.current.contains(event.relatedTarget))) setChoosing(false);
    };
    document.addEventListener('pointerdown', away);
    document.addEventListener('pointerdown', pointerDown, true);
    document.addEventListener('pointerup', pointerUp, true);
    document.addEventListener('pointercancel', pointerCancel, true);
    document.addEventListener('keydown', key, true);
    document.addEventListener('focusout', focusOut);
    return () => {
      document.removeEventListener('pointerdown', away);
      document.removeEventListener('pointerdown', pointerDown, true);
      document.removeEventListener('pointerup', pointerUp, true);
      document.removeEventListener('pointercancel', pointerCancel, true);
      document.removeEventListener('keydown', key, true);
      document.removeEventListener('focusout', focusOut);
      menuPointerDownRef.current = false;
      menuItemPressRef.current = false;
    };
  }, [choosing]);

  const pick = async (kind: 'folder' | 'video') => {
    if (busyRef.current) return;
    setChoosing(false);
    let selected: string | string[] | null;
    try {
      selected = kind === 'folder'
        ? await open({ directory: true, multiple: false, title: 'Choose a Wallpaper Engine item folder' })
        : await open({ directory: false, multiple: false, filters: VIDEO_FILTER, title: 'Choose a video' });
    } catch (err) {
      reportError(err instanceof Error ? err.message : String(err));
      triggerRef.current?.focus();
      return;
    }
    const path = Array.isArray(selected) ? selected[0] : selected;
    if (!path) { triggerRef.current?.focus(); return; }
    const hadTriggerFocusAtStart = document.activeElement === triggerRef.current;
    setSharedBusy(true);
    onStatus?.('Copying into your library…');
    try {
      const item = await importLocalWallpaper(path);
      onImported?.(item);
      onStatus?.(`Imported “${item.title}”.`);
    } catch (err) {
      reportError(err instanceof Error ? err.message : String(err));
    } finally {
      setSharedBusy(false);
      refocusTrigger(hadTriggerFocusAtStart);
    }
  };

  return (
    <span className="local-import" ref={root}>
      <button ref={triggerRef} type="button" className="button" aria-haspopup="menu" aria-expanded={choosing} disabled={busy} onClick={() => setChoosing((v) => !v)}>
        <FolderInput size={14} />{busy ? 'Importing…' : label}
      </button>
      {choosing && (
        <div className="menu-popover" role="menu" aria-label="Import from computer">
          <button type="button" role="menuitem" className="menu-item" onClick={() => void pick('folder')}>Folder with project.json</button>
          <button type="button" role="menuitem" className="menu-item" onClick={() => void pick('video')}>Video file</button>
        </div>
      )}
    </span>
  );
};
