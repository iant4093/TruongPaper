// src/lib/useModalFocus.ts
// Keyboard behaviour shared by modal dialogs: focus moves in, Tab stays inside,
// Escape closes, and focus returns to the opener.
import { useEffect, useRef, type RefObject } from 'react';
import { hasNewerEscapeLayer, isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from './escapeStack';

const FOCUSABLE =
  'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [href], [tabindex]:not([tabindex="-1"]), summary, [contenteditable]:not([contenteditable="false"]), audio[controls], video[controls], iframe';

/** Actually tabbable right now: positive/zero tabIndex, not hidden, not inert. */
function isTabbable(el: HTMLElement): boolean {
  // The first `summary` of a `details`, `contenteditable` (unless "false") and media
  // with `controls` are tabbable by nature even though some engines report a default
  // tabIndex of -1 for them (jsdom does): admit those unless an explicit `tabindex`
  // says otherwise. Only the FIRST summary child of a details is a tab stop — later
  // summaries are ordinary (non-tabbable) content unless given an explicit tabindex.
  const contentEditableAttr = el.getAttribute('contenteditable');
  const isFirstSummary = el.tagName === 'SUMMARY'
    && el.parentElement?.tagName === 'DETAILS'
    && [...el.parentElement.children].find((child) => child.tagName === 'SUMMARY') === el;
  const naturallyTabbable =
    isFirstSummary
    || ((el.tagName === 'AUDIO' || el.tagName === 'VIDEO') && el.hasAttribute('controls'))
    || (contentEditableAttr !== null && contentEditableAttr.toLowerCase() !== 'false');
  // Nested contenteditable: an editing host inside another editing host is part
  // of that host's single tab stop, not a stop of its own — only the outermost
  // host is exposed. The NEAREST contenteditable ancestor decides: `false`
  // re-enables this element as its own host, a true/empty ancestor absorbs it.
  if (contentEditableAttr !== null && contentEditableAttr.toLowerCase() !== 'false') {
    let ancestor = el.parentElement;
    while (ancestor) {
      const ancestorAttr = ancestor.getAttribute('contenteditable');
      if (ancestorAttr !== null) {
        if (ancestorAttr.toLowerCase() !== 'false') return false;
        break;
      }
      ancestor = ancestor.parentElement;
    }
  }
  if (el.tabIndex < 0 && !(naturallyTabbable && !el.hasAttribute('tabindex'))) return false;
  // The `[tabindex]` selector branch would otherwise admit disabled controls
  // (e.g. a disabled button carrying a tabindex).
  if ((el as HTMLButtonElement).disabled || el.hasAttribute('disabled')) return false;
  try {
    if (el.matches(':disabled')) return false;
  } catch { /* selector unsupported: the checks above still apply */ }
  if (el instanceof HTMLInputElement && el.type === 'hidden') return false;
  if (el.closest('[inert]')) return false;
  // Ancestor checks `checkVisibility`/jsdom do not reliably apply, decided by computed
  // style so an author `display` override beats the `hidden` attribute: a closed
  // `<details>` shows only its first summary (everything slotted outside it is
  // hidden), a `content-visibility: hidden` subtree is not rendered, and a
  // `display: none` (incl. an un-overridden `[hidden]`) ancestor hides its subtree.
  try {
    if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
      let node: HTMLElement | null = el;
      let childOnPath: HTMLElement | null = null;
      while (node) {
        if (childOnPath && node.tagName === 'DETAILS' && !node.hasAttribute('open')) {
          const firstSummary = [...node.children].find((child) => child.tagName === 'SUMMARY');
          if (firstSummary !== childOnPath) return false;
        }
        const style = window.getComputedStyle(node) as CSSStyleDeclaration & { contentVisibility?: string };
        if (style.contentVisibility === 'hidden') return false;
        if (style.display === 'none') return false;
        if (node.hasAttribute('hidden') && style.display === '') return false;
        childOnPath = node;
        node = node.parentElement;
      }
    }
  } catch { /* keep the element: the visibility checks below still apply */ }
  const checkable = el as HTMLElement & { checkVisibility?: (options?: { checkVisibilityCSS?: boolean }) => boolean };
  if (typeof checkable.checkVisibility === 'function') {
    try {
      if (!checkable.checkVisibility({ checkVisibilityCSS: true })) return false;
    } catch { /* keep the element */ }
  } else if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
    // Fallback when `checkVisibility` is unavailable: walk the ancestor chain,
    // because an element's own computed style does not reflect a `display: none`
    // (or hidden visibility) ancestor hiding it.
    try {
      let node: HTMLElement | null = el;
      // `display: none` on any ancestor hides the whole subtree, but `visibility` is
      // overridable: the nearest ancestor-or-self that *specifies* a visibility wins,
      // so a descendant explicitly `visibility: visible` inside a hidden ancestor is
      // shown — only the first specified visibility (walking up from the element)
      // decides, and a hidden/collapse there hides the element.
      let visibilityDecided = false;
      while (node) {
        const style = window.getComputedStyle(node);
        if (style.display === 'none') return false;
        if (!visibilityDecided && style.visibility) {
          if (style.visibility === 'hidden' || style.visibility === 'collapse') return false;
          visibilityDecided = true;
        }
        node = node.parentElement;
      }
    } catch { /* keep the element */ }
  }
  return true;
}

