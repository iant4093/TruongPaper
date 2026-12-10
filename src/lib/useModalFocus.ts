// src/lib/useModalFocus.ts
// Keyboard behaviour shared by modal dialogs: focus moves in, Tab stays inside,
// Escape closes, and focus returns to the opener.
import { useEffect, useRef, type RefObject } from 'react';
import { hasNewerEscapeLayer, isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from './escapeStack';

const FOCUSABLE =
  'button:not(:disabled), input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [href], area[href], [tabindex]:not([tabindex="-1"]), summary, details, [contenteditable]:not([contenteditable="false"]), audio[controls], video[controls], iframe';

/** Realm-safe element checks: elements from an iframe's document fail
 *  `instanceof` against this realm's constructors, so resolve the constructor
 *  from the element's own `ownerDocument.defaultView`. */
function isInputElement(el: HTMLElement): el is HTMLInputElement {
  const Ctor = el.ownerDocument?.defaultView?.HTMLInputElement
    ?? (typeof HTMLInputElement !== 'undefined' ? HTMLInputElement : undefined);
  return Ctor ? el instanceof Ctor : false;
}

function isIframeElement(el: HTMLElement): el is HTMLIFrameElement {
  const Ctor = el.ownerDocument?.defaultView?.HTMLIFrameElement
    ?? (typeof HTMLIFrameElement !== 'undefined' ? HTMLIFrameElement : undefined);
  return Ctor ? el instanceof Ctor : false;
}

/** Strict integer parse of the `tabindex` attribute: only an optional sign and
 *  digits (HTML ASCII whitespace may surround them) is a valid integer; anything
 *  else (`""`, `"abc"`, `"1.5"`, `"2x"`) is invalid and counts as absent, exactly
 *  like a missing attribute — never trust the reflected `tabIndex` for it. */
function parsedTabIndex(el: HTMLElement): number | null {
  const attr = el.getAttribute('tabindex');
  if (attr === null || !/^[ \t\n\f\r]*[+-]?\d+[ \t\n\f\r]*$/.test(attr)) return null;
  const value = Number.parseInt(attr, 10);
  return Number.isFinite(value) ? value : null;
}


/** The `<img>` whose `usemap` references this area's `<map>`, if any. The reference
 *  is the fragment after the FIRST `#` in the `usemap` value, and resolves to the
 *  first `<map>` in tree order whose `id` OR `name` equals that fragment (an area in
 *  a later duplicate map is not referenced). */
function referencingImgForArea(el: HTMLElement): HTMLElement | null {
  if (el.tagName !== 'AREA' || !el.hasAttribute('href')) return null;
  let mapNode: HTMLElement | null = el.parentElement;
  while (mapNode && mapNode.tagName !== 'MAP') mapNode = mapNode.parentElement;
  if (!mapNode) return null;
  const doc = el.ownerDocument;
  if (!doc) return null;
  const maps = [...doc.querySelectorAll('map')];
  for (const img of doc.querySelectorAll('img')) {
    const usemap = img.getAttribute('usemap');
    if (usemap === null) continue;
    const hashAt = usemap.indexOf('#');
    if (hashAt < 0) continue;
    const fragment = usemap.slice(hashAt + 1);
    if (!fragment) continue;
    const firstMatchingMap = maps.find(
      (candidate) => candidate.id === fragment || candidate.getAttribute('name') === fragment,
    );
    if (firstMatchingMap === mapNode) return img as HTMLElement;
  }
  return null;
}

/** An `<area href>` is a tab stop only when it sits in a `<map>` that some
 *  `<img usemap>` in the same document references (the spec's referenced-map rule). */
function isAreaInReferencedMap(el: HTMLElement): boolean {
  return referencingImgForArea(el) !== null;
}

type ContentEditableState = 'host' | 'false';

/** The valid specified state of a `contenteditable` attribute, or null when it
 *  does not specify one: only `""`/`"true"`/`"plaintext-only"` are editing-host
 *  states and only `"false"` is the false state (all ASCII case-insensitive).
 *  Any other value is invalid and INHERITS, exactly like a missing attribute. */
function specifiedContentEditableState(el: HTMLElement): ContentEditableState | null {
  const attr = el.getAttribute('contenteditable');
  if (attr === null) return null;
  const value = attr.toLowerCase();
  if (value === '' || value === 'true' || value === 'plaintext-only') return 'host';
  if (value === 'false') return 'false';
  return null;
}

/** Effective editing-host state: the nearest ancestor-or-self with a VALID
 *  specified state decides; invalid/missing values inherit past themselves. */
function isEditingHost(el: HTMLElement): boolean {
  let node: HTMLElement | null = el;
  while (node) {
    const state = specifiedContentEditableState(node);
    if (state) return state === 'host';
    node = node.parentElement;
  }
  return false;
}

/** Whether an ancestor (excluding `el` itself) is an editing host, by the same
 *  nearest-valid-state walk: a nearer `"false"` island breaks the host. */
function hasEditingHostAncestor(el: HTMLElement): boolean {
  let node = el.parentElement;
  while (node) {
    const state = specifiedContentEditableState(node);
    if (state) return state === 'host';
    node = node.parentElement;
  }
  return false;
}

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
  // Only a valid host state (own, or inherited through invalid/missing values)
  // makes the element itself naturally tabbable — and only when it carries the
  // attribute: a plain descendant of a host is part of that host's one stop,
  // not a stop of its own. An invalid value with no host ancestor inherits
  // non-host, and a valid `"false"` is not a host at all.
  const editingHost = contentEditableAttr !== null && isEditingHost(el);
  // A `details` with no `summary` child has a synthesized default summary as its
  // first child conceptually, and that summary is a tab stop; the `details`
  // element itself stands in for it here. A `details` WITH a summary contributes
  // its first summary (below) and is not a stop of its own.
  const isSummarylessDetails = el.tagName === 'DETAILS'
    && ![...el.children].some((child) => child.tagName === 'SUMMARY');
  const parsedTab = parsedTabIndex(el);
  const hasTabIndex = parsedTab !== null;
  const tabIndexAttr = el.getAttribute('tabindex');
  const invalidTabIndex = tabIndexAttr !== null && parsedTab === null;
  const naturallyTabbable =
    isFirstSummary
    || isSummarylessDetails
    || ((el.tagName === 'AUDIO' || el.tagName === 'VIDEO') && el.hasAttribute('controls'))
    || editingHost
    || el.tagName === 'IFRAME'
    || ['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA'].includes(el.tagName)
    || (el.tagName === 'A' && el.hasAttribute('href'))
    || (el.tagName === 'AREA' && isAreaInReferencedMap(el));
  // A non-host contenteditable element (valid `"false"`, or an invalid value
  // inheriting non-host) on an element with no other natural tabbability is
  // not a stop on the attribute's account alone — only an explicit tabindex
  // (checked below) can still make it one. This also guards engines whose
  // default tabIndex for such an element is not -1.
  const NATIVELY_TABBABLE = new Set(['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA', 'SUMMARY']);
  if (contentEditableAttr !== null && !editingHost && !hasTabIndex
    && !NATIVELY_TABBABLE.has(el.tagName)
    && el.tagName !== 'IFRAME'
    && !isSummarylessDetails
    && !(el.tagName === 'AREA' && isAreaInReferencedMap(el))
    && !(el.tagName === 'A' && el.hasAttribute('href'))
    && !((el.tagName === 'AUDIO' || el.tagName === 'VIDEO') && el.hasAttribute('controls'))) {
    return false;
  }
  // Only the FIRST summary of a `details` is a natural tab stop (per spec); a
  // later summary — or a summary outside any `details` — is ordinary content
  // unless an explicit valid tabindex makes it one.
  if (el.tagName === 'SUMMARY' && !isFirstSummary && !hasTabIndex) return false;
  // Any descendant of an editing host is part of that host's single tab stop,
  // not a stop of its own — `a[href]`, buttons, a nested host alike — unless it
  // carries its own valid explicit tabindex (0/positive). The NEAREST VALID
  // ancestor state decides (invalid values inherit past themselves): a nearer
  // `"false"` island breaks the host and re-enables its descendants.
  if (hasEditingHostAncestor(el) && !(parsedTab !== null && parsedTab >= 0)) return false;
  if (invalidTabIndex) {
    // An invalid `tabindex` (`""`, `"abc"`, `"1.5"`) counts as absent: only an
    // element tabbable by nature passes (an href-less `<a tabindex="">` is not,
    // whatever the engine's reflected tabIndex for the invalid value be).
    if (!naturallyTabbable) return false;
  } else if ((parsedTab ?? el.tabIndex) < 0 && !(naturallyTabbable && !hasTabIndex)) return false;
  // The `[tabindex]` selector branch would otherwise admit disabled controls
  // (e.g. a disabled button carrying a tabindex). The `disabled` attribute only
  // disables form controls — on an `a[href]` or a `summary` it has no effect.
  if (['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA'].includes(el.tagName)
    && ((el as HTMLButtonElement).disabled || el.hasAttribute('disabled'))) return false;
  try {
    if (el.matches(':disabled')) return false;
  } catch { /* selector unsupported: the checks above still apply */ }
  if (isInputElement(el) && el.type === 'hidden') return false;
  if (el.closest('[inert]')) return false;
  // An `<area>` has no rendering of its own: its visibility is that of the `<img>`
  // whose `usemap` references its map (computed display/visibility of the img and
  // its ancestors), never the area's own computed style.
  const visibilityEl = el.tagName === 'AREA' ? (referencingImgForArea(el) ?? el) : el;
  // Ancestor checks `checkVisibility`/jsdom do not reliably apply, decided by computed
  // style so an author `display` override beats the `hidden` attribute: a closed
  // `<details>` shows only its first summary (everything slotted outside it is
  // hidden), a `content-visibility: hidden` subtree is not rendered, and a
  // `display: none` (incl. an un-overridden `[hidden]`) ancestor hides its subtree.
  try {
    if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
      let node: HTMLElement | null = visibilityEl;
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
  const checkable = visibilityEl as HTMLElement & { checkVisibility?: (options?: { checkVisibilityCSS?: boolean }) => boolean };
  if (typeof checkable.checkVisibility === 'function') {
    try {
      if (!checkable.checkVisibility({ checkVisibilityCSS: true })) {
        // `display: contents` generates no box of its own, so the box-based
        // checkVisibility result must not hide it: its ancestors (already walked
        // above) decide. A contents control is tabbable.
        let isContents = false;
        try {
          isContents = typeof window !== 'undefined' && typeof window.getComputedStyle === 'function'
            && window.getComputedStyle(visibilityEl).display === 'contents';
        } catch { /* keep the visibility verdict */ }
        if (!isContents) return false;
      }
    } catch { /* keep the element */ }
  } else if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
    // Fallback when `checkVisibility` is unavailable: walk the ancestor chain,
    // because an element's own computed style does not reflect a `display: none`
    // (or hidden visibility) ancestor hiding it.
    try {
      let node: HTMLElement | null = visibilityEl;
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

/** Focusable candidates in flat-tree order: the root itself first, then descendants
 *  walking the composed tree — shadow-root children for hosts, assigned nodes (in
 *  order) for slots, light children otherwise. */
function collectFocusable(root: HTMLElement): HTMLElement[] {
  const out: HTMLElement[] = [];
  const seen = new Set<Element>();
  const visit = (node: Element): void => {
    if (seen.has(node)) return;
    seen.add(node);
    try {
      if (node.matches(FOCUSABLE)) out.push(node as HTMLElement);
    } catch { /* selector unsupported on this node: still traverse below */ }
    const el = node as HTMLElement;
    if (el.tagName === 'SLOT') {
      let assigned: Node[] = [];
      try {
        const slot = el as unknown as HTMLSlotElement;
        if (typeof slot.assignedNodes === 'function') assigned = slot.assignedNodes({ flatten: true });
      } catch { assigned = []; }
      if (assigned.length > 0) {
        for (const child of assigned) {
          if (child.nodeType === 1) visit(child as Element);
        }
        return;
      }
      // No assigned nodes: fall through to the slot's own (fallback) children.
    }
    let shadow: ShadowRoot | null = null;
    try { shadow = el.shadowRoot ?? null; } catch { shadow = null; }
    if (shadow) {
      for (const child of [...shadow.children]) visit(child);
      return;
    }
    for (const child of [...el.children]) visit(child);
  };
  visit(root);
  return out;
}

/** Tabbable elements in tab order: positive tabIndex first (ascending), then document order. */
function tabbableIn(root: HTMLElement): HTMLElement[] {
  const items = collectFocusable(root).filter(isTabbable);
  // Radio groups (same name + same form owner): only the checked radio — or,
  // when none is checked, the first enabled one — is a tab stop; every other
  // member is reachable with arrow keys once the group has focus. Unnamed
  // radios are singleton groups and always stay. The representative is chosen
  // from the FULL group in the document, but it must be keyboard-focusable:
  // the checked radio only when it is itself tabbable, else the first tabbable
  // member there — a checked-but-disabled/hidden representative carries no stop.
  const radioGroups = new Map<HTMLFormElement | null, Map<string, HTMLElement[]>>();
  for (const el of items) {
    if (isInputElement(el) && el.type === 'radio' && el.name) {
      const formKey = el.form;
      if (!radioGroups.has(formKey)) radioGroups.set(formKey, new Map());
      const byName = radioGroups.get(formKey)!;
      if (!byName.has(el.name)) byName.set(el.name, []);
      byName.get(el.name)!.push(el);
    }
  }
  const radioTabStops = new Set<HTMLElement>();
  for (const [formKey, byName] of radioGroups) {
    for (const [name, members] of byName) {
      let representative: HTMLElement | undefined;
      const doc = members[0].ownerDocument;
      const fullMembers = doc
        ? [...doc.querySelectorAll<HTMLInputElement>('input[type="radio"]')]
          .filter((candidate) => candidate.name === name && candidate.form === formKey)
        : [];
      if (fullMembers.length > 0) {
        // The representative must be keyboard-focusable: the checked radio only
        // when it is itself tabbable (not disabled/hidden/inert/tabindex=-1);
        // otherwise the first tabbable member carries the group's stop.
        const focusableMembers = fullMembers.filter((m) => isTabbable(m));
        representative = focusableMembers.find((m) => m.checked) ?? focusableMembers[0];
      } else {
        representative = members.find((m) => (m as HTMLInputElement).checked) ?? members[0];
      }
      if (representative && members.includes(representative)) radioTabStops.add(representative);
    }
  }
  // Filter unconditionally (no empty-set shortcut): when the sole group's
  // representative lives OUTSIDE this root, no in-root radio is a stop — filtering
  // to none, not admitting every in-root member as its own stop.
  const groupFiltered = items.filter(
    (el) => !(isInputElement(el) && el.type === 'radio' && el.name) || radioTabStops.has(el),
  );
  return groupFiltered
    .map((el, index) => {
      const parsed = parsedTabIndex(el);
      const rankValue = parsed ?? el.tabIndex;
      return { el, index, rank: rankValue > 0 ? rankValue : Number.POSITIVE_INFINITY };
    })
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
    // The initial-focus path applies the same grouping/visibility rules as Tab
    // navigation (a non-representative radio, for instance, is not a stop):
    // only an element that survives `tabbableIn` may be the initial target.
    const initialItems = focusable();
    const initialTarget = initial && initialItems.includes(initial) ? initial : undefined;
    (initialTarget ?? initialItems[0])?.focus();
    const onKey = (event: KeyboardEvent, iframeElement?: HTMLIFrameElement) => {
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
      if (iframeElement) {
        // Tab pressed INSIDE an embedded document: internal focusables keep
        // their own tab order until the first/last one, where the trap takes
        // over — moving to the item after/before the iframe (wrapping at the
        // dialog edges) instead of letting focus escape the dialog.
        if (items.length === 0) { event.preventDefault(); return; }
        let innerItems: HTMLElement[] = [];
        let innerActive: Element | null = null;
        try {
          const innerDoc = iframeElement.contentDocument;
          innerActive = innerDoc?.activeElement ?? null;
          if (innerDoc?.body) innerItems = tabbableIn(innerDoc.body as HTMLElement);
        } catch { /* inaccessible: the focus-boundary guard below covers exits */ }
        // Focus inside the frame is on a non-tabbable element (the inner body, a
        // `tabindex="-1"` target, a control that just stopped being tabbable):
        // enter the inner tab order at its position — the next tabbable after it
        // (Tab) or before it (Shift+Tab), wrapping at the inner edges — instead
        // of treating every such press as a frame-boundary exit.
        if (innerItems.length > 0 && innerActive && !innerItems.includes(innerActive as HTMLElement)) {
          event.preventDefault();
          const activeInFrame = innerActive as HTMLElement;
          const target = event.shiftKey
            ? [...innerItems].reverse().find((item) => !!(activeInFrame.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_PRECEDING)) ?? innerItems[innerItems.length - 1]
            : innerItems.find((item) => !!(activeInFrame.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_FOLLOWING)) ?? innerItems[0];
          target?.focus();
          return;
        }
        const atInnerBoundary = innerItems.length === 0
          || !innerActive
          || (event.shiftKey ? innerItems[0] === innerActive : innerItems[innerItems.length - 1] === innerActive);
        if (!atInnerBoundary) return; // default moves within the embedded document
        event.preventDefault();
        const frameIndex = items.indexOf(iframeElement);
        let target: HTMLElement | undefined;
        if (frameIndex >= 0) {
          target = event.shiftKey
            ? (items[frameIndex - 1] ?? items[items.length - 1])
            : (items[frameIndex + 1] ?? items[0]);
        } else {
          // The frame itself is excluded from the tab order: search from the exit
          // side — forward finds the first following item, Shift+Tab REVERSE-searches
          // for the nearest preceding one (not the first preceding in tab order).
          target = event.shiftKey
            ? [...items].reverse().find((item) => !!(iframeElement.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_PRECEDING))
            : items.find((item) => !!(iframeElement.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_FOLLOWING));
          target ??= event.shiftKey ? items[items.length - 1] : items[0];
        }
        target?.focus();
        return;
      }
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
    // Keydowns inside an embedded document never reach this document, so a
    // focusable <iframe> in the dialog needs the same handler attached inside
    // its document (Escape closes, Tab wraps at the boundary — see onKey).
    // Same-origin documents are reachable; every navigation replaces the
    // document, so re-attach on load and watch for later-inserted frames.
    // RESIDUAL: a cross-origin frame's internal keydowns cannot be observed
    // at all — for those, the focus-boundary guard below is the containment.
    const iframeCleanups: Array<() => void> = [];
    const attachedIframeDocs = new Set<Document>();
    const inaccessibleIframes = new Set<HTMLIFrameElement>();
    const attachIframeListeners = (iframe: HTMLIFrameElement) => {
      let doc: Document | null = null;
      try { doc = iframe.contentDocument; } catch { doc = null; }
      if (!doc) { inaccessibleIframes.add(iframe); return; }
      inaccessibleIframes.delete(iframe);
      if (attachedIframeDocs.has(doc)) return;
      attachedIframeDocs.add(doc);
      const handler = (event: KeyboardEvent) => onKey(event, iframe);
      doc.addEventListener('keydown', handler, true);
      iframeCleanups.push(() => {
        doc.removeEventListener('keydown', handler, true);
        attachedIframeDocs.delete(doc);
      });
    };
    const loadWatchedFrames = new Set<HTMLIFrameElement>();
    const scanIframes = () => {
      const root = dialogRef.current;
      if (!root) return;
      const frames = isIframeElement(root)
        ? [root]
        : [...root.querySelectorAll<HTMLIFrameElement>('iframe')];
      for (const frame of frames) {
        attachIframeListeners(frame);
        if (loadWatchedFrames.has(frame)) continue;
        loadWatchedFrames.add(frame);
        const onLoad = () => attachIframeListeners(frame);
        frame.addEventListener('load', onLoad);
        iframeCleanups.push(() => frame.removeEventListener('load', onLoad));
      }
    };
    scanIframes();
    let iframeObserver: MutationObserver | null = null;
    if (typeof MutationObserver !== 'undefined' && dialogRef.current) {
      iframeObserver = new MutationObserver(() => scanIframes());
      iframeObserver.observe(dialogRef.current, { childList: true, subtree: true });
    }
    // Focus-boundary guard for frames we cannot listen into: once focus has
    // entered an inaccessible frame, a focusin landing OUTSIDE the dialog is
    // an exit through the frame boundary — pull it back inside instead of
    // letting it escape the trap. Direction-aware: the exit target's position
    // relative to the frame says which way focus left — a backward (Shift+Tab)
    // exit lands before the frame and returns to its PREDECESSOR (wrapping to
    // the last item), a forward exit to its successor (wrapping to the first).
    let enteredInaccessibleFrame: HTMLIFrameElement | null = null;
    const onFocusInBoundary = (event: FocusEvent) => {
      if (!isTopEscapeLayer(layer) || !dialogRef.current) return;
      const target = event.target as HTMLElement | null;
      if (!target) return;
      if (isIframeElement(target) && inaccessibleIframes.has(target)) {
        enteredInaccessibleFrame = target;
        return;
      }
      if (dialogRef.current.contains(target)) {
        enteredInaccessibleFrame = null;
        return;
      }
      if (!enteredInaccessibleFrame) return;
      const frame = enteredInaccessibleFrame;
      enteredInaccessibleFrame = null;
      const items = focusable();
      let backward = false;
      try {
        backward = !!(frame.compareDocumentPosition(target) & Node.DOCUMENT_POSITION_PRECEDING);
      } catch { backward = false; }
      const at = items.indexOf(frame);
      let rescue: HTMLElement | undefined;
      if (at >= 0) {
        rescue = backward
          ? (items[at - 1] ?? items[items.length - 1])
          : (items[at + 1] ?? items[0]);
      } else if (backward) {
        rescue = [...items].reverse().find(
          (item) => !!(frame.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_PRECEDING),
        ) ?? items[items.length - 1];
      } else {
        rescue = items.find(
          (item) => !!(frame.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_FOLLOWING),
        ) ?? items[0];
      }
      rescue?.focus();
    };
    document.addEventListener('focusin', onFocusInBoundary, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      document.removeEventListener('focusin', onFocusInBoundary, true);
      iframeObserver?.disconnect();
      for (const cleanup of iframeCleanups) cleanup();
      // A newer dialog is still open on top of this one: it owns focus, so restoring
      // the pre-dialog element here would steal focus out from under it.
      const newerOpen = hasNewerEscapeLayer(layer);
      popEscapeLayer(layer);
      if (!newerOpen && previous?.isConnected) previous.focus();
    };
  }, [active, dialogRef, initialFocusRef]);
}
