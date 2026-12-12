// src/components/ContextMenu.tsx
// The app's own right-click menu (replaces the web view's Reload / Inspect menu): text editing
// on fields and selections, and quick wallpaper controls everywhere else.
import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ClipboardPaste, Copy, Pause, Play, Scissors, Settings, SkipForward, TextSelect } from 'lucide-react';
import { useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { endPlaybackNext, isPlaybackNextPending, tryBeginPlaybackNext } from './SourceDetails';

export interface ContextMenuItem {
  label: string;
  icon: React.ReactNode;
  run: () => void | Promise<void>;
  disabled?: boolean;
}

type Editable = HTMLInputElement | HTMLTextAreaElement;

const TEXT_INPUT_TYPES = new Set(['text', 'search', 'url', 'email', 'tel', 'password', 'number', '']);

/** The text field the click landed in, if any. */
export function editableTarget(target: EventTarget | null): Editable | null {
  if (target instanceof HTMLTextAreaElement) return target;
  if (target instanceof HTMLInputElement && TEXT_INPUT_TYPES.has(target.type)) return target;
  return null;
}

function hasSelection(field: Editable): boolean {
  try {
    return (field.selectionStart ?? 0) !== (field.selectionEnd ?? 0);
  } catch {
    return false; // number inputs have no selection API
  }
}

/** Replaces the field's selection with `text` the way typing would (React sees the change). */
function insertText(field: Editable, text: string) {
  field.focus();
  let inserted = false;
  try { inserted = document.execCommand('insertText', false, text); } catch { inserted = false; }
  if (inserted) return;
  // Number/email (and similar) inputs have no usable selection/setRangeText API:
  // reading selectionStart or calling setRangeText throws InvalidStateError
  // (or yields null) there, which used to surface as a spurious "Could not
  // paste". Fall back to writing the value directly for those; textable
  // fields keep the selection-replacing behavior above the fallback.
  try {
    const start = field.selectionStart;
    const end = field.selectionEnd;
    if (start === null || end === null) throw new Error('selection API unavailable');
    field.setRangeText(text, start, end, 'end');
  } catch {
    // Write through the NATIVE value setter, bypassing React's tracked
    // instance setter: `field.value = text` updates React's value tracker to
    // the new text, so the synthetic 'input' below reads as "unchanged" and
    // the controlled onChange never fires (a pasted number was lost, and
    // invalid number text sanitized to '' with no onChange at all).
    const descriptor = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value')
      ?? Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
    if (descriptor?.set) descriptor.set.call(field, text);
    else field.value = text;
  }
  field.dispatchEvent(new Event('input', { bubbles: true }));
}

/** Menu entries for a right-click on `target`. */
export function contextMenuItems(
  target: EventTarget | null,
  actions: { next: () => void; togglePause: () => void; paused: boolean; canNext: boolean; openSettings: () => void },
): ContextMenuItem[] {
  const items: ContextMenuItem[] = [];
  const field = editableTarget(target);
  const selected = field ? '' : window.getSelection()?.toString() ?? '';
  if (field) {
    const readOnly = field.readOnly || field.disabled;
    const some = hasSelection(field);
    // Build-time snapshot: typing/Backspace behind a mouse-opened menu (focus
    // stays in the field) must not desync Cut/Copy — at activation the field
    // is verified against this snapshot and the command aborts on drift.
    let buildValue: string | null = null;
    try { buildValue = field.value; } catch { buildValue = null; }
    let buildSelStart: number | null = null;
    let buildSelEnd: number | null = null;
    try {
      if (field.selectionStart !== null && field.selectionEnd !== null) {
        buildSelStart = field.selectionStart;
        buildSelEnd = field.selectionEnd;
      }
    } catch { buildSelStart = null; buildSelEnd = null; }
    const fieldDriftedSinceBuild = (): boolean => {
      try { if (buildValue !== null && field.value !== buildValue) return true; } catch { /* unreadable */ }
      try {
        if (buildSelStart !== null && field.selectionStart !== buildSelStart) return true;
        if (buildSelEnd !== null && field.selectionEnd !== buildSelEnd) return true;
      } catch { /* selection API unavailable */ }
      return false;
    };
    // Field Cut/Copy: check the execCommand RESULT (it returns false on
    // engines without the command, and throws on some) and fall back to
    // the async clipboard API — the selection Copy below is hardened the
    // same way. Only a total failure (both paths) toasts.
    const runFieldCommand = async (command: 'cut' | 'copy') => {
      // Entry recheck (Paste has one): the field may have detached or
      // become non-editable between menu build and the click.
      if (!field.isConnected) return;
      // Stale-build guard: the field changed since the menu was built (typing
      // behind a mouse-opened menu) — clipboard content would be wrong.
      if (fieldDriftedSinceBuild()) return;
      if (command === 'cut' && (field.readOnly || field.disabled)) return;
      field.focus();
      // Intent snapshot at start (same pattern as Paste below): after the
      // clipboard await, a detached field, a focus the user has since
      // moved, a CHANGED selection/value, or a field that stopped being
      // editable must not be written to — insertText(field, '') for Cut
      // would focus-yank the field back and delete whatever selection it
      // holds NOW (the clipboard would hold the OLD text). The body
      // exemption is gone for a not-field start: focus landing on <body>
      // from another element is a genuine move away, not a disable-drop
      // (an unchanged start focus — including an unchanged <body> — is
      // still not a loss, via the now===focusAtStart check).
      const focusAtStart = document.activeElement;
      let valueAtStart: string | null = null;
      try { valueAtStart = field.value; } catch { valueAtStart = null; }
      let selAtStart: { start: number; end: number } | null = null;
      try {
        if (field.selectionStart !== null && field.selectionEnd !== null) {
          selAtStart = { start: field.selectionStart, end: field.selectionEnd };
        }
      } catch { selAtStart = null; }
      const intentLost = (): boolean => {
        if (!field.isConnected) return true;
        if (command === 'cut' && (field.readOnly || field.disabled)) return true;
        if (valueAtStart !== null) {
          try { if (field.value !== valueAtStart) return true; } catch { /* unreadable: skip */ }
        }
        if (selAtStart) {
          try {
            if (field.selectionStart !== selAtStart.start || field.selectionEnd !== selAtStart.end) return true;
          } catch { /* selection API unavailable: skip */ }
        }
        const now = document.activeElement;
        if (now === field) return false;
        if (focusAtStart === field) return true;
        return now !== focusAtStart;
      };
      let ok = false;
      try { ok = typeof document.execCommand === 'function' && document.execCommand(command); }
      catch { ok = false; }
      if (ok) return;
      try {
        if (typeof navigator.clipboard?.writeText !== 'function') throw new Error('Clipboard is unavailable');
        const start = field.selectionStart;
        const end = field.selectionEnd;
        if (start === null || end === null) throw new Error('Could not read the selection');
        const text = field.value.slice(start, end);
        await navigator.clipboard.writeText(text);
        if (intentLost()) return;
        if (command === 'cut') insertText(field, '');
      } catch (err) {
        if (intentLost()) return;
        toast.error(err, command === 'cut' ? 'Could not cut' : 'Could not copy');
      }
    };
    items.push(
      { label: 'Cut', icon: <Scissors size={14} />, disabled: readOnly || !some || field.type === 'password', run: () => runFieldCommand('cut') },
      { label: 'Copy', icon: <Copy size={14} />, disabled: field.disabled || !some || field.type === 'password', run: () => runFieldCommand('copy') },
      {
        label: 'Paste', icon: <ClipboardPaste size={14} />, disabled: readOnly,
        run: async () => {
          if (!field.isConnected || field.readOnly || field.disabled) return;
          // Intent snapshot at start: paste only lands if the user has not
          // moved on during the clipboard await — a field that unmounted
          // (detached), stopped being editable, changed value/selection,
          // or lost focus to another control meanwhile must not be pasted
          // into (insertText would focus-yank it back and replace the NEW
          // selection), and a late rejection must not toast over whatever
          // replaced it. No body exemption for a not-field start (see
          // runFieldCommand): landing on <body> from another element is a
          // genuine move; an unchanged start focus is not a loss.
          const focusAtStart = document.activeElement;
          let valueAtStart: string | null = null;
          try { valueAtStart = field.value; } catch { valueAtStart = null; }
          let selAtStart: { start: number; end: number } | null = null;
          try {
            if (field.selectionStart !== null && field.selectionEnd !== null) {
              selAtStart = { start: field.selectionStart, end: field.selectionEnd };
            }
          } catch { selAtStart = null; }
          const intentLost = (): boolean => {
            if (!field.isConnected || field.readOnly || field.disabled) return true;
            if (valueAtStart !== null) {
              try { if (field.value !== valueAtStart) return true; } catch { /* skip */ }
            }
            if (selAtStart) {
              try {
                if (field.selectionStart !== selAtStart.start || field.selectionEnd !== selAtStart.end) return true;
              } catch { /* skip */ }
            }
            const now = document.activeElement;
            if (now === field) return false;
            if (focusAtStart === field) return true;
            return now !== focusAtStart;
          };
          try {
            if (typeof navigator.clipboard?.readText !== 'function') throw new Error('Clipboard is unavailable');
            const text = await navigator.clipboard.readText();
            if (intentLost()) return;
            // An exactly-empty clipboard is a no-op: inserting '' would run
            // insertText with an empty string and DELETE the field's current
            // selection for no gain.
            if (text === '') return;
            insertText(field, text);
          } catch (err) {
            // intentLost covers the detached case too, and also a focus
            // move during the read: a late rejection must not toast over
            // whatever replaced the field.
            if (intentLost()) return;
            toast.error(err, 'Could not paste');
          }
        },
      },
      { label: 'Select all', icon: <TextSelect size={14} />, disabled: field.disabled, run: () => { field.focus(); field.select(); } },
    );
  } else if (selected) {
    items.push({
      label: 'Copy', icon: <Copy size={14} />,
      run: async () => {
        // `navigator.clipboard` may be undefined (WebKitGTK/WKWebView
        // without the async clipboard API): accessing `.writeText` threw
        // synchronously and escaped uncaught instead of reaching the
        // "Could not copy" toast (with the menu already closed).
        try {
          if (typeof navigator.clipboard?.writeText !== 'function') throw new Error('Clipboard is unavailable');
          await navigator.clipboard.writeText(selected);
        } catch (err) { toast.error(err, 'Could not copy'); }
      },
    });
  }
  items.push(
    { label: 'Next wallpaper', icon: <SkipForward size={14} />, disabled: !actions.canNext, run: actions.next },
    { label: actions.paused ? 'Resume all' : 'Pause all', icon: actions.paused ? <Play size={14} /> : <Pause size={14} />, run: actions.togglePause },
    { label: 'Settings', icon: <Settings size={14} />, run: actions.openSettings },
  );
  return items;
}

export const ContextMenu: React.FC<{ onOpenSettings: () => void }> = ({ onOpenSettings }) => {
  const [menu, setMenu] = useState<{ x: number; y: number; items: ContextMenuItem[]; instance: number; keyboardInvoked?: boolean } | null>(null);
  // Open-instance counter: the escape-layer effect keys on this identity,
  // NOT the menu object — an in-menu right-click reposition replaces the
  // object and would otherwise pop/re-push the layer, stealing top from a
  // newer layer pushed meanwhile (Escape then closed the menu and restored
  // focus behind the newer layer).
  const menuInstanceSeqRef = useRef(0);
  const [highlight, setHighlight] = useState(-1);
  // Keyboard-active highlighting: arrow-key navigation owns the highlight
  // until a REAL pointer move, so a hovered row (mouseenter from a cursor
  // resting over the opened menu) cannot steal it — Enter/Arrows then act
  // on the keyboard-highlighted row, not the hovered one.
  const [keyboardActive, setKeyboardActive] = useState(false);
  // Latest-value mirrors for the document-level navigation handler below,
  // which runs from the menu-instance effect while focus stays on the
  // opener (the list is no longer focused on open).
  const highlightRef = useRef(-1);
  highlightRef.current = highlight;
  const menuRef = useRef(menu);
  menuRef.current = menu;
  const listRef = useRef<HTMLUListElement>(null);
  const openerRef = useRef<HTMLElement | null>(null);
  const layerRef = useRef<symbol | null>(null);
  const swallowerCleanupRef = useRef<(() => void) | null>(null);
  // Opener field snapshot at menu-build time (item: live Cut/Copy refresh).
  const buildFieldSnapshotRef = useRef<{ field: Editable; value: string; start: number | null; end: number | null } | null>(null);
  const close = useCallback(() => setMenu(null), []);
  /** Close and give keyboard focus back to whatever opened the menu. */
  const closeAndRestore = useCallback(() => {
    setMenu(null);
    // A <body> opener is NO opener (its focus() trivially "lands" on
    // <body> itself, bypassing the heading fallback below).
    const rawOpener = openerRef.current;
    const opener = rawOpener && rawOpener !== document.body && rawOpener !== document.documentElement ? rawOpener : null;
    const openerDisabled = !!opener && (opener as HTMLButtonElement).disabled === true;
    if (opener?.isConnected && !openerDisabled) {
      opener.focus();
      if (document.activeElement === opener) return;
    }
    // Fallback chain: a disabled/stale/hidden opener's focus() no-ops and
    // would strand focus on <body>. When focus is stranded (body, or the
    // unmounting menu list), land on the view heading instead.
    const active = document.activeElement;
    if (!active || active === document.body || listRef.current?.contains(active as Node)) {
      document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
    }
  }, []);

  // Live Cut/Copy refresh for mouse-opened menus: focus stays in the opener
  // field, so typing/Backspace/selection changes behind the menu drift from
  // the build snapshot. Recompute Cut/Copy disabled from CURRENT field state
  // (drifted => disabled) and return whether drifted (activation must abort).
  const refreshMenuForFieldDrift = useCallback((): boolean => {
    const snap = buildFieldSnapshotRef.current;
    if (!snap) return false;
    const field = snap.field;
    let drifted = !field.isConnected;
    try { if (field.isConnected && field.value !== snap.value) drifted = true; } catch { /* unreadable */ }
    try {
      if (snap.start !== null && field.selectionStart !== snap.start) drifted = true;
      if (snap.end !== null && field.selectionEnd !== snap.end) drifted = true;
    } catch { /* selection API unavailable */ }
    const current = menuRef.current;
    if (current && field.isConnected) {
      const hasSel = hasSelection(field);
      let changed = false;
      const nextItems = current.items.map((it) => {
        if (it.label !== 'Cut' && it.label !== 'Copy') return it;
        const disabled = drifted || field.disabled || !hasSel || field.type === 'password' || (it.label === 'Cut' && field.readOnly);
        if (it.disabled === disabled) return it;
        changed = true;
        return { ...it, disabled };
      });
      if (changed) {
        setMenu({ ...current, items: nextItems });
        const h = highlightRef.current;
        if (h >= 0 && nextItems[h]?.disabled) setHighlight(-1);
      }
    } else if (current && !field.isConnected) {
      const nextItems = current.items.map((it) => (it.label === 'Cut' || it.label === 'Copy') ? { ...it, disabled: true } : it);
      if (nextItems.some((it, i) => it.disabled !== current.items[i].disabled)) setMenu({ ...current, items: nextItems });
    }
    return drifted;
  }, []);

  // Held-key repeat swallower, armed when an Enter/Space press ACTIVATES a
  // menu item: that first press closes+unmounts the menu and restores
  // focus to the opener, so the SAME held press's auto-repeats (and, for
  // Space, its activating keyup) land on the opener — re-clicking it,
  // re-submitting its form, or inserting spaces into its field. The ul's
  // own `event.repeat` guard can never see those (the ul is gone). Watch
  // capture-phase on document: swallow repeat keydowns of the arming key
  // that target the opener, swallow the arming press's own keyup there
  // too, and remove both listeners at that keyup.
  const armRepeatSwallower = useCallback((activationKey: string) => {
    const rawOpener = openerRef.current;
    const opener = rawOpener && rawOpener !== document.body && rawOpener !== document.documentElement ? rawOpener : null;
    // Arm even with no usable opener: closeAndRestore falls back to the view
    // heading (or <body>), and the held press's repeats/keyup land there —
    // arming nothing let a held Space scroll the view.
    const fallbackHeading = (): HTMLElement | null =>
      document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]');
    const targetsOpenerOrFallback = (event: Event): boolean => {
      const target = event.target;
      if (target === document.body || target === document.documentElement || target === document) return true;
      try {
        if (typeof event.composedPath === 'function') {
          const path = event.composedPath();
          if (opener?.isConnected && path.includes(opener)) return true;
          const heading = fallbackHeading();
          if (heading && path.includes(heading)) return true;
        }
      } catch { /* fall through to the target check */ }
      const heading = fallbackHeading();
      if (heading && (target === heading || (target instanceof Node && heading.contains(target)))) return true;
      return !!opener?.isConnected && (target === opener || (target instanceof Node && opener.contains(target)));
    };
    function cleanup(): void {
      window.removeEventListener('keydown', onRepeatKeyDown, true);
      window.removeEventListener('keyup', onRepeatKeyUp, true);
      window.removeEventListener('blur', cleanup);
      window.clearTimeout(safetyTimer);
      if (swallowerCleanupRef.current === cleanup) swallowerCleanupRef.current = null;
    }
    const onRepeatKeyDown = (event: KeyboardEvent): void => {
      if (!event.repeat || event.key !== activationKey) return;
      // While armed, swallow repeats regardless of target (capture on window):
      // they are the arming press auto-repeating, wherever focus landed.
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
    };
    const onRepeatKeyUp = (event: KeyboardEvent): void => {
      if (event.key !== activationKey) return;
      if (targetsOpenerOrFallback(event)) {
        event.preventDefault();
        event.stopPropagation();
        event.stopImmediatePropagation();
      }
      cleanup();
    };
    // Safety timeout + blur cleanup: a missed keyup (Alt-Tab away and back)
    // must not leak this listener swallowing the next genuine Space keyup.
    const safetyTimer = window.setTimeout(cleanup, 5000);
    swallowerCleanupRef.current?.();
    swallowerCleanupRef.current = cleanup;
    window.addEventListener('keydown', onRepeatKeyDown, true);
    window.addEventListener('keyup', onRepeatKeyUp, true);
    window.addEventListener('blur', cleanup);
  }, []);
  // Unmount cleanup for an armed swallower (listeners live on window).
  useEffect(() => () => { swallowerCleanupRef.current?.(); }, []);

  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      event.preventDefault();
      // Capture the opener from where the click landed: a mouse right-click may not
      // focus the target first (WKWebView), so activeElement alone misses it. Walk the
      // composed path to the nearest focusable/control ancestor, else fall back.
      const pathEl = event.composedPath?.().find((n): n is Element => n instanceof Element);
      const targetEl = pathEl ?? (event.target instanceof Element ? event.target : null);
      // Keyboard-invoked context menus (Menu key / Shift+F10) carry
      // clientX/clientY 0,0 (or invalid values): anchor those to the
      // captured opener's rect instead of opening at the top-left corner.
      const anchoredCoords = (anchorEl: HTMLElement | null): { x: number; y: number; keyboardInvoked: boolean } => {
        let x = event.clientX;
        let y = event.clientY;
        const invalid = !Number.isFinite(x) || !Number.isFinite(y) || (x === 0 && y === 0);
        if (!invalid) return { x, y, keyboardInvoked: false };
        try {
          const rect = anchorEl?.getBoundingClientRect?.();
          if (rect && Number.isFinite(rect.left) && Number.isFinite(rect.top)) { x = rect.left; y = rect.top; }
        } catch { /* keep the raw coords */ }
        return { x, y, keyboardInvoked: true };
      };
      // A right-click INSIDE the already-open menu: keep the open menu and
      // its items exactly as they are (rebuilding from the menu's own
      // target would make the field entries vanish and turn selection
      // Copy into a copy of the menu label). Only reposition it.
      if (listRef.current && targetEl && listRef.current.contains(targetEl)) {
        const anchor = anchoredCoords(openerRef.current);
        setMenu((prev) => (prev ? { ...prev, x: anchor.x, y: anchor.y } : prev));
        return;
      }
      // Skip disabled controls while walking to the opener: a disabled
      // button's focus() is a no-op, so restoring to it would strand
      // focus on <body> — continue the walk above it (then the active
      // element, itself only if enabled).
      let fromTarget: HTMLElement | null = null;
      let searchFrom: Element | null = targetEl;
      while (searchFrom) {
        const candidate = searchFrom.closest?.('button, input, textarea, select, a[href], [tabindex]') as HTMLElement | null | undefined;
        if (!candidate) break;
        if ((candidate as HTMLButtonElement).disabled !== true) { fromTarget = candidate; break; }
        searchFrom = candidate.parentElement;
      }
      // A right-click lands inside the already-open menu (its own <ul> is the
      // nearest [tabindex] ancestor): never capture the menu subtree as opener,
      // or restoring focus would target the unmounting menu. Keep the old opener.
      const inOwnMenu = !!fromTarget && !!listRef.current?.contains(fromTarget);
      const activeEl = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      // <body>/<html> as the captured opener counts as NONE: focusing
      // <body> "succeeds" (activeElement === opener) while stranding
      // focus there — closeAndRestore must fall through to the heading.
      const usableFromTarget = fromTarget && fromTarget !== document.body && fromTarget !== document.documentElement ? fromTarget : null;
      const usableActive = activeEl && activeEl !== document.body && activeEl !== document.documentElement
        && (activeEl as HTMLButtonElement).disabled !== true ? activeEl : null;
      openerRef.current = inOwnMenu
        ? openerRef.current
        : usableFromTarget ?? usableActive;
      const s = useAppStore.getState();
      const monitor = s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0];
      const kind = monitor?.activeSource.kind;
      const paused = s.monitors.length > 0 && s.monitors.every((m) => m.userPaused);
      const items = contextMenuItems(event.target, {
        // Disabled while a shared Next advance is already in flight for
        // this monitor (another surface owns it): choosing it would
        // silently no-op at the claim instead of advancing.
        canNext: !!monitor && (kind === 'photo_api' || kind === 'playlist') && !isPlaybackNextPending(monitor.monitorId),
        next: () => {
          if (!monitor) return;
          // Shared per-monitor Next claim (SourceDetails registry): a Next
          // already in flight from the drawer/PlaybackBar must not be
          // double-advanced by this menu.
          const claim = tryBeginPlaybackNext(monitor.monitorId);
          if (claim === null) return;
          s.playbackNext(monitor.monitorId)
            .catch((err) => toast.error(err, 'Could not go to the next one'))
            .finally(() => endPlaybackNext(monitor.monitorId, claim));
        },
        paused,
        togglePause: () => { s.setPlaybackPaused(!paused).catch((err) => toast.error(err, 'Could not change playback')); },
        openSettings: onOpenSettings,
      });
      const buildField = editableTarget(event.target);
      if (buildField) {
        let snapValue = '';
        try { snapValue = buildField.value; } catch { snapValue = ''; }
        let snapStart: number | null = null;
        let snapEnd: number | null = null;
        try {
          if (buildField.selectionStart !== null && buildField.selectionEnd !== null) {
            snapStart = buildField.selectionStart;
            snapEnd = buildField.selectionEnd;
          }
        } catch { snapStart = null; snapEnd = null; }
        buildFieldSnapshotRef.current = { field: buildField, value: snapValue, start: snapStart, end: snapEnd };
      } else {
        buildFieldSnapshotRef.current = null;
      }
      setHighlight(-1);
      setKeyboardActive(false);
      menuInstanceSeqRef.current += 1;
      const anchor = anchoredCoords(openerRef.current ?? (targetEl instanceof HTMLElement ? targetEl : null));
      setMenu({ x: anchor.x, y: anchor.y, items, instance: menuInstanceSeqRef.current, keyboardInvoked: anchor.keyboardInvoked });
    };
    document.addEventListener('contextmenu', onContextMenu);
    return () => document.removeEventListener('contextmenu', onContextMenu);
  }, [onOpenSettings]);

  // Keep the menu inside the window.
  useLayoutEffect(() => {
    const list = listRef.current;
    if (!menu || !list) return;
    const rect = list.getBoundingClientRect();
    const x = Math.min(menu.x, window.innerWidth - rect.width - 4);
    const y = Math.min(menu.y, window.innerHeight - rect.height - 4);
    list.style.left = `${Math.max(4, x)}px`;
    list.style.top = `${Math.max(4, y)}px`;
    // No list.focus() for MOUSE opens: moving focus off the opener blurs
    // its field, firing blur-commits (e.g. a PageJump draft commits on a
    // right-click). Focus stays on the opener and navigation keys are
    // handled document-wide below (plus the ul's own handler inside the
    // list), with aria-activedescendant tracking the highlight. Only a
    // KEYBOARD-invoked open (0,0/invalid coords) moves focus to the list.
    if (menu.keyboardInvoked) {
      // Editable openers keep focus too (document handler covers nav): focusing
      // the list would blur-commit the field behind the menu.
      const opener = openerRef.current;
      const activeEl = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      const editableOpener = (opener !== null && (editableTarget(opener) !== null || opener.isContentEditable))
        || (activeEl !== null && editableTarget(activeEl) !== null);
      if (!editableOpener) list.focus();
    }
  }, [menu]);

  const menuInstance = menu?.instance ?? null;
  useEffect(() => {
    if (menuInstance === null) return;
    const onPointer = (event: PointerEvent) => {
      if (!listRef.current?.contains(event.target as Node)) close();
    };
    // Escape is layer-ordered via the shared escape stack (modals, dropdowns,
    // color pickers): this menu closes on Escape only while it is the top
    // layer, whatever the capture registration order is. Tab still always
    // closes+restores (focus is leaving the menu either way).
    const layer = pushEscapeLayer(listRef.current);
    layerRef.current = layer;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        if (!isTopEscapeLayer(layer)) return;
        event.preventDefault();
        event.stopPropagation();
        // One Escape closes only the top layer: same-node capture listeners
        // (e.g. an open dropdown's) must not also fire for this keypress.
        event.stopImmediatePropagation();
        closeAndRestore();
      } else if (event.key === 'Tab') {
        // Tab is layer-gated like Escape: while a newer layer owns the
        // keyboard, this menu must not close/restore focus underneath it.
        if (!isTopEscapeLayer(layer)) return;
        event.preventDefault();
        closeAndRestore();
      }
    };
    // Navigation/activation for keys landing OUTSIDE the list (focus stays
    // on the opener now — see the layout effect): the ul's own React
    // handler below owns events inside the list, so this handler stands
    // down there to avoid handling one press twice. Layer-gated like the
    // ul handler.
    const onNavKey = (event: KeyboardEvent) => {
      const key = event.key;
      const isNav = key === 'ArrowDown' || key === 'ArrowUp' || key === 'Home' || key === 'End';
      const isActivation = key === 'Enter' || key === ' ' || key === 'Spacebar';
      if (!isNav && !isActivation) return;
      // Modified / IME-composing presses belong to the opener field.
      if (event.ctrlKey || event.metaKey || event.altKey || event.isComposing) return;
      if (!isTopEscapeLayer(layer)) return;
      const target = event.target;
      if (target instanceof Node && listRef.current?.contains(target)) return;
      const currentMenu = menuRef.current;
      if (!currentMenu) return;
      event.preventDefault();
      event.stopPropagation();
      if (isActivation) {
        if (event.repeat) return;
        const item = currentMenu.items[highlightRef.current];
        if (item && !item.disabled) {
          closeAndRestore();
          armRepeatSwallower(key);
          void item.run();
        }
        return;
      }
      setKeyboardActive(true);
      const enabledNow = currentMenu.items.map((it, i) => (it.disabled ? -1 : i)).filter((i) => i >= 0);
      if (enabledNow.length === 0) return;
      if (key === 'Home') { setHighlight(enabledNow[0]); return; }
      if (key === 'End') { setHighlight(enabledNow[enabledNow.length - 1]); return; }
      const at = enabledNow.indexOf(highlightRef.current);
      const step = key === 'ArrowDown' ? 1 : -1;
      setHighlight(at < 0 ? enabledNow[step === 1 ? 0 : enabledNow.length - 1]
        : enabledNow[(at + step + enabledNow.length) % enabledNow.length]);
    };
    const capturedSnap = buildFieldSnapshotRef.current;
    const onFieldDriftEvent = () => { refreshMenuForFieldDrift(); };
    document.addEventListener('input', onFieldDriftEvent, true);
    document.addEventListener('selectionchange', onFieldDriftEvent);
    window.addEventListener('pointerdown', onPointer, true);
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('keydown', onNavKey, true);
    window.addEventListener('blur', close);
    window.addEventListener('resize', close);
    document.addEventListener('scroll', close, true);
    return () => {
      popEscapeLayer(layer);
      if (layerRef.current === layer) layerRef.current = null;
      document.removeEventListener('input', onFieldDriftEvent, true);
      document.removeEventListener('selectionchange', onFieldDriftEvent);
      if (buildFieldSnapshotRef.current === capturedSnap) buildFieldSnapshotRef.current = null;
      window.removeEventListener('pointerdown', onPointer, true);
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('keydown', onNavKey, true);
      window.removeEventListener('blur', close);
      window.removeEventListener('resize', close);
      document.removeEventListener('scroll', close, true);
    };
  }, [menuInstance, close, closeAndRestore, armRepeatSwallower, refreshMenuForFieldDrift]);

  if (!menu) return null;
  const enabled = menu.items.map((item, i) => (item.disabled ? -1 : i)).filter((i) => i >= 0);
  const run = (item: ContextMenuItem, activationKey?: string) => {
    if (item.disabled) return;
    // Verify-and-abort: field drifted since build — refresh items and don't
    // act on stale Cut/Copy state.
    if ((item.label === 'Cut' || item.label === 'Copy') && refreshMenuForFieldDrift()) return;
    // Restore focus like Escape/Tab do; the action itself may move focus on (e.g. paste
    // into a field), which then wins because it runs after the restore.
    closeAndRestore();
    // Keyboard activation: swallow this held press's repeats (and its
    // Space keyup) if they land on the restored opener.
    if (activationKey) armRepeatSwallower(activationKey);
    void item.run();
  };
  const onKeyDown = (event: React.KeyboardEvent) => {
    // Every key this handler acts on is escape-layer-gated: while a newer
    // layer owns the keyboard, Arrow/Home/End navigation and Enter/Space
    // activation must not move/close this menu underneath it either (the
    // capture handler already stood down for Escape/Tab).
    if (layerRef.current && !isTopEscapeLayer(layerRef.current)) return;
    if (event.key === 'Escape' || event.key === 'Tab') {
      event.preventDefault(); closeAndRestore(); return;
    }
    // Modified / IME-composing presses are not menu navigation/activation.
    if (event.ctrlKey || event.metaKey || event.altKey || event.nativeEvent.isComposing) return;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp' || event.key === 'Home' || event.key === 'End') {
      event.preventDefault();
      setKeyboardActive(true);
      if (enabled.length === 0) return;
      if (event.key === 'Home') { setHighlight(enabled[0]); return; }
      if (event.key === 'End') { setHighlight(enabled[enabled.length - 1]); return; }
      const at = enabled.indexOf(highlight);
      const step = event.key === 'ArrowDown' ? 1 : -1;
      // From no highlight, Down starts at the first item and Up at the last.
      setHighlight(at < 0 ? enabled[step === 1 ? 0 : enabled.length - 1]
        : enabled[(at + step + enabled.length) % enabled.length]);
    }
    // Enter/Space are activation keys whether or not anything is
    // highlighted: always preventDefault (a no-highlight Space otherwise
    // scrolls the focused <ul>, and the capture scroll listener closes
    // the menu); only a highlighted item actually runs.
    if (event.key === 'Enter' || event.key === ' ' || event.key === 'Spacebar') {
      event.preventDefault();
      // Held-key auto-repeat must not re-activate: the first press already
      // ran and closed+restored focus to the opener, so a repeat landing
      // there would activate the opener (double action).
      if (event.repeat) return;
      if (highlight >= 0) run(menu.items[highlight], event.key);
    }
  };
  // A REAL pointer move ends keyboard ownership AND syncs the highlight to
  // the row being entered: clearing the flag alone left the keyboard row
  // highlighted, so the following mouseenter (same batch, stale closure)
  // was ignored and Enter ran the keyboard row instead of the hovered one.
  const syncHighlightFromPointer = (event: React.PointerEvent | React.MouseEvent) => {
    setKeyboardActive(false);
    const row = (event.target as Element | null)?.closest?.('li[data-menu-index]');
    if (!row) return;
    const idx = Number(row.getAttribute('data-menu-index'));
    if (!Number.isInteger(idx) || idx < 0 || idx >= menu.items.length) return;
    setHighlight(menu.items[idx].disabled ? -1 : idx);
  };
  return (
    <ul ref={listRef} role="menu" aria-label="Context menu" tabIndex={-1} className="dropdown-menu context-menu"
      aria-activedescendant={highlight >= 0 ? `context-menu-item-${highlight}` : undefined}
      data-keyboard-active={keyboardActive || undefined}
      onPointerMove={syncHighlightFromPointer} onMouseMove={syncHighlightFromPointer}
      style={{ left: menu.x, top: menu.y }} onKeyDown={onKeyDown}>
      {menu.items.map((item, i) => (
        <React.Fragment key={item.label}>
          {/* Text editing above, wallpaper controls below. */}
          {item.label === 'Next wallpaper' && i > 0 && <li role="separator" className="context-menu-separator" />}
          <li id={`context-menu-item-${i}`} data-menu-index={i} role="menuitem" aria-disabled={item.disabled || undefined}
            className={`${i === highlight ? 'is-highlighted' : ''}${item.disabled ? ' is-disabled' : ''}`}
            onMouseEnter={() => { if (!keyboardActive) setHighlight(item.disabled ? -1 : i); }}
            onClick={() => run(item)}>
            <span className="context-menu-label">{item.icon}{item.label}</span>
          </li>
        </React.Fragment>
      ))}
    </ul>
  );
};