/** Tabbable elements in tab order: positive tabIndex first (ascending), then document order. */
function tabbableIn(root: HTMLElement): HTMLElement[] {
  const items = [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter(isTabbable);
  // Radio groups (same name + same form owner): only the checked radio — or,
  // when none is checked, the first enabled one — is a tab stop; every other
  // member is reachable with arrow keys once the group has focus. Unnamed
  // radios are singleton groups and always stay. Grouping is scoped to this
  // root's candidates (disabled members are already filtered out above, so
  // "first enabled" is the first surviving member in document order).
  const radioGroups = new Map<HTMLFormElement | null, Map<string, HTMLElement[]>>();
  for (const el of items) {
    if (el instanceof HTMLInputElement && el.type === 'radio' && el.name) {
      const formKey = el.form;
      if (!radioGroups.has(formKey)) radioGroups.set(formKey, new Map());
      const byName = radioGroups.get(formKey)!;
      if (!byName.has(el.name)) byName.set(el.name, []);
      byName.get(el.name)!.push(el);
    }
  }
  const radioTabStops = new Set<HTMLElement>();
  for (const byName of radioGroups.values()) {
    for (const members of byName.values()) {
      radioTabStops.add(members.find((m) => (m as HTMLInputElement).checked) ?? members[0]);
    }
  }
  const groupFiltered = radioTabStops.size === 0
    ? items
    : items.filter((el) => !(el instanceof HTMLInputElement && el.type === 'radio' && el.name) || radioTabStops.has(el));
  return groupFiltered
    .map((el, index) => ({ el, index, rank: el.tabIndex > 0 ? el.tabIndex : Number.POSITIVE_INFINITY }))
    .sort((a, b) => (a.rank - b.rank) || (a.index - b.index))
    .map(({ el }) => el);
}

export function useModalFocus(
  active: boolean,
  dialogRef: RefObject<HTMLElement | null>,
  onClose: () => void,
  initialFocusRef?: RefObject<HTMLElement | null>,
) {
  // Read through a ref so a caller's inline function never re-runs the effect (and steals focus).
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  useEffect(() => {
    if (!active) return;
    const previous = document.activeElement as HTMLElement | null;
    const layer = pushEscapeLayer();
    const focusable = () => (dialogRef.current ? tabbableIn(dialogRef.current) : []);
    const initial = initialFocusRef?.current;
    const initialTarget = initial && dialogRef.current?.contains(initial) && isTabbable(initial)
      ? initial
      : undefined;
    (initialTarget ?? focusable()[0])?.focus();
    const onKey = (event: KeyboardEvent) => {
      // Capture phase + stopImmediatePropagation: one Escape closes only the top layer.
      if (event.key === 'Escape') {
        // An Escape that ends (or is swallowed by) an IME composition must not
        // close the dialog out from under the composing user (keyCode 229 is the
        // composition keydown in engines that do not set isComposing). Shield
        // the escape layers with stopImmediatePropagation ONLY — never
        // preventDefault: the browser's default handling is what CANCELS the
        // composition, and preventing it would strand the composing user.
        if (event.isComposing || event.keyCode === 229) {
          event.stopImmediatePropagation();
          return;
        }
        if (!isTopEscapeLayer(layer)) return; // a newer layer (a confirm dialog) owns this key press
        event.preventDefault(); event.stopPropagation(); event.stopImmediatePropagation(); closeRef.current(); return;
      }
      if (event.key !== 'Tab' || !dialogRef.current || !isTopEscapeLayer(layer)) return;
      const items = focusable();
      const dialog = dialogRef.current;
      const activeElement = document.activeElement as HTMLElement | null;
      // The focused button may have just become disabled, which drops focus to <body>: pull it back in.
      if (!dialog.contains(activeElement)) {
        event.preventDefault();
        (event.shiftKey ? items[items.length - 1] : items[0])?.focus();
        return;
      }
      if (items.length === 0) { event.preventDefault(); return; }
      // Focus inside the dialog but not on a tabbable item (the dialog container
      // itself, a `tabindex="-1"` element, a control that just stopped being
      // tabbable): contain it based on the element's position — the next tabbable
      // after it (Tab) or before it (Shift+Tab), wrapping at the edges.
      if (!items.includes(activeElement as HTMLElement)) {
        event.preventDefault();
        const active = activeElement as HTMLElement;
        const wraps = items.some((item) => item !== active);
        if (wraps) {
          const target = event.shiftKey
            ? [...items].reverse().find((item) => item !== active && !!(active.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_PRECEDING))
            : items.find((item) => item !== active && !!(active.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_FOLLOWING));
          (target ?? (event.shiftKey ? items[items.length - 1] : items[0]))?.focus();
        }
        return;
      }
      const first = items[0], last = items[items.length - 1];
      if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last.focus(); }
      else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first.focus(); }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      // A newer dialog is still open on top of this one: it owns focus, so restoring
      // the pre-dialog element here would steal focus out from under it.
      const newerOpen = hasNewerEscapeLayer(layer);
      popEscapeLayer(layer);
      if (!newerOpen && previous?.isConnected) previous.focus();
    };
  }, [active, dialogRef, initialFocusRef]);
}
