// src/lib/useModalFocus.ts
// Keyboard behaviour shared by modal dialogs: focus moves in, Tab stays inside,
// Escape closes, and focus returns to the opener.
import { useEffect, useLayoutEffect, useRef, type RefObject } from 'react';
import { captureEscapeLayerBatchStart, escapeLayerAnchor, escapeLayerOrder, hasNewerEscapeLayer, insertEscapeLayerBefore, isTopEscapeLayer, mintEscapeLayerPushSeq, popEscapeLayer, pushEscapeLayer, pushEscapeLayerBelowNewerThan, setEscapeLayerPrePushFlush } from './escapeStack';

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

/** The shadow root `node` sits in, or null for document/fragment roots. */
function shadowRootOf(node: Node): ShadowRoot | null {
  try {
    const root = node.getRootNode() as ShadowRoot | null;
    return root && 'host' in root ? root : null;
  } catch { return null; }
}

/** Depth cap for ancestor walks: a seen-set alone cannot stop a hostile
 *  fixture whose parent/slot getters fabricate a fresh element per read
 *  (never repeating identity), so every composed-ancestor walk also
 *  stops after this many steps. Real trees are far shallower. */
const MAX_ANCESTOR_WALK_DEPTH = 1000;

/** Descent caps for the flat-tree walks below (flatElements /
 *  allTreeElements / collectFocusable / the elementById fallback): a
 *  seen-set stops cycles but not a hostile fixture whose children getters
 *  fabricate a fresh element per read — descent stops past this depth and
 *  this many visited nodes, keeping the prefix already collected, so a
 *  pathological tree cannot freeze (or stack-overflow) a scan. Depth
 *  reuses the ancestor-walk cap (1000); the node cap is generous enough
 *  for whole-document scans of real app trees. */
const MAX_DESCENT_DEPTH = MAX_ANCESTOR_WALK_DEPTH;
const MAX_DESCENT_NODES = 10000;

/** Composed-tree parent: an assigned slot wins over the light parent, and a shadow
 *  root's host continues the walk — so shadow/slot boundaries are transparent. */
function composedParent(node: Element): Element | null {
  try {
    const slot = (node as HTMLElement).assignedSlot as Element | null | undefined;
    if (slot) return slot;
  } catch { /* fall through to the parent chain */ }
  try {
    if (node.parentElement) return node.parentElement;
  } catch { /* fall through to the host chain */ }
  return shadowRootOf(node)?.host ?? null;
}

/** Whether `ancestor` composed-contains `el` (crossing shadow/slot boundaries,
 *  which `Node.contains` does not). */
function composedContains(ancestor: Element, el: Element): boolean {
  let node: Element | null = el;
  const seen = new Set<Element>();
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    if (node === ancestor) return true;
    seen.add(node);
    depth += 1;
    node = composedParent(node);
  }
  return false;
}

/** The deepest active element in `doc`, descending through open shadow roots:
 *  `document.activeElement` stops at the host, so shadow focus is otherwise
 *  invisible to flat-tree comparisons. */
function deepActiveElement(doc: Document | null | undefined): Element | null {
  try {
    let el: Element | null = doc?.activeElement ?? null;
    const seen = new Set<Element>();
    let depth = 0;
    while (el && !seen.has(el) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      seen.add(el);
      depth += 1;
      let inner: Element | null = null;
      try { inner = (el as HTMLElement).shadowRoot?.activeElement ?? null; } catch { inner = null; }
      if (!inner || inner === el) break;
      el = inner;
    }
    return el;
  } catch {
    try { return doc?.activeElement ?? null; } catch { return null; }
  }
}

/** Every element of the flat (composed) tree under `root`, in flat-tree order:
 *  shadow-root children for hosts, assigned nodes for slots. */
function flatElements(root: Element): Element[] {
  const out: Element[] = [];
  const seen = new Set<Element>();
  const visit = (node: Element, depth: number): void => {
    if (seen.has(node) || depth > MAX_DESCENT_DEPTH || out.length >= MAX_DESCENT_NODES) return;
    seen.add(node);
    out.push(node);
    const el = node as HTMLElement;
    // Per-element guarded reads (round-49): one hostile element
    // (throwing tagName/nodeType) is SKIPPED for SLOT detection /
    // descent-kind purposes instead of aborting the whole walk —
    // `tabbableIn`'s flat-position map must survive a hostile child
    // so the trap still orders its remaining focusables.
    let tagName = '';
    try { tagName = el.tagName; } catch { tagName = ''; }
    if (tagName === 'SLOT') {
      let assigned: Node[] = [];
      try {
        const slot = el as unknown as HTMLSlotElement;
        if (typeof slot.assignedNodes === 'function') assigned = slot.assignedNodes({ flatten: true });
      } catch { assigned = []; }
      if (assigned.length > 0) {
        for (const child of assigned) {
          if (out.length >= MAX_DESCENT_NODES) return;
          let isElementChild = false;
          try { isElementChild = child.nodeType === 1; } catch { isElementChild = false; }
          if (isElementChild) {
            try { visit(child as Element, depth + 1); } catch { /* skip the hostile assigned node */ }
          }
        }
        return;
      }
    }
    let shadow: ShadowRoot | null = null;
    try { shadow = el.shadowRoot ?? null; } catch { shadow = null; }
    if (shadow) {
      let shadowKids: Element[] = [];
      try { shadowKids = [...shadow.children]; } catch { shadowKids = []; }
      for (const child of shadowKids) {
        if (out.length >= MAX_DESCENT_NODES) return;
        try { visit(child, depth + 1); } catch { /* skip the hostile shadow child */ }
      }
      return;
    }
    let kids: Element[] = [];
    try { kids = [...el.children]; } catch { kids = []; }
    if (!Array.isArray(kids)) kids = [];
    for (const child of kids) {
      if (out.length >= MAX_DESCENT_NODES) return;
      try { visit(child, depth + 1); } catch { /* skip the hostile child */ }
    }
  };
  try { visit(root, 0); } catch { /* unreadable root: collected prefix stands */ }
  return out;
}

/** Guarded compareDocumentPosition predicate: a throwing comparison
 *  (foreign/disconnected mock element) reads as "no match" for that
 *  item, so .find() predicates fall through to the edge wrap instead of
 *  aborting the whole Tab/boundary handler. */
function docPositionMatches(el: Element, other: Element, preceding: boolean): boolean {
  try {
    const mask = preceding ? Node.DOCUMENT_POSITION_PRECEDING : Node.DOCUMENT_POSITION_FOLLOWING;
    return !!(el.compareDocumentPosition(other) & mask);
  } catch { return false; }
}

/** The topmost composed ancestor of `el` (its flat-tree root element). */
function topmostComposedAncestor(el: Element): Element {
  let node: Element = el;
  const seen = new Set<Element>();
  let depth = 0;
  for (;;) {
    if (seen.has(node) || depth >= MAX_ANCESTOR_WALK_DEPTH) return node;
    seen.add(node);
    depth += 1;
    const parent = composedParent(node);
    if (!parent || parent === node) return node;
    node = parent;
  }
}

/** Whether `el` is a reading-flow container: a `reading-flow` declaration other
 *  than the default `normal` (inline style text first — jsdom drops the unknown
 *  property from computed style — then the computed value where supported). */
/** Strip a trailing `!important` priority (and normalize case/whitespace) so
 *  an inline `reading-flow: normal !important` is judged by its VALUE —
 *  comparing the raw captured text misclassified it as a reading-flow
 *  container. */
function stripImportantPriority(value: string): string {
  return value.trim().toLowerCase().replace(/\s*!\s*important\s*$/, '').trim();
}

/** All inline declarations of `property` in source order (real declaration
 *  boundaries only — a `--property` custom property must not match), each
 *  with its priority stripped value and !important flag. */
function inlineDeclarationsFor(el: Element, property: string): Array<{ value: string; important: boolean }> {
  const styleAttr = (el as HTMLElement).getAttribute?.('style') ?? '';
  const pattern = new RegExp(`(?:^|;)\\s*${property}\\s*:\\s*([^;]*)`, 'gi');
  const decls: Array<{ value: string; important: boolean }> = [];
  for (const match of styleAttr.matchAll(pattern)) {
    const rawValue = match[1] ?? '';
    decls.push({
      value: stripImportantPriority(rawValue),
      important: /!\s*important\s*$/i.test(rawValue),
    });
  }
  return decls;
}

/** Cascade order for duplicate declarations: !important layer first (last
 *  wins within it), then normal (last wins). Invalid declarations are
 *  dropped at parse in CSS, so callers scan this order for the first VALID
 *  value — an invalid last duplicate must not shadow an earlier valid one
 *  (and an invalid !important must not shadow an earlier valid normal). */
function inlineCascadeOrder(decls: ReadonlyArray<{ value: string; important: boolean }>): Array<{ value: string; important: boolean }> {
  return [
    ...decls.filter((d) => d.important).reverse(),
    ...decls.filter((d) => !d.important).reverse(),
  ];
}

/** The computed integer value of a camelCase property, or null when the
 *  engine reports no valid integer (unknown property in jsdom, empty). */
function computedIntegerValue(el: Element, camelProperty: 'readingOrder' | 'order'): number | null {
  try {
    if (typeof window === 'undefined' || typeof window.getComputedStyle !== 'function') return null;
    const raw = (window.getComputedStyle(el as HTMLElement) as unknown as Record<string, unknown>)[camelProperty];
    if (typeof raw !== 'string') return null;
    const value = stripImportantPriority(raw);
    return /^[+-]?\d+$/.test(value) ? Number.parseInt(value, 10) : null;
  } catch { return null; }
}

const READING_FLOW_VALUES = new Set([
  'normal', 'source-order',
  'flex-visual', 'flex-flow',
  'grid-rows', 'grid-columns', 'grid-order',
]);

function isReadingFlowContainer(el: Element): boolean {
  try {
    // Parse declarations properly: only a real `reading-flow` property at a
    // declaration boundary counts (a `--reading-flow` custom property must
    // not match). Duplicates scan in CASCADE order (!important layer, last
    // first; then normal, last first) for the first VALID value: CSS drops
    // an invalid declaration at parse, so an invalid last duplicate must
    // not shadow an earlier valid one (the old pick-last-then-discard
    // lost it). The valid set is SINGLE spec keywords only (incl. the
    // hyphenated layout keywords) — values like `columns` / `rows` /
    // `flex-source-order` are not valid, space-separated combos are
    // invalid, and CSS-wide keywords / var()/calc() are not inline-valid:
    // all of those fall through to the computed style, which resolves
    // what the stylesheet actually applies, exactly as before.
    let chosen: { value: string; important: boolean } | null = null;
    for (const decl of inlineCascadeOrder(inlineDeclarationsFor(el, 'reading-flow'))) {
      const tokens = decl.value.split(/\s+/).filter(Boolean);
      if (tokens.length === 1 && READING_FLOW_VALUES.has(tokens[0])) {
        chosen = { value: tokens[0], important: decl.important };
        break;
      }
    }
    if (chosen !== null) {
      if (chosen.important) {
        // Inline !important beats a stylesheet !important: authoritative.
        return chosen.value !== 'normal';
      }
      // Inline NORMAL loses to a stylesheet !important: when the engine
      // reports a valid computed value that DIFFERS from the inline one,
      // the computed (cascaded) value is the real one — trust it. No
      // valid computed value (jsdom drops the unknown property) keeps
      // the inline verdict.
      try {
        if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
          const raw = (window.getComputedStyle(el as HTMLElement) as CSSStyleDeclaration & { readingFlow?: string }).readingFlow;
          const computedValue = raw ? stripImportantPriority(raw) : '';
          const computedTokens = computedValue.split(/\s+/).filter(Boolean);
          if (computedTokens.length === 1 && READING_FLOW_VALUES.has(computedTokens[0])
            && computedTokens[0] !== chosen.value) {
            return computedTokens[0] !== 'normal';
          }
        }
      } catch { /* keep the inline verdict */ }
      return chosen.value !== 'normal';
    }
  } catch { /* fall through to computed style */ }
  try {
    if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
      const raw = (window.getComputedStyle(el as HTMLElement) as CSSStyleDeclaration & { readingFlow?: string }).readingFlow;
      const value = raw ? stripImportantPriority(raw) : raw;
      // Validate like the inline path: only a single READING_FLOW_VALUES
      // keyword (other than the `normal` default) is a reading-flow
      // container — any other non-empty string (a foreign/junk computed
      // value) must not bypass that validation by mere non-`normal`-ness.
      const tokens = value ? value.split(/\s+/).filter(Boolean) : [];
      if (tokens.length === 1 && READING_FLOW_VALUES.has(tokens[0]) && tokens[0] !== 'normal') return true;
    }
  } catch { /* not a reading-flow container */ }
  return false;
}

/** The element's `reading-order` value (integer, default 0): the inline
 *  style declaration wins (last winning declaration, like the cascade for
 *  duplicates), then the computed value where the engine reports it.
 *  Only meaningful inside a reading-flow container — the tab-order sort
 *  applies it there as the PRIMARY key (before rect and DOM order), per
 *  the reading-flow spec's simplified traversal. */
/** An element's explicit INLINE integer declaration for `property`, or
 *  null when no VALID inline declaration exists — distinguishing an
 *  explicit `0` from "not specified", which the computed style's default
 *  makes indistinguishable. Duplicates scan in cascade order for the
 *  first valid integer (CSS drops invalid declarations at parse, so an
 *  invalid last duplicate — same-priority or !important — must not
 *  shadow an earlier valid one). The winning priority rides along: a
 *  NORMAL inline loses to a stylesheet !important (callers compare
 *  against the computed value), an inline !important does not. */
function parseInlineIntegerDeclaration(el: Element, property: string): { value: number; important: boolean } | null {
  try {
    for (const decl of inlineCascadeOrder(inlineDeclarationsFor(el, property))) {
      if (/^[+-]?\d+$/.test(decl.value)) {
        return { value: Number.parseInt(decl.value, 10), important: decl.important };
      }
    }
  } catch { /* no explicit inline value */ }
  return null;
}

function readingOrderOf(el: Element | null): number {
  if (!el) return 0;
  const inline = parseInlineIntegerDeclaration(el, 'reading-order');
  if (inline !== null) {
    if (inline.important) return inline.value;
    // Inline normal loses to a stylesheet !important: a differing valid
    // computed value is the cascaded truth; otherwise inline stands.
    const computed = computedIntegerValue(el, 'readingOrder');
    return computed !== null && computed !== inline.value ? computed : inline.value;
  }
  const computed = computedIntegerValue(el, 'readingOrder');
  return computed !== null ? computed : 0;
}

/** Effective reading-order for flow sorting: the nearest ancestor-or-self
 *  (within `scopeEl`, exclusive) carrying an explicit reading-order
 *  decides — a wrapper's reading-order positions ALL its descendant stops
 *  (the wrapper is the reading-flow item), not just the wrapper itself.
 *  Falls back to the element's own (computed) reading-order. */
/** Whether an AUTHOR stylesheet rule actually declares `property` for `el`
 *  (CSSOM scan; cross-origin sheets throw on access and are skipped). This
 *  is what distinguishes a cascaded `0` (a rule sets order/reading-order: 0)
 *  from the computed style's bare default `0`, which every element reports
 *  even with no declaration at all — treating that default as explicit
 *  stopped the effective-order ancestor walk at the element itself and a
 *  wrapper's order never positioned its descendants. */
function hasAuthorRuleForPropertyUncached(el: Element, property: string): boolean {
  try {
    const sheets: unknown[] = [];
    const seenSheets = new Set<unknown>();
    const addSheets = (list: unknown): void => {
      try {
        if (!list || typeof list !== 'object') return;
        for (const sheet of list as Iterable<unknown>) {
          if (sheet && typeof sheet === 'object' && !seenSheets.has(sheet)) {
            seenSheets.add(sheet);
            sheets.push(sheet);
          }
        }
      } catch { /* unreadable sheet list */ }
    };
    try { addSheets(el.ownerDocument?.styleSheets); } catch { /* no document sheets */ }
    try {
      const root = el.getRootNode?.() as (Node & { adoptedStyleSheets?: unknown; styleSheets?: unknown }) | null;
      if (root) {
        addSheets(root.adoptedStyleSheets);
        addSheets(root.styleSheets);
      }
    } catch { /* no tree-root sheets */ }
    // The DECLARED value must parse to integer 0: any non-empty value
    // (order: 5, a junk string) does not prove a cascaded 0, and a
    // numeric 0 from a fixture getPropertyValue is falsy-but-zero.
    const declaredValueIsZero = (raw: unknown): boolean => {
      if (raw == null) return false;
      const text = String(raw).trim().toLowerCase().replace(/\s*!\s*important\s*$/, '').trim();
      return /^[+-]?\d+$/.test(text) && Number.parseInt(text, 10) === 0;
    };
    const ruleDeclaresZero = (style: unknown): boolean => {
      if (!style || typeof style !== 'object') return false;
      try {
        const getVal = (style as { getPropertyValue?: unknown }).getPropertyValue;
        if (typeof getVal === 'function' && declaredValueIsZero((getVal as (p: string) => unknown).call(style, property))) return true;
      } catch { /* fall through to the direct read */ }
      try {
        const rec = style as Record<string, unknown>;
        const camel = property.replace(/-([a-z])/g, (_m, c: string) => c.toUpperCase());
        if (declaredValueIsZero(rec[property]) || declaredValueIsZero(rec[camel])) return true;
      } catch { /* unreadable style */ }
      return false;
    };
    const conditionTextOf = (rec: Record<string, unknown>): string | null => {
      try {
        const ct = rec.conditionText;
        if (typeof ct === 'string' && ct.trim()) return ct;
      } catch { /* keep looking */ }
      try {
        const c = rec.condition;
        if (typeof c === 'string' && c.trim()) return c;
      } catch { /* keep looking */ }
      return null;
    };
    const mediaTextOf = (rec: Record<string, unknown>): string | null => {
      try {
        const direct = rec.mediaText;
        if (typeof direct === 'string' && direct.trim()) return direct;
      } catch { /* keep looking */ }
      try {
        const media = rec.media;
        if (typeof media === 'string' && media.trim()) return media;
        if (media && typeof media === 'object') {
          const mt = (media as { mediaText?: unknown }).mediaText;
          if (typeof mt === 'string' && mt.trim()) return mt;
          try {
            const first = (media as Record<number, unknown>)[0];
            if (typeof first === 'string' && first.trim()) return first;
          } catch { /* no indexed media */ }
        }
      } catch { /* no media condition */ }
      return null;
    };
    // Minimal media evaluator for environments without matchMedia
    // (jsdom): comma = OR, media type, min/max width/height and
    // orientation features; unknown features stay permissive.
    const simpleMediaMatches = (text: string): boolean => {
      const px = (raw: string): number | null => {
        const m = raw.trim().toLowerCase().match(/^([+-]?[\d.]+)(px|em|rem)?$/);
        if (!m) return null;
        const n = Number.parseFloat(m[1]);
        return m[2] && m[2] !== 'px' ? n * 16 : n;
      };
      return text.split(',').some((part) => {
        let t = part.trim().toLowerCase();
        if (!t) return true;
        let negate = false;
        if (t.startsWith('not ')) { negate = true; t = t.slice(4).trim(); }
        if (t.startsWith('only ')) t = t.slice(5).trim();
        let result = true;
        const typeMatch = t.match(/^(screen|print|all|speech)\b/);
        if (typeMatch && (typeMatch[1] === 'print' || typeMatch[1] === 'speech')) result = false;
        if (result) {
          for (const m of t.matchAll(/\(([^)]*)\)/g)) {
            const inner = (m[1] ?? '').trim();
            const colon = inner.indexOf(':');
            if (colon < 0) {
              // Media range features (round-48): `(width > 400px)`,
              // `(400px <= width <= 800px)`, `(400px < height)` — a
              // colon-less numeric comparison of width/height against
              // a px/em/rem value (either or both sides).
              const rangeText = inner.toLowerCase();
              const rangeFeatureValue = (feature: string): number | null =>
                feature === 'width' ? (typeof window !== 'undefined' ? window.innerWidth : 0)
                : feature === 'height' ? (typeof window !== 'undefined' ? window.innerHeight : 0) : null;
              const compareRange = (lhs: number, op: string, rhs: number): boolean =>
                op === '<' ? lhs < rhs : op === '<=' ? lhs <= rhs : op === '>' ? lhs > rhs : op === '>=' ? lhs >= rhs : op === '=' ? lhs === rhs : false;
              let rangeMatched: boolean | null = null;
              const tripleRange = rangeText.match(/^([+-]?[\d.]+(?:px|em|rem)?)\s*(<=|>=|<|>|=)\s*(width|height)\s*(<=|>=|<|>|=)\s*([+-]?[\d.]+(?:px|em|rem)?)$/);
              if (tripleRange) {
                const v1 = px(tripleRange[1] ?? ''); const fv = rangeFeatureValue(tripleRange[3] ?? ''); const v2 = px(tripleRange[5] ?? '');
                if (v1 !== null && fv !== null && v2 !== null) rangeMatched = compareRange(v1, tripleRange[2] ?? '', fv) && compareRange(fv, tripleRange[4] ?? '', v2);
              } else {
                const featFirst = rangeText.match(/^(width|height)\s*(<=|>=|<|>|=)\s*([+-]?[\d.]+(?:px|em|rem)?)$/);
                if (featFirst) {
                  const fv = rangeFeatureValue(featFirst[1] ?? ''); const v = px(featFirst[3] ?? '');
                  if (fv !== null && v !== null) rangeMatched = compareRange(fv, featFirst[2] ?? '', v);
                } else {
                  const valFirst = rangeText.match(/^([+-]?[\d.]+(?:px|em|rem)?)\s*(<=|>=|<|>|=)\s*(width|height)$/);
                  if (valFirst) {
                    const v = px(valFirst[1] ?? ''); const fv = rangeFeatureValue(valFirst[3] ?? '');
                    if (v !== null && fv !== null) rangeMatched = compareRange(v, valFirst[2] ?? '', fv);
                  }
                }
              }
              if (rangeMatched !== null && !rangeMatched) result = false;
              continue;
            }
            const feature = inner.slice(0, colon).trim();
            const val = inner.slice(colon + 1).trim();
            const w = typeof window !== 'undefined' ? window.innerWidth : 0;
            const h = typeof window !== 'undefined' ? window.innerHeight : 0;
            if (feature === 'min-width') { const n = px(val); if (n !== null && !(w >= n)) result = false; }
            else if (feature === 'max-width') { const n = px(val); if (n !== null && !(w <= n)) result = false; }
            else if (feature === 'width') { const n = px(val); if (n !== null && !(w === n)) result = false; }
            else if (feature === 'min-height') { const n = px(val); if (n !== null && !(h >= n)) result = false; }
            else if (feature === 'max-height') { const n = px(val); if (n !== null && !(h <= n)) result = false; }
            else if (feature === 'height') { const n = px(val); if (n !== null && !(h === n)) result = false; }
            else if (feature === 'orientation') {
              if (val === 'portrait' && !(h >= w)) result = false;
              if (val === 'landscape' && !(w > h)) result = false;
            }
            // unknown feature: permissive (keep result)
          }
        }
        return negate ? !result : result;
      });
    };
    const mediaMatches = (cond: string | null): boolean => {
      if (cond === null) return true;
      const text = cond.trim();
      if (!text) return true;
      try {
        const mm = (typeof window !== 'undefined' ? (window as { matchMedia?: unknown }).matchMedia : undefined);
        if (typeof mm === 'function') {
          const r = (mm as (q: string) => { matches?: unknown }).call(window, text);
          if (r && typeof r.matches === 'boolean') return r.matches;
        }
      } catch { /* fall through to the simple evaluator */ }
      return simpleMediaMatches(text);
    };
    const supportsMatches = (rec: Record<string, unknown>): boolean => {
      const cond = conditionTextOf(rec);
      if (cond === null) return true;
      const KNOWN_PROPS = new Set([
        'display', 'order', 'reading-order', 'position', 'width', 'height', 'min-width', 'min-height', 'max-width', 'max-height',
        'margin', 'padding', 'color', 'background', 'background-color', 'border', 'flex', 'flex-direction', 'flex-wrap', 'gap',
        'grid', 'grid-template-columns', 'grid-template-rows', 'transform', 'transition', 'animation', 'opacity', 'visibility',
        'overflow', 'overflow-x', 'overflow-y', 'content', 'aspect-ratio', 'object-fit', 'font-size', 'font-weight', 'font-family',
        'line-height', 'text-align', 'vertical-align', 'z-index', 'top', 'left', 'right', 'bottom', 'inset', 'float', 'clear',
        'box-sizing', 'box-shadow', 'border-radius', 'outline', 'cursor', 'pointer-events', 'user-select', 'resize',
        'align-items', 'align-content', 'align-self', 'justify-content', 'justify-items', 'justify-self', 'place-items', 'place-content',
        'white-space', 'word-break', 'overflow-wrap', 'text-overflow', 'text-transform', 'text-decoration', 'letter-spacing',
        'list-style', 'table-layout', 'border-collapse', 'border-spacing', 'caption-side', 'empty-cells',
        'scroll-behavior', 'scroll-margin', 'scroll-padding', 'accent-color', 'caret-color', 'color-scheme',
        'filter', 'backdrop-filter', 'clip-path', 'mask', 'mix-blend-mode', 'object-position', 'image-rendering',
        'transform-origin', 'transform-style', 'perspective', 'rotate', 'scale', 'translate', 'offset',
        'contain', 'container', 'content-visibility', 'view-timeline', 'scroll-timeline', 'animation-timeline',
        'inset-area', 'position-area', 'position-anchor', 'anchor-name', 'reading-flow',
      ]);
      // Structural fallback evaluator (CSS.supports unavailable): evaluates
      // the or/and/not tree instead of requiring EVERY declaration to be
      // known — an `or` branch is true when ANY branch is known-true, a
      // `not` branch negates its operand, and an `and` needs all branches.
      // A leaf declaration is known-true when its property is known (or a
      // custom property); non-declaration leaves (selector(...), font-*())
      // stay permissive, as before.
      const evalSupportsCondition = (raw: string): boolean => {
        const s = raw.toLowerCase();
        let pos = 0;
        const skipWs = (): void => { while (pos < s.length && /\s/.test(s[pos] as string)) pos += 1; };
        const peekWord = (w: string): boolean => {
          skipWs();
          if (!s.startsWith(w, pos)) return false;
          const after = s[pos + w.length];
          return after === undefined || /[\s(]/.test(after);
        };
        const consumeWord = (w: string): boolean => {
          if (!peekWord(w)) return false;
          pos += w.length;
          return true;
        };
        const matchingParen = (open: number): number => {
          let depth = 0;
          for (let i = open; i < s.length; i += 1) {
            if (s[i] === '(') depth += 1;
            else if (s[i] === ')') { depth -= 1; if (depth === 0) return i; }
          }
          return s.length - 1;
        };
        const hasTopLevelCombinator = (inner: string): boolean => {
          let depth = 0;
          for (let i = 0; i < inner.length; i += 1) {
            const ch = inner[i];
            if (ch === '(') depth += 1;
            else if (ch === ')') depth -= 1;
            else if (depth === 0) {
              for (const w of ['and', 'or', 'not']) {
                if (inner.startsWith(w, i)
                  && (i === 0 || /[\s()]/.test(inner[i - 1] as string))
                  && (i + w.length >= inner.length || /[\s()]/.test(inner[i + w.length] as string))) return true;
              }
            }
          }
          return false;
        };
        const leafKnown = (inner: string): boolean => {
          const propM = inner.trim().match(/^(-{0,2}[a-z-]+)\s*:/);
          if (!propM) return true;
          const p = propM[1] as string;
          return p.startsWith('-') || KNOWN_PROPS.has(p);
        };
        function parsePrimary(): boolean {
          skipWs();
          if (s[pos] === '(') {
            const open = pos;
            const close = matchingParen(open);
            const inner = s.slice(open + 1, close);
            pos = close + 1;
            const trimmed = inner.trim();
            if (!trimmed) return true;
            // A declaration leaf (prop at the start) decides by its
            // property alone, whatever its value contains.
            if (/^-{0,2}[a-z-]+\s*:/.test(trimmed)) return leafKnown(trimmed);
            if (trimmed.startsWith('(') || hasTopLevelCombinator(trimmed)) return evalSupportsCondition(trimmed);
            return leafKnown(trimmed);
          }
          const fnM = /^[a-z-]+/.exec(s.slice(pos));
          if (fnM) {
            pos += fnM[0].length;
            skipWs();
            if (s[pos] === '(') pos = matchingParen(pos) + 1;
            return true;
          }
          pos += 1;
          return true;
        }
        function parseNot(): boolean {
          if (consumeWord('not')) return !parseNot();
          return parsePrimary();
        }
        function parseAnd(): boolean {
          let value = parseNot();
          while (consumeWord('and')) {
            const rhs = parseNot();
            value = value && rhs;
          }
          return value;
        }
        function parseOr(): boolean {
          let value = parseAnd();
          while (consumeWord('or')) {
            const rhs = parseAnd();
            value = value || rhs;
          }
          return value;
        }
        return parseOr();
      };
      try {
        const cssObj = (typeof window !== 'undefined' ? (window as { CSS?: unknown }).CSS : undefined)
          ?? (globalThis as { CSS?: unknown }).CSS;
        const supports = cssObj && typeof cssObj === 'object' ? (cssObj as { supports?: unknown }).supports : undefined;
        if (typeof supports === 'function') {
          try {
            const r = (supports as (c: string) => unknown).call(cssObj, cond);
            if (typeof r === 'boolean') return r;
          } catch { /* try the declaration form below */ }
          // Declaration form for a SINGLE-declaration condition only
          // (leading `not`s negated, redundant outer parens stripped):
          // applying it to the FIRST declaration of a multi-declaration
          // or/and condition discarded every other branch — those go
          // through the structural fallback instead.
          let singleText = cond.trim().toLowerCase();
          let singleNegate = false;
          for (;;) {
            singleText = singleText.trim();
            if (singleText.startsWith('not ') || singleText.startsWith('not(')) {
              singleNegate = !singleNegate;
              singleText = singleText.slice(3);
              continue;
            }
            break;
          }
          for (;;) {
            singleText = singleText.trim();
            if (!singleText.startsWith('(')) break;
            let depth = 0;
            let closeAt = -1;
            for (let i = 0; i < singleText.length; i += 1) {
              if (singleText[i] === '(') depth += 1;
              else if (singleText[i] === ')') { depth -= 1; if (depth === 0) { closeAt = i; break; } }
            }
            if (closeAt !== singleText.length - 1) break;
            singleText = singleText.slice(1, -1);
          }
          const singleMatch = singleText.trim().match(/^(-{0,2}[a-z-]+)\s*:\s*([\s\S]*)$/);
          if (singleMatch) {
            try {
              const r = (supports as (p: string, v: string) => unknown).call(cssObj, singleMatch[1], (singleMatch[2] ?? '').trim());
              if (typeof r === 'boolean') return singleNegate ? !r : r;
            } catch { /* fall through to the structural fallback */ }
          }
        }
      } catch { /* CSS.supports unavailable: structural fallback below */ }
      return evalSupportsCondition(cond);
    };
    // Sheet-level applicability: a DISABLED sheet's rules never cascade,
    // and a sheet whose own media condition doesn't match (`<style
    // media="print">`, a media-attributed link) likewise contributes
    // nothing — both must be respected by the scan (and folded into the
    // signature cache key below) instead of posing as live author rules.
    const sheetApplies = (sheet: unknown): boolean => {
      try {
        const rec = sheet as Record<string, unknown> | null;
        if (!rec || typeof rec !== 'object') return false;
        try { if (rec.disabled === true) return false; } catch { /* unreadable disabled: keep scanning */ }
        const sheetMedia = mediaTextOf(rec);
        return sheetMedia === null || mediaMatches(sheetMedia);
      } catch { return true; }
    };
    const visitedImportSheets = new Set<unknown>(sheets);
    const seenRuleLists = new Set<object>();
    const visitRules = (rules: unknown, depth = 0): boolean => {
      try {
        if (!rules || typeof rules !== 'object') return false;
        if (depth > 50 || seenRuleLists.has(rules as object)) return false;
        seenRuleLists.add(rules as object);
        for (const rule of rules as Iterable<unknown>) {
          try {
            const rec = rule as {
              style?: unknown; selectorText?: unknown; cssRules?: unknown; styleSheet?: unknown;
              type?: unknown; cssText?: unknown; media?: unknown; conditionText?: unknown;
            } | null;
            if (!rec || typeof rec !== 'object') continue;
            const recObj = rec as unknown as Record<string, unknown>;
            // @import: follow the linked sheet (guarded — cross-origin
            // cssRules access throws and is skipped, cycles visited once),
            // respecting the import's own media condition.
            let importSheet: unknown;
            try { importSheet = rec.styleSheet; } catch { importSheet = undefined; }
            if (importSheet && typeof importSheet === 'object') {
              if (!visitedImportSheets.has(importSheet) && sheetApplies(importSheet) && mediaMatches(mediaTextOf(recObj) ?? conditionTextOf(recObj))) {
                visitedImportSheets.add(importSheet);
                let importRules: unknown;
                try { importRules = (importSheet as { cssRules?: unknown }).cssRules; } catch { importRules = undefined; }
                if (importRules && visitRules(importRules, depth + 1)) return true;
              }
              continue;
            }
            // Own selector/style FIRST: a style rule bearing BOTH its own
            // declarations and nested rules (CSS nesting) declares for
            // matching elements itself — recursing into cssRules and
            // `continue`-ing skipped its own selector/style entirely.
            if (ruleDeclaresZero(rec.style)) {
              const ownSelector = rec.selectorText;
              if (typeof ownSelector === 'string' && ownSelector) {
                try {
                  if (typeof (el as HTMLElement).matches === 'function' && el.matches(ownSelector)) return true;
                } catch { /* unmatchable selector: keep scanning */ }
              }
            }
            // Grouping rules: evaluate @media/@supports conditions
            // before descending (a non-matching block's declarations
            // are not cascaded for this element).
            let cssRules: unknown;
            try { cssRules = rec.cssRules; } catch { cssRules = undefined; }
            if (cssRules) {
              let applies = true;
              try {
                const cssTextStr = typeof rec.cssText === 'string' ? rec.cssText : '';
                const isSupports = rec.type === 12 || cssTextStr.startsWith('@supports');
                // Bare conditionText (round-47): a grouping rule whose
                // ONLY condition field is conditionText (no
                // mediaText/media, no type 4/@media identity) evaluates
                // via matchMedia WHEN the text parses as a media query
                // (looksLikeMediaQueryText) — otherwise it is a
                // container-shaped query (named container, inline/
                // block-size features) whose size context matchMedia
                // cannot evaluate, so descent is refused
                // (applies=false) rather than gated on the viewport.
                // Typed @container (type 17 / @container text) always
                // refuses, media-shaped or not.
                const bareConditionText = (!isSupports && rec.type !== 4 && !cssTextStr.startsWith('@media')
                  && mediaTextOf(recObj) === null) ? conditionTextOf(recObj) : null;
                const bareMediaShaped = bareConditionText !== null && looksLikeMediaQueryText(bareConditionText);
                const isContainer = rec.type === 17 || cssTextStr.startsWith('@container')
                  || (bareConditionText !== null && !bareMediaShaped);
                // @media for media conditions: type 4 / @media text / a
                // real media-condition field (mediaText/media), or a
                // media-shaped bare conditionText (evaluated through
                // matchMedia via the conditionText fallback below).
                const isMedia = !isContainer && (rec.type === 4 || cssTextStr.startsWith('@media')
                  || (!isSupports && mediaTextOf(recObj) !== null) || bareMediaShaped);
                if (isSupports) applies = supportsMatches(recObj);
                else if (isContainer) applies = false;
                else if (isMedia) applies = mediaMatches(mediaTextOf(recObj) ?? conditionTextOf(recObj));
              } catch { applies = true; }
              if (applies && visitRules(cssRules, depth + 1)) return true;
              continue;
            }
            if (ruleDeclaresZero(rec.style)) {
              const selector = rec.selectorText;
              if (typeof selector === 'string' && selector) {
                try {
                  if (typeof (el as HTMLElement).matches === 'function' && el.matches(selector)) return true;
                } catch { /* unmatchable selector: keep scanning */ }
              }
            }
          } catch { /* keep scanning the rule list */ }
        }
      } catch { /* unreadable rule list */ }
      return false;
    };
    for (const sheet of sheets) {
      if (!sheetApplies(sheet)) continue;
      let rules: unknown;
      try { rules = (sheet as { cssRules?: unknown }).cssRules; } catch { continue; }
      if (visitRules(rules)) return true;
    }
    return false;
  } catch { return false; }
}

/** Memoized author-rule scan: the full CSSOM walk used to re-run for
 *  every element on every sort comparison (Tab in a dialog with many
 *  CSSOM sheets froze), even though the same (element, property) answer
 *  was recomputed O(n log n) times per tabbableIn. Results are cached
 *  per element + property in a WeakMap, keyed by a stylesheet-list
 *  signature (sheet counts + cssRules lengths, plus strided sampled
 *  rule selector+style hashes per sheet — recursing into nested and
 *  imported rules within a bounded budget — for the owner document
 *  and the element's tree root) — adding a sheet or a rule, or
 *  editing a sampled rule's content, changes the signature and
 *  invalidates the entry, while the per-check cost stays
 *  O(sheets × sample). */
const authorRulePropertyCache = new WeakMap<Element, Map<string, { signature: string; cheapKey?: string; value: boolean }>>();
/** @media/@supports condition text of a rule, mirroring the uncached
 *  scan's conditionTextOf/mediaTextOf extraction (conditionText, then
 *  condition, then mediaText / media.mediaText / media[0]). */
const authorRuleConditionTextOf = (rec: Record<string, unknown>): string | null => {
  try {
    const ct = rec.conditionText;
    if (typeof ct === 'string' && ct.trim()) return ct;
  } catch { /* keep looking */ }
  try {
    const c = rec.condition;
    if (typeof c === 'string' && c.trim()) return c;
  } catch { /* keep looking */ }
  try {
    const direct = rec.mediaText;
    if (typeof direct === 'string' && direct.trim()) return direct;
  } catch { /* keep looking */ }
  try {
    const media = rec.media;
    if (typeof media === 'string' && media.trim()) return media;
    if (media && typeof media === 'object') {
      const mt = (media as { mediaText?: unknown }).mediaText;
      if (typeof mt === 'string' && mt.trim()) return mt;
      try {
        const first = (media as Record<number, unknown>)[0];
        if (typeof first === 'string' && first.trim()) return first;
      } catch { /* no indexed media */ }
    }
  } catch { /* no media condition */ }
  return null;
};
/** Media-condition text ONLY (mediaText/media fields) — the signature
 *  counterpart of the uncached scan's mediaTextOf: a bare conditionText
 *  (@container/@supports shape) is not a media condition. */
const authorRuleMediaTextOf = (rec: Record<string, unknown>): string | null => {
  try {
    const direct = rec.mediaText;
    if (typeof direct === 'string' && direct.trim()) return direct;
  } catch { /* keep looking */ }
  try {
    const media = rec.media;
    if (typeof media === 'string' && media.trim()) return media;
    if (media && typeof media === 'object') {
      const mt = (media as { mediaText?: unknown }).mediaText;
      if (typeof mt === 'string' && mt.trim()) return mt;
      try {
        const first = (media as Record<number, unknown>)[0];
        if (typeof first === 'string' && first.trim()) return first;
      } catch { /* no indexed media */ }
    }
  } catch { /* no media condition */ }
  return null;
};
/** Whether a bare `conditionText` (a grouping rule carrying NO
 *  mediaText/media identity, type or @media text) parses as a MEDIA
 *  query: every comma part must start with a media type (only/not
 *  allowed), or with a parenthesised feature condition, and must not
 *  use container-only inline/block-size features. A named container
 *  query ('sidebar (min-width: …)') or a container-only feature
 *  condition is NOT media-shaped and refuses descent; a media-shaped
 *  bare conditionText is evaluated through matchMedia exactly like a
 *  typed @media rule. Shared by the uncached scan and the signature
 *  sampler so both classify a bare conditionText identically. */
function looksLikeMediaQueryText(raw: string): boolean {
  const text = raw.trim().toLowerCase();
  if (!text) return false;
  return text.split(',').every((part) => {
    let t = part.trim();
    if (!t) return false;
    if (t.startsWith('only ')) t = t.slice(5).trim();
    else if (t.startsWith('not ')) t = t.slice(4).trim();
    if (/^(screen|print|all|speech|tty|tv|projection|handheld|braille|embossed)\b/.test(t)) return true;
    if (/\b(?:inline-size|block-size)\b/.test(t)) return false;
    return t.startsWith('(');
  });
}

/** Minimal media evaluator for the signature snapshot in environments
 *  without matchMedia (jsdom) — mirrors the uncached scan's simple
 *  evaluator: comma = OR, media type, min/max width/height and
 *  orientation; unknown features stay permissive. */
const authorRuleSimpleMediaMatches = (text: string): boolean => {
  const px = (raw: string): number | null => {
    const m = raw.trim().toLowerCase().match(/^([+-]?[\d.]+)(px|em|rem)?$/);
    if (!m) return null;
    const n = Number.parseFloat(m[1]);
    return m[2] && m[2] !== 'px' ? n * 16 : n;
  };
  return text.split(',').some((part) => {
    let t = part.trim().toLowerCase();
    if (!t) return true;
    let negate = false;
    if (t.startsWith('not ')) { negate = true; t = t.slice(4).trim(); }
    if (t.startsWith('only ')) t = t.slice(5).trim();
    let result = true;
    const typeMatch = t.match(/^(screen|print|all|speech)\b/);
    if (typeMatch && (typeMatch[1] === 'print' || typeMatch[1] === 'speech')) result = false;
    if (result) {
      for (const m of t.matchAll(/\(([^)]*)\)/g)) {
        const inner = (m[1] ?? '').trim();
        const colon = inner.indexOf(':');
        if (colon < 0) {
          // Media range features (round-48, signature-copy twin):
          // `(width > 400px)`, `(400px <= width <= 800px)`, etc.
          const rangeText = inner.toLowerCase();
          const rangeFeatureValue = (feature: string): number | null =>
            feature === 'width' ? (typeof window !== 'undefined' ? window.innerWidth : 0)
            : feature === 'height' ? (typeof window !== 'undefined' ? window.innerHeight : 0) : null;
          const compareRange = (lhs: number, op: string, rhs: number): boolean =>
            op === '<' ? lhs < rhs : op === '<=' ? lhs <= rhs : op === '>' ? lhs > rhs : op === '>=' ? lhs >= rhs : op === '=' ? lhs === rhs : false;
          let rangeMatched: boolean | null = null;
          const tripleRange = rangeText.match(/^([+-]?[\d.]+(?:px|em|rem)?)\s*(<=|>=|<|>|=)\s*(width|height)\s*(<=|>=|<|>|=)\s*([+-]?[\d.]+(?:px|em|rem)?)$/);
          if (tripleRange) {
            const v1 = px(tripleRange[1] ?? ''); const fv = rangeFeatureValue(tripleRange[3] ?? ''); const v2 = px(tripleRange[5] ?? '');
            if (v1 !== null && fv !== null && v2 !== null) rangeMatched = compareRange(v1, tripleRange[2] ?? '', fv) && compareRange(fv, tripleRange[4] ?? '', v2);
          } else {
            const featFirst = rangeText.match(/^(width|height)\s*(<=|>=|<|>|=)\s*([+-]?[\d.]+(?:px|em|rem)?)$/);
            if (featFirst) {
              const fv = rangeFeatureValue(featFirst[1] ?? ''); const v = px(featFirst[3] ?? '');
              if (fv !== null && v !== null) rangeMatched = compareRange(fv, featFirst[2] ?? '', v);
            } else {
              const valFirst = rangeText.match(/^([+-]?[\d.]+(?:px|em|rem)?)\s*(<=|>=|<|>|=)\s*(width|height)$/);
              if (valFirst) {
                const v = px(valFirst[1] ?? ''); const fv = rangeFeatureValue(valFirst[3] ?? '');
                if (v !== null && fv !== null) rangeMatched = compareRange(v, valFirst[2] ?? '', fv);
              }
            }
          }
          if (rangeMatched !== null && !rangeMatched) result = false;
          continue;
        }
        const feature = inner.slice(0, colon).trim();
        const val = inner.slice(colon + 1).trim();
        const w = typeof window !== 'undefined' ? window.innerWidth : 0;
        const h = typeof window !== 'undefined' ? window.innerHeight : 0;
        if (feature === 'min-width') { const n = px(val); if (n !== null && !(w >= n)) result = false; }
        else if (feature === 'max-width') { const n = px(val); if (n !== null && !(w <= n)) result = false; }
        else if (feature === 'width') { const n = px(val); if (n !== null && !(w === n)) result = false; }
        else if (feature === 'min-height') { const n = px(val); if (n !== null && !(h >= n)) result = false; }
        else if (feature === 'max-height') { const n = px(val); if (n !== null && !(h <= n)) result = false; }
        else if (feature === 'height') { const n = px(val); if (n !== null && !(h === n)) result = false; }
        else if (feature === 'orientation') {
          if (val === 'portrait' && !(h >= w)) result = false;
          if (val === 'landscape' && !(w > h)) result = false;
        }
      }
    }
    return negate ? !result : result;
  });
};
/** Media-match snapshot for the signature cache key: matchMedia when
 *  available (mirroring the uncached scan), else the simple evaluator
 *  over the current viewport — a breakpoint flip changes this bit and
 *  invalidates the cached verdict even though no rule text changed. */
const authorRuleMediaMatches = (cond: string | null): boolean => {
  if (cond === null) return true;
  const text = cond.trim();
  if (!text) return true;
  try {
    const mm = (typeof window !== 'undefined' ? (window as { matchMedia?: unknown }).matchMedia : undefined);
    if (typeof mm === 'function') {
      const r = (mm as (q: string) => { matches?: unknown }).call(window, text);
      if (r && typeof r.matches === 'boolean') return r.matches;
    }
  } catch { /* fall through to the simple evaluator */ }
  return authorRuleSimpleMediaMatches(text);
};
function authorRuleSignature(el: Element): string {
  const parts: string[] = [];
  // Small string hash (sampled rule content below): catches a rule whose
  // selector/body CHANGED without changing any rule count — the old
  // count/length-only signature served the stale cached verdict then.
  const hashSample = (text: string): string => {
    // Strided-position hash over the WHOLE text (bounded ~128 probes):
    // hashing only a prefix missed same-length content edits past the
    // prefix and in the middle/end of a long selector/body.
    let h = 5381;
    const len = text.length;
    const step = len > 128 ? Math.ceil(len / 128) : 1;
    for (let i = 0; i < len; i += step) h = ((h * 33) ^ text.charCodeAt(i)) >>> 0;
    return `${len}:${h.toString(36)}`;
  };
  // Recursive rule sampler with a hard per-sheet budget: nested grouping
  // rules (cssRules) and imported sheets (styleSheet.cssRules) are
  // sampled too (an author rule hiding in an @media/@supports block or an
  // imported sheet changed the verdict without touching any top-level
  // sampled rule). Depth-capped (2) and budget-capped so the signature
  // stays O(sheets × sample), never O(rules).
  const MAX_SAMPLED_RULES_PER_SHEET = 16;
  const sampleRule = (rule: unknown, depth: number, budget: { left: number }): string => {
    try {
      if (budget.left <= 0) return '~';
      budget.left -= 1;
      if (!rule || typeof rule !== 'object') return '~';
      const rec = rule as {
        selectorText?: unknown; style?: { cssText?: unknown } | null;
        type?: unknown; cssText?: unknown;
        conditionText?: unknown; condition?: unknown; mediaText?: unknown; media?: unknown;
      };
      const selector = typeof rec.selectorText === 'string' ? hashSample(rec.selectorText) : '-';
      let cssText = '-';
      try {
        const rawCss: unknown = rec.style?.cssText;
        cssText = typeof rawCss === 'string' ? hashSample(rawCss) : '-';
      } catch { cssText = '?'; }
      // @media/@supports condition text: a same-length edit to the
      // condition (a breakpoint moved, a supports declaration swapped)
      // changes the verdict without touching selector/style/rules, so
      // hash it into the signature. For @media rules also fold in the
      // CURRENT mediaMatches bit: crossing a breakpoint flips it and
      // must invalidate the cached verdict even though the text is
      // unchanged. @supports conditions are viewport-independent, so
      // only their text is hashed.
      let conditionPart = '';
      try {
        const cond = authorRuleConditionTextOf(rec as Record<string, unknown>);
        if (cond !== null) {
          const ruleCssText = typeof rec.cssText === 'string' ? rec.cssText : '';
          const isSupports = rec.type === 12 || ruleCssText.startsWith('@supports');
          // Bare conditionText mirrors the scan (round-47): a
          // media-shaped bare conditionText IS a media rule here (its
          // match bit folds in below so a breakpoint flip
          // invalidates), while a container-shaped one (typed
          // @container, or bare text that does not parse as a media
          // query) never folds a bit.
          const bareConditionText = (!isSupports && rec.type !== 4 && !ruleCssText.startsWith('@media')
            && authorRuleMediaTextOf(rec as Record<string, unknown>) === null) ? cond : null;
          const bareMediaShaped = bareConditionText !== null && looksLikeMediaQueryText(bareConditionText);
          const isContainer = rec.type === 17 || ruleCssText.startsWith('@container')
            || (bareConditionText !== null && !bareMediaShaped);
          // Fold the CURRENT media-match bit ONLY for actual @media rules
          // (type 4 / @media text / a real media-condition field / a
          // media-shaped bare conditionText), mirroring the scan.
          const isMedia = !isContainer && (rec.type === 4 || ruleCssText.startsWith('@media')
            || (!isSupports && authorRuleMediaTextOf(rec as Record<string, unknown>) !== null) || bareMediaShaped);
          conditionPart = `@${hashSample(cond)}`;
          if (!isSupports && isMedia) conditionPart += `:${authorRuleMediaMatches(cond) ? 1 : 0}`;
        }
      } catch { conditionPart = '@?'; }
      let children = '';
      if (depth < 2) {
        try {
          const nested: unknown = (rule as { cssRules?: unknown }).cssRules;
          if (nested && typeof nested === 'object') children += `>${sampleRuleList(nested, depth + 1, budget)}`;
        } catch { children += '>?'; }
        try {
          const sheet: unknown = (rule as { styleSheet?: unknown }).styleSheet;
          if (sheet && typeof sheet === 'object') {
            // Imported-sheet flag (top-level sheetFlag parity): a
            // DISABLED imported sheet or one whose own media condition
            // stops matching contributes no author rules, so toggling
            // either must change the signature and invalidate the
            // cached verdict even though its sampled rules are unchanged.
            let importedFlag = '?';
            try {
              const sheetRec = sheet as Record<string, unknown>;
              let disabledFlag = '-';
              try { disabledFlag = sheetRec.disabled === true ? 'D' : '-'; } catch { disabledFlag = '?'; }
              let mediaFlag = 'M-';
              try {
                const sheetMedia = authorRuleMediaTextOf(sheetRec);
                mediaFlag = sheetMedia === null ? 'M-' : authorRuleMediaMatches(sheetMedia) ? 'M1' : 'M0';
              } catch { mediaFlag = 'M?'; }
              importedFlag = `${disabledFlag}${mediaFlag}:`;
            } catch { importedFlag = '?:'; }
            const imported: unknown = (sheet as { cssRules?: unknown }).cssRules;
            children += imported && typeof imported === 'object' ? `>${importedFlag}${sampleRuleList(imported, depth + 1, budget)}` : `>${importedFlag}?`;
          }
        } catch { children += '>?'; }
      }
      return `${selector}/${cssText}${conditionPart}${children}`;
    } catch { return '?'; }
  };
  const sampleRuleList = (rules: { length: number; item?: unknown } | unknown, depth: number, budget: { left: number }): string => {
    try {
      const len: unknown = (rules as { length?: unknown } | null)?.length;
      if (typeof len !== 'number' || !Number.isFinite(len) || len < 0) return '?';
      if (len === 0) return '0[]';
      // Strided probes across the whole list (eighths + last), not only
      // first/middle/last — a same-length content edit to any sampled
      // rule position invalidates the cache.
      const probes = [...new Set([
        0,
        Math.floor(len / 8), Math.floor(len / 4), Math.floor((3 * len) / 8),
        Math.floor(len / 2), Math.floor((5 * len) / 8), Math.floor((3 * len) / 4),
        Math.floor((7 * len) / 8), len - 1,
      ])].filter((p) => p >= 0 && p < len);
      const parts = probes.map((p) => {
        try { return sampleRule((rules as { [key: number]: unknown })[p], depth, budget); } catch { return '?'; }
      });
      return `${len}[${parts.join(',')}]`;
    } catch { return '?'; }
  };
  const addList = (list: unknown): void => {
    try {
      if (!list || typeof list !== 'object') { parts.push('0/0'); return; }
      let count = 0;
      let ruleTotal = 0;
      const sheetParts: string[] = [];
      for (const sheet of list as Iterable<unknown>) {
        count += 1;
        // Sheet-level flag (scan parity): a DISABLED sheet or one whose
        // own media condition does not match contributes no author rules,
        // so toggling either must change the signature and invalidate
        // the cached verdict just like a rule edit would.
        let sheetFlag = '';
        try {
          const sheetRec = sheet as Record<string, unknown> | null;
          let disabledFlag = '-';
          try { disabledFlag = sheetRec?.disabled === true ? 'D' : '-'; } catch { disabledFlag = '?'; }
          let mediaFlag = 'M-';
          try {
            const sheetMedia = sheetRec && typeof sheetRec === 'object' ? authorRuleMediaTextOf(sheetRec) : null;
            mediaFlag = sheetMedia === null ? 'M-' : authorRuleMediaMatches(sheetMedia) ? 'M1' : 'M0';
          } catch { mediaFlag = 'M?'; }
          sheetFlag = `${disabledFlag}${mediaFlag}:`;
        } catch { sheetFlag = '?:'; }
        try {
          const rules = (sheet as { cssRules?: unknown } | null)?.cssRules;
          const len = rules && typeof rules === 'object' ? (rules as { length?: unknown }).length : undefined;
          if (typeof len === 'number' && Number.isFinite(len)) {
            ruleTotal += len;
            // Per-sheet content sample: length + strided rule selector &
            // style hashes, recursing into nested/imported rules within
            // a bounded budget. A same-length content edit to a sampled
            // rule changes the signature and invalidates the cache; the
            // cost stays O(sheets × sample), never O(rules).
            sheetParts.push(`${sheetFlag}${sampleRuleList(rules as never, 0, { left: MAX_SAMPLED_RULES_PER_SHEET })}`);
          } else {
            ruleTotal += -1;
            sheetParts.push(`${sheetFlag}?`);
          }
        } catch { ruleTotal += -1; sheetParts.push(`${sheetFlag}!`); }
      }
      parts.push(`${count}/${ruleTotal}:${sheetParts.join(';')}`);
    } catch { parts.push('?'); }
  };
  try { addList(el.ownerDocument?.styleSheets); } catch { parts.push('?'); }
  try {
    const root = el.getRootNode?.() as (Node & { adoptedStyleSheets?: unknown; styleSheets?: unknown }) | null;
    if (root) {
      addList(root.adoptedStyleSheets);
      addList(root.styleSheets);
    }
  } catch { /* no tree-root sheets */ }
  return parts.join('|');
}
function hasAuthorRuleForProperty(el: Element, property: string): boolean {
  let signature = '';
  try { signature = authorRuleSignature(el); } catch { signature = ''; }
  // The cached verdict key also carries a mediaMatches/viewport
  // snapshot: the signature above folds in each sampled @media rule's
  // current match bit, and the viewport dimensions cover any
  // unsampled @media rule — a breakpoint flip in either changes the
  // key and forces a rescan instead of serving the stale verdict.
  try {
    const vw = typeof window !== 'undefined' ? window.innerWidth : undefined;
    const vh = typeof window !== 'undefined' ? window.innerHeight : undefined;
    signature += `|viewport:${vw}x${vh}`;
  } catch { signature += '|viewport:?'; }
  // Element match-inputs fingerprint (bounded): the cached verdict is
  // keyed by the ELEMENT OBJECT, but the same object can change the
  // attributes rules match on between checks (React toggling a class
  // or id) while every sheet stays identical — tag + id + class attr
  // in the key forces a rescan on such a flip. Guarded per part: an
  // unreadable part reads '?' instead of escaping the check.
  const partOf = (read: () => unknown): string => {
    try {
      const value = read();
      return typeof value === 'string' ? value : '';
    } catch { return '?'; }
  };
  // Bounded element fingerprint (round-47 widening): tag + id + class
  // alone miss attribute selectors ([data-state="on"]), descendant
  // selectors (ancestor attribute/class flips), and structural
  // pseudo-classes (:first-child/:nth-child/:empty depend on sibling
  // position/count and child count) — all of which can flip the
  // verdict for the SAME element object with sheets unchanged. The
  // fingerprint therefore also samples attribute names+values
  // (bounded count/length), the composed ancestor chain to depth 4,
  // the whole sibling list (identity hash + first/last/prev/next and
  // uncapped index/total), and a child identity sample beyond the
  // child count — every read independently guarded (round-48 bounds
  // widening replaces the round-47 parent-only/capped-index samples).
  const attrSampleOf = (node: unknown, limit: number): string => {
    try {
      const attrs = (node as Element).attributes;
      if (!attrs || typeof attrs !== 'object') return '-';
      let count = 0;
      try { count = typeof attrs.length === 'number' && Number.isFinite(attrs.length) ? attrs.length : 0; } catch { count = 0; }
      const parts: string[] = [];
      const n = Math.min(count, limit);
      for (let i = 0; i < n; i += 1) {
        try {
          const attr = attrs[i];
          if (!attr) { parts.push('?'); continue; }
          const aname = partOf(() => attr.name);
          const aval = partOf(() => String(attr.value).slice(0, 32));
          parts.push(`${aname}=${aval}`);
        } catch { parts.push('?'); }
      }
      return `${count}[${parts.join(',')}]`;
    } catch { return '?'; }
  };
  const nodeFingerprint = (node: unknown, attrLimit: number, includeChildren = true): string => {
    try {
      if (!node || typeof node !== 'object') return '-';
      const n = node as Element;
      const tag = partOf(() => n.tagName);
      const id = partOf(() => (typeof n.getAttribute === 'function' ? n.getAttribute('id') : null) ?? (n as HTMLElement).id);
      const cls = partOf(() => (typeof n.getAttribute === 'function' ? n.getAttribute('class') : null) ?? (n as HTMLElement).className);
      const kids = partOf(() => String(n.childElementCount));
      // Child identity hash sample (round-48): the count alone missed a
      // same-count child swap (:empty flips, :has(> .x) first/last child
      // identity) — sample the first few children's shallow fingerprints
      // plus the last child's, each read independently guarded.
      let childSample = '';
      if (includeChildren) {
        try {
          const parts: string[] = [];
          let child: Element | null = null;
          try { child = n.firstElementChild; } catch { child = null; }
          let sampled = 0;
          while (child && sampled < 8) {
            parts.push(nodeFingerprint(child, 4, false));
            sampled += 1;
            let nextChild: Element | null = null;
            try { nextChild = child.nextElementSibling; } catch { nextChild = null; }
            child = nextChild;
          }
          try {
            const lastChild = n.lastElementChild;
            if (lastChild) parts.push(`last:${nodeFingerprint(lastChild, 4, false)}`);
          } catch { parts.push('last:?'); }
          childSample = `|c:[${parts.join(',')}]`;
        } catch { childSample = '|c:?'; }
      }
      return `${tag}#${id}.${cls}(${attrSampleOf(n, attrLimit)})kids:${kids}${childSample}`;
    } catch { return '?'; }
  };
  // Bounds widened (round-48): the element's own attributes sample to
  // 32 (a matching attribute past the old 12-cap flipped the verdict
  // invisibly); ancestors walk a bounded chain (below); siblings are
  // sampled whole (below) instead of the capped index walk.
  const elFp = nodeFingerprint(el, 32);
  // Ancestor chain sample (round-48): descendant combinators match on
  // grandparents and up, so walk composed ancestors to depth 4
  // (parent/grandparent/great-grandparent/great-great-grandparent)
  // sampling attrs/classes at each level — the parent-only sample
  // missed a grandparent attribute flip.
  let ancestorFp = '-';
  try {
    // Sibling index of ONE node among its parent's element children
    // (round-49): parent-children identity scan first, previous-
    // sibling identity walk as fallback — property reads on siblings
    // are never fingerprinted here, only identities walked.
    const siblingIndexOf = (node: Element): string => {
      try {
        const parentEl = composedParent(node);
        if (parentEl) {
          try {
            const kids = [...parentEl.children];
            const at = kids.indexOf(node);
            if (at >= 0) return String(at);
          } catch { /* fall through to the identity walk */ }
        }
      } catch { /* fall through to the identity walk */ }
      try {
        let idx = 0;
        const seenSibs = new Set<Element>();
        for (let s: Element | null = node.previousElementSibling; s && !seenSibs.has(s) && seenSibs.size < 10000;) {
          seenSibs.add(s);
          idx += 1;
          let prev: Element | null = null;
          try { prev = s.previousElementSibling; } catch { prev = null; }
          s = prev;
        }
        return String(idx);
      } catch { return '?'; }
    };
    const parts: string[] = [];
    let ancestor: Element | null = null;
    try { ancestor = composedParent(el); } catch { ancestor = null; }
    let depth = 0;
    const seenAncestors = new Set<Element>();
    while (ancestor && depth < 4 && !seenAncestors.has(ancestor)) {
      seenAncestors.add(ancestor);
      depth += 1;
      // Each ancestor's SIBLING INDEX rides along (round-49): a
      // wrapper moved among its siblings flips :nth-child/sibling-
      // combinator matches for descendants even when every sampled
      // attribute/class stays identical.
      parts.push(`${nodeFingerprint(ancestor, 6, depth === 1)}@${siblingIndexOf(ancestor)}`);
      let nextAncestor: Element | null = null;
      try { nextAncestor = composedParent(ancestor); } catch { nextAncestor = null; }
      ancestor = nextAncestor;
    }
    ancestorFp = parts.length > 0 ? parts.join('>') : '-';
  } catch { ancestorFp = '?'; }
  // Cheap cache lookup BEFORE the full sibling signature (round-49):
  // sheets+viewport+el+ancestor (with sibling indices) plus the
  // cheap sibling part (identity index/total + first/last/prev/next
  // shallow fingerprints) is computed first; a cached verdict keyed
  // by exactly that cheap string returns WITHOUT walking and
  // fingerprinting every sibling. Only a cheap miss pays for the
  // full all-siblings walk below.
  const cheapKey = ((): string => {
    let cheapSib = '?';
    try {
      let cheapIdx = '?';
      let cheapTotal = '?';
      let prevSibC: Element | null = null;
      let nextSibC: Element | null = null;
      try { prevSibC = (el as Element).previousElementSibling; } catch { prevSibC = null; }
      try { nextSibC = (el as Element).nextElementSibling; } catch { nextSibC = null; }
      try {
        const parentEl = composedParent(el);
        if (parentEl) {
          const kids = [...parentEl.children];
          const at = kids.indexOf(el as Element);
          if (at >= 0) { cheapIdx = String(at); cheapTotal = String(kids.length); }
        }
      } catch { /* identity-walk fallback below */ }
      if (cheapIdx === '?') {
        // Identity-only counts (no per-sibling fingerprint reads):
        let prevCount = 0;
        const seenP = new Set<Element>();
        for (let s: Element | null = prevSibC; s && !seenP.has(s) && seenP.size < 10000;) {
          seenP.add(s); prevCount += 1;
          let p: Element | null = null;
          try { p = s.previousElementSibling; } catch { p = null; }
          s = p;
        }
        let nextCount = 0;
        const seenN = new Set<Element>();
        for (let s: Element | null = nextSibC; s && !seenN.has(s) && seenN.size < 10000;) {
          seenN.add(s); nextCount += 1;
          let n: Element | null = null;
          try { n = s.nextElementSibling; } catch { n = null; }
          s = n;
        }
        cheapIdx = String(prevCount);
        cheapTotal = String(prevCount + 1 + nextCount);
      }
      let firstC = '-';
      let lastC = '-';
      try {
        const parentEl = composedParent(el);
        firstC = nodeFingerprint(parentEl?.firstElementChild ?? null, 4, false);
        lastC = nodeFingerprint(parentEl?.lastElementChild ?? null, 4, false);
      } catch { firstC = '?'; lastC = '?'; }
      cheapSib = `idx:${cheapIdx}|total:${cheapTotal}|first:${firstC}|last:${lastC}|prev:${nodeFingerprint(prevSibC, 8)}|next:${nodeFingerprint(nextSibC, 8)}`;
    } catch { cheapSib = '?'; }
    return `${signature}|el:${elFp}|anc:${ancestorFp}|cheap:${cheapSib}`;
  })();
  try {
    const cheapHit = authorRulePropertyCache.get(el)?.get(property);
    if (cheapHit && cheapHit.cheapKey !== undefined && cheapHit.cheapKey === cheapKey) return cheapHit.value;
  } catch { /* cache unreadable: fall through to the full signature */ }
  let siblingFp = '?';
  try {
    const prevSib = (el as Element).previousElementSibling;
    const nextSib = (el as Element).nextElementSibling;
    // All-siblings sample (round-48): walk EVERY previous/next sibling
    // (the old index walk capped at 16, so :nth-child(20) flips at
    // index 17+ were invisible) building an identity hash over the
    // whole sibling list, plus the explicit first/last/prev/next
    // fingerprints and the uncapped index/total counts. The walk is
    // seen-set + hard-capped only against a hostile fabricating
    // fixture (mirrors the descent caps), never at test scale.
    let idxPart = '?';
    let totalPart = '?';
    let allHashPart = '?';
    let firstPart = '-';
    let lastPart = '-';
    try {
      const prevParts: string[] = [];
      let idx = 0;
      const seenPrev = new Set<Element>();
      for (let s: Element | null = prevSib; s && !seenPrev.has(s) && seenPrev.size < 10000;) {
        seenPrev.add(s);
        idx += 1;
        try { prevParts.push(nodeFingerprint(s, 0, false)); } catch { prevParts.push('?'); }
        let prevNext: Element | null = null;
        try { prevNext = s.previousElementSibling; } catch { prevNext = null; }
        s = prevNext;
      }
      idxPart = String(idx);
      const nextParts: string[] = [];
      let nextCount = 0;
      const seenNext = new Set<Element>();
      for (let s: Element | null = nextSib; s && !seenNext.has(s) && seenNext.size < 10000;) {
        seenNext.add(s);
        nextCount += 1;
        try { nextParts.push(nodeFingerprint(s, 0, false)); } catch { nextParts.push('?'); }
        let nextNext: Element | null = null;
        try { nextNext = s.nextElementSibling; } catch { nextNext = null; }
        s = nextNext;
      }
      totalPart = String(idx + 1 + nextCount);
      const allSiblingsText = [...prevParts.reverse(), nodeFingerprint(el, 0, false), ...nextParts].join('|');
      // Length + SAMPLED WINDOWS hash (round-49): hashing only the
      // first 8192 chars made a tail-only sibling change (same total
      // length) invisible. The sampled windows cover the head, the
      // TAIL, and strided quarter windows, so a change in any region
      // of a long sibling text moves the hash (length already pins
      // the total size) without hashing the whole joined string.
      let allHash = 5381;
      const hashWindow = (from: number, to: number): void => {
        const start = Math.max(0, from);
        const end = Math.min(allSiblingsText.length, to);
        for (let i = start; i < end; i += 1) allHash = ((allHash * 33) ^ allSiblingsText.charCodeAt(i)) >>> 0;
        // Window separator: mixing the boundary keeps a window shift
        // from aliasing with the neighbouring window's content.
        allHash = ((allHash * 33) ^ 35) >>> 0;
      };
      hashWindow(0, 8192);
      if (allSiblingsText.length > 8192) {
        hashWindow(allSiblingsText.length - 8192, allSiblingsText.length);
        for (const fraction of [0.25, 0.5, 0.75]) {
          const center = Math.floor(allSiblingsText.length * fraction);
          hashWindow(center - 1024, center + 1024);
        }
      }
      allHashPart = `${allSiblingsText.length}:${allHash.toString(36)}`;
      try {
        const parentEl = composedParent(el);
        firstPart = nodeFingerprint(parentEl?.firstElementChild ?? null, 4, false);
        lastPart = nodeFingerprint(parentEl?.lastElementChild ?? null, 4, false);
      } catch { firstPart = '?'; lastPart = '?'; }
    } catch { /* parts above keep their '?' defaults */ }
    siblingFp = `all:${allHashPart}|idx:${idxPart}|total:${totalPart}|first:${firstPart}|last:${lastPart}|prev:${nodeFingerprint(prevSib, 8)}|next:${nodeFingerprint(nextSib, 8)}`;
  } catch { siblingFp = '?'; }
  signature = `${cheapKey}|sib:${siblingFp}`;
  try {
    const hit = authorRulePropertyCache.get(el)?.get(property);
    if (hit && hit.signature === signature) return hit.value;
  } catch { /* cache unreadable: rescan */ }
  const value = hasAuthorRuleForPropertyUncached(el, property);
  try {
    let byProperty = authorRulePropertyCache.get(el);
    if (!byProperty) {
      byProperty = new Map();
      authorRulePropertyCache.set(el, byProperty);
    }
    byProperty.set(property, { signature, cheapKey, value });
  } catch { /* cache write best-effort */ }
  return value;
}

/** Explicit reading-order of ONE element: inline declaration, else the
 *  COMPUTED value when the engine reports a non-empty integer (a stylesheet
 *  rule on a wrapper counts; an absent/empty computed value does not). */
function explicitReadingOrderOf(el: Element | null): number | null {
  if (!el) return null;
  const inline = parseInlineIntegerDeclaration(el, 'reading-order');
  if (inline !== null) {
    if (inline.important) return inline.value;
    // Inline normal loses to a stylesheet !important: a differing valid
    // computed value wins — INCLUDING a computed 0. With an inline
    // declaration present, a differing computed value can only be a
    // real cascaded rule overriding it (inline normal would otherwise
    // win over stylesheet normal), so cascaded-zero is explicit here,
    // unlike the no-inline branch below where a computed 0 is the
    // indistinguishable default. Returning null for it would keep
    // walking ancestors and let a wrapper's reading-order misposition
    // this element's stops.
    const computed = computedIntegerValue(el, 'readingOrder');
    if (computed !== null && computed !== inline.value) return computed;
    return inline.value;
  }
  const parsed = computedIntegerValue(el, 'readingOrder');
  if (parsed !== null) {
    if (parsed !== 0) return parsed;
    // A computed 0 with NO inline declaration is the indistinguishable
    // default every element reports — EXCEPT when an author rule actually
    // sets reading-order: 0 on this element (a cascaded zero, e.g. a
    // stylesheet !important 0), which must stay explicit so a wrapper's
    // reading-order does not misposition this element. Detect that via
    // CSSOM; otherwise return null and keep walking ancestors.
    return hasAuthorRuleForProperty(el, 'reading-order') ? 0 : null;
  }
  return null;
}

function effectiveReadingOrderOf(el: Element | null, scopeEl: Element | null): number {
  if (!el) return 0;
  let node: Element | null = el;
  const seen = new Set<Element>();
  let depth = 0;
  while (node && node !== scopeEl && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    const explicit = explicitReadingOrderOf(node);
    if (explicit !== null) return explicit;
    node = composedParent(node);
  }
  return readingOrderOf(el);
}

/** The element's own CSS `order` value (integer, default 0) for the
 *  order-modified tie-break in reading-flow scopes. */
function cssOrderOf(el: Element | null): number {
  if (!el) return 0;
  const inline = parseInlineIntegerDeclaration(el, 'order');
  if (inline !== null) {
    if (inline.important) return inline.value;
    // Inline normal loses to a stylesheet !important: a differing valid
    // computed value is the cascaded truth; otherwise inline stands.
    const computed = computedIntegerValue(el, 'order');
    return computed !== null && computed !== inline.value ? computed : inline.value;
  }
  const computed = computedIntegerValue(el, 'order');
  return computed !== null ? computed : 0;
}

/** Explicit CSS `order` of ONE element: inline declaration, else a COMPUTED
 *  non-zero value, else a cascaded 0 detected via an author rule (see
 *  explicitReadingOrderOf). A bare computed 0 — the default every element
 *  reports — is NOT explicit and must not stop the ancestor walk. */
function explicitCssOrderOf(el: Element | null): number | null {
  if (!el) return null;
  const inline = parseInlineIntegerDeclaration(el, 'order');
  if (inline !== null) {
    if (inline.important) return inline.value;
    // Inline normal loses to a stylesheet !important: a differing valid
    // computed value wins — INCLUDING a computed 0 (an explicit cascaded
    // zero when an inline declaration is present; see
    // explicitReadingOrderOf for why it must not read as unset here).
    const computed = computedIntegerValue(el, 'order');
    if (computed !== null && computed !== inline.value) return computed;
    return inline.value;
  }
  const parsed = computedIntegerValue(el, 'order');
  if (parsed === null) return null;
  if (parsed !== 0) return parsed;
  return hasAuthorRuleForProperty(el, 'order') ? 0 : null;
}

/** Effective CSS `order` for reading-flow tie-breaks: the nearest
 *  ancestor-or-self (within `scopeEl`, exclusive) carrying an explicit
 *  order decides — a wrapper that is the flow item positions ALL its
 *  descendant stops by its order, not just stops that are the wrapper
 *  itself. Falls back to the element's own cssOrderOf. */
function effectiveCssOrderOf(el: Element | null, scopeEl: Element | null): number {
  if (!el) return 0;
  let node: Element | null = el;
  const seen = new Set<Element>();
  let depth = 0;
  while (node && node !== scopeEl && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    const explicit = explicitCssOrderOf(node);
    if (explicit !== null) return explicit;
    node = composedParent(node);
  }
  return cssOrderOf(el);
}

function isPopoverElement(node: Element): boolean {
  try { return (node as HTMLElement).hasAttribute?.('popover') ?? false; } catch { return false; }
}

/** Whether these mutations ADD an iframe, a popover, or a popover trigger
 *  anywhere in an added subtree (flat-tree walk of the added node only).
 *  The iframe/popover observers below gate their full scans on this: a
 *  text/attribute churn mutation previously ran `scanIframes` — full
 *  flat-tree walks plus a `tabbableIn` — on EVERY mutation record batch. */
function mutationAddsIframeOrPopover(mutations: ReadonlyArray<MutationRecord>): boolean {
  for (const record of mutations) {
    // Attribute-only popover changes (adding `popover` to an existing
    // element, or `popovertarget` to an existing button) arrive with no
    // added nodes: gate them in on the target / attribute name itself.
    try {
      if (record.type === 'attributes') {
        const target = record.target;
        if (target && target.nodeType === 1) {
          const el = target as Element;
          try {
            if (el.tagName === 'IFRAME') return true;
            if (isPopoverElement(el)) return true;
            if ((el as HTMLElement).getAttribute?.('popovertarget')) return true;
            if (popoverTargetElementOf(el)) return true;
          } catch { /* fall through to the attribute-name check */ }
          const attrName = (record as { attributeName?: unknown }).attributeName;
          if (attrName === 'popover' || attrName === 'popovertarget') return true;
        }
        continue;
      }
    } catch { /* keep scanning the batch */ }
    for (const node of record.addedNodes) {
      if (!node || node.nodeType !== 1) continue;
      // allTreeElements, not flatElements: a new shadow host's LIGHT
      // children (e.g. an unassigned popover) are invisible to the flat
      // walk, which descends only into the shadow tree.
      for (const el of allTreeElements(node as Element)) {
        try {
          if (el.tagName === 'IFRAME') return true;
          if (isPopoverElement(el)) return true;
          if ((el as HTMLElement).getAttribute?.('popovertarget')) return true;
          if (popoverTargetElementOf(el)) return true;
        } catch { /* keep scanning the added subtree */ }
      }
    }
  }
  return false;
}

/** Whether these mutations REMOVE an iframe (or a popover) from the tree:
 *  a frame moved out of the dialog arrives as a removal with no added
 *  nodes, and the adds-gate above alone would never rescan — leaving its
 *  listeners attached until cleanup. The scan observers also trigger on
 *  removals so scanIframes can detach the absent frame promptly. */
function mutationRemovesIframeOrPopover(mutations: ReadonlyArray<MutationRecord>): boolean {
  for (const record of mutations) {
    try {
      for (const node of record.removedNodes) {
        if (!node || node.nodeType !== 1) continue;
        for (const el of allTreeElements(node as Element)) {
          try {
            if (el.tagName === 'IFRAME') return true;
            if (isPopoverElement(el)) return true;
          } catch { /* keep scanning the removed subtree */ }
        }
      }
    } catch { /* keep scanning the batch */ }
  }
  return false;
}

/** The element a popover declares as its target — the native
 *  `popoverTargetElement` (the actual invoker for popover-target buttons),
 *  where the engine/fixture exposes it. */
function popoverTargetElementOf(el: Element): Element | null {
  try {
    const target = (el as HTMLElement & { popoverTargetElement?: unknown }).popoverTargetElement;
    return target && typeof target === 'object' ? (target as Element) : null;
  } catch { return null; }
}

/** Actual-invoker cache, recorded AT TOGGLE TIME: a capture-phase click on
 *  a popover target (the invoker element itself, even when the click lands
 *  on its contents or inside a shadow tree) and a `toggle` event carrying
 *  the native `popoverTargetElement` both pin WHICH trigger opened a given
 *  popover, instead of guessing the first `popovertarget` match in tree
 *  order when several triggers name the same popover. */
const popoverInvokerCache = new WeakMap<Element, Element>();
const rememberPopoverInvoker = (invoker: Element, popover: Element): void => {
  try { popoverInvokerCache.set(popover, invoker); } catch { /* gone */ }
};
const onPopoverInvokerClick = (event: MouseEvent): void => {
    try {
      // composedPath is a FUNCTION: its `.length` is its arity (0), never the
      // path length — calling it (guarded) is the only way to see the actual
      // path, so contents/shadow clicks cache the real invoker instead of
      // only ever examining the retargeted target.
      let path: Array<EventTarget | null>;
      try {
        path = typeof event.composedPath === 'function' ? event.composedPath() : [event.target];
      } catch { path = [event.target]; }
      if (!Array.isArray(path) || path.length === 0) path = [event.target];
      for (const node of path) {
        if (!node || typeof node !== 'object' || !('getAttribute' in node)) continue;
        const candidate = node as HTMLElement;
        let popover: Element | null = popoverTargetElementOf(candidate);
        if (!popover) {
          const targetId = candidate.getAttribute?.('popovertarget');
          if (targetId) popover = elementByIdInTreeRoot(candidate, targetId);
        }
        if (popover) { rememberPopoverInvoker(candidate, popover); break; }
      }
    } catch { /* invoker tracking is best-effort */ }
};
const onPopoverInvokerToggle = (event: Event): void => {
  try {
    const popover = event.target as Element | null;
    if (!popover) return;
    // Clear the cached invoker on close: a detached/repointed trigger from
    // a previous open must never preempt the next open's scan.
    const newState = (event as unknown as { newState?: unknown }).newState;
    if (newState === 'closed') {
      try { popoverInvokerCache.delete(popover); } catch { /* gone */ }
      return;
    }
    const invoker = popoverTargetElementOf(popover);
    if (invoker) rememberPopoverInvoker(invoker, popover);
  } catch { /* invoker tracking is best-effort */ }
};
// Lazy-guarded install: the import-time registration used to run bare at
// module load, so a throwing `document.addEventListener` (hostile stub /
// revoked document) took the whole module down with it. Each leg now
// installs in its own try (a failed leg stays uninstalled and RETRIES
// lazily on first use — findAllPopoverTriggers / modal mount), and the
// import-time attempt itself is wrapped so loading never throws here.
let popoverInvokerClickInstalled = false;
let popoverInvokerToggleInstalled = false;
function ensurePopoverInvokerTracking(): void {
  try {
    if (typeof document === 'undefined' || typeof document.addEventListener !== 'function') return;
    if (!popoverInvokerClickInstalled) {
      try { document.addEventListener('click', onPopoverInvokerClick, true); popoverInvokerClickInstalled = true; } catch { /* lazy retry on use */ }
    }
    if (!popoverInvokerToggleInstalled) {
      try { document.addEventListener('toggle', onPopoverInvokerToggle, true); popoverInvokerToggleInstalled = true; } catch { /* lazy retry on use */ }
    }
  } catch { /* tracking install is best-effort */ }
}
try { ensurePopoverInvokerTracking(); } catch { /* import-time install deferred to first use */ }

/** Every element in the composed tree under `root`, PLUS light-DOM children
 *  a shadow host short-circuits in the flat tree (unassigned light children,
 *  e.g. an unassigned popover) — deduped, shadow subtree first. */
function allTreeElements(root: Element): Element[] {
  const out: Element[] = [];
  const seen = new Set<Element>();
  const visit = (node: Element, depth: number): void => {
    if (seen.has(node) || depth > MAX_DESCENT_DEPTH || out.length >= MAX_DESCENT_NODES) return;
    seen.add(node);
    out.push(node);
    const el = node as HTMLElement;
    // Per-element guarded reads (round-49, flatElements parity): a
    // throwing tagName/nodeType skips only this descent leg, never
    // the whole tree scan (popover gathering in tabbableIn rides on
    // this walk).
    let tagName = '';
    try { tagName = el.tagName; } catch { tagName = ''; }
    if (tagName === 'SLOT') {
      let assigned: Node[] = [];
      try {
        const slot = el as unknown as HTMLSlotElement;
        if (typeof slot.assignedNodes === 'function') assigned = slot.assignedNodes({ flatten: true });
      } catch { assigned = []; }
      for (const child of assigned) {
        if (out.length >= MAX_DESCENT_NODES) return;
        let isElementChild = false;
        try { isElementChild = child.nodeType === 1; } catch { isElementChild = false; }
        if (isElementChild) {
          try { visit(child as Element, depth + 1); } catch { /* skip the hostile assigned node */ }
        }
      }
    }
    let shadow: ShadowRoot | null = null;
    try { shadow = el.shadowRoot ?? null; } catch { shadow = null; }
    if (shadow) {
      let shadowKids: Element[] = [];
      try { shadowKids = [...shadow.children]; } catch { shadowKids = []; }
      for (const child of shadowKids) {
        if (out.length >= MAX_DESCENT_NODES) return;
        try { visit(child, depth + 1); } catch { /* skip the hostile shadow child */ }
      }
    }
    let kids: Element[] = [];
    try { kids = [...el.children]; } catch { kids = []; }
    if (!Array.isArray(kids)) kids = [];
    for (const child of kids) {
      if (out.length >= MAX_DESCENT_NODES) return;
      try { visit(child, depth + 1); } catch { /* skip the hostile child */ }
    }
  };
  try { visit(root, 0); } catch { /* unreadable root: collected prefix stands */ }
  return out;
}

/** Resolve `id` in the tree root `el` actually lives in (its document or
 *  shadow root), never the bare ownerDocument: duplicate ids across shadow
 *  roots must resolve to the candidate's own tree, first-in-tree there. */
function elementByIdInTreeRoot(el: Element, id: string): Element | null {
  if (!id) return null;
  try {
    const root = el.getRootNode?.() as (Node & { getElementById?: unknown }) | null;
    if (root && typeof root.getElementById === 'function') {
      const hit = (root.getElementById as (id: string) => unknown)(id);
      return hit && typeof hit === 'object' ? hit as Element : null;
    }
    // No getElementById on the tree root (a Document/Fragment/ShadowRoot
    // fixture without it): search the ROOT's whole subtree by walking its
    // childNodes recursively — never just the candidate element's own
    // subtree, which missed every popover outside `el` (the Document case
    // has no tagName, so the old fallback rooted the walk at `el` itself).
    // Shadow content is walked too (a host's shadowRoot childNodes ride
    // along), keeping the old flat-tree coverage.
    const start: Node = (root && typeof root === 'object') ? root : el;
    // Descent-capped stack walk (depth + node count, like the flat-tree
    // walks above): a hostile childNodes/shadow fabrication must not grow
    // this stack or the seen-set without bound.
    const stack: Array<{ node: Node; depth: number }> = [{ node: start, depth: 0 }];
    const seen = new Set<Node>();
    while (stack.length > 0) {
      const { node, depth } = stack.pop() as { node: Node; depth: number };
      if (seen.has(node) || depth > MAX_DESCENT_DEPTH || seen.size >= MAX_DESCENT_NODES) continue;
      seen.add(node);
      try {
        if (node.nodeType === 1 && (node as HTMLElement).id === id) return node as Element;
      } catch { /* keep walking */ }
      if (depth >= MAX_DESCENT_DEPTH || seen.size >= MAX_DESCENT_NODES) continue;
      try {
        const shadow = node.nodeType === 1 ? (node as HTMLElement).shadowRoot : null;
        if (shadow) stack.push({ node: shadow as unknown as Node, depth: depth + 1 });
      } catch { /* no shadow access */ }
      try {
        const kids = node.childNodes;
        for (let i = kids.length - 1; i >= 0; i -= 1) stack.push({ node: kids[i], depth: depth + 1 });
      } catch { /* leaf */ }
    }
    return null;
  } catch { return null; }
}

/** Whether a cached invoker still targets `popover`: still connected, and
 *  its declared target (native back-pointer, its popover's own
 *  popoverTargetElement, or its tree-root-resolved `popovertarget`) still
 *  names this popover. A detached or repointed trigger fails here so the
 *  caller rescans instead of splicing after a stale invoker. */
function cachedInvokerStillTargets(cached: Element, popover: Element): boolean {
  try {
    if ((cached as HTMLElement).isConnected === false) return false;
  } catch { return false; }
  try {
    if (popoverTargetElementOf(popover) === cached) return true;
    const direct = popoverTargetElementOf(cached);
    if (direct) return direct === popover;
    const attr = (cached as HTMLElement).getAttribute?.('popovertarget');
    if (attr) {
      const resolved = elementByIdInTreeRoot(cached, attr);
      if (resolved) return resolved === popover;
      return attr === (popover as HTMLElement).id && !!(popover as HTMLElement).id;
    }
    return false;
  } catch { return false; }
}

/** ALL invokers that target `popover`, in authority order: its own
 *  `popoverTargetElement`, a still-valid toggle-time cached invoker, then
 *  (preferred candidates first, then the whole document, then its own
 *  tree) every element whose `popoverTargetElement` is this popover and
 *  every `popovertarget` match resolved in the CANDIDATE's tree root
 *  (duplicate ids across shadow roots never misresolve to this popover),
 *  then unresolved `popovertarget` matches (attribute names the id but
 *  resolves nowhere — cross-tree/portaled). Several buttons may declare
 *  the same popover id: gathering must consider EVERY trigger (an
 *  in-dialog trigger qualifies its popover even when an earlier
 *  out-of-dialog button names the same id), while single-trigger
 *  consumers take the first, exactly as before. */
function findAllPopoverTriggers(popover: Element, preferredCandidates: Iterable<Element> = []): HTMLElement[] {
  // Declared OUTSIDE the try: a throw anywhere below (e.g. an unguarded
  // whole-document scan over a hostile fixture) must preserve the triggers
  // already found, never discard them to an empty result.
  const triggers: HTMLElement[] = [];
  try {
    const seenTriggers = new Set<Element>();
    const addTrigger = (candidate: Element): void => {
      if (seenTriggers.has(candidate)) return;
      seenTriggers.add(candidate);
      triggers.push(candidate as HTMLElement);
    };
    const direct = popoverTargetElementOf(popover);
    if (direct) addTrigger(direct);
    // Lazy retry of the guarded invoker-listener install (see above): a
    // leg that failed at import installs here on first use.
    ensurePopoverInvokerTracking();
    const cached = popoverInvokerCache.get(popover);
    if (cached) {
      if (cachedInvokerStillTargets(cached, popover)) addTrigger(cached);
      else { try { popoverInvokerCache.delete(popover); } catch { /* gone */ } }
    }
    // Short-circuit: the popover's own native invoker or a still-valid
    // toggle-time cached invoker IS the actual trigger — scanning the
    // whole document (and the popover's own tree) on every call made
    // tabbableIn's scope/anchor resolution O(scopes x document). The full
    // multi-trigger scan below only runs when neither authority exists
    // (e.g. engines/fixtures with no native invoker), preserving the
    // every-declaring-button gathering for that case.
    if (triggers.length > 0) return triggers;
    const id = (popover as HTMLElement).id;
    const seen = new Set<Element>();
    // Candidate lists in authority order (preferred, document, own tree),
    // deduped across lists.
    const lists: Element[][] = [];
    const takeList = (candidates: Iterable<Element>): Element[] => {
      const list = [...candidates].filter((c) => {
        if (seen.has(c)) return false;
        seen.add(c);
        return true;
      });
      lists.push(list);
      return list;
    };
    const collectNative = (list: Element[]): void => {
      for (const candidate of list) {
        try { if (popoverTargetElementOf(candidate) === popover) addTrigger(candidate); } catch { /* keep scanning */ }
      }
    };
    // `exact` pass: the candidate's `popovertarget` resolves (in the
    // CANDIDATE's tree root) to THIS popover. Unresolved pass (below): no
    // resolution in the candidate's tree at all, but the attribute still
    // names this popover's id (cross-tree/portaled). Exact candidates must
    // win over unresolved ones wherever they sit in the lists — an
    // unresolved match earlier in tree order previously preempted a later
    // exact same-tree candidate.
    const collectAttr = (list: Element[], exact: boolean): void => {
      if (!id) return;
      for (const candidate of list) {
        try {
          if ((candidate as HTMLElement).getAttribute?.('popovertarget') !== id) continue;
          const resolved = elementByIdInTreeRoot(candidate, id);
          if (exact ? resolved === popover : !resolved) addTrigger(candidate);
        } catch { /* keep scanning */ }
      }
    };
    const collectExact = (list: Element[]): void => { collectNative(list); collectAttr(list, true); };
    // Each scan is guarded individually: a throwing candidate list or tree
    // walk must not discard triggers already found by earlier scans.
    try { collectExact(takeList(preferredCandidates)); } catch { /* keep found triggers */ }
    try {
      const docRoot = popover.ownerDocument?.documentElement;
      if (docRoot) collectExact(takeList(allTreeElements(docRoot)));
    } catch { /* keep found triggers */ }
    try {
      collectExact(takeList(allTreeElements(topmostComposedAncestor(popover))));
    } catch { /* no detached-tree candidates */ }
    // No exact candidate anywhere for a given trigger: unresolved matches
    // follow, in the same list order.
    for (const list of lists) collectAttr(list, false);
    return triggers;
  } catch { return triggers; }
}

/** The actual invoker for `popover`, in authority order (see
 *  findAllPopoverTriggers): its own `popoverTargetElement`, a still-valid
 *  toggle-time cached invoker, then (preferred candidates first, then the
 *  whole document) an element whose `popoverTargetElement` is this
 *  popover, then a `popovertarget` match resolved in the candidate's tree
 *  root. */
function findPopoverTrigger(popover: Element, preferredCandidates: Iterable<Element> = []): HTMLElement | null {
  return findAllPopoverTriggers(popover, preferredCandidates)[0] ?? null;
}

/** Focus-navigation scope owner: the innermost scope boundary met walking the
 *  COMPOSED ancestors — a `<slot>` element for assigned nodes (the slot's own
 *  tabindex positions its assigned nodes, and the slot itself is not a stop
 *  when assigned), a popover element for its contents (flattened after the
 *  trigger), a reading-flow container for its children (reading order), else
 *  the host of the innermost shadow tree, else the document. Positive tabindex
 *  sorts within this scope. The shadow host is DEFERRED while walking to the
 *  top of that shadow tree so a slot/popover/reading-flow boundary inside the
 *  same shadow tree wins over the host. */
function focusScopeOwner(el: Element, startNode: Element | null = el): object {
  let node: Element | null = startNode;
  const seen = new Set<Element>();
  // The innermost shadow host is only a CANDIDATE: it is deferred while the
  // walk continues to the top of the composed tree, so a slot/popover/
  // reading-flow ancestor BEYOND the host's immediate parent (in the outer
  // tree) still wins — returning the host at the first parent in the same
  // tree missed those ancestors and put the shadow items in the wrong
  // scope/order. Only when no such boundary exists up to the top does the
  // innermost shadow host own the scope.
  let shadowCandidate: object | null = null;
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    if (node !== el) {
      try {
        if (node.tagName === 'SLOT') return node;
        if (isPopoverElement(node)) return node;
        if (isReadingFlowContainer(node)) return node;
      } catch { /* keep walking */ }
    }
    const root = shadowRootOf(node);
    if (root && !shadowCandidate) {
      shadowCandidate = root.host ?? (root as unknown as object);
      if (node === el && shadowCandidate === el) return shadowCandidate;
    }
    node = composedParent(node);
  }
  if (shadowCandidate) return shadowCandidate;
  try { return el.ownerDocument ?? el.getRootNode(); } catch { return el; }
}

/** A `delegatesFocus` shadow host: focus delegation replaces the host as a
 *  sequential stop — its shadow scope is entered at the host's position. */
function isDelegatesFocusHost(el: HTMLElement): boolean {
  try {
    const shadow = el.shadowRoot as (ShadowRoot & { delegatesFocus?: boolean }) | null;
    return shadow?.delegatesFocus === true;
  } catch { return false; }
}

/** Chrome's scroll-container rule: an element with no explicit tabindex, with
 *  scrollable overflow (`auto`/`scroll`/`overlay`) that actually overflows,
 *  and no focusable descendants is itself a natural sequential stop. */
/** Scroll-container checks currently on the stack: `tabbableIn(el)` below
 *  re-evaluates `el` itself (collectFocusable/isTabbable), which would
 *  recurse forever without this guard — a re-entrant check for the same
 *  element reads as "not (yet) a scroll stop", which is exactly right for
 *  the descendant test (the element under test is excluded there anyway). */
const scrollStopChecksInProgress = new Set<HTMLElement>();
function isScrollContainerStop(el: HTMLElement): boolean {
  try {
    if (scrollStopChecksInProgress.has(el)) return false;
    if (parsedTabIndex(el) !== null) return false;
    if (typeof window === 'undefined' || typeof window.getComputedStyle !== 'function') return false;
    const style = window.getComputedStyle(el);
    const scrollable = [style.overflow, style.overflowX, style.overflowY]
      .some((v) => v === 'auto' || v === 'scroll' || v === 'overlay');
    if (!scrollable) return false;
    if (!(el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth)) return false;
    // Descendant test via the real tabbable list: a descendant that merely
    // MATCHES the focusable selector (hidden input, inert/disabled-by-
    // ancestor, non-representative radio, editing-host content…) is not a
    // tab stop and must not suppress the scroll container's own stop.
    scrollStopChecksInProgress.add(el);
    try {
      // Nested call via the INNER fn (round-55): this descendant test
      // runs INSIDE an outer tabbableIn (via isTabbable), whose wrapper
      // catches throws to []. Calling the wrapper here swallowed a
      // throwing nested gather as "no tabbable descendants" — a false
      // scroll-stop. The inner fn propagates the throw to this
      // function's catch (not a scroll stop); entry-point calls keep
      // the wrapper's catch-to-[] outside.
      return !tabbableInInner(el).some((descendant) => descendant !== el);
    } finally {
      scrollStopChecksInProgress.delete(el);
    }
  } catch { return false; }
}

/** Whether a flat-tree ancestor-or-self is a modal dialog whose OUTSIDE ancestors
 *  must not inert its contents (the walk stops here). */
function isModalDialogStop(node: Element): boolean {
  try {
    if (node.tagName === 'DIALOG') {
      // ONLY a top-layer modal dialog stops the inert walk: a merely OPEN
      // (show()) non-modal dialog does not escape ancestor inert. Where
      // `:modal` is unsupported (selector throws), fall back to `open`.
      try { return node.matches(':modal'); } catch { return (node as unknown as HTMLDialogElement).open === true; }
    }
    // Custom (div) dialogs: role=dialog/alertdialog + aria-modal marks a
    // modal stop; `hasInertAncestorOrSelf` then lets only the TOPMOST such
    // stop (last in document order — the top of the modal stack) escape
    // ancestor inert. (alertdialog is the other modal dialog role — the
    // confirm/trust prompts use it — and stops the walk exactly like dialog.)
    // `role` is a space-separated TOKEN LIST (ASCII case-insensitive): the
    // first VALID role token decides — an unrecognized token is skipped,
    // a recognized non-dialog role (button, link, …) is authoritative and
    // stops the search. `aria-modal` is an enumerated attribute compared
    // ASCII case-insensitively (`"TRUE"` is true).
    const roleTokens = (node.getAttribute?.('role') ?? '').trim().toLowerCase().split(/\s+/).filter(Boolean);
    const KNOWN_NON_DIALOG_ROLES = new Set([
      'alert', 'application', 'article', 'banner', 'blockquote', 'button', 'caption', 'cell', 'checkbox', 'code',
      'columnheader', 'combobox', 'complementary', 'contentinfo', 'definition', 'deletion', 'directory',
      'document', 'emphasis', 'feed', 'figure', 'form', 'generic', 'graphics-document', 'graphics-object', 'graphics-symbol', 'grid', 'gridcell', 'group', 'heading',
      'img', 'insertion', 'link', 'list', 'listbox', 'listitem', 'log', 'main', 'marquee', 'math', 'menu',
      'menubar', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'meter', 'navigation', 'none', 'note',
      'option', 'paragraph', 'presentation', 'progressbar', 'radio', 'radiogroup', 'region', 'row',
      'rowgroup', 'rowheader', 'scrollbar', 'search', 'searchbox', 'separator', 'slider', 'spinbutton',
      'status', 'strong', 'subscript', 'superscript', 'switch', 'tab', 'table', 'tablist', 'tabpanel',
      'term', 'textbox', 'time', 'timer', 'toolbar', 'tooltip', 'tree', 'treegrid', 'treeitem',
    ]);
    let modalRole = false;
    for (const token of roleTokens) {
      if (token === 'dialog' || token === 'alertdialog') { modalRole = true; break; }
      if (KNOWN_NON_DIALOG_ROLES.has(token)) break;
      // Unrecognized token: not a valid role token — keep scanning.
    }
    const ariaModal = (node.getAttribute?.('aria-modal') ?? '').trim().toLowerCase();
    if (modalRole && ariaModal === 'true') return true;
  } catch { /* not a stop */ }
  return false;
}

/** The topmost still-open modal scope's dialog element, by ESCAPE-STACK
 *  order (the actual top layer) — not flat DOM order, where a later-in-DOM
 *  lower modal (portaled under the real top) would win and misjudge the
 *  real top as inert (no tabbables). Null when no scope is open. */
function topmostModalDialogElementFromStack(): Element | null {
  try {
    const order = escapeLayerOrder();
    let bestAt = -1;
    let best: { dialogRef: RefObject<HTMLElement | null> } | null = null;
    for (const scope of openModalScopes) {
      const at = scope.token ? order.indexOf(scope.token) : -1;
      if (at > bestAt) { bestAt = at; best = scope; }
    }
    return best ? safeDialogRefElement(best.dialogRef) : null;
  } catch { return null; }
}

/** Flat-tree inert check: `closest('[inert]')` stops at shadow boundaries, so walk
 *  composed ancestors (slots/hosts). Only the TOPMOST modal dialog escapes
 *  ancestor inert: an inert ancestor BELOW the first modal stop (inside the
 *  dialog) always applies; an inert ancestor ABOVE the nearest modal stop is
 *  ignored only when that nearest stop IS the document's topmost (last) modal
 *  dialog — content of a lower, non-topmost modal does not escape inert
 *  ancestors above its own dialog. */
function hasInertAncestorOrSelf(el: Element): boolean {
  let node: Element | null = el;
  const seen = new Set<Element>();
  let inertBeforeModal = false;
  let inertAfterModal = false;
  const modalStops: Element[] = [];
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    try {
      if (node.hasAttribute?.('inert')) {
        if (modalStops.length === 0) inertBeforeModal = true;
        else inertAfterModal = true;
      }
    } catch { /* keep walking */ }
    if (isModalDialogStop(node)) modalStops.push(node);
    node = composedParent(node);
  }
  if (inertBeforeModal) return true;
  if (modalStops.length === 0 || !inertAfterModal) return false;
  // The topmost modal dialog from the escape-layer stack (actual top), not
  // the last aria-modal in flat DOM order (a hidden/later lower modal would
  // win there and misjudge the real top as inert). Only when it is this
  // element's NEAREST modal ancestor does the inert above it not apply.
  const stackTop = topmostModalDialogElementFromStack();
  if (stackTop) {
    // Resolve the stack top (a dialogRef element) to its associated
    // dialog STOP: the ref is often an INNER panel whose role=dialog
    // ancestor (e.g. the backdrop) is the stop — comparing the raw ref
    // element never equalled modalStops[0], marking every control inert
    // under an inert ancestor above the backdrop. Walk up from the ref
    // to the first modal-dialog ancestor-or-self; failing that, a stop
    // containing (or contained by) the ref is its associated stop.
    let resolvedTop: Element = stackTop;
    let node: Element | null = stackTop;
    const seenTop = new Set<Element>();
    // Distinguish the walk outcomes: found-self (dialogRef IS the stop) or
    // found-ancestor-stop both resolve directly and must NOT fall into the
    // associated search — conflating found-self with found-none let the
    // search re-resolve a NESTED descendant stop contained in the top
    // dialog, so controls in an inert wrapper between the top and nested
    // dialogs wrongly escaped that inert. Only found-none (no stop on the
    // walk from the ref) uses the containment association.
    let walkFoundStop = false;
    let topDepth = 0;
    while (node && !seenTop.has(node) && topDepth < MAX_ANCESTOR_WALK_DEPTH) {
      seenTop.add(node);
      topDepth += 1;
      if (isModalDialogStop(node)) { resolvedTop = node; walkFoundStop = true; break; }
      node = composedParent(node);
    }
    if (!walkFoundStop) {
      // Associated stop = the OUTERMOST stop in the containment chain
      // (modalStops is newest-first = nearest-first, so the LAST match
      // wins), never the nearest nested stop a non-stop dialogRef
      // wrapper merely contains: resolving to that nested stop let
      // controls in an inert wrapper between the true top stop and the
      // nested one wrongly escape that inert ancestor.
      let associated: Element | undefined;
      for (const stop of modalStops) {
        try {
          if (composedContains(stop, stackTop) || composedContains(stackTop, stop)) associated = stop;
        } catch { /* keep scanning the chain */ }
      }
      if (associated) resolvedTop = associated;
    }
    return modalStops[0] !== resolvedTop;
  }
  let topmost: Element | null = null;
  try {
    const rootEl = el.ownerDocument?.documentElement;
    if (rootEl) {
      for (const candidate of flatElements(rootEl)) {
        if (isModalDialogStop(candidate)) topmost = candidate;
      }
    }
  } catch { topmost = null; }
  return !(topmost && modalStops[0] === topmost);
}

/** Whether `el` is rendered-visible per computed style along its composed
 *  ancestors (display/content-visibility/hidden, nearest specified visibility). */
function isVisiblyRendered(el: Element): boolean {
  try {
    if (typeof window === 'undefined' || typeof window.getComputedStyle !== 'function') return true;
    let node: Element | null = el;
    const seen = new Set<Element>();
    let visibilityDecided = false;
    let depth = 0;
    while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      seen.add(node);
      depth += 1;
      let style: CSSStyleDeclaration;
      try { style = window.getComputedStyle(node as HTMLElement); } catch { return true; }
      const styled = style as CSSStyleDeclaration & { contentVisibility?: string };
      if (styled.contentVisibility === 'hidden') return false;
      if (style.display === 'none') return false;
      if (node.hasAttribute?.('hidden') && style.display === '') return false;
      if (!visibilityDecided && style.visibility) {
        if (style.visibility === 'hidden' || style.visibility === 'collapse') return false;
        visibilityDecided = true;
      }
      node = composedParent(node);
    }
    return true;
  } catch { return true; }
}


/** The `<img>` whose `usemap` references this area's `<map>`, if any. The reference
 *  is the fragment after the FIRST `#` in the `usemap` value, and resolves to the
 *  first `<map>` in tree order whose `id` OR `name` equals that fragment (an area in
 *  a later duplicate map is not referenced). */
function referencingImgForArea(el: HTMLElement): HTMLElement | null {
  if (el.tagName !== 'AREA' || !el.hasAttribute('href')) return null;
  let mapNode: HTMLElement | null = el.parentElement;
  const seenMapWalk = new Set<Element>();
  let mapWalkDepth = 0;
  while (mapNode && mapNode.tagName !== 'MAP' && !seenMapWalk.has(mapNode) && mapWalkDepth < MAX_ANCESTOR_WALK_DEPTH) {
    seenMapWalk.add(mapNode);
    mapWalkDepth += 1;
    mapNode = mapNode.parentElement;
  }
  if (!mapNode || mapNode.tagName !== 'MAP') return null;
  // Flat-tree search (shadow/slot imgs included): ANY visible referencing img
  // qualifies — return the first visible one, else the first referencing one so
  // the map still counts as referenced (its visibility decides in `isTabbable`).
  const flat = flatElements(topmostComposedAncestor(el));
  const maps = flat.filter((candidate) => candidate.tagName === 'MAP');
  const referencing: HTMLElement[] = [];
  for (const img of flat) {
    if (img.tagName !== 'IMG') continue;
    const usemap = img.getAttribute('usemap');
    if (usemap === null) continue;
    const hashAt = usemap.indexOf('#');
    if (hashAt < 0) continue;
    const fragment = usemap.slice(hashAt + 1);
    if (!fragment) continue;
    const firstMatchingMap = maps.find(
      (candidate) => candidate.id === fragment || candidate.getAttribute('name') === fragment,
    );
    if (firstMatchingMap === mapNode) referencing.push(img as HTMLElement);
  }
  return referencing.find((img) => isVisiblyRendered(img)) ?? referencing[0] ?? null;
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
  const seen = new Set<Element>();
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    const state = specifiedContentEditableState(node);
    if (state) return state === 'host';
    // Composed walk: an editing host outside the shadow tree (or across a
    // slot) still governs shadow/slotted descendants — `parentElement`
    // stops at the shadow root.
    node = composedParent(node) as HTMLElement | null;
  }
  return false;
}

/** Whether an ancestor (excluding `el` itself) is an editing host, by the same
 *  nearest-valid-state walk: a nearer `"false"` island breaks the host. */
function hasEditingHostAncestor(el: HTMLElement): boolean {
  let node = composedParent(el) as HTMLElement | null;
  const seen = new Set<Element>();
  let depth = 0;
  while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
    seen.add(node);
    depth += 1;
    const state = specifiedContentEditableState(node);
    if (state) return state === 'host';
    node = composedParent(node) as HTMLElement | null;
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
  // A slot is never a stop ITSELF: assigned nodes stand in its scope when
  // present, and its FALLBACK children occupy its position when none are
  // assigned (fallback content is rendered then) — either way the slot
  // element positions other stops, so a slot with only fallback/text
  // content must not become a phantom stop of its own.
  if (el.tagName === 'SLOT') return false;
  // A delegatesFocus host is not a stop: delegation replaces it with its
  // shadow scope, entered at the host's position.
  if (isDelegatesFocusHost(el)) return false;
  const parsedTab = parsedTabIndex(el);
  const hasTabIndex = parsedTab !== null;
  const tabIndexAttr = el.getAttribute('tabindex');
  const invalidTabIndex = tabIndexAttr !== null && parsedTab === null;
  const scrollContainerStop = isScrollContainerStop(el);
  const naturallyTabbable =
    isFirstSummary
    || isSummarylessDetails
    || ((el.tagName === 'AUDIO' || el.tagName === 'VIDEO') && el.hasAttribute('controls'))
    || editingHost
    || el.tagName === 'IFRAME'
    || scrollContainerStop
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
    && !scrollContainerStop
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
  // The `contenteditable="false"` island ROOT itself is not a host
  // descendant (only its descendants are governed by the island): the
  // nearest-valid-state ancestor walk would still see the host above it,
  // so exempt the root itself — its own tabbability then decides (natural
  // tabbability or an explicit tabindex, both already checked).
  if (specifiedContentEditableState(el) !== 'false'
    && hasEditingHostAncestor(el) && !(parsedTab !== null && parsedTab >= 0)) return false;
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
  if (hasInertAncestorOrSelf(el)) return false;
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
      const seenVisibilityWalk = new Set<Element>();
      let visibilityWalkDepth = 0;
      while (node && !seenVisibilityWalk.has(node) && visibilityWalkDepth < MAX_ANCESTOR_WALK_DEPTH) {
        seenVisibilityWalk.add(node);
        visibilityWalkDepth += 1;
        if (childOnPath && node.tagName === 'DETAILS' && !node.hasAttribute('open')) {
          const firstSummary = [...node.children].find((child) => child.tagName === 'SUMMARY');
          if (firstSummary !== childOnPath) return false;
        }
        const style = window.getComputedStyle(node) as CSSStyleDeclaration & { contentVisibility?: string };
        if (style.contentVisibility === 'hidden') return false;
        if (style.display === 'none') return false;
        if (node.hasAttribute('hidden') && style.display === '') return false;
        childOnPath = node;
        node = composedParent(node) as HTMLElement | null;
      }
    }
  } catch { /* keep the element: the visibility checks below still apply */ }
  const checkable = visibilityEl as HTMLElement & { checkVisibility?: (options?: { checkVisibilityCSS?: boolean }) => boolean };
  if (typeof checkable.checkVisibility === 'function') {
    try {
      if (!checkable.checkVisibility({ checkVisibilityCSS: true })) {
        // `display: contents` generates no box of its own, so a MISSING-BOX
        // verdict must not hide it: its ancestors (already walked above) decide.
        // The exemption does NOT cover a visibility rejection: distinguish via
        // the options — failing only WITH `checkVisibilityCSS` (passing without
        // it) is a `visibility:hidden` verdict, and a nearest-specified hidden/
        // collapse visibility on the element/ancestors is one too.
        let isContents = false;
        try {
          isContents = typeof window !== 'undefined' && typeof window.getComputedStyle === 'function'
            && window.getComputedStyle(visibilityEl).display === 'contents';
        } catch { /* keep the visibility verdict */ }
        if (!isContents) return false;
        let cssOnlyFailure = false;
        try {
          cssOnlyFailure = checkable.checkVisibility({ checkVisibilityCSS: false }) === true;
        } catch { cssOnlyFailure = false; }
        if (cssOnlyFailure) return false;
        try {
          if (typeof window !== 'undefined' && typeof window.getComputedStyle === 'function') {
            let node: Element | null = visibilityEl;
            const seen = new Set<Element>();
            let visibilityDepth = 0;
            while (node && !seen.has(node) && visibilityDepth < MAX_ANCESTOR_WALK_DEPTH) {
              seen.add(node);
              visibilityDepth += 1;
              const visibility = window.getComputedStyle(node as HTMLElement).visibility;
              if (visibility) {
                if (visibility === 'hidden' || visibility === 'collapse') return false;
                break;
              }
              node = composedParent(node);
            }
          }
        } catch { /* keep the missing-box exemption */ }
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
      const seenFallbackWalk = new Set<Element>();
      let fallbackWalkDepth = 0;
      while (node && !seenFallbackWalk.has(node) && fallbackWalkDepth < MAX_ANCESTOR_WALK_DEPTH) {
        seenFallbackWalk.add(node);
        fallbackWalkDepth += 1;
        const style = window.getComputedStyle(node);
        if (style.display === 'none') return false;
        if (!visibilityDecided && style.visibility) {
          if (style.visibility === 'hidden' || style.visibility === 'collapse') return false;
          visibilityDecided = true;
        }
        node = composedParent(node) as HTMLElement | null;
      }
    } catch { /* keep the element */ }
  }
  return true;
}

/** Programmatically (not sequentially) focusable RIGHT NOW, for restore
 *  candidates (lastFocused / initial-focus / previous): connected, not
 *  disabled/inert/hidden, tabIndex >= -1 or naturally focusable — a
 *  `tabindex="-1"` opener inside the dialog is a valid restore target
 *  even though `isTabbable` rejects it as a sequential stop. Callers
 *  still verify focus actually landed before trusting a candidate, so a
 *  false positive here only costs a failed focus() attempt. */
function isProgrammaticallyFocusable(el: HTMLElement | null | undefined): el is HTMLElement {
  if (!el) return false;
  try {
    if (!el.isConnected) return false;
    if (el === document.body || el === document.documentElement) return false;
    const tag = el.tagName;
    if (['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA'].includes(tag)
      && ((el as HTMLButtonElement).disabled || el.hasAttribute('disabled'))) return false;
    try { if (el.matches(':disabled')) return false; } catch { /* selector unsupported */ }
    if (isInputElement(el) && el.type === 'hidden') return false;
    if (hasInertAncestorOrSelf(el)) return false;
    if (!isVisiblyRendered(el)) return false;
    // A delegatesFocus host is programmatically focusable even with no
    // tabindex (its focus() delegates into its shadow tree), though
    // isTabbable excludes it as a sequential stop of its own.
    if (isDelegatesFocusHost(el)) return true;
    const parsed = parsedTabIndex(el);
    if (parsed !== null) return parsed >= -1;
    if (el.tabIndex >= 0) return true;
    // Naturally focusable even where tabIndex reports -1 (jsdom reports
    // -1 for summary / contenteditable / media-with-controls).
    if (tag === 'BUTTON' || tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'IFRAME') return true;
    if ((tag === 'A' || tag === 'AREA') && el.hasAttribute('href')) return true;
    if (tag === 'SUMMARY') {
      // Only the FIRST summary of a details is focusable; a later/orphan
      // summary's focus() no-ops and must not count as a restore target.
      const parent = el.parentElement;
      return !!parent && parent.tagName === 'DETAILS'
        && [...parent.children].find((child) => child.tagName === 'SUMMARY') === el;
    }
    if ((tag === 'AUDIO' || tag === 'VIDEO') && el.hasAttribute('controls')) return true;
    if (el.getAttribute('contenteditable') !== null && isEditingHost(el)) return true;
    // A summaryless <details> stands in for its synthesized default
    // summary as a tab/programmatic stop (mirroring isTabbable); a
    // details WITH a summary contributes its first summary instead.
    if (tag === 'DETAILS' && ![...el.children].some((child) => child.tagName === 'SUMMARY')) return true;
    // Scroll-container stops that isTabbable admits (overflow + actual
    // overflow + no tabbable descendants, via the shared check) are
    // programmatically focusable restore targets too.
    if (isScrollContainerStop(el)) return true;
  } catch { return false; }
  return false;
}

/** Focusable candidates in flat-tree order: the root itself first, then descendants
 *  walking the composed tree — shadow-root children for hosts, assigned nodes (in
 *  order) for slots, light children otherwise. */
function collectFocusable(root: HTMLElement): HTMLElement[] {
  const out: HTMLElement[] = [];
  const seen = new Set<Element>();
  // Node budget counts POSITIONS visited (seen), not just matches: the
  // descent itself is the unbounded work on a hostile tree.
  const visit = (node: Element, depth: number): void => {
    // Per-element guarded (round-48): one hostile element (throwing
    // matches/tagName/children reads) is skipped for THIS position and
    // traversal continues with its siblings — never aborting the whole
    // collection. The budget/seen checks stay outside per-node tries.
    if (seen.has(node) || depth > MAX_DESCENT_DEPTH || seen.size >= MAX_DESCENT_NODES) return;
    seen.add(node);
    try {
      let matchesFocusable = false;
      try { matchesFocusable = typeof node.matches === 'function' && node.matches(FOCUSABLE); } catch { matchesFocusable = false; }
      let scrollStop = false;
      try { scrollStop = isScrollContainerStop(node as HTMLElement); } catch { scrollStop = false; }
      if (matchesFocusable || scrollStop) out.push(node as HTMLElement);
    } catch { /* per-element guarded: still traverse below when readable */ }
    const el = node as HTMLElement;
    let tagName = '';
    try { tagName = el.tagName; } catch { tagName = ''; }
    // A negative-tabindex scope owner (shadow host / slot) IS entered: its
    // own tabindex only removes ITSELF as a sequential stop — the scope's
    // contents remain sequential stops (at the owner's position), whether
    // the owner is the query root (a tabindex=-1 dialog root) or focus is
    // currently inside the scope. (`isTabbable` still excludes the owner
    // itself via its negative tabindex; only traversal was gated here.)
    if (tagName === 'SLOT') {
      let assigned: Node[] = [];
      try {
        const slot = el as unknown as HTMLSlotElement;
        if (typeof slot.assignedNodes === 'function') assigned = slot.assignedNodes({ flatten: true });
      } catch { assigned = []; }
      if (!Array.isArray(assigned)) assigned = [];
      if (assigned.length > 0) {
        for (const child of assigned) {
          if (seen.size >= MAX_DESCENT_NODES) return;
          let isElementChild = false;
          try { isElementChild = child.nodeType === 1; } catch { isElementChild = false; }
          if (isElementChild) {
            try { visit(child as Element, depth + 1); } catch { /* skip the unreadable assigned node */ }
          }
        }
        return;
      }
      // No assigned nodes: fall through to the slot's own (fallback) children.
    }
    let shadow: ShadowRoot | null = null;
    try { shadow = el.shadowRoot ?? null; } catch { shadow = null; }
    if (shadow) {
      let shadowKids: Element[] = [];
      try { shadowKids = [...shadow.children]; } catch { shadowKids = []; }
      for (const child of shadowKids) {
        if (seen.size >= MAX_DESCENT_NODES) return;
        try { visit(child, depth + 1); } catch { /* skip the unreadable shadow child */ }
      }
      return;
    }
    let kids: Element[] = [];
    try { kids = [...el.children]; } catch { kids = []; }
    if (!Array.isArray(kids)) kids = [];
    for (const child of kids) {
      if (seen.size >= MAX_DESCENT_NODES) return;
      try { visit(child, depth + 1); } catch { /* skip the unreadable child */ }
    }
  };
  try { visit(root, 0); } catch { /* unreadable root: collected prefix stands */ }
  return out;
}

/** Tabbable elements in tab order: positive tabIndex first (ascending) WITHIN each
 *  focus-navigation scope (shadow-root/slot scope owner), scopes in flat-tree
 *  order, then document order within the scope. */
/** Re-entrancy guard for the portaled-popover gathering below: collecting a
 *  popover's items runs isTabbable, which can re-enter tabbableIn (scroll-
 *  container descendant tests); nested calls must not re-gather popovers. */
let gatheringPortaledPopovers = false;

/** Portaled/top-layer popover ROOTS gathered for `root` (round-52
 *  extraction): every popover whose invoker is in scope (or which is
 *  itself contained in `root` / an already-gathered popover), iterated
 *  to a fixpoint. `tabbableIn` consumes this for its item list; the
 *  inside-helper below consumes the roots directly for ELEMENT
 *  containment (a focused non-tabbable inside a gathered popover is
 *  still inside `root`'s territory). Re-entrancy-guarded like the
 *  original inline block: a nested call while gathering reads []. */
function gatheredPortaledPopoverRoots(root: HTMLElement): Element[] {
  if (gatheringPortaledPopovers) return [];
  gatheringPortaledPopovers = true;
  let includedPopovers: Element[] = [];
  try {
    const scanRoots: Element[] = [];
    try { scanRoots.push(topmostComposedAncestor(root)); } catch { /* detached root */ }
    try {
      const docEl = root.ownerDocument?.documentElement;
      if (docEl && !scanRoots.includes(docEl)) scanRoots.push(docEl);
    } catch { /* no document */ }
    const seenElements = new Set<Element>();
    const candidatePopovers: Element[] = [];
    for (const scanRoot of scanRoots) {
      for (const el of allTreeElements(scanRoot)) {
        if (seenElements.has(el)) continue;
        seenElements.add(el);
        if (isPopoverElement(el)) candidatePopovers.push(el);
      }
    }
    const preferredTriggers = [...seenElements];
    const inScope = (el: Element | null | undefined): boolean => {
      if (!el) return false;
      try {
        if (el === (root as Element) || composedContains(root, el)) return true;
      } catch { /* keep checking */ }
      return includedPopovers.some((p) => {
        try { return p === el || composedContains(p, el); } catch { return false; }
      });
    };
    let progressed = true;
    while (progressed) {
      progressed = false;
      for (const popoverEl of candidatePopovers) {
        if (includedPopovers.includes(popoverEl)) continue;
        let include = false;
        try {
          if (popoverEl === (root as Element) || composedContains(root, popoverEl)
            || includedPopovers.some((p) => composedContains(p, popoverEl))) include = true;
        } catch { /* fall through to the trigger check */ }
        if (!include) {
          // EVERY trigger naming this popover qualifies (an in-dialog
          // trigger counts even when an earlier out-of-dialog button
          // declares the same popover id and wins the single-trigger
          // lookup).
          const triggers = findAllPopoverTriggers(popoverEl, preferredTriggers);
          if (triggers.some((trigger) => inScope(trigger))) include = true;
        }
        if (include) { includedPopovers.push(popoverEl); progressed = true; }
      }
    }
  } catch { includedPopovers = []; /* gathering is best-effort */ }
  gatheringPortaledPopovers = false;
  return includedPopovers;
}

function tabbableIn(root: HTMLElement, includeForOrder?: HTMLElement | null, insideCache?: InsideCheckCache): HTMLElement[] {
  try { return tabbableInInner(root, includeForOrder, insideCache); } catch { return []; }
}

function tabbableInInner(root: HTMLElement, includeForOrder?: HTMLElement | null, insideCache?: InsideCheckCache): HTMLElement[] {
  // Per-element guarded isTabbable: one element whose tabbability
  // reads throw (foreign stub/mocked getter) is SKIPPED instead of
  // aborting the whole filter (and the tab order with it).
  const guardedIsTabbable = (el: HTMLElement): boolean => {
    try { return isTabbable(el); } catch { return false; }
  };
  let items = collectFocusable(root).filter(guardedIsTabbable);
  // Collect portaled/top-layer popovers whose invoker is in scope: an open
  // popover moved to <body> (or an unassigned light-DOM popover child of a
  // shadow host inside the dialog) is outside the flat walk above, so
  // without this its sequence is skipped/wrapped around. Follow the same
  // trigger authority as popoverTriggerFor below; nested popovers iterate
  // to a fixpoint (a popover whose invoker sits in an included popover).
  if (!gatheringPortaledPopovers) {
    // Gathered roots via the shared extraction (round-52); the
    // re-entrancy guard inside it keeps nested tabbableIn calls
    // (scroll-container descendant tests) from re-gathering.
    // Per-event dedupe (round-53): when an InsideCheckCache is in
    // play (tabbableInCached), the internal gather goes through
    // gatheredRootsCached so it shares the SAME cache key/entry as
    // the gathered leg instead of re-gathering the popovers here.
    const gatheredRoots = insideCache ? gatheredRootsCached(root, insideCache) : gatheredPortaledPopoverRoots(root);
    // Hold the guard during ITEM collection too (round-53): the
    // extraction clears it on return, but collectFocusable/
    // isTabbable below can re-enter tabbableIn (scroll-container
    // descendant tests) — nested calls must not re-gather while
    // this popover's items are being collected.
    gatheringPortaledPopovers = true;
    try {
      for (const popoverEl of gatheredRoots) {
        if (popoverEl === (root as Element)) continue;
        try {
          for (const extra of collectFocusable(popoverEl as HTMLElement).filter(guardedIsTabbable)) {
            if (!items.includes(extra)) items.push(extra);
          }
        } catch { /* one popover's collection is best-effort */ }
      }
    } finally { gatheringPortaledPopovers = false; }
  }
  // Radio groups (same tree root + same name + same form owner): only the checked
  // radio — or, when none is checked, the first enabled one — is a tab stop; every
  // other member is reachable with arrow keys once the group has focus. Unnamed
  // radios are singleton groups and always stay. The representative is chosen
  // from the FULL group in that tree root (document or shadow root), but it must
  // be keyboard-focusable: the checked radio only when it is itself tabbable,
  // else the first tabbable member there — a checked-but-disabled/hidden
  // representative carries no stop.
  // Guarded per-element radio reads: a throwing type/name/form/
  // checked getter (foreign element/mock member) must degrade that
  // member (unnamed / unchecked) instead of escaping tabbableIn and
  // taking the whole tab order with it.
  const radioNameOf = (el: HTMLElement): string | null => {
    try {
      if (!isInputElement(el) || el.type !== 'radio') return null;
      const n: unknown = el.name;
      return typeof n === 'string' && n ? n : null;
    } catch { return null; }
  };
  const radioCheckedOf = (el: HTMLElement): boolean => {
    try { return !!(el as HTMLInputElement).checked; } catch { return false; }
  };
  const radioGroups = new Map<object, Map<HTMLFormElement | null, Map<string, HTMLElement[]>>>();
  for (const el of items) {
    const radioName = radioNameOf(el);
    if (radioName) {
      let rootKey: object;
      try { rootKey = (el.getRootNode() ?? el.ownerDocument) as object; }
      catch {
        try { rootKey = el.ownerDocument as object; } catch { rootKey = el; }
      }
      // A nullish resolved root (mock getRootNode/ownerDocument) must
      // not merge unrelated radios under one shared null key: fall
      // back to the element itself (singleton group) for the record.
      if (rootKey === null || rootKey === undefined) rootKey = el;
      let formKey: HTMLFormElement | null = null;
      try { formKey = (el as HTMLInputElement).form ?? null; } catch { formKey = null; }
      if (!radioGroups.has(rootKey)) radioGroups.set(rootKey, new Map());
      const byForm = radioGroups.get(rootKey)!;
      if (!byForm.has(formKey)) byForm.set(formKey, new Map());
      const byName = byForm.get(formKey)!;
      if (!byName.has(radioName)) byName.set(radioName, []);
      byName.get(radioName)!.push(el);
    }
  }
  const radioTabStops = new Set<HTMLElement>();
  for (const [rootKey, byForm] of radioGroups) {
    for (const [formKey, byName] of byForm) {
    for (const [name, members] of byName) {
      let representative: HTMLElement | undefined;
      const rootNode = rootKey as { querySelectorAll?: Document['querySelectorAll'] };
      // Guarded full-group scan: a throwing querySelectorAll read/call
      // (foreign root node) or a throwing candidate name/form getter
      // degrades to the in-root `members` fallback below instead of
      // escaping — per-candidate guards keep the readable members.
      let fullMembers: HTMLInputElement[] = [];
      try {
        const queryAll = rootNode.querySelectorAll;
        if (typeof queryAll === 'function') {
          fullMembers = [...queryAll.call(rootNode, 'input[type="radio"]') as Iterable<HTMLInputElement>]
            .filter((candidate) => {
              try { return candidate.name === name && candidate.form === formKey; } catch { return false; }
            });
        }
      } catch { fullMembers = []; }
      if (fullMembers.length > 0) {
        // The representative must be keyboard-focusable: the checked radio only
        // when it is itself tabbable (not disabled/hidden/inert/tabindex=-1);
        // otherwise the first tabbable member carries the group's stop.
        // isTabbable/checked are guarded per member (a throwing member
        // reads as not-tabbable / not-checked, never an escape).
        const focusableMembers = fullMembers.filter(guardedIsTabbable);
        representative = focusableMembers.find((m) => radioCheckedOf(m)) ?? focusableMembers[0];
        // Guarded-scan fallback: the full-root scan yielded members
        // but NO usable (tabbable) representative — e.g. every
        // candidate's name/form/tabbability read threw at scan time
        // while the in-root recorded members (already tabbable when
        // collected) remain readable. Fall back to those recorded
        // members instead of leaving the group with no tab stop.
        if (!representative) representative = members.find((m) => radioCheckedOf(m)) ?? members[0];
      } else {
        representative = members.find((m) => radioCheckedOf(m)) ?? members[0];
      }
      if (representative && members.includes(representative)) radioTabStops.add(representative);
    }
    }
  }
  // Filter unconditionally (no empty-set shortcut): when the sole group's
  // representative lives OUTSIDE this root, no in-root radio is a stop — filtering
  // to none, not admitting every in-root member as its own stop.
  const groupFiltered = items.filter(
    (el) => radioNameOf(el) === null || radioTabStops.has(el),
  );
  // Positive tabindex sorts WITHIN its scope owner only, and scope groups are
  // flattened RECURSIVELY at their owner position: a nested scope's items are
  // spliced where its owner (host / slot / popover trigger / reading-flow
  // container) sits in the containing scope's order — not appended after every
  // containing-scope item that merely shares a first flat appearance.
  type ScopedEntry = { el: HTMLElement; index: number; rank: number; flatPos: number };
  const flatPosByElement = new Map<Element, number>();
  try { flatElements(root).forEach((el, i) => flatPosByElement.set(el, i)); } catch { /* partial flat map stands: ordering below still runs */ }
  const flatPosOf = (el: Element): number => flatPosByElement.get(el) ?? Number.POSITIVE_INFINITY;
  // A caller may ask for one extra element's SEQUENTIAL position (the
  // focused-but-not-tabbable neighbour case): it joins the ordering
  // virtually (its own scope/rank/flat position) so callers can read the
  // tabbable AFTER/PREVIOUS it by index, then it is part of the returned
  // list at exactly that position.
  const orderingItems = includeForOrder && !groupFiltered.includes(includeForOrder)
    ? [...groupFiltered, includeForOrder]
    : groupFiltered;
  const scoped = new Map<object, ScopedEntry[]>();
  orderingItems.forEach((el, index) => {
    // Per-element guarded (round-49): one hostile element (throwing
    // getAttribute/tabIndex/scope reads) is SKIPPED from the ordering
    // instead of aborting tabbableIn — the trap still orders and
    // cycles every remaining focusable.
    try {
      const parsed = parsedTabIndex(el);
      const rankValue = parsed ?? el.tabIndex;
      const scope = focusScopeOwner(el);
      if (!scoped.has(scope)) scoped.set(scope, []);
      scoped.get(scope)!.push({ el, index, rank: rankValue > 0 ? rankValue : Number.POSITIVE_INFINITY, flatPos: flatPosOf(el) });
    } catch { /* hostile element skipped */ }
  });
  const scopeOwnerElement = (scope: object): HTMLElement | null => {
    try {
      return scope && typeof scope === 'object' && 'tagName' in scope ? (scope as HTMLElement) : null;
    } catch { return null; }
  };
  // The scope that CONTAINS `el` as a member: for a scope-owner element its own
  // focus scope is itself, so walk one composed level up (repeatedly).
  const containingScopeOf = (el: Element): object => {
    let cur: Element | null = el;
    const guard = new Set<Element>();
    let depth = 0;
    while (cur && !guard.has(cur) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      guard.add(cur);
      depth += 1;
      const scope = focusScopeOwner(cur);
      if (scope !== cur) return scope;
      // `cur` is its OWN scope owner (a shadow host: focusScopeOwner returns
      // the host itself). Its MEMBER scope is decided by its composed
      // ancestors INCLUSIVE of the immediate parent — hopping to the parent
      // and recomputing with the parent as `el` suppressed the parent's own
      // slot/popover/reading-flow boundary (the walk only checks ancestors
      // OTHER than the starting element), so the host scope was attached to
      // the grandparent scope and its contents never interleaved at the
      // host's position. Walk from the parent with `cur` as the origin.
      const parent = composedParent(cur);
      if (!parent) break;
      const memberScope = focusScopeOwner(cur, parent);
      if (memberScope !== cur) return memberScope;
      cur = parent;
    }
    try { return el.ownerDocument ?? el.getRootNode(); } catch { return el; }
  };
  // Popover trigger lookup — the ACTUAL invoker, in authority order: the
  // popover's own `popoverTargetElement`, the invoker cached at toggle
  // time (click/`toggle` capture above), an element declaring this popover
  // as its `popoverTargetElement`, then the first `popovertarget` match —
  // the scans cover the whole document, not just this root, so a trigger
  // outside the dialog is still found.
  const popoverTriggerFor = (popover: HTMLElement): HTMLElement | null =>
    findPopoverTrigger(popover, flatPosByElement.keys());
  // Where a child scope splices in its containing scope: after its owner
  // element — except a popover scope, which splices after its TRIGGER.
  const anchorForScope = (scope: object): HTMLElement | null => {
    const owner = scopeOwnerElement(scope);
    if (!owner) return null;
    if (isPopoverElement(owner)) return popoverTriggerFor(owner) ?? owner;
    return owner;
  };
  // Effective parent scope of a scope: for a POPOVER scope, the trigger's
  // member scope — the popover element's DOM parent is irrelevant, since a
  // nested popover sits at top level while its actual invoker lives in the
  // outer popover's scope, and its contents splice after that trigger
  // THERE (resolving the DOM parent instead would strand the items at the
  // popover element's flat position in the outer scope). A trigger inside
  // its own popover (member scope === the popover scope) falls back to the
  // DOM containing scope. Every other scope's parent is its owner
  // element's containing scope.
  const scopeParent = (scopeKey: object): object => {
    const owner = scopeOwnerElement(scopeKey);
    if (!owner) return scopeKey;
    if (isPopoverElement(owner)) {
      const trigger = popoverTriggerFor(owner);
      if (trigger) {
        // Break the cycle at ANY ancestor depth: the trigger may sit inside
        // a reading-flow / slot / shadow scope nested in this very popover
        // (popover → nested scope → popover). Walking the trigger's whole
        // DOM scope-parent chain and finding this popover anywhere on it
        // means splicing after the trigger would loop — fall back to the
        // popover element's own containing scope instead of stranding its
        // contents in the safety tail.
        let curScope: object = containingScopeOf(trigger);
        const seenScopes = new Set<object>();
        let cycles = false;
        let scopeDepth = 0;
        while (curScope && !seenScopes.has(curScope) && scopeDepth < MAX_ANCESTOR_WALK_DEPTH) {
          seenScopes.add(curScope);
          scopeDepth += 1;
          if (curScope === scopeKey) { cycles = true; break; }
          const curOwner = scopeOwnerElement(curScope);
          if (!curOwner) break;
          const nextScope = containingScopeOf(curOwner);
          if (nextScope === curScope) break;
          curScope = nextScope;
        }
        if (!cycles) return containingScopeOf(trigger);
      }
    }
    return containingScopeOf(owner);
  };
  // The containing scope of a scope, resolved through EMPTY intermediate
  // scopes (scopes with no direct entries — e.g. a popover wrapping a
  // reading-flow container, whose items' nearest boundary is the
  // container, not the popover): walk the scope-ancestor chain (slot /
  // popover / reading-flow / shadow-host parents are scopes themselves)
  // until a scope that actually carries entries (or the terminal document
  // scope) is reached. `emitScope` recursion goes through these empty
  // intermediates instead of stranding their child scopes in the safety net.
  const resolvedContainingScopeOf = (scopeKey: object): object => {
    let curScope: object = scopeKey;
    const guard = new Set<object>();
    let depth = 0;
    while (!guard.has(curScope) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      guard.add(curScope);
      depth += 1;
      const ownerEl = scopeOwnerElement(curScope);
      if (!ownerEl) return curScope;
      const parent = scopeParent(curScope);
      if (parent === curScope || scoped.has(parent) || !scopeOwnerElement(parent)) return parent;
      curScope = parent;
    }
    return curScope;
  };
  // The scope to START emission from for `root`, resolved the same way:
  // root's own containing scope may be an empty intermediate.
  const resolvedContainingScopeOfElement = (el: Element): object => {
    let curScope = containingScopeOf(el);
    const guard = new Set<object>();
    let depth = 0;
    while (!guard.has(curScope) && !scoped.has(curScope) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      guard.add(curScope);
      depth += 1;
      const ownerEl = scopeOwnerElement(curScope);
      if (!ownerEl) break;
      const parent = scopeParent(curScope);
      if (parent === curScope) break;
      curScope = parent;
    }
    return curScope;
  };
  // A child scope's anchor within `targetScope`, resolved through empty
  // intermediates: a reading-flow scope inside a popover splices after the
  // POPOVER's trigger (the anchor of the outermost empty intermediate on
  // the chain), not after the reading-flow container's own flat position.
  const effectiveAnchorForScopeIn = (scopeKey: object, targetScope: object): HTMLElement | null => {
    let curScope: object = scopeKey;
    const guard = new Set<object>();
    let depth = 0;
    while (!guard.has(curScope) && depth < MAX_ANCESTOR_WALK_DEPTH) {
      guard.add(curScope);
      depth += 1;
      const ownerEl = scopeOwnerElement(curScope);
      if (!ownerEl) return anchorForScope(scopeKey);
      const parent = scopeParent(curScope);
      if (parent === targetScope || scoped.has(parent) || !scopeOwnerElement(parent)) {
        return anchorForScope(curScope);
      }
      curScope = parent;
    }
    return anchorForScope(scopeKey);
  };
  const ownerRankOf = (el: HTMLElement | null): number => {
    if (!el) return Number.POSITIVE_INFINITY;
    try {
      const rankValue = parsedTabIndex(el) ?? el.tabIndex;
      return rankValue > 0 ? rankValue : Number.POSITIVE_INFINITY;
    } catch { return Number.POSITIVE_INFINITY; }
  };
  const ordered: HTMLElement[] = [];
  const emitted = new Set<HTMLElement>();
  const visitedScopes = new Set<object>();
  const emitScope = (scope: object): void => {
    if (visitedScopes.has(scope)) return;
    visitedScopes.add(scope);
    const entries = scoped.get(scope) ?? [];
    const entryEls = new Set(entries.map((e) => e.el));
    const scopeOwnerEl = scopeOwnerElement(scope);
    const readingFlow = scopeOwnerEl ? isReadingFlowContainer(scopeOwnerEl) : false;
    // Effective-order keys PRECOMPUTED once per sort (round-49): the
    // comparators below must not re-run `effectiveReadingOrderOf` /
    // `effectiveCssOrderOf` (and their author-rule fingerprint reads)
    // per comparison — each distinct element's keys are computed ONCE
    // here (entries upfront; scope-event anchors lazily on first use
    // below, still once per element per scope emission).
    const readingOrderKeyByEl = new Map<Element | null, number>();
    const cssOrderKeyByEl = new Map<Element | null, number>();
    const readingKeyOf = (el: Element | null): number => {
      if (!readingOrderKeyByEl.has(el)) {
        let value = 0;
        try { value = effectiveReadingOrderOf(el, scopeOwnerEl); } catch { value = 0; }
        readingOrderKeyByEl.set(el, value);
      }
      return readingOrderKeyByEl.get(el) ?? 0;
    };
    const cssKeyOf = (el: Element | null): number => {
      if (!cssOrderKeyByEl.has(el)) {
        let value = 0;
        try { value = effectiveCssOrderOf(el, scopeOwnerEl); } catch { value = 0; }
        cssOrderKeyByEl.set(el, value);
      }
      return cssOrderKeyByEl.get(el) ?? 0;
    };
    if (readingFlow) {
      for (const entry of entries) { readingKeyOf(entry.el); cssKeyOf(entry.el); }
    }
    const byReadingOrder = (a: ScopedEntry, b: ScopedEntry): number => {
      if (readingFlow) {
        // Effective `reading-order` (nearest explicit ancestor-or-self
        // within the scope) is the primary key inside a reading-flow
        // container (spec traversal); ties break by order-modified
        // source order (CSS `order`, then flat/source position) — never
        // by visual rect, which misorders source/grid-order flows.
        const orderDiff = readingKeyOf(a.el) - readingKeyOf(b.el);
        if (orderDiff !== 0) return orderDiff;
        const cssOrderDiff = cssKeyOf(a.el) - cssKeyOf(b.el);
        if (cssOrderDiff !== 0) return cssOrderDiff;
      }
      return (a.flatPos - b.flatPos) || (a.index - b.index);
    };
    const positiveEntries = entries.filter((e) => e.rank !== Number.POSITIVE_INFINITY)
      .sort((a, b) => (a.rank - b.rank) || byReadingOrder(a, b));
    const zeroEntries = entries.filter((e) => e.rank === Number.POSITIVE_INFINITY)
      .sort(byReadingOrder);
    // Child scopes, resolved THROUGH empty intermediate scopes (see
    // `resolvedContainingScopeOf`): always recurse into them at their
    // (effective) owner position below, regardless of whether they — or an
    // intermediate scope — have direct entries in this scope.
    const childScopes = [...scoped.keys()].filter((key) => {
      if (key === scope) return false;
      const owner = scopeOwnerElement(key);
      return !!owner && resolvedContainingScopeOf(key) === scope;
    });
    const anchorByChildScope = new Map<object, HTMLElement | null>(
      childScopes.map((key) => [key, effectiveAnchorForScopeIn(key, scope)]),
    );
    if (readingFlow) {
      // Precompute scope-event anchor/owner keys once (see above) so
      // `compareByReading` never re-reads a fingerprint per comparison.
      for (const key of childScopes) {
        const anchorEl = anchorByChildScope.get(key) ?? scopeOwnerElement(key);
        readingKeyOf(anchorEl);
        cssKeyOf(anchorEl);
      }
    }
    // An anchor outside this root (e.g. a popover trigger beyond the dialog)
    // has no flat position here: fall back to the scope owner's own position.
    const anchorPosOf = (key: object): number => {
      const anchor = anchorByChildScope.get(key);
      const pos = anchor ? flatPosOf(anchor) : Number.POSITIVE_INFINITY;
      if (pos !== Number.POSITIVE_INFINITY) return pos;
      const owner = scopeOwnerElement(key);
      return owner ? flatPosOf(owner) : pos;
    };
    const anchoredAfter = (anchor: Element): object[] => childScopes
      .filter((key) => anchorByChildScope.get(key) === anchor)
      .sort((a, b) => anchorPosOf(a) - anchorPosOf(b));
    const emitEntry = (entry: ScopedEntry): void => {
      if (emitted.has(entry.el)) return;
      emitted.add(entry.el);
      ordered.push(entry.el);
      for (const child of anchoredAfter(entry.el)) emitScope(child);
    };
    const unanchored = childScopes.filter((key) => {
      const anchor = anchorByChildScope.get(key);
      return !anchor || !entryEls.has(anchor as HTMLElement);
    });
    type ScopeEvent =
      | { kind: 'item'; rank: number; pos: number; seq: number; entry: ScopedEntry }
      | { kind: 'scope'; rank: number; pos: number; seq: number; key: object };
    const positiveScopeEvents = unanchored
      .filter((key) => ownerRankOf(anchorByChildScope.get(key) ?? null) !== Number.POSITIVE_INFINITY)
      .map((key): ScopeEvent => ({ kind: 'scope', rank: ownerRankOf(anchorByChildScope.get(key) ?? null), pos: anchorPosOf(key), seq: 0, key }));
    const zeroScopeEvents = unanchored
      .filter((key) => ownerRankOf(anchorByChildScope.get(key) ?? null) === Number.POSITIVE_INFINITY)
      .map((key): ScopeEvent => ({ kind: 'scope', rank: Number.POSITIVE_INFINITY, pos: anchorPosOf(key), seq: 0, key }));
    // Reading-flow order must survive the event re-sort: sorting purely by
    // flat DOM position discards byReadingOrder (positive-tie ranks
    // included). Compare events by effective reading-order (anchor
    // element for scope events), then order-modified source order,
    // falling back to flat position / construction sequence.
    const eventEl = (event: ScopeEvent): Element | null =>
      event.kind === 'item' ? event.entry.el : (anchorByChildScope.get(event.key) ?? scopeOwnerElement(event.key));
    const compareByReading = (a: ScopeEvent, b: ScopeEvent): number => {
      if (readingFlow) {
        const orderDiff = readingKeyOf(eventEl(a)) - readingKeyOf(eventEl(b));
        if (orderDiff !== 0) return orderDiff;
        const cssOrderDiff = cssKeyOf(eventEl(a)) - cssKeyOf(eventEl(b));
        if (cssOrderDiff !== 0) return cssOrderDiff;
      }
      return (a.pos - b.pos) || (a.seq - b.seq);
    };
    const positiveEvents: ScopeEvent[] = [
      ...positiveEntries.map((entry): ScopeEvent => ({ kind: 'item', rank: entry.rank, pos: entry.flatPos, seq: 0, entry })),
      ...positiveScopeEvents,
    ].map((event, seq) => ({ ...event, seq }))
      .sort((a, b) => (a.rank - b.rank) || compareByReading(a, b));
    const zeroEvents: ScopeEvent[] = [
      ...zeroEntries.map((entry): ScopeEvent => ({ kind: 'item', rank: Number.POSITIVE_INFINITY, pos: entry.flatPos, seq: 0, entry })),
      ...zeroScopeEvents,
    ].map((event, seq) => ({ ...event, seq }))
      .sort(compareByReading);
    // Reading-flow scopes IGNORE positive tabindex entirely: positive and
    // zero items interleave by reading order alone. Emitting positives
    // first regardless put every positive-tabindex item ahead of the
    // reading flow whichever order the container declared.
    const orderedScopeEvents: ScopeEvent[] = readingFlow
      ? [
        ...positiveEntries.map((entry): ScopeEvent => ({ kind: 'item', rank: entry.rank, pos: entry.flatPos, seq: 0, entry })),
        ...zeroEntries.map((entry): ScopeEvent => ({ kind: 'item', rank: Number.POSITIVE_INFINITY, pos: entry.flatPos, seq: 0, entry })),
        ...positiveScopeEvents,
        ...zeroScopeEvents,
      ].map((event, seq) => ({ ...event, seq })).sort(compareByReading)
      : [...positiveEvents, ...zeroEvents];
    for (const event of orderedScopeEvents) {
      if (event.kind === 'item') emitEntry(event.entry);
      else emitScope(event.key);
    }
    // Anchored child scopes whose anchor was not an entry of this scope and
    // slipped the unanchored classification (anchor identity via a different
    // object): emit any remaining child scopes now, at this scope's tail.
    for (const child of childScopes) emitScope(child);
  };
  emitScope(resolvedContainingScopeOfElement(root));
  // Safety net: any scope not reached from the root scope appends in
  // first-appearance order, so no tabbable item is ever dropped.
  for (const scope of scoped.keys()) emitScope(scope);
  return ordered;
}

/** Per-event caches for the inside-helper below (round-52): one
 *  focusin handler may test the SAME root many times (every open
 *  scope, every direct layer anchor, descendant-scope exclusions) —
 *  `tabbableIn` and popover gathering per root are deduped by root
 *  for the duration of that single event instead of rescanning the
 *  document per check. */
interface InsideCheckCache {
  gatheredByRoot: Map<Element, Element[]>;
  tabbableByRoot: Map<Element, HTMLElement[]>;
}
function newInsideCheckCache(): InsideCheckCache {
  return { gatheredByRoot: new Map(), tabbableByRoot: new Map() };
}
function gatheredRootsCached(root: Element, cache?: InsideCheckCache): Element[] {
  try {
    const hit = cache?.gatheredByRoot.get(root);
    if (hit) return hit;
  } catch { /* cache unreadable: recompute below */ }
  let roots: Element[] = [];
  try { roots = gatheredPortaledPopoverRoots(root as HTMLElement); } catch { roots = []; }
  try { cache?.gatheredByRoot.set(root, roots); } catch { /* cache write best-effort */ }
  return roots;
}
function tabbableInCached(root: Element, cache?: InsideCheckCache): HTMLElement[] {
  try {
    const hit = cache?.tabbableByRoot.get(root);
    if (hit) return hit;
  } catch { /* cache unreadable: recompute below */ }
  let items: HTMLElement[] = [];
  // Pass the per-event cache through (round-53): tabbableIn's
  // internal popover gather then dedupes against the gathered-roots
  // leg under the same cache instead of gathering twice per event.
  try { items = tabbableIn(root as HTMLElement, undefined, cache); } catch { items = []; }
  try { cache?.tabbableByRoot.set(root, items); } catch { /* cache write best-effort */ }
  return items;
}
/** aria-controls / aria-owns containment (round-52): BOTH attributes
 *  are whitespace-separated IDREF LISTS (multi-IDREF) — every listed
 *  id resolves in the ANCHOR's tree root (`elementByIdInTreeRoot`,
 *  never the bare ownerDocument, so shadow-tree menus resolve in
 *  their own tree), and `el` inside any resolved menu counts. */
function elementInsideAriaControlledMenu(anchor: Element, el: Element): boolean {
  for (const attr of ['aria-controls', 'aria-owns'] as const) {
    let raw: string | null = null;
    try { raw = (anchor as HTMLElement).getAttribute?.(attr) ?? null; } catch { raw = null; }
    if (!raw) continue;
    for (const id of raw.split(/\s+/).filter(Boolean)) {
      let menuEl: Element | null = null;
      try { menuEl = elementByIdInTreeRoot(anchor, id); } catch { menuEl = null; }
      if (!menuEl) continue;
      try { if (menuEl === el || composedContains(menuEl, el)) return true; } catch { /* keep checking */ }
    }
  }
  return false;
}
/** One anchor's territory (round-52 inside-helper leg): the anchor
 *  itself / composed containment, ELEMENT containment in any of its
 *  gathered popover roots (not merely membership in the tabbable
 *  list — a focused non-tabbable inside a gathered popover counts),
 *  the (cached) tabbable list, and aria-controlled menus. */
function elementInsideAnchorTerritory(anchor: Element | null | undefined, el: Element | null | undefined, cache?: InsideCheckCache): boolean {
  if (!anchor || !el) return false;
  try { if (anchor === el || composedContains(anchor, el)) return true; } catch { /* keep checking other legs */ }
  try {
    for (const pop of gatheredRootsCached(anchor, cache)) {
      try { if (pop === el || composedContains(pop, el)) return true; } catch { /* keep checking */ }
    }
  } catch { /* gathered leg unavailable */ }
  try { if (tabbableInCached(anchor, cache).includes(el as HTMLElement)) return true; } catch { /* tabbable leg unavailable */ }
  try { if (elementInsideAriaControlledMenu(anchor, el)) return true; } catch { /* aria leg unavailable */ }
  return false;
}
/** Inside-`root` verdict (round-52): composed containment OR
 *  gathered-popover containment OR direct-layer anchor containment —
 *  a direct escape layer anchored inside `root` (or inside one of
 *  root's gathered popovers) extends root's territory to the
 *  anchor's own territory (its gathered popovers / aria menus).
 *  Used by the focus-outside tracker, onScopeFocusIn, the iframe
 *  rescue's prevUsable check, and the close-restore prevUsable. */
function elementInsideRoot(root: Element | null | undefined, el: Element | null | undefined, cache?: InsideCheckCache): boolean {
  if (!root || !el) return false;
  if (elementInsideAnchorTerritory(root, el, cache)) return true;
  try {
    const gathered = gatheredRootsCached(root, cache);
    for (const token of escapeLayerOrder()) {
      let anchor: Element | null = null;
      try { anchor = escapeLayerAnchor(token); } catch { anchor = null; }
      if (!anchor || anchor === root) continue;
      let anchorInside = false;
      try {
        anchorInside = composedContains(root, anchor)
          || gathered.some((p) => { try { return p === anchor || composedContains(p, anchor); } catch { return false; } });
      } catch { anchorInside = false; }
      if (!anchorInside) continue;
      if (elementInsideAnchorTerritory(anchor, el, cache)) return true;
    }
  } catch { /* direct-layer leg unavailable */ }
  return false;
}

// Same-commit escape-layer pushes are batched and ordered by TREE
// position, not effect order: layout effects run child-before-parent (and
// sibling order is render order), so a nested child dialog's push landing
// before its parent's made the PARENT top of the stack — Escape closed
// the wrong dialog. The topmost layer must be the deepest / latest in
// tree order, so pushes sort ascending by document position (parent
// before child, earlier sibling before later) and the deepest/latest
// lands last (top). The batch flushes on a microtask after the commit
// (all layout effects have registered) and synchronously at the first
// passive effect that needs its token.
interface PendingEscapeLayer {
  seq: number;
  /** Escape-stack push seq in force when this layer's synchronous batch
   *  began: the flush slots the token below direct layers pushed after it
   *  (same-commit descendant direct layers), above everything pre-batch. */
  batchStartSeq: number;
  /** Escape-stack push seq minted at QUEUE time (not flush time), so the
   *  flush's seq comparison against same-batch direct layers is meaningful. */
  queuedSeq: number;
  dialogRef: RefObject<HTMLElement | null>;
  assign: (token: symbol) => void;
  cancelled: boolean;
  /** Token minted for this entry by the flush BEFORE placement: the entry
   *  is assigned the token first, then the token is placed in the stack,
   *  so a throwing assign never leaves a placed-but-unowned token. A
   *  retry reuses this same token (placement de-dupes it) instead of
   *  minting a duplicate phantom layer. */
  placedToken?: symbol;
}
let pendingEscapeLayers: PendingEscapeLayer[] = [];
let pendingEscapeSeq = 0;
let escapeFlushScheduled = false;
let escapeFlushRunning = false;
let escapeFlushFailures = 0;
/** Guarded dialog-ref read for the escape batch machinery: a throwing
 *  `current` getter (foreign ref object) reads as null (the null group /
 *  no anchor) instead of aborting the comparator or the flush and
 *  losing the whole batch. */
const safeDialogRefElement = (ref: RefObject<HTMLElement | null>): HTMLElement | null => {
  try { return ref?.current ?? null; } catch { return null; }
};
/** Tree-order comparison of two elements (negative = `a` sorts first /
 *  below `b`). Disconnected pairs (different trees) have no document
 *  position — reported as 0 ("no opinion") so seq/group keys decide. */
function compareElementsTreeOrder(a: Element, b: Element): number {
  if (a === b) return 0;
  try {
    const pos = a.compareDocumentPosition(b);
    const disconnected = typeof Node !== 'undefined' ? Node.DOCUMENT_POSITION_DISCONNECTED : 1;
    if (pos & disconnected) {
      // Shadow-disconnected pairs have no document position, but composed
      // ancestry still orders ancestor/descendant pairs across shadow
      // boundaries (host chain): an ancestor direct pusher MUST slot
      // below a descendant modal living in its shadow tree — returning
      // 0 ("no opinion") here left the ancestor on top, so Escape
      // closed the wrong layer.
      try { if (composedContains(a, b)) return -1; } catch { /* keep resolving */ }
      try { if (composedContains(b, a)) return 1; } catch { /* keep resolving */ }
      // Non-ancestor shadow pairs (siblings in different shadow trees):
      // resolve by flat-tree position under their shared composed root
      // (the host chain's top), which orders shadow contents by their
      // hosts' document positions.
      try {
        const topA = topmostComposedAncestor(a);
        const topB = topmostComposedAncestor(b);
        if (topA === topB) {
          const flat = flatElements(topA);
          const ia = flat.indexOf(a);
          const ib = flat.indexOf(b);
          if (ia >= 0 && ib >= 0 && ia !== ib) return ia < ib ? -1 : 1;
        }
      } catch { /* truly incomparable */ }
      return 0;
    }
    if (pos & Node.DOCUMENT_POSITION_PRECEDING) return 1; // b precedes a
    if (pos & Node.DOCUMENT_POSITION_FOLLOWING) return -1; // b follows a
  } catch { /* not comparable */ }
  return 0;
}
/** Total-order comparator for one flush batch: rank tuple (tree-root
 *  group, document position within the group, mount sequence), computed
 *  as PRECOMPUTED KEYS so the order is transitive by construction.
 *
 *  The old pairwise comparator mixed document order (connected pairs)
 *  with mount sequence (disconnected pairs) in ONE comparison — with a
 *  disconnected layer interleaved, pairwise verdicts could cycle
 *  (A<B by document, B<C by seq, C<A by seq) and Array.sort landed in
 *  an arbitrary, engine-dependent order. Grouping by the element's own
 *  TREE ROOT (`getRootNode()` — document, shadow root, or detached top)
 *  fixes the shadow/light case the topmost-ancestor grouping missed:
 *  `compareDocumentPosition` across a shadow boundary reports
 *  DISCONNECTED, so shadow layers fell back to seq pairwise while light
 *  pairs used doc order inside one mixed group — the same cycle. Now
 *  every layer belongs to exactly one tree-root group (a missing element
 *  is the null group); groups order by their first layer's mount seq
 *  (seq decides CONSISTENTLY between disconnected roots), and within a
 *  group the flat-tree position (a total order in one tree) decides,
 *  with mount seq breaking same-element / unreachable ties. */
function escapeBatchComparator(batch: PendingEscapeLayer[]): (a: PendingEscapeLayer, b: PendingEscapeLayer) => number {
  const rootOf = new Map<PendingEscapeLayer, Node | null>();
  const groupFirstSeq = new Map<Node | null, number>();
  for (const entry of batch) {
    const el = safeDialogRefElement(entry.dialogRef);
    let root: Node | null = null;
    if (el) {
      try { root = el.getRootNode(); } catch { root = null; }
    }
    rootOf.set(entry, root);
    const prev = groupFirstSeq.get(root);
    if (prev === undefined || entry.seq < prev) groupFirstSeq.set(root, entry.seq);
  }
  const groups = [...groupFirstSeq.entries()].sort((x, y) => x[1] - y[1]).map(([root]) => root);
  // Order groups by COMPOSED-TREE ANCESTRY, not first-seq: a same-commit
  // nested child queues before its parent (child-first effects), so seq
  // order put the child group BELOW the parent and Escape closed the
  // parent. Depth = number of OTHER groups whose element composed-contains
  // one of this group's elements (shadow host inside the parent dialog puts
  // the child group strictly deeper); ties fall back to first seq.
  const membersByGroup = new Map<Node | null, Element[]>();
  for (const entry of batch) {
    const el = safeDialogRefElement(entry.dialogRef);
    if (!el) continue;
    const r = rootOf.get(entry) ?? null;
    const arr = membersByGroup.get(r) ?? [];
    arr.push(el);
    membersByGroup.set(r, arr);
  }
  const groupDepth = new Map<Node | null, number>();
  for (const root of groups) {
    const mine = membersByGroup.get(root) ?? [];
    let depth = 0;
    for (const other of groups) {
      if (other === root) continue;
      const others = membersByGroup.get(other) ?? [];
      if (mine.some((m) => others.some((o) => o !== m && composedContains(o, m)))) depth += 1;
    }
    groupDepth.set(root, depth);
  }
  groups.sort((a, b) => ((groupDepth.get(a) ?? 0) - (groupDepth.get(b) ?? 0))
    || ((groupFirstSeq.get(a) ?? Number.POSITIVE_INFINITY) - (groupFirstSeq.get(b) ?? Number.POSITIVE_INFINITY)));
  const groupIndex = new Map<Node | null, number>(groups.map((root, i) => [root, i]));
  // Flat-tree position per element, computed once per tree root and
  // SCOPED PER GROUP: within one root this is a total order, so no
  // pairwise disconnected fallback can reintroduce a cycle. A single
  // shared map let the first group enumerated claim a slotted element
  // with a shadow-local index that was then reused as its DOCUMENT-group
  // position, inverting that group's order.
  const flatPosByGroup = new Map<Node | null, Map<Element, number>>();
  const INF = Number.POSITIVE_INFINITY;
  const posOf = new Map<PendingEscapeLayer, number>();
  for (const root of groups) {
    let members: Element[] = [];
    try {
      if (root && 'tagName' in (root as object)) {
        members = allTreeElements(root as unknown as Element);
      } else if (root && 'children' in (root as object)) {
        for (const child of [...(root as unknown as { children: HTMLCollection }).children]) {
          members.push(...allTreeElements(child as Element));
        }
      }
    } catch { members = []; }
    const groupPos = new Map<Element, number>();
    members.forEach((el, i) => { if (!groupPos.has(el)) groupPos.set(el, i); });
    flatPosByGroup.set(root, groupPos);
  }
  for (const entry of batch) {
    const el = safeDialogRefElement(entry.dialogRef);
    posOf.set(entry, el ? (flatPosByGroup.get(rootOf.get(entry) ?? null)?.get(el) ?? INF) : INF);
  }
  return (a, b) => {
    const ga = groupIndex.get(rootOf.get(a) ?? null) ?? 0;
    const gb = groupIndex.get(rootOf.get(b) ?? null) ?? 0;
    if (ga !== gb) return ga - gb;
    const pa = posOf.get(a) ?? INF;
    const pb = posOf.get(b) ?? INF;
    if (pa !== pb) return pa < pb ? -1 : 1;
    return a.seq - b.seq;
  };
}
/** Guarded flush scheduling: a throwing queueMicrotask/Promise stub
 *  must clear the scheduled latch instead of wedging `escapeFlushScheduled`
 *  true forever (queued layers would then never flush). Fallback chain:
 *  queueMicrotask → Promise.then → synchronous flush (its own running
 *  guard makes a re-entrant call a no-op, and the flush-failure retry
 *  bound stops any spin). */
function schedulePendingEscapeFlush(): void {
  if (escapeFlushScheduled) return;
  escapeFlushScheduled = true;
  let scheduled = false;
  try {
    if (typeof queueMicrotask === 'function') { queueMicrotask(flushPendingEscapeLayers); scheduled = true; }
  } catch { scheduled = false; }
  if (!scheduled) {
    try { void Promise.resolve().then(flushPendingEscapeLayers); scheduled = true; } catch { scheduled = false; }
  }
  if (!scheduled) {
    escapeFlushScheduled = false;
    try { flushPendingEscapeLayers(); } catch { escapeFlushScheduled = false; }
  }
}
function flushPendingEscapeLayers(): Array<{ entry: PendingEscapeLayer; token: symbol }> {
  if (escapeFlushRunning) return [];
  escapeFlushScheduled = false;
  if (pendingEscapeLayers.length === 0) return [];
  escapeFlushRunning = true;
  const batch = pendingEscapeLayers;
  pendingEscapeLayers = [];
  const flushed: Array<{ entry: PendingEscapeLayer; token: symbol }> = [];
  const placedEntries = new Set<PendingEscapeLayer>();
  try {
    const live = batch.filter((entry) => !entry.cancelled);
    live.sort(escapeBatchComparator(live));
    const placed = new Set<symbol>();
    for (const entry of live) {
      // Slot against same-batch direct layers pushed after this batch
      // began BY TREE POSITION (a descendant direct layer from this
      // commit owns Escape before this ancestor modal, but a direct layer
      // preceding this modal in tree order stays below it) instead of
      // appending above every pre-existing layer.
      // Assign BEFORE placement: mint (or reuse on retry) the token,
      // hand it to the entry, and only then place it in the stack. The
      // old place-then-assign order left a placed token behind when
      // assign threw — the retry then minted a SECOND token for the
      // same entry (and a passive-effect direct push could add a
      // third), leaving phantom layers nobody ever popped.
      if (!entry.placedToken) entry.placedToken = Symbol('escape-layer');
      const token = entry.placedToken;
      entry.assign(token);
      pushEscapeLayerBelowNewerThan(entry.batchStartSeq, placed, safeDialogRefElement(entry.dialogRef), entry.queuedSeq, token);
      placed.add(token);
      placedEntries.add(entry);
      flushed.push({ entry, token });
    }
    escapeFlushFailures = 0;
    return flushed;
  } catch {
    // Flush failure (a throwing comparator/push/assign path) must not
    // LOSE the batch: entries not yet placed are retained at the FRONT
    // of the pending queue in their original (fallback) order, ahead of
    // anything queued during the failed flush, and a bounded retry is
    // scheduled (a persistent failure retires to "next external flush
    // trigger" instead of spinning microtasks forever). Already-placed
    // entries keep their tokens and are never re-pushed.
    const remaining = batch.filter((entry) => !entry.cancelled && !placedEntries.has(entry));
    if (remaining.length > 0) {
      pendingEscapeLayers = [...remaining, ...pendingEscapeLayers];
      escapeFlushFailures += 1;
      if (escapeFlushFailures < 3) schedulePendingEscapeFlush();
    }
    return flushed;
  } finally {
    escapeFlushRunning = false;
  }
}
// Direct passive pushes (menus, dropdowns) flush this queue first (see
// escapeStack.pushEscapeLayer), so a same-commit passive layer lands ABOVE
// the modal tokens its commit queued instead of being buried under them —
// UNLESS the direct pusher is an ANCESTOR of a queued layer (the details
// drawer pushing directly in its layout effect while a descendant modal
// queued earlier that commit): then it slots BELOW that descendant (and
// everything after it in tree order) instead of on top.
setEscapeLayerPrePushFlush((directToken, anchor) => {
  const flushed = flushPendingEscapeLayers();
  if (!anchor || flushed.length === 0) return;
  for (const { entry, token } of flushed) {
    const el = safeDialogRefElement(entry.dialogRef);
    if (!el || el === anchor) continue;
    if (compareElementsTreeOrder(anchor, el) < 0) {
      insertEscapeLayerBefore(directToken, token);
      return;
    }
  }
});
function queueEscapeLayer(
  dialogRef: RefObject<HTMLElement | null>,
  assign: (token: symbol) => void,
): PendingEscapeLayer {
  const batchStartSeq = captureEscapeLayerBatchStart();
  // Mint at queue (push-attempt) time, AFTER capturing the batch start:
  // direct layers pushed later in this batch then carry higher seqs, so
  // an incomparable-anchor queued modal correctly slots below them.
  const queuedSeq = mintEscapeLayerPushSeq();
  const entry: PendingEscapeLayer = { seq: pendingEscapeSeq++, batchStartSeq, queuedSeq, dialogRef, assign, cancelled: false };
  pendingEscapeLayers.push(entry);
  schedulePendingEscapeFlush();
  return entry;
}

/** Still-open modal scopes, for nested close-restore resolution: a child
 *  mounted in the SAME commit as its parent captures `previous` BEFORE the
 *  parent's (deferred, non-top) effect focuses anything inside it, so its
 *  saved previous points outside the still-open parent. On close, the
 *  restore must therefore resolve against the scopes that REMAIN open:
 *  previous inside the top remaining scope wins; otherwise focus lands
 *  inside that scope (its last-focused element, its initial target, or
 *  its first tabbable item) instead of escaping the parent trap. */
/** Last element focused OUTSIDE any modal dialog stop, tracked from module
 *  load so a modal whose first capture already sees focus INSIDE itself
 *  (autoFocus input, or a descendant layout effect focusing before an
 *  ancestor modal's layout capture) can fall back to the pre-mount opener
 *  instead of recording its own soon-to-unmount element as `previous`
 *  (restoring to it strands focus on <body> at close). */
let lastFocusOutsideDialog: HTMLElement | null = null;
let focusOutsideTrackerInstalled = false;
function ensureFocusOutsideTracker(): void {
  if (focusOutsideTrackerInstalled || typeof document === 'undefined' || typeof document.addEventListener !== 'function') return;
  document.addEventListener('focusin', (event) => {
    try {
      // Clear a disconnected stored opener at tracker events: it can
      // never be a restore target again, and keeping it would let a
      // later reconnect of the same node resurrect it as a stale
      // fallback. (An inside-dialog focusin returns below without
      // storing — the clear must happen before that early return.)
      const stored = lastFocusOutsideDialog;
      if (stored) {
        let storedConnected = false;
        try { storedConnected = stored.isConnected; } catch { storedConnected = false; }
        if (!storedConnected) lastFocusOutsideDialog = null;
      }
      const target = event.target;
      if (!(target instanceof Element)) return;
      // Store the DEEP element, not the retargeted host: for focus inside a
      // shadow tree the event target is the (often non-focusable) host, and
      // restoring focus() to it later no-ops and strands focus. The real
      // target is composedPath()[0]; deepActiveElement (shadow-descending)
      // is the fallback when the path is unavailable, and the host itself
      // only when no deep element can be confirmed.
      let deep: Element | null = null;
      try {
        const path = typeof event.composedPath === 'function' ? event.composedPath() : [];
        const first = Array.isArray(path) ? path[0] : undefined;
        if (first instanceof Element) deep = first;
      } catch { deep = null; }
      if (!deep) {
        try {
          const active = deepActiveElement(document);
          if (active && (active === target || composedContains(target, active))) deep = active;
        } catch { deep = null; }
      }
      const el = (deep ?? target) as HTMLElement;
      if (el === document.body || el === document.documentElement) return;
      let node: Element | null = el;
      const seen = new Set<Element>();
      let depth = 0;
      while (node && !seen.has(node) && depth < MAX_ANCESTOR_WALK_DEPTH) {
        seen.add(node);
        depth += 1;
        if (isModalDialogStop(node)) return;
        node = composedParent(node);
      }
      // Ignore transient inside-rescue focus (round-49): focus landing
      // inside ANY still-open modal scope — e.g. the boundary guard's
      // rescue focus after an inaccessible-frame exit — is not an
      // outside opener, even when that dialog is not classified as a
      // modal stop by the ancestor walk above. Storing it would
      // clobber the tracked pre-mount opener with an element that
      // unmounts with the dialog.
      try {
        // Inside-helper + per-event cache (round-52): one cache for
        // this whole focusin, so `tabbableIn`/popover gathering per
        // root runs once even when several scopes/layers share a root
        // (or the same root is rechecked as scope then anchor below).
        const insideCache = newInsideCheckCache();
        for (const scope of openModalScopes) {
          const scopeDialog = safeDialogRefElement(scope.dialogRef);
          if (!scopeDialog) continue;
          // Composed OR gathered-popover ELEMENT containment (a
          // portaled popover whose invoker sits in this dialog is
          // outside the flat tree but inside the trap — including its
          // non-tabbable focused elements) OR a direct layer anchored
          // in this dialog: none of these focusins is an outside opener.
          if (elementInsideRoot(scopeDialog, el, insideCache)) return;
        }
        // Pending dialog roots (round-54): a dialog mounted in this
        // commit whose layout registration has not landed yet — a
        // descendant autoFocus/layout focus fires BEFORE the ancestor
        // dialog's own layout effect registers its scope, so the
        // registered-scope scan above misses it and the inside focus
        // would clobber the true pre-mount opener. Consult the
        // queued-but-unflushed escape layers' roots, then query the
        // dialog roots present in the document for containment.
        try {
          for (const pendingEntry of pendingEscapeLayers) {
            try {
              if (pendingEntry.cancelled) continue;
              const pendingRoot = safeDialogRefElement(pendingEntry.dialogRef);
              if (pendingRoot && elementInsideRoot(pendingRoot, el, insideCache)) return;
            } catch { /* skip the unreadable pending entry */ }
          }
        } catch { /* pending scan unavailable: registered scopes stand */ }
        try {
          // Pending-root scan via isModalDialogStop semantics (round-55):
          // the old flat querySelectorAll('[role="dialog"], …') missed
          // multi-token roles (role="banner dialog"), shadow-root
          // dialogs, and case-variant aria-modal, and wrongly claimed
          // non-modal dialogs/backdrops. Walk the FLAT tree (shadow
          // roots included) and keep only true modal stops — the same
          // classification the ancestor walk above uses — then test
          // containment through the per-event insideCache shared with
          // the scope/pending/layer scans of this focusin.
          const rootEl = document.documentElement;
          if (rootEl) {
            for (const pendingRoot of flatElements(rootEl)) {
              try {
                // Cheap prefilter: only DIALOG tags or role carriers can
                // be modal stops; isModalDialogStop decides the rest
                // (multi-token first-valid role + aria-modal=true).
                let tagName = '';
                try { tagName = pendingRoot.tagName; } catch { continue; }
                if (tagName !== 'DIALOG') {
                  let roleAttr: string | null = null;
                  try { roleAttr = pendingRoot.getAttribute?.('role') ?? null; } catch { continue; }
                  if (roleAttr === null) continue;
                }
                if (!isModalDialogStop(pendingRoot)) continue;
                if (elementInsideRoot(pendingRoot, el, insideCache)) return;
              } catch { /* skip the unreadable root */ }
            }
          }
        } catch { /* document scan unavailable: registered scopes stand */ }
        // Direct layers (round-51): focus inside a direct escape layer's
        // anchor territory (dropdown trigger/menu, context-menu list,
        // color-picker panel pushed via pushEscapeLayer outside any modal
        // scope) is likewise not an outside opener — those elements unmount
        // with the layer. The helper covers the anchor's own gathered
        // popovers and its aria-controls/aria-owns menus (multi-IDREF,
        // tree-root resolved) exactly like the scope leg above.
        for (const token of escapeLayerOrder()) {
          const anchor = escapeLayerAnchor(token);
          if (!anchor) continue;
          if (elementInsideRoot(anchor, el, insideCache)) return;
        }
      } catch { /* scope scan unavailable: the stop walk above stands */ }
      lastFocusOutsideDialog = el;
    } catch { /* tracking is best-effort */ }
  }, true);
  // Mark installed only AFTER addEventListener succeeds: a throwing
  // registration must stay retryable on the next modal mount instead
  // of latching installed=true with no listener behind it.
  focusOutsideTrackerInstalled = true;
}
try { ensureFocusOutsideTracker(); } catch { /* tracker installs lazily on first modal mount */ }
/** The tracked pre-mount opener when it is usable as a restore fallback for
 *  `dialog`: connected, not body/html, outside the dialog itself, and
 *  programmatically FOCUSABLE right now (round-54) — a candidate
 *  disabled/inert/hidden since it was tracked would silently no-op
 *  its restore focus() and strand focus on <body>, so it reads as no
 *  fallback (the caller falls through) instead of a false promise. */
function focusOutsideDialogFallback(dialog: Element | null): HTMLElement | null {
  const candidate = lastFocusOutsideDialog;
  if (!candidate) return null;
  try {
    // Clear a disconnected candidate on read: it can never restore,
    // and clearing stops a later reconnect of the same node from
    // resurrecting it as a stale fallback for a future modal.
    if (!candidate.isConnected) { lastFocusOutsideDialog = null; return null; }
    if (candidate === document.body || candidate === document.documentElement) return null;
    if (dialog && composedContains(dialog, candidate)) return null;
    try { if (!isProgrammaticallyFocusable(candidate)) return null; } catch { return null; }
  } catch {
    try { if (!candidate.isConnected) lastFocusOutsideDialog = null; } catch { /* keep */ }
    return null;
  }
  return candidate;
}

interface ModalScopeRecord {
  dialogRef: RefObject<HTMLElement | null>;
  initialFocusRef?: RefObject<HTMLElement | null>;
  token: symbol | null;
  lastFocused: HTMLElement | null;
}
const openModalScopes: ModalScopeRecord[] = [];

export function useModalFocus(
  active: boolean,
  dialogRef: RefObject<HTMLElement | null>,
  onClose: () => void,
  initialFocusRef?: RefObject<HTMLElement | null>,
) {
  // Read through a ref so a caller's inline function never re-runs the effect (and steals focus).
  // Assigned in a LAYOUT effect (committed renders only): a render-phase
  // assignment leaked an abandoned concurrent render's onClose into the
  // ref, so Escape could invoke a callback that never committed.
  const closeRef = useRef(onClose);
  useLayoutEffect(() => { closeRef.current = onClose; });
  // Mounted-ness for the cleanup tracker restore: layout cleanups run
  // before passive cleanups in a commit, so a REAL unmount reads false
  // in the passive cleanup below while an active-flip (exit animation
  // still mounted) reads true.
  const modalMountedRef = useRef(true);
  useLayoutEffect(() => {
    modalMountedRef.current = true;
    return () => { modalMountedRef.current = false; };
  }, []);
  // The escape layer registers in a LAYOUT effect (during the commit,
  // before any passive-effect layers of same-commit descendants), but the
  // push itself is batched and tree-ordered (see queueEscapeLayer above):
  // effect order alone (child layout effects run before the parent's)
  // still inverted nested same-commit dialogs, leaving the parent on top.
  // Everything else (initial focus, listeners, pop + opener restore) stays
  // in the passive effect below: a layout-effect cleanup's focus restore
  // is overridden by React's post-commit focus restoration to the
  // pre-commit element, while the passive cleanup's restore sticks. The
  // layout effect therefore does NOT pop on cleanup — the passive cleanup
  // pops the token it captured (the stack order the batched push earned
  // is preserved until then, and hasNewer checks see the still-present
  // token). A queued-but-unflushed registration is cancelled on cleanup
  // so a dialog unmounted before the flush never lands a phantom layer.
  const layerRef = useRef<symbol | null>(null);
  // Scope record registered in the LAYOUT effect (round-50) and reused
  // by the passive effect: the focus-outside tracker ignores focus
  // inside any registered scope (see ensureFocusOutsideTracker), but a
  // record pushed only in the passive effect leaves a commit window —
  // descendant layout effects / autoFocus focusing inside this dialog
  // BEFORE the passive registration lands get stored by the tracker as
  // the "outside opener", clobbering the true pre-mount element.
  // Registering during layout (before passive focus) closes that
  // window; removal stays owned by the passive cleanup (the layout
  // cleanup below only removes a record whose passive effect never
  // ran — see its guard).
  const layoutScopeRef = useRef<ModalScopeRecord | null>(null);
  // Layout-effect capture of the pre-modal focused element: passive
  // effects run child-before-parent, so in a SAME-COMMIT nested mount
  // the child's passive effect focuses inside the child FIRST and the
  // parent's passive capture would record that (soon-unmounting) child
  // element as ITS previous — on the parent's later close the restore
  // target is disconnected and focus strands on <body>. Layout effects
  // run during the commit, before any passive initial-focus, so the
  // capture here predates the child's focus. A re-run capture that
  // lands INSIDE this dialog (focus already moved in) keeps the earlier
  // outside capture instead of recording our own element.
  const previousLayoutRef = useRef<{ captured: boolean; element: HTMLElement | null }>({ captured: false, element: null });
  useLayoutEffect(() => {
    if (!active) {
      // Deactivation resets the layout capture: a later activation of this
      // same hook instance must recapture (including the inside-focus
      // fallback below), not restore to the FIRST session's opener. (The
      // passive cleanup's restore uses its own closure-captured previous,
      // so resetting the ref here cannot starve it.)
      previousLayoutRef.current = { captured: false, element: null };
      return;
    }
    try {
      ensureFocusOutsideTracker();
      ensurePopoverInvokerTracking();
      const el = deepActiveElement(document) as HTMLElement | null;
      const dialog = safeDialogRefElement(dialogRef);
      const insideOwn = !!el && !!dialog && composedContains(dialog, el);
      if (insideOwn) {
        // Never record an inside-dialog element as `previous` — not even
        // on the FIRST capture (autoFocus / a descendant layout effect
        // may have focused inside before this ancestor's layout capture;
        // restoring to that element lands on the closing dialog/body).
        // Keep an earlier outside capture when re-running; otherwise fall
        // back to the pre-mount outside-focus chain (tracked opener).
        if (!previousLayoutRef.current.captured) {
          const fallback = focusOutsideDialogFallback(dialog);
          if (fallback) previousLayoutRef.current = { captured: true, element: fallback };
        }
      } else {
        previousLayoutRef.current = { captured: true, element: el };
      }
    } catch { /* passive capture below remains the fallback */ }
    const pending = queueEscapeLayer(dialogRef, (token) => {
      // De-dupe on (re)landing: if a passive-effect direct push already
      // registered a token for this hook instance (the flush's assign
      // threw or had not landed yet), that direct token is a duplicate
      // phantom once this flush token lands — pop it before taking the
      // flush token as current.
      try {
        const prev = layerRef.current;
        if (prev && prev !== token) popEscapeLayer(prev);
      } catch { /* previous-token dedupe guarded */ }
      layerRef.current = token;
      // Mutable shared token update: a passive effect that already ran
      // captured the direct token it pushed (and registered it in its
      // scope record). This flush assign popping that direct token
      // left those captures stale — handlers checked the popped token
      // against the stack and Escape/Tab went dead for this dialog.
      // Retarget every scope record belonging to THIS dialogRef at the
      // flush token (handlers also read layerRef live — see liveLayer).
      try {
        for (const scope of openModalScopes) {
          try { if (scope.dialogRef === dialogRef) scope.token = token; } catch { /* per-scope guarded */ }
        }
      } catch { /* scope retarget guarded */ }
    });
    // Register the scope root NOW, in layout (round-50): the
    // focus-outside tracker containment-checks every registered scope
    // (ensureFocusOutsideTracker), so a descendant/autoFocus focusin
    // inside this dialog during the commit — before the passive
    // effect below registers — is ignored instead of clobbering the
    // tracked pre-mount opener. The record is created once per hook
    // instance (layoutScopeRef) and reused by the passive effect,
    // which stamps its layer token on it.
    let layoutScope: ModalScopeRecord | null = null;
    try {
      let rec = layoutScopeRef.current;
      if (!rec) {
        rec = { dialogRef, initialFocusRef, token: null, lastFocused: null };
        layoutScopeRef.current = rec;
      }
      try { rec.dialogRef = dialogRef; } catch { /* per-field guarded */ }
      try { rec.initialFocusRef = initialFocusRef; } catch { /* per-field guarded */ }
      try { rec.token = null; } catch { /* per-field guarded */ }
      try { rec.lastFocused = null; } catch { /* per-field guarded */ }
      if (!openModalScopes.includes(rec)) openModalScopes.push(rec);
      layoutScope = rec;
    } catch { layoutScope = null; }
    // Cancel the queued entry WHENEVER it still exists (not only when no
    // token landed): a direct passive push / retry flush may have set
    // layerRef while this entry is STILL queued (unflushed or awaiting
    // its bounded retry), and leaving it uncancelled let the later flush
    // land a phantom token after this dialog already cleaned up.
    return () => {
      pending.cancelled = true;
      // Layout-cleanup scope removal (round-50): covers the unmount-
      // before-passive case (the passive cleanup that normally splices
      // the record never ran, which would leak the scope root into
      // the tracker's containment set forever). On a normal unmount /
      // active flip the splice is idempotent — the passive cleanup's
      // own splice simply finds nothing (its removal precedes its
      // top-remaining resolution either way), and a re-run setup
      // re-pushes the same record.
      try {
        if (layoutScope) {
          const at = openModalScopes.indexOf(layoutScope);
          if (at >= 0) openModalScopes.splice(at, 1);
        }
      } catch { /* scope removal best-effort */ }
    };
  }, [active, dialogRef, initialFocusRef]);
  useEffect(() => {
    if (!active) return;
    let previous = (previousLayoutRef.current.captured
      ? previousLayoutRef.current.element
      : deepActiveElement(document) as HTMLElement | null);
    // Passive fallback must obey the same outside-own rule as the layout
    // capture: a descendant's passive initial focus (child-first) or an
    // autoFocus already inside this dialog is not a restore target —
    // substitute the tracked pre-mount opener chain instead.
    try {
      const dialogNow = safeDialogRefElement(dialogRef);
      if (previous && dialogNow && composedContains(dialogNow, previous)) {
        previous = focusOutsideDialogFallback(dialogNow);
      }
    } catch { /* keep the captured previous */ }
    flushPendingEscapeLayers();
    // Record a passive direct-push token in layerRef too: if the queued
    // flush later lands (retry after a throwing assign), its assign
    // de-dupes this direct token instead of leaving a phantom layer.
    // Guarded dialogRef read (safeDialogRefElement): a throwing
    // dialogRef.current here previously aborted the passive effect
    // AFTER the flush had placed its token — before the scope record
    // and listeners registered — leaking the placed token untrapped.
    const layer = (() => {
      let before: symbol | null = null;
      try { before = layerRef.current; } catch { before = null; }
      if (before) return before;
      const direct = pushEscapeLayer(safeDialogRefElement(dialogRef));
      // Single incarnation: pushEscapeLayer's PRE-PUSH flush may have
      // succeeded for THIS dialog — its assign installed the flush token
      // in layerRef while the direct token was also placed. When that
      // happened, return the FLUSH token as the layer and pop the direct
      // duplicate; overwriting layerRef with the direct token (the old
      // order) stranded the flush token as a phantom layer no cleanup
      // ever popped (cleanup pops the live/captured/refreshed tokens).
      let flushedToken: symbol | null = null;
      try {
        const now = layerRef.current;
        if (now && now !== before && now !== direct) flushedToken = now;
      } catch { flushedToken = null; }
      if (flushedToken) {
        try { popEscapeLayer(direct); } catch { /* duplicate pop guarded */ }
        return flushedToken;
      }
      try { layerRef.current = direct; } catch { /* ref write guarded */ }
      return direct;
    })();
    // Live token accessor: a flush assign landing AFTER this effect
    // captured `layer` pops the direct token above and installs its
    // own in layerRef (retargeting the scope record too). Handlers
    // must check the LIVE token, never the captured const — the popped
    // direct token is no longer in the stack, so isTopEscapeLayer on
    // it was permanently false and Escape/Tab went dead.
    const liveLayer = (): symbol => {
      try {
        const live = layerRef.current;
        if (live) return live;
      } catch { /* fall through to the captured token */ }
      return layer;
    };
    // Register this scope for nested close-restore resolution (see
    // ModalScopeRecord): the record's last-focused element is tracked on
    // focusin inside the dialog so a child's close can land back inside
    // this scope when its saved previous predates this scope's focus.
    // Reuse the layout-registered record (round-50, see layoutScopeRef)
    // so the tracker's containment set covers this dialog from the
    // commit onward with no passive-registration window; stamp the
    // passive layer token on it and push only if absent (a layout
    // cleanup + re-run may have spliced/re-pushed it interleaved with
    // this effect's own cleanup bookkeeping).
    const scopeRecord: ModalScopeRecord = ((): ModalScopeRecord => {
      let rec = layoutScopeRef.current;
      if (!rec) {
        rec = { dialogRef, initialFocusRef, token: layer, lastFocused: null };
        layoutScopeRef.current = rec;
      }
      try { rec.dialogRef = dialogRef; } catch { /* per-field guarded */ }
      try { rec.initialFocusRef = initialFocusRef; } catch { /* per-field guarded */ }
      try { rec.token = layer; } catch { /* per-field guarded */ }
      if (!openModalScopes.includes(rec)) openModalScopes.push(rec);
      return rec;
    })();
    const onScopeFocusIn = (event: FocusEvent) => {
      const target = event.target;
      const dialog = safeDialogRefElement(dialogRef);
      // Store the DEEP target: for focus inside a shadow tree the event
      // target is retargeted to the shadow HOST, and recording the host as
      // lastFocused made a later restore focus the host instead of the
      // actual inner control. composedPath()[0] is the real target;
      // deepActiveElement is the fallback when no path is available.
      // Deep resolution mirrors the focus-outside tracker: start from
      // NO deep target so the deepActiveElement fallback is REACHABLE
      // when composedPath is unavailable/empty (seeding deepTarget with
      // the retargeted target made the fallback dead code — a shadow
      // host stayed recorded instead of the inner control).
      let deepTarget: Element | null = null;
      try {
        const first = typeof event.composedPath === 'function' ? event.composedPath()[0] : undefined;
        if (first instanceof Element) deepTarget = first;
      } catch { deepTarget = null; }
      if (!deepTarget) {
        try {
          const active = deepActiveElement(document);
          if (active && target instanceof Element && (active === target || composedContains(target, active))) deepTarget = active;
        } catch { deepTarget = null; }
      }
      if (!deepTarget) deepTarget = target instanceof Element ? target : null;
      // Inside-helper (round-52): composed containment OR gathered-
      // popover element containment OR a direct layer anchored in
      // this dialog — focus in this scope's portaled popover/dropdown
      // is THIS scope's lastFocused, not ignored. One per-event cache
      // dedupes the root scans across the descendant checks below.
      const insideCache = newInsideCheckCache();
      if (dialog && deepTarget && elementInsideRoot(dialog, deepTarget, insideCache)) {
        // Ignore focus inside a DESCENDANT scope: that focus is the child's
        // lastFocused, not this scope's. Recording it here made a child
        // exit-animation close restore to the exiting element, whose
        // unmount then dropped focus to <body>.
        for (const other of openModalScopes) {
          if (other === scopeRecord) continue;
          const otherDialog = safeDialogRefElement(other.dialogRef);
          if (otherDialog && otherDialog !== dialog
            && elementInsideRoot(dialog, otherDialog, insideCache) && elementInsideRoot(otherDialog, deepTarget, insideCache)) return;
        }
        scopeRecord.lastFocused = deepTarget as HTMLElement;
      }
    };
    // Per-leg guarded registration: a throwing addEventListener for THIS
    // leg must not abort the passive effect before the remaining legs
    // register and the cleanup below is returned (the abort leaked the
    // scope record + escape token already pushed above, untrapped).
    try { document.addEventListener('focusin', onScopeFocusIn, true); } catch { /* leg skipped: trap below still registers */ }
    // Guarded: a throwing tabbableIn (hostile children/shadow getters in
    // the dialog tree) at the INITIAL call below must not abort this
    // passive effect before the keydown listeners register — the abort
    // leaked the scope record + escape token pushed above (cleanup never
    // returned) and left an untrapped modal. Degrade to [] instead.
    const focusable = (): HTMLElement[] => {
      try {
        const dialogEl = safeDialogRefElement(dialogRef);
        return dialogEl ? tabbableIn(dialogEl) : [];
      } catch { return []; }
    };
    // Guarded read: a throwing initialFocusRef getter must not abort
    // this passive effect between the scope push above and the keydown
    // registration below (the abort leaked the scope record + escape
    // token and left the modal untrapped). Unreadable reads undefined.
    const initial = ((): HTMLElement | null | undefined => {
      try { return initialFocusRef?.current ?? undefined; } catch { return undefined; }
    })();
    // The initial-focus path applies the same grouping/visibility rules as Tab
    // navigation (a non-representative radio, for instance, is not a stop):
    // a SEQUENTIAL tabbable survives `tabbableIn`. A programmatically
    // focusable (tabindex=-1) target inside the dialog is accepted too —
    // callers point initialFocusRef at headings/containers that are
    // focus()-able but never Tab stops, and requiring sequential
    // tabbability silently dropped them for the first tabbable instead.
    const initialItems = focusable();
    // Guarded read: a throwing dialogRef.current here must not abort the
    // passive effect before the keydown listeners register (that leaked
    // the scope/token pushed above, leaving the modal untrapped).
    // Unreadable reads null and registration simply proceeds.
    const dialogNowForInitial = safeDialogRefElement(dialogRef);
    const initialTarget = (() => {
      if (!initial) return undefined;
      if (initialItems.includes(initial)) return initial;
      try {
        if (dialogNowForInitial && initial.isConnected
          && (initial === dialogNowForInitial || composedContains(dialogNowForInitial, initial))
          && isProgrammaticallyFocusable(initial)) return initial;
      } catch { /* fall through */ }
      return undefined;
    })();
    // Only the TOP layer initial-focuses: passive effects run
    // child-before-parent in a same-commit nested mount, so an ungated
    // parent effect would focus its first item AFTER the child focused
    // its own, stealing focus (and Enter/Space) to the underlying dialog.
    // Non-top layers defer (their opener-restore on the top layer's close
    // lands focus back inside them).
    if (isTopEscapeLayer(liveLayer())) {
      const candidates: HTMLElement[] = [];
      if (initialTarget) candidates.push(initialTarget);
      if (initialItems[0]) candidates.push(initialItems[0]);
      // No tabbables at mount: focus the dialog container itself when it
      // is programmatically focusable (the tabindex=-1 dialog root), else
      // the first programmatically-focusable (-1) descendant — anything
      // focusable inside beats leaving the opener focused under the modal.
      if (dialogNowForInitial) {
        try { if (isProgrammaticallyFocusable(dialogNowForInitial)) candidates.push(dialogNowForInitial); } catch { /* not focusable */ }
        try {
          for (const el of flatElements(dialogNowForInitial)) {
            if (el === dialogNowForInitial) continue;
            const hel = el as HTMLElement;
            if (parsedTabIndex(hel) === -1 && isProgrammaticallyFocusable(hel)) { candidates.push(hel); break; }
          }
        } catch { /* no -1 descendant */ }
      }
      // Verify each candidate actually took focus (a focus() that silently
      // no-ops must fall through, like the close-restore path below).
      for (const candidate of candidates) {
        try { candidate.focus(); } catch { continue; }
        try {
          if (deepActiveElement(document) === candidate || document.activeElement === candidate) break;
        } catch { /* keep trying */ }
      }
    }
    // Guarded boundary focus: a throwing focus() (hostile element stub)
    // or an undefined wrap target (empty tabbable list) must never escape
    // the Tab/boundary handlers — the wrap is best-effort containment.
    const safeFocus = (el: HTMLElement | undefined | null): void => {
      try { el?.focus(); } catch { /* boundary focus guarded */ }
    };
    const onKey = (event: KeyboardEvent, iframeElement?: HTMLIFrameElement) => {
      // Capture phase + stopImmediatePropagation: one Escape closes only the top layer.
      if (event.key === 'Escape') {
        // IME shield FIRST (round-47): an Escape that ends (or is
        // swallowed by) an IME composition must not close the dialog
        // out from under the composing user (keyCode 229 is the
        // composition keydown in engines that do not set isComposing).
        // Shield the escape layers with stopImmediatePropagation ONLY —
        // never preventDefault: the browser's default handling is what
        // CANCELS the composition, and preventing it would strand the
        // composing user. This precedes the repeat handling below, so
        // a REPEAT composing Escape is likewise swallowed with no
        // preventDefault instead of hitting the repeat branch's
        // preventDefault-and-stop swallow.
        if (event.isComposing || event.keyCode === 229) {
          event.stopImmediatePropagation();
          return;
        }
        // Held-Escape auto-repeat: ignore repeats entirely. The first press
        // already closed the top layer; a repeat reaching THIS (underlying)
        // modal is the same held press and must not close it too. When this
        // layer is NOW top (the layer above it was closed by the first
        // press), the repeat must be SWALLOWED (prevent + stop) rather
        // than returned bare: a bare return let the held press fall
        // through to bubble listeners (e.g. the drawer's Escape handler)
        // and close a layer it never should have reached.
        if (event.repeat) {
          if (isTopEscapeLayer(liveLayer())) {
            event.preventDefault();
            event.stopPropagation();
            event.stopImmediatePropagation();
          }
          return;
        }
        if (!isTopEscapeLayer(liveLayer())) return; // a newer layer (a confirm dialog) owns this key press
        event.preventDefault(); event.stopPropagation(); event.stopImmediatePropagation(); closeRef.current(); return;
      }
      // Ctrl/Meta/Alt+Tab are browser/OS tab switching, not dialog
      // navigation: never trap (or preventDefault) them. Shift+Tab is
      // reverse navigation and stays trapped below.
      const dialogForTab = safeDialogRefElement(dialogRef);
      if (event.key !== 'Tab' || !dialogForTab || event.ctrlKey || event.metaKey || event.altKey) return;
      // Late-attach rescan at the trap entry point: an iframe inside a
      // shadow tree attached AFTER the last scan (async custom-element
      // upgrade — no childList mutation crosses the shadow boundary for
      // the observers) is invisible until discovered; rescanning on
      // Tab entry attaches it before this press routes through it.
      try { scanIframes(); } catch { /* rescan is best-effort */ }
      if (!isTopEscapeLayer(liveLayer())) {
        // A DIRECT layer (dropdown / color picker / context menu pushed via
        // pushEscapeLayer, not a useModalFocus scope) is on top: it owns
        // most keys and closes on Tab WITHOUT trapping it, so at this
        // modal's edge the default Tab would escape the dialog entirely.
        // Only the NEAREST modal scope under that direct layer intervenes,
        // and only at the boundary: wrap to first/last so focus cannot
        // leave. Mid-dialog Tabs are left alone (the direct layer closes
        // and the default move stays inside). A newer MODAL scope on top
        // owns the trap wholesale — stand down completely then.
        const order = escapeLayerOrder();
        let nearestModalToken: symbol | null = null;
        for (let i = order.length - 1; i >= 0; i -= 1) {
          if (openModalScopes.some((scope) => scope.token === order[i])) { nearestModalToken = order[i]; break; }
        }
        if (nearestModalToken !== liveLayer()) return;
        const dialogNow = dialogForTab;
        const directItems = focusable();
        const directActive = deepActiveElement(document) as HTMLElement | null;
        const activeOutside = !directActive
          || (!composedContains(dialogNow, directActive) && !directItems.includes(directActive));
        const atBoundary = activeOutside || directItems.length === 0
          || (event.shiftKey
            ? directActive === directItems[0]
            : directActive === directItems[directItems.length - 1]);
        if (!atBoundary) return;
        event.preventDefault();
        safeFocus(event.shiftKey ? directItems[directItems.length - 1] : directItems[0]);
        return;
      }
      const items = focusable();
      const dialog = dialogForTab;
      if (iframeElement) {
        // Tab pressed INSIDE an embedded document: internal focusables keep
        // their own tab order until the first/last one, where the trap takes
        // over — moving to the item after/before the iframe (wrapping at the
        // dialog edges) instead of letting focus escape the dialog.
        // Delegate to the inner document FIRST even when the outer dialog
        // has no tabbable items (e.g. only a tabindex=-1 iframe): the
        // previous empty-outer early return preventDefaulted every Tab
        // before inner handling and froze focus inside the frame. The
        // boundary exit below still traps at the frame edges.
        let innerItems: HTMLElement[] = [];
        let innerActive: Element | null = null;
        try {
          const innerDoc = iframeElement.contentDocument;
          innerActive = deepActiveElement(innerDoc);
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
          // Neighbour by sequential position in the frame, like the
          // main-dialog entry below (virtual inclusion in the ordering).
          let target: HTMLElement | undefined;
          try {
            const innerBody = iframeElement.contentDocument?.body;
            if (innerBody) {
              const virtualInnerItems = tabbableIn(innerBody as HTMLElement, activeInFrame);
              const activeIndex = virtualInnerItems.indexOf(activeInFrame);
              if (activeIndex >= 0) {
                target = event.shiftKey
                  ? (virtualInnerItems[activeIndex - 1] ?? innerItems[innerItems.length - 1])
                  : (virtualInnerItems[activeIndex + 1] ?? innerItems[0]);
                if (target === activeInFrame) target = undefined;
              }
            }
          } catch { target = undefined; }
          if (!target) {
            // Fallback: shadow-including neighbour search in the frame's
            // composed tree, for the same reason as below.
            const innerFlatPos = new Map<Element, number>();
            try {
              const innerBody = iframeElement.contentDocument?.body;
              if (innerBody) flatElements(innerBody as HTMLElement).forEach((el, i) => innerFlatPos.set(el, i));
            } catch { /* fall back to document positions */ }
            const innerActivePos = innerFlatPos.get(activeInFrame);
            if (innerActivePos !== undefined) {
              target = event.shiftKey
                ? [...innerItems].reverse().find((item) => (innerFlatPos.get(item) ?? Number.POSITIVE_INFINITY) < innerActivePos)
                : innerItems.find((item) => (innerFlatPos.get(item) ?? -1) > innerActivePos);
            } else {
              target = event.shiftKey
                ? [...innerItems].reverse().find((item) => docPositionMatches(activeInFrame, item, true))
                : innerItems.find((item) => docPositionMatches(activeInFrame, item, false));
            }
          }
          safeFocus(target ?? (event.shiftKey ? innerItems[innerItems.length - 1] : innerItems[0]));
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
          // The frame itself is excluded from the tab order (tabindex="-1"):
          // step by SEQUENTIAL position, like the main-dialog entry below —
          // virtually include the frame in the ordering and take its
          // neighbour there. Document position is wrong here: a positive-
          // tabindex item that is DOM-after the frame sorts BEFORE it
          // sequentially, so a forward document-position search would land
          // on it wrongly. Document position remains only as the fallback.
          try {
            const virtualItems = tabbableIn(dialog, iframeElement);
            const at = virtualItems.indexOf(iframeElement);
            if (at >= 0) {
              target = event.shiftKey
                ? (virtualItems[at - 1] ?? items[items.length - 1])
                : (virtualItems[at + 1] ?? items[0]);
              if (target === iframeElement) target = undefined;
            }
          } catch { target = undefined; }
          if (!target) {
            // Search from the exit side — forward finds the first following
            // item, Shift+Tab REVERSE-searches for the nearest preceding one
            // (not the first preceding in tab order).
            target = event.shiftKey
              ? [...items].reverse().find((item) => docPositionMatches(iframeElement, item, true))
              : items.find((item) => docPositionMatches(iframeElement, item, false));
            target ??= event.shiftKey ? items[items.length - 1] : items[0];
          }
        }
        // Iframe-only dialog (no outer tabbable items, or the frame is
        // its own sole neighbour): there is no outer target to step to —
        // wrap into the frame's own opposite edge instead of
        // preventDefault-ing the Tab and focusing nothing, which froze
        // focus on the inner first/last item forever.
        if (!target || target === iframeElement) {
          safeFocus(event.shiftKey ? innerItems[innerItems.length - 1] : innerItems[0]);
          return;
        }
        safeFocus(target);
        return;
      }
      // Resolve through open shadow roots first: `document.activeElement` stops at
      // the host, so a shadow button would never compare equal to its flat item.
      const activeElement = deepActiveElement(document) as HTMLElement | null;
      // A body-portaled popover's items are part of `items` (gathered in
      // tabbableIn) even though composedContains(dialog, …) is false for them:
      // treat a collected item as INSIDE for the next/prev computation below
      // instead of jumping straight to a dialog edge and skipping the
      // popover's own sequence.
      const activeInItems = activeElement ? items.includes(activeElement as HTMLElement) : false;
      // The focused button may have just become disabled, which drops focus to <body>: pull it back in.
      if (!activeElement || (!composedContains(dialog, activeElement) && !activeInItems)) {
        event.preventDefault();
        safeFocus(event.shiftKey ? items[items.length - 1] : items[0]);
        return;
      }
      if (items.length === 0) { event.preventDefault(); return; }
      if (!composedContains(dialog, activeElement)) {
        // Portaled-popover item: the browser's default Tab would follow the
        // popover's body DOM order out of the dialog, so step explicitly to
        // the next/previous item in sequential (tabbableIn) order, wrapping
        // at the dialog edges like every other stop.
        event.preventDefault();
        const at = items.indexOf(activeElement as HTMLElement);
        const target = event.shiftKey
          ? (items[at - 1] ?? items[items.length - 1])
          : (items[at + 1] ?? items[0]);
        safeFocus(target);
        return;
      }
      // Focus inside the dialog but not on a tabbable item (the dialog container
      // itself, a `tabindex="-1"` element, a control that just stopped being
      // tabbable): contain it based on the element's position — the next tabbable
      // after it (Tab) or before it (Shift+Tab), wrapping at the edges.
      if (!items.includes(activeElement as HTMLElement)) {
        event.preventDefault();
        const active = activeElement as HTMLElement;
        const wraps = items.some((item) => item !== active);
        if (wraps) {
          // Neighbour by SEQUENTIAL position: run the same tabbable ordering
          // with the active element included virtually, then take the item
          // right after/before its index in that order. (Flat-tree position
          // alone is wrong when positive tabindex or scope splicing —
          // popover-after-trigger, slot/shadow scopes — reorders items.)
          let target: HTMLElement | undefined;
          try {
            const virtualItems = tabbableIn(dialog, active);
            const activeIndex = virtualItems.indexOf(active);
            if (activeIndex >= 0) {
              target = event.shiftKey
                ? (virtualItems[activeIndex - 1] ?? items[items.length - 1])
                : (virtualItems[activeIndex + 1] ?? items[0]);
              if (target === active) target = undefined;
            }
          } catch { target = undefined; }
          if (!target) {
            // Fallback: shadow-including flat neighbour search
            // (`compareDocumentPosition` does not order across shadow
            // boundaries, so positions come from the flat tree).
            const flatPos = new Map<Element, number>();
            // Guarded flatElements: a throwing flat-tree walk leaves an
            // empty map, so activePos stays undefined and the search
            // falls through to the (guarded) document-position branch
            // and then the edge wrap below.
            try { flatElements(dialog).forEach((el, i) => flatPos.set(el, i)); } catch { /* fall through */ }
            const activePos = flatPos.get(active);
            if (activePos !== undefined) {
              target = event.shiftKey
                ? [...items].reverse().find((item) => item !== active && (flatPos.get(item) ?? Number.POSITIVE_INFINITY) < activePos)
                : items.find((item) => item !== active && (flatPos.get(item) ?? -1) > activePos);
            } else {
              target = event.shiftKey
                ? [...items].reverse().find((item) => item !== active && docPositionMatches(active, item, true))
                : items.find((item) => item !== active && docPositionMatches(active, item, false));
            }
            target ??= event.shiftKey ? items[items.length - 1] : items[0];
          }
          safeFocus(target);
        }
        return;
      }
      const first = items[0], last = items[items.length - 1];
      if (event.shiftKey && activeElement === first) { event.preventDefault(); safeFocus(last); }
      else if (!event.shiftKey && activeElement === last) { event.preventDefault(); safeFocus(first); }
    };
    // Per-leg guarded (focusin parity above): a throwing registration
    // here must not abort before the iframe/boundary legs and cleanup.
    try { document.addEventListener('keydown', onKey, true); } catch { /* leg skipped: boundary guard below still stands */ }
    // Keydowns inside an embedded document never reach this document, so a
    // focusable <iframe> in the dialog needs the same handler attached inside
    // its document (Escape closes, Tab wraps at the boundary — see onKey).
    // Same-origin documents are reachable; every navigation replaces the
    // document, so re-attach on load and watch for later-inserted frames.
    // RESIDUAL: a cross-origin frame's internal keydowns cannot be observed
    // at all — for those, the focus-boundary guard below is the containment.
    const iframeCleanups: Array<() => void> = [];
    const attachedIframeDocs = new Set<Document>();
    const observedFrameShadowRoots = new Set<ShadowRoot>();
    const inaccessibleIframes = new Set<HTMLIFrameElement>();
    const loadWatchedFrames = new Set<HTMLIFrameElement>();
    // Per-frame attachment registries for rescan detach: a frame moved OUT
    // of the dialog tree must have its load/keydown listeners and frame
    // observers removed on the next scan, not leak until effect cleanup
    // (its inner keydowns would otherwise keep driving this dialog).
    const frameLoadHandlers = new Map<HTMLIFrameElement, () => void>();
    const frameKeyHandlers = new Map<HTMLIFrameElement, Array<{ doc: Document; handler: (event: KeyboardEvent) => void }>>();
    const frameDocObservers = new Map<HTMLIFrameElement, MutationObserver[]>();
    // Which document each registered frame observer watches (its frame
    // document, or the frame document owning its shadow root): pruning a
    // navigated-away document disconnects exactly its observers.
    const frameObserverDocs = new Map<MutationObserver, Document>();
    const frameShadowRoots = new Map<HTMLIFrameElement, Set<ShadowRoot>>();
    const docFrameOwner = new Map<Document, HTMLIFrameElement>();
    // Subframe element -> the frame document it was discovered in: the
    // candidate set for frame-document detach scans (a subframe removed
    // from its owning document is detached by identity, not by walking
    // the owner's NEW tree it no longer appears in).
    const frameParentDocs = new Map<HTMLIFrameElement, Document>();
    // Dialog-scope frames from the LAST scanIframes pass (subframes nested
    // inside a frame document are not dialog-scope and are detached
    // recursively through their owning frame, not by this set).
    const scannedFrames = new Set<HTMLIFrameElement>();
    const registerFrameDocObserver = (frame: HTMLIFrameElement, observer: MutationObserver, doc?: Document): void => {
      const list = frameDocObservers.get(frame) ?? [];
      list.push(observer);
      frameDocObservers.set(frame, list);
      if (doc) frameObserverDocs.set(observer, doc);
    };
    const watchFrameLoad = (frame: HTMLIFrameElement) => {
      if (loadWatchedFrames.has(frame)) return;
      const onLoad = () => attachIframeListeners(frame);
      // Latch ONLY after addEventListener succeeds: a throwing
      // registration (foreign frame mock) must leave the frame
      // unwatched so a later scan can retry, instead of latching
      // loadWatchedFrames forever with no listener actually attached.
      try { frame.addEventListener('load', onLoad); } catch { return; }
      loadWatchedFrames.add(frame);
      frameLoadHandlers.set(frame, onLoad);
      iframeCleanups.push(() => frame.removeEventListener('load', onLoad));
    };
    // Subframe discovery inside a frame document, shared by attach-time
    // recursion and every mutation path: walks the frame's flat tree
    // (shadow/slot transparent), observes each shadow root found so
    // LATER insertions into frame-document shadow trees are seen too
    // (the document observer cannot see inside a shadow root), and
    // attaches (recursively) every subframe present.
    const discoverSubframesInDoc = (doc: Document): void => {
      try {
        const subRoot = doc.documentElement;
        if (!subRoot) return;
        for (const el of flatElements(subRoot)) {
          try {
            const shadow = (el as HTMLElement).shadowRoot ?? null;
            if (shadow) observeFrameShadowRoot(doc, shadow);
          } catch { /* shadow unreadable: keep scanning */ }
          // Per-frame try: one subframe whose watch/attach throws must
          // not abort discovery of the remaining subframes.
          try {
            if (!isIframeElement(el as HTMLElement)) continue;
            const sub = el as HTMLIFrameElement;
            frameParentDocs.set(sub, doc);
            watchFrameLoad(sub);
            attachIframeListeners(sub);
          } catch { /* this frame failed: keep scanning */ }
        }
      } catch { /* cross-origin subframe tree: boundary guard covers it */ }
    };
    const observeFrameShadowRoot = (doc: Document, shadowRoot: ShadowRoot): void => {
      if (observedFrameShadowRoots.has(shadowRoot) || typeof MutationObserver === 'undefined') return;
      observedFrameShadowRoots.add(shadowRoot);
      try {
        const observer = new MutationObserver((mutations) => {
          // Removals too (mirror the main-document observers): a subframe
          // removed inside this frame document must be DETACHED, not just
          // additions discovered — rescanFrameDoc does both.
          if (mutationAddsIframeOrPopover(mutations) || mutationRemovesIframeOrPopover(mutations)) rescanFrameDoc(doc);
        });
        observer.observe(shadowRoot, { childList: true, subtree: true, attributes: true, attributeFilter: ['popover', 'popovertarget'] });
        // Registered under the owning frame (when known) so a rescan that
        // finds the frame moved out can disconnect this observer (and
        // stop suppressing a re-observe if the frame returns).
        const ownerFrame = docFrameOwner.get(doc);
        if (ownerFrame) {
          registerFrameDocObserver(ownerFrame, observer, doc);
          const roots = frameShadowRoots.get(ownerFrame) ?? new Set<ShadowRoot>();
          roots.add(shadowRoot);
          frameShadowRoots.set(ownerFrame, roots);
        }
        iframeCleanups.push(() => {
          observer.disconnect();
          observedFrameShadowRoots.delete(shadowRoot);
        });
      } catch { observedFrameShadowRoots.delete(shadowRoot); }
    };
    // Prune ONE previous document of a frame (navigation replaced it):
    // detach subframes that lived in the old document, remove the frame's
    // keydown handlers registered on it, disconnect the observers watching
    // it, and drop its registry entries — the new document is then
    // attached fresh by the caller. Without this the old document's
    // handlers/observers kept driving the dialog until effect cleanup.
    const detachIframeDoc = (frame: HTMLIFrameElement, oldDoc: Document): void => {
      const staleSubs = new Set<HTMLIFrameElement>();
      try {
        if (oldDoc.documentElement) {
          for (const el of flatElements(oldDoc.documentElement)) {
            if (isIframeElement(el as HTMLElement)) staleSubs.add(el as HTMLIFrameElement);
          }
        }
      } catch { /* old document unreadable: registry candidates below still detach */ }
      for (const [sub, parentDoc] of [...frameParentDocs]) {
        if (parentDoc === oldDoc) staleSubs.add(sub);
      }
      for (const sub of staleSubs) {
        if (sub !== frame) detachIframeFrame(sub);
      }
      const handlers = frameKeyHandlers.get(frame) ?? [];
      const keptHandlers: Array<{ doc: Document; handler: (event: KeyboardEvent) => void }> = [];
      for (const entry of handlers) {
        if (entry.doc === oldDoc) {
          try { entry.doc.removeEventListener('keydown', entry.handler, true); } catch { /* document gone */ }
        } else keptHandlers.push(entry);
      }
      if (keptHandlers.length > 0) frameKeyHandlers.set(frame, keptHandlers);
      else frameKeyHandlers.delete(frame);
      const observers = frameDocObservers.get(frame) ?? [];
      const keptObservers: MutationObserver[] = [];
      for (const observer of observers) {
        if (frameObserverDocs.get(observer) === oldDoc) {
          try { observer.disconnect(); } catch { /* observer gone */ }
          frameObserverDocs.delete(observer);
        } else keptObservers.push(observer);
      }
      if (keptObservers.length > 0) frameDocObservers.set(frame, keptObservers);
      else frameDocObservers.delete(frame);
      const roots = frameShadowRoots.get(frame);
      if (roots) {
        for (const shadowRoot of [...roots]) {
          try {
            const hostDoc = (shadowRoot.host as HTMLElement | undefined)?.ownerDocument ?? null;
            if (hostDoc === oldDoc) {
              observedFrameShadowRoots.delete(shadowRoot);
              roots.delete(shadowRoot);
            }
          } catch { /* keep the root registered */ }
        }
        if (roots.size === 0) frameShadowRoots.delete(frame);
      }
      attachedIframeDocs.delete(oldDoc);
      if (docFrameOwner.get(oldDoc) === frame) docFrameOwner.delete(oldDoc);
    };
    const attachIframeListeners = (iframe: HTMLIFrameElement) => {
      let doc: Document | null = null;
      try { doc = iframe.contentDocument; } catch { doc = null; }
      if (!doc) { inaccessibleIframes.add(iframe); return; }
      inaccessibleIframes.delete(iframe);
      if (attachedIframeDocs.has(doc)) return;
      // Navigation replaced this frame's document: prune the PREVIOUS
      // document's handlers/observers/registries (and its subframes)
      // before attaching the new one — never accumulate stale docs.
      const previousDocs = new Set<Document>();
      for (const entry of frameKeyHandlers.get(iframe) ?? []) previousDocs.add(entry.doc);
      for (const [ownerDoc, owner] of [...docFrameOwner]) {
        if (owner === iframe) previousDocs.add(ownerDoc);
      }
      for (const oldDoc of previousDocs) {
        if (oldDoc !== doc) detachIframeDoc(iframe, oldDoc);
      }
      const handler = (event: KeyboardEvent) => onKey(event, iframe);
      // Latch ONLY after addEventListener succeeds (watchFrameLoad
      // parity): a throwing registration must leave the doc unattached
      // so a later scan/load can retry, instead of latching
      // attachedIframeDocs/docFrameOwner with no listener attached.
      try { doc.addEventListener('keydown', handler, true); } catch {
        // Registration-failed frame: no keydown listener landed, so this
        // frame is boundary-only exactly like a cross-origin one — mark
        // it inaccessible so the focus-boundary guard can rescue Tab
        // exits through it (a later scan/rescue retries the install).
        inaccessibleIframes.add(iframe);
        return;
      }
      attachedIframeDocs.add(doc);
      docFrameOwner.set(doc, iframe);
      const keyHandlers = frameKeyHandlers.get(iframe) ?? [];
      keyHandlers.push({ doc, handler });
      frameKeyHandlers.set(iframe, keyHandlers);
      iframeCleanups.push(() => {
        doc.removeEventListener('keydown', handler, true);
        attachedIframeDocs.delete(doc);
      });
      // Dynamically inserted same-origin subframes in THIS frame document
      // get listeners too (attach-time recursion below only sees frames
      // present now): observe the frame document and attach (recursively)
      // any iframe that appears later.
      try {
        if (typeof MutationObserver !== 'undefined') {
          const frameObserver = new MutationObserver((mutations) => {
            // Additions discover new subframes; REMOVALS must detach the
            // removed subframe (mirror the main-document observers, whose
            // removal branch rescans and detaches stale frames) —
            // rescanFrameDoc does both against the current tree.
            if (!mutationAddsIframeOrPopover(mutations) && !mutationRemovesIframeOrPopover(mutations)) return;
            rescanFrameDoc(doc);
          });
          frameObserver.observe(doc, { childList: true, subtree: true, attributes: true, attributeFilter: ['popover', 'popovertarget'] });
          registerFrameDocObserver(iframe, frameObserver, doc);
          iframeCleanups.push(() => frameObserver.disconnect());
        }
      } catch { /* frame document unobservable: attach-time recursion stands */ }
      // Recurse into same-origin SUBFRAMES: a frame nested inside this
      // frame's document never appears in the dialog's flat tree, so its
      // keydowns (Escape/Tab) need their own listener, attached the same
      // way (and load-watched for navigations). Cross-origin subdocs
      // throw on access and are skipped — the boundary guard covers them.
      // discoverSubframesInDoc also observes this frame's shadow roots,
      // so frames inserted into them later are found (their mutations
      // never reach the document observer above).
      discoverSubframesInDoc(doc);
    };
    // Detach one frame (recursively its subframes): remove its load
    // watcher, inner-document keydown handler, and frame/shadow
    // observers, and drop it from the inaccessible set — used by
    // scanIframes when a rescan finds the frame no longer contained in
    // the dialog tree (moved out / removed), so its listeners stop
    // driving this dialog immediately instead of leaking to cleanup.
    // Registries clear so a frame that returns gets a fresh attach.
    const detachIframeFrame = (frame: HTMLIFrameElement, visited: Set<HTMLIFrameElement> = new Set()): void => {
      if (visited.has(frame)) return;
      visited.add(frame);
      try {
        const doc = frame.contentDocument;
        if (doc?.documentElement) {
          for (const el of flatElements(doc.documentElement)) {
            if (el !== (frame as Element) && isIframeElement(el as HTMLElement)) detachIframeFrame(el as HTMLIFrameElement, visited);
          }
        }
      } catch { /* inaccessible/dead frame document: no subframes reachable */ }
      try {
        const onLoad = frameLoadHandlers.get(frame);
        if (onLoad) frame.removeEventListener('load', onLoad);
      } catch { /* frame gone */ }
      frameLoadHandlers.delete(frame);
      loadWatchedFrames.delete(frame);
      for (const { doc, handler } of frameKeyHandlers.get(frame) ?? []) {
        try { doc.removeEventListener('keydown', handler, true); } catch { /* document gone */ }
        attachedIframeDocs.delete(doc);
        if (docFrameOwner.get(doc) === frame) docFrameOwner.delete(doc);
      }
      frameKeyHandlers.delete(frame);
      for (const observer of frameDocObservers.get(frame) ?? []) {
        try { observer.disconnect(); } catch { /* observer gone */ }
        frameObserverDocs.delete(observer);
      }
      frameDocObservers.delete(frame);
      for (const shadowRoot of frameShadowRoots.get(frame) ?? []) observedFrameShadowRoots.delete(shadowRoot);
      frameShadowRoots.delete(frame);
      frameParentDocs.delete(frame);
      inaccessibleIframes.delete(frame);
    };
    // Detach scan for ONE frame document (mirror scanIframes): subframes
    // discovered in this doc that are no longer in its current tree are
    // detached (their listeners/observers stop driving the dialog), then
    // the current tree is (re)discovered so additions attach. Triggered by
    // removal mutations in the frame document/shadow roots, which the
    // additions-only observers previously never acted on.
    const rescanFrameDoc = (doc: Document): void => {
      const current = new Set<HTMLIFrameElement>();
      try {
        const rootEl = doc.documentElement;
        if (!rootEl) return;
        for (const el of flatElements(rootEl)) {
          if (isIframeElement(el as HTMLElement)) current.add(el as HTMLIFrameElement);
        }
      } catch { return; }
      const candidates = new Set<HTMLIFrameElement>();
      for (const [sub, parentDoc] of [...frameParentDocs]) {
        if (parentDoc === doc) candidates.add(sub);
      }
      for (const frame of [...frameLoadHandlers.keys()]) {
        try { if (frame.ownerDocument === doc) candidates.add(frame); } catch { /* keep scanning */ }
      }
      for (const sub of [...docFrameOwner.values()]) {
        try { if (sub.ownerDocument === doc) candidates.add(sub); } catch { /* keep scanning */ }
      }
      for (const stale of candidates) {
        if (!current.has(stale)) detachIframeFrame(stale);
      }
      discoverSubframesInDoc(doc);
    };
    // Shadow roots discovered by flat-tree scans are observed too (the dialog-root
    // observer cannot see inside them), so frames inserted into a shadow tree
    // later are still found and attached.
    const observedShadowRoots = new Set<ShadowRoot>();
    const observeShadowRoot = (shadowRoot: ShadowRoot) => {
      if (observedShadowRoots.has(shadowRoot) || typeof MutationObserver === 'undefined') return;
      observedShadowRoots.add(shadowRoot);
      // Guarded: a foreign/throwing shadow root must not throw out of
      // a scan (the initial one runs before the effect's cleanup is
      // returned, so the throw would leak the registered scope).
      let observer: MutationObserver;
      try {
        observer = new MutationObserver((mutations) => {
          if (mutationAddsIframeOrPopover(mutations) || mutationRemovesIframeOrPopover(mutations)) scanIframes();
        });
        observer.observe(shadowRoot, { childList: true, subtree: true, attributes: true, attributeFilter: ['popover', 'popovertarget'] });
      } catch {
        observedShadowRoots.delete(shadowRoot);
        return;
      }
      iframeCleanups.push(() => {
        observer.disconnect();
        observedShadowRoots.delete(shadowRoot);
      });
    };
    const scanIframes = () => {
      const root = safeDialogRefElement(dialogRef);
      if (!root) return;
      // Flat-tree discovery: iframes inside shadow trees (or slotted) are found too,
      // not just light-DOM descendants.
      const flat = flatElements(root);
      const frames = new Set<HTMLIFrameElement>();
      for (const el of flat) {
        if (isIframeElement(el as HTMLElement)) frames.add(el as HTMLIFrameElement);
        let shadow: ShadowRoot | null = null;
        try { shadow = (el as HTMLElement).shadowRoot ?? null; } catch { shadow = null; }
        if (shadow) observeShadowRoot(shadow);
      }
      // Body-portaled popover iframes: a popover moved to <body> is
      // outside the dialog's flat tree, but tabbableIn GATHERS its items
      // (trigger in scope) — every iframe in that gathered set needs a
      // keydown listener too, or Escape/Tab inside it escapes the trap.
      try {
        for (const item of tabbableIn(root)) {
          if (isIframeElement(item)) frames.add(item as HTMLIFrameElement);
        }
      } catch { /* gathered-set scan is best-effort */ }
      // Same for popover frames tabbableIn excludes (e.g. tabindex=-1):
      // scan the document for popovers OWNED by this scope (trigger in
      // scope, iterated to a fixpoint for nested popovers) and gather
      // their iframes directly.
      try {
        const docEl = root.ownerDocument?.documentElement;
        if (docEl) {
          const popovers = allTreeElements(docEl).filter((el) => isPopoverElement(el));
          if (popovers.length > 0) {
            const includedScopes: Element[] = [root];
            let progressed = true;
            while (progressed) {
              progressed = false;
              for (const pop of popovers) {
                if (includedScopes.includes(pop)) continue;
                let include = false;
                try { include = includedScopes.some((s) => composedContains(s, pop)); } catch { include = false; }
                if (!include) {
                  try {
                    // Any trigger in scope qualifies (see the gathering
                    // site in tabbableIn): a later in-dialog invoker must
                    // not lose to an earlier out-of-dialog one.
                    const trigs = findAllPopoverTriggers(pop);
                    if (trigs.some((trig) => includedScopes.some((s) => s === trig || composedContains(s, trig)))) include = true;
                  } catch { include = false; }
                }
                if (include) {
                  includedScopes.push(pop);
                  progressed = true;
                  for (const el of allTreeElements(pop)) {
                    if (isIframeElement(el as HTMLElement)) frames.add(el as HTMLIFrameElement);
                    // Observe shadow roots inside the portaled popover
                    // too: a frame inserted into one later is invisible
                    // to both the dialog and document observers.
                    try {
                      const popShadow = (el as HTMLElement).shadowRoot ?? null;
                      if (popShadow) observeShadowRoot(popShadow);
                    } catch { /* shadow unreadable: keep scanning */ }
                  }
                }
              }
            }
          }
        }
      } catch { /* document popover scan is best-effort */ }
      // Detach frames a previous scan attached that are no longer in the
      // dialog scope (moved out / removed): their listeners/observers
      // must not keep driving this dialog until cleanup.
      for (const staleFrame of [...scannedFrames]) {
        if (!frames.has(staleFrame)) detachIframeFrame(staleFrame);
      }
      scannedFrames.clear();
      frames.forEach((frame) => scannedFrames.add(frame));
      for (const frame of frames) {
        // Per-frame try: one frame whose watch/attach throws must not
        // abort attaching the remaining frames in this scan.
        try {
          watchFrameLoad(frame);
          attachIframeListeners(frame);
        } catch { /* this frame failed: keep scanning */ }
      }
    };
    // Initial scan guarded: token/scope/listeners are already
    // registered, so a throwing scan must degrade here — the effect
    // still registers its observers and returns its cleanup.
    try { scanIframes(); } catch { /* initial iframe scan is best-effort */ }
    let iframeObserver: MutationObserver | null = null;
    // Guarded construction + observe (shadow/doc observer parity): an
    // unguarded throw here aborted the passive effect BEFORE its cleanup
    // was returned, leaking the already-registered escape token, scope
    // record and document listeners. A throwing dialogRef read or a
    // foreign MutationObserver degrades to no dialog-root observer.
    try {
      const dialogRootForObserver = safeDialogRefElement(dialogRef);
      if (typeof MutationObserver !== 'undefined' && dialogRootForObserver) {
        iframeObserver = new MutationObserver((mutations) => {
          if (mutationAddsIframeOrPopover(mutations) || mutationRemovesIframeOrPopover(mutations)) scanIframes();
        });
        iframeObserver.observe(dialogRootForObserver, { childList: true, subtree: true, attributes: true, attributeFilter: ['popover', 'popovertarget'] });
      }
    } catch { iframeObserver = null; }
    // Document-level trigger: a body-portaled popover (moved to <body>)
    // is outside the dialog-root observer's subtree, so insertions into
    // it — an iframe added later, a shadow host obtaining a shadow
    // tree, a nested popover — never rescanned. Observe the whole
    // document body (gated on iframe/popover additions exactly like
    // the dialog observer; scanIframes itself filters to this scope's
    // frames) and re-scan on popover toggle (an iframe inserted while
    // the popover was closed, or a shadow attached while closed, is
    // picked up when it actually opens).
    let documentPopoverObserver: MutationObserver | null = null;
    if (typeof MutationObserver !== 'undefined') {
      try {
        const dialogForDocRoot = safeDialogRefElement(dialogRef);
        const docRoot: Node | null = dialogForDocRoot?.ownerDocument?.body
          ?? dialogForDocRoot?.ownerDocument?.documentElement
          ?? (typeof document !== 'undefined' ? document.body ?? document.documentElement : null);
        if (docRoot) {
          documentPopoverObserver = new MutationObserver((mutations) => {
            if (mutationAddsIframeOrPopover(mutations) || mutationRemovesIframeOrPopover(mutations)) scanIframes();
          });
          documentPopoverObserver.observe(docRoot, { childList: true, subtree: true, attributes: true, attributeFilter: ['popover', 'popovertarget'] });
        }
      } catch { documentPopoverObserver = null; }
    }
    const onPopoverToggleScan = (event: Event) => {
      try {
        const target = event.target as Element | null;
        if (target && isPopoverElement(target)) scanIframes();
      } catch { /* toggle scan is best-effort */ }
    };
    try { document.addEventListener('toggle', onPopoverToggleScan, true); } catch { /* no document: skip */ }
    // Focus-boundary guard for frames we cannot listen into: once focus has
    // entered an inaccessible frame, a focusin landing OUTSIDE the dialog is
    // an exit through the frame boundary — pull it back inside instead of
    // letting it escape the trap. Direction-aware: the exit target's position
    // relative to the frame says which way focus left — a backward (Shift+Tab)
    // exit lands before the frame and returns to its PREDECESSOR (wrapping to
    // the last item), a forward exit to its successor (wrapping to the first).
    let enteredInaccessibleFrame: HTMLIFrameElement | null = null;
    const onFocusInBoundary = (event: FocusEvent) => {
      // Late-attach rescan at the focusin trap entry (Tab-entry twin
      // above): a shadow iframe attached after the last scan (async
      // upgrade) must be discovered before this focusin is judged
      // against the frame set.
      try { if (isTopEscapeLayer(liveLayer())) scanIframes(); } catch { /* rescan is best-effort */ }
      const boundaryDialog = safeDialogRefElement(dialogRef);
      // Newer-scope focusin: while a newer scope is top, this scope's
      // handler stands down — and any frame entry recorded under THIS
      // scope is stale (focus has moved into the newer scope), so clear
      // it instead of resurrecting a boundary rescue through it when
      // this scope becomes top again.
      if (!isTopEscapeLayer(liveLayer())) { enteredInaccessibleFrame = null; return; }
      if (!boundaryDialog) return;
      const target = event.target as HTMLElement | null;
      if (!target) return;
      // The retargeted focusin target is the shadow HOST for a
      // shadow-wrapped iframe, never the iframe itself — keying off the
      // target alone never set enteredInaccessibleFrame there and Tab
      // escaped. Detect the entered frame via composedPath() (the real
      // target chain, incl. the shadow host's iframe), falling back to
      // the target itself for the plain light-DOM case.
      let enteredFrame: HTMLIFrameElement | null = null;
      let eventPath: Array<EventTarget | null> = [];
      try {
        eventPath = typeof event.composedPath === 'function' ? event.composedPath() : [];
      } catch { eventPath = []; }
      try {
        if (isIframeElement(target) && inaccessibleIframes.has(target)) enteredFrame = target;
      } catch { /* keep scanning the path */ }
      if (!enteredFrame) {
        try {
          const path = eventPath;
          for (const node of path) {
            try {
              if (node && typeof node === 'object' && 'tagName' in (node as object)
                && isIframeElement(node as HTMLElement)
                && inaccessibleIframes.has(node as HTMLIFrameElement)) {
                enteredFrame = node as HTMLIFrameElement;
                break;
              }
            } catch { /* keep scanning the path */ }
          }
        } catch { /* composedPath unavailable: target check above stands */ }
      }
      if (!enteredFrame) {
        // Target-chain fallback: the retargeted target (shadow host)
        // CONTAINS the inaccessible iframe in its flat tree even when the
        // dispatched path does not surface it (synthetic events). Flat
        // containment alone is a FALSE POSITIVE: focus entering a SIBLING
        // shadow control inside the same host (or the host/container
        // itself) also flat-contains the iframe, and setting
        // enteredInaccessibleFrame then armed the boundary rescue for a
        // frame that was never entered. Confirm the deep target is
        // actually inside the frame — the deep active element is the frame
        // (or an element of its inner document), or the event's composed
        // path includes the frame element — before setting it.
        const deepInFrame = (frameEl: HTMLIFrameElement): boolean => {
          try { if (eventPath.includes(frameEl)) return true; } catch { /* keep checking */ }
          try {
            const deep = deepActiveElement(document);
            if (deep === frameEl) return true;
          } catch { /* keep checking */ }
          try {
            const inner = frameEl.contentDocument;
            const innerDeep = inner ? deepActiveElement(inner) : null;
            if (innerDeep && innerDeep !== inner?.body && innerDeep !== inner?.documentElement) return true;
          } catch { /* inaccessible frame: no inner document to confirm through */ }
          return false;
        };
        try {
          for (const el of flatElements(target)) {
            if (!isIframeElement(el as HTMLElement) || !inaccessibleIframes.has(el as HTMLIFrameElement)) continue;
            // Shadow-host retargeting only: a light-DOM iframe's own
            // focusin targets the iframe itself (first check above), so a
            // light wrapper containing one is not a frame entry.
            let root: Node | null = null;
            try { root = el.getRootNode(); } catch { root = null; }
            if (root && 'host' in root && deepInFrame(el as HTMLIFrameElement)) { enteredFrame = el as HTMLIFrameElement; break; }
          }
        } catch { /* flat scan unavailable */ }
      }
      if (enteredFrame) {
        enteredInaccessibleFrame = enteredFrame;
        return;
      }
      // Composed containment, NOT light-DOM contains: a slotted element
      // (light parent outside the dialog, assigned inside it) or a shadow
      // target (host inside, deep element in the shadow tree) is INSIDE
      // the dialog in flat-tree terms — light-DOM contains false-positived
      // those as frame exits and rescued focus away from legitimate stops.
      if (composedContains(boundaryDialog, target)) {
        enteredInaccessibleFrame = null;
        return;
      }
      if (!enteredInaccessibleFrame) return;
      const frame = enteredInaccessibleFrame;
      enteredInaccessibleFrame = null;
      // Stale entry: the frame was detached by a rescan (moved out of the
      // dialog — its load watch and handlers are gone) since it was
      // entered; no boundary rescue through a frame this dialog no
      // longer contains. The guard keys off `inaccessibleIframes` (the
      // boundary set detach clears), NOT the load-watcher latch: a frame
      // whose load-watch registration FAILED (watchFrameLoad's throwing
      // addEventListener) never latches loadWatchedFrames, and the old
      // guard stranded its rescue. Retry the install now (load watch +
      // attach): a registration that failed earlier may land this time;
      // if it does, the frame's own keydown path drives from here on,
      // and this rescue still completes for the exit already taken.
      if (!inaccessibleIframes.has(frame)) return;
      try { watchFrameLoad(frame); } catch { /* retry is best-effort */ }
      try { attachIframeListeners(frame); } catch { /* retry is best-effort */ }
      const items = focusable();
      // Inside-helper cache for this rescue event (round-52): shared
      // by the gathered exception below and the prevUsable check.
      const insideCache = newInsideCheckCache();
      // Gathered-items exception (Tab-path parity): a body-portaled
      // popover's item is part of `items` (gathered in tabbableIn) even
      // though composedContains(dialog, ...) above is false for it — focus
      // landing on such an item after entering an inaccessible frame is
      // INSIDE the trap's sequence, not a frame exit, so do not rescue
      // focus away from it. The deep active element resolves shadow
      // retargeting, exactly as the Tab path's activeInItems check does.
      // Round-52: the inside-helper also counts ELEMENT containment in
      // a gathered popover root / direct-layer anchor territory, so a
      // focused NON-tabbable inside the popover survives the exit too.
      try {
        const deepTarget = deepActiveElement(document) as HTMLElement | null;
        if (items.includes(target as HTMLElement)
          || (deepTarget !== null && items.includes(deepTarget))
          || elementInsideRoot(boundaryDialog, target as HTMLElement, insideCache)
          || (deepTarget !== null && elementInsideRoot(boundaryDialog, deepTarget, insideCache))) {
          // Popover exception: focus is inside the trap's sequence via a
          // gathered popover item, so no frame entry survives it.
          enteredInaccessibleFrame = null;
          return;
        }
      } catch { /* gathered check unavailable: boundary rescue stands */ }
      // Direction by COMPOSED (flat-tree) position, not
      // compareDocumentPosition: a slotted/shadow frame and the exit
      // target in different trees compare as DISCONNECTED there, so the
      // light-DOM bits misread the exit direction. Flat position under
      // their shared composed root orders them; light-DOM comparison is
      // only the fallback for truly incomparable pairs.
      let backward = false;
      let composedOrderDecided = false;
      try {
        const flat = flatElements(topmostComposedAncestor(frame));
        const framePos = flat.indexOf(frame);
        const targetPos = flat.indexOf(target);
        if (framePos >= 0 && targetPos >= 0 && framePos !== targetPos) {
          backward = targetPos < framePos;
          composedOrderDecided = true;
        }
      } catch { /* fall back to document position below */ }
      if (!composedOrderDecided) {
        try {
          backward = !!(frame.compareDocumentPosition(target) & Node.DOCUMENT_POSITION_PRECEDING);
        } catch { backward = false; }
      }
      const at = items.indexOf(frame);
      let rescue: HTMLElement | undefined;
      if (at >= 0) {
        rescue = backward
          ? (items[at - 1] ?? items[items.length - 1])
          : (items[at + 1] ?? items[0]);
      } else {
        // Frame excluded from the tab order: neighbour by SEQUENTIAL
        // position (virtual inclusion, like the iframe-exit path above) —
        // document position misorders positive-tabindex items.
        try {
          const virtualItems = tabbableIn(boundaryDialog, frame);
          const virtAt = virtualItems.indexOf(frame);
          if (virtAt >= 0) {
            rescue = backward
              ? (virtualItems[virtAt - 1] ?? items[items.length - 1])
              : (virtualItems[virtAt + 1] ?? items[0]);
            if (rescue === frame) rescue = undefined;
          }
        } catch { rescue = undefined; }
        if (!rescue) {
          // Flat-tree neighbour search first (composed position orders
          // slotted/shadow frames that compareDocumentPosition reports
          // as disconnected); light-DOM comparison only as last resort.
          try {
            const flat = flatElements(topmostComposedAncestor(frame));
            const flatPos = new Map<Element, number>();
            flat.forEach((el, i) => flatPos.set(el, i));
            const framePos = flatPos.get(frame);
            if (framePos !== undefined) {
              rescue = backward
                ? [...items].reverse().find((item) => (flatPos.get(item) ?? Number.POSITIVE_INFINITY) < framePos)
                : items.find((item) => (flatPos.get(item) ?? -1) > framePos);
            }
          } catch { rescue = undefined; }
          if (!rescue) {
            rescue = backward
              ? [...items].reverse().find(
                (item) => docPositionMatches(frame, item, true),
              ) ?? items[items.length - 1]
              : items.find(
                (item) => docPositionMatches(frame, item, false),
              ) ?? items[0];
          }
        }
      }
      // Restore the tracker opener record (round-49): the exit
      // focusin that brought us here already overwrote
      // `lastFocusOutsideDialog` with the transient outside exit
      // target (the tracker runs before this boundary handler), and
      // the rescue focusin below is inside-dialog focus the tracker
      // ignores — without this restore the exit target would pose
      // as the pre-mount opener for the next modal's fallback.
      // Round-50 normalization: a usable previous (connected, not
      // body/html, outside THIS dialog AND outside every OTHER open
      // scope) is restored as the tracker opener — never store a
      // previous that lives inside another still-open scope. When
      // previous is body/null/disconnected/inside-a-scope, the
      // transient exit target the tracker just stored is CLEARED
      // (only when the tracker still holds THAT transient — a
      // legitimate earlier opener the exit focusin never overwrote,
      // e.g. an exit landing on <body> which the tracker ignores,
      // is left untouched).
      try {
        const prevEl = previous as HTMLElement | null;
        const prevUsableOutside = ((): boolean => {
          try {
            if (!prevEl || !prevEl.isConnected) return false;
            if (prevEl === document.body || prevEl === document.documentElement) return false;
            // Inside-helper (round-52): prev inside this dialog via
            // composed, gathered-popover, OR direct-layer anchor
            // containment is not an outside opener.
            if (boundaryDialog && elementInsideRoot(boundaryDialog, prevEl, insideCache)) return false;
            for (const scope of openModalScopes) {
              if (scope === scopeRecord) continue;
              const scopeDialogEl = safeDialogRefElement(scope.dialogRef);
              if (scopeDialogEl && elementInsideRoot(scopeDialogEl, prevEl, insideCache)) return false;
            }
            return true;
          } catch { return false; }
        })();
        if (prevUsableOutside && prevEl) {
          lastFocusOutsideDialog = prevEl;
        } else {
          const trackerNow = lastFocusOutsideDialog;
          if (trackerNow) {
            let holdsTransient = trackerNow === (target as HTMLElement);
            if (!holdsTransient) {
              try {
                const deepNow = deepActiveElement(document) as HTMLElement | null;
                holdsTransient = deepNow !== null && trackerNow === deepNow;
              } catch { holdsTransient = false; }
            }
            if (holdsTransient) lastFocusOutsideDialog = null;
          }
        }
      } catch { /* tracker restore is best-effort */ }
      if (!rescue || rescue === frame) {
        // No tabbable rescue exists (e.g. the dialog holds only this
        // tabindex=-1 frame): leaving focus outside would escape the
        // trap, so land on the dialog container itself when it is
        // programmatically focusable, else its first programmatically
        // focusable (-1) descendant — the initial-focus path's fallback.
        const dialogEl = safeDialogRefElement(dialogRef);
        const fallbackCandidates: HTMLElement[] = [];
        try {
          if (dialogEl && isProgrammaticallyFocusable(dialogEl)) fallbackCandidates.push(dialogEl);
        } catch { /* dialog not focusable */ }
        try {
          if (dialogEl) {
            for (const el of flatElements(dialogEl)) {
              if (el === dialogEl) continue;
              const hel = el as HTMLElement;
              if (parsedTabIndex(hel) === -1 && isProgrammaticallyFocusable(hel)) { fallbackCandidates.push(hel); break; }
            }
          }
        } catch { /* no -1 descendant */ }
        let landedOnFallback = false;
        for (const candidate of fallbackCandidates) {
          try { candidate.focus(); } catch { continue; }
          try {
            if (deepActiveElement(document) === candidate || document.activeElement === candidate) { landedOnFallback = true; break; }
          } catch { /* keep trying */ }
        }
        if (!landedOnFallback) safeFocus(rescue);
      } else {
        safeFocus(rescue);
      }
    };
    // Per-leg guarded (parity above): even with the keydown leg skipped,
    // the cleanup below must ALWAYS be returned.
    try { document.addEventListener('focusin', onFocusInBoundary, true); } catch { /* leg skipped: cleanup still returned */ }
    return () => {
      // Per-leg guarded removal: one throwing removeEventListener must
      // not skip the remaining legs, the observer disconnects, or the
      // pop/restore teardown below (which would leak this layer).
      try { document.removeEventListener('keydown', onKey, true); } catch { /* teardown continues */ }
      try { document.removeEventListener('focusin', onFocusInBoundary, true); } catch { /* teardown continues */ }
      try { document.removeEventListener('focusin', onScopeFocusIn, true); } catch { /* teardown continues */ }
      try { iframeObserver?.disconnect(); } catch { /* teardown continues */ }
      try { documentPopoverObserver?.disconnect(); } catch { /* teardown continues */ }
      try { document.removeEventListener('toggle', onPopoverToggleScan, true); } catch { /* teardown continues */ }
      // Each passive cleanup is guarded: one throwing cleanup (a stale
      // frame document, a revoked proxy) must not abort the rest of
      // teardown and leak the escape layer below.
      for (const cleanup of iframeCleanups) {
        try { cleanup(); } catch { /* continue teardown */ }
      }
      // A newer dialog is still open on top of this one: it owns focus, so restoring
      // the pre-dialog element here would steal focus out from under it.
      const refreshedLayer = layerRef.current;
      // Pop the CURRENT token (liveLayer: a flush assign after capture
      // retargeted layerRef/scopeRecord to its token and popped the
      // captured direct one) — plus the captured/legacy tokens when
      // they differ, so no incarnation of this dialog's layer leaks.
      const currentLayer = liveLayer();
      const newerOpen = hasNewerEscapeLayer(currentLayer)
        || (!!refreshedLayer && refreshedLayer !== currentLayer && hasNewerEscapeLayer(refreshedLayer))
        || (layer !== currentLayer && hasNewerEscapeLayer(layer));
      popEscapeLayer(currentLayer);
      // A flush token that landed after this passive effect captured its
      // (direct) layer owns layerRef now: pop it too, or it leaks as a
      // phantom layer nobody else will ever pop.
      if (refreshedLayer && refreshedLayer !== currentLayer) popEscapeLayer(refreshedLayer);
      if (layer !== currentLayer) popEscapeLayer(layer);
      // Any incarnation present: the scope record's token is retargeted
      // by flush assigns independently — pop it too when it differs, so
      // no incarnation of this dialog's layer survives cleanup.
      const scopeLayer = scopeRecord.token;
      if (scopeLayer && scopeLayer !== currentLayer && scopeLayer !== refreshedLayer && scopeLayer !== layer) popEscapeLayer(scopeLayer);
      if (layerRef.current === currentLayer || layerRef.current === refreshedLayer || layerRef.current === layer || layerRef.current === scopeLayer) layerRef.current = null;
      const scopeAt = openModalScopes.indexOf(scopeRecord);
      if (scopeAt >= 0) openModalScopes.splice(scopeAt, 1);
      if (!newerOpen) {
        // Guarded restore reads (snapshotted once for this block): a
        // throwing isConnected getter, document.body/documentElement
        // read, or activeElement read must degrade to "not usable /
        // not landed" instead of escaping the cleanup mid-restore.
        const safeIsConnected = (el: HTMLElement | null | undefined): el is HTMLElement => {
          try { return !!el?.isConnected; } catch { return false; }
        };
        // Guarded composedContains for the restore reads below: a
        // throwing parent-chain/getter walk reads as "not contained"
        // instead of escaping the cleanup mid-restore.
        const safeComposedContains = (ancestor: Element | null | undefined, el: Element | null | undefined): boolean => {
          try {
            if (!ancestor || !el) return false;
            return composedContains(ancestor, el);
          } catch { return false; }
        };
        let cleanupBody: unknown;
        let cleanupDocumentElement: unknown;
        try { cleanupBody = document.body; } catch { cleanupBody = undefined; }
        try { cleanupDocumentElement = document.documentElement; } catch { cleanupDocumentElement = undefined; }
        // Restore-target resolution: `previous` was captured at mount —
        // for a same-commit nested mount that predates the parent's own
        // initial focus, so it can point OUTSIDE a scope that is still
        // open. When a scope remains, only a previous inside the TOP
        // remaining scope may be restored directly; anything else lands
        // inside that scope (last focused → initial target → first item).
        const order = escapeLayerOrder();
        let topRemaining: ModalScopeRecord | null = null;
        let topIndex = -2;
        for (const scope of openModalScopes) {
          const at = scope.token ? order.indexOf(scope.token) : -1;
          if (at > topIndex) { topIndex = at; topRemaining = scope; }
        }
        const prev = previous;
        const topDialog = topRemaining ? safeDialogRefElement(topRemaining.dialogRef) : null;
        // Focusable revalidation (R25, widened): connected+contained alone
        // passed for a target disabled/inert/hidden since mount — its
        // focus() silently no-ops and the fallback below never ran. But
        // SEQUENTIAL tabbability is the wrong gate for restore targets:
        // a tabindex=-1 opener inside the dialog is programmatically
        // focusable and must win. Accept connected+contained+
        // programmatically-focusable NOW for previous/lastFocused/
        // initial; sequential tabbability is only the final fallback.
        const focusableNow = (el: HTMLElement | null | undefined): el is HTMLElement => {
          if (!el) return false;
          try { return isProgrammaticallyFocusable(el); } catch { return false; }
        };
        // Inside-helper for the top remaining scope (round-52):
        // prev/candidates inside its gathered popovers or direct-layer
        // anchors count as inside the top scope, not just flat-tree
        // composed containment. One cache for this cleanup event.
        const cleanupInsideCache = newInsideCheckCache();
        const insideTopDialog = (el: HTMLElement | null | undefined): boolean => {
          try { return !!topDialog && !!el && (safeComposedContains(topDialog, el) || elementInsideRoot(topDialog, el, cleanupInsideCache)); } catch { return false; }
        };
        const prevUsable = safeIsConnected(prev) && prev !== cleanupBody && prev !== cleanupDocumentElement
          && (!topRemaining || insideTopDialog(prev))
          && (!topRemaining || focusableNow(prev));
        // prevUsable is trusted only with LANDED verification (like the
        // candidates below): a focus() that silently no-ops (e.g. a
        // non-first summary) must fall through to the in-scope candidates.
        let prevLanded = false;
        if (prevUsable && prev) {
          try { prev.focus(); } catch { /* fall through to candidates */ }
          try { prevLanded = deepActiveElement(document) === prev || document.activeElement === prev; } catch { prevLanded = false; }
        }
        if (!prevLanded && topRemaining && topDialog) {
          const usable = (el: HTMLElement | null | undefined): el is HTMLElement =>
            !!el && safeIsConnected(el) && insideTopDialog(el) && focusableNow(el);
          // Each candidate is read/gated in its OWN try, and the tabbable
          // fallback in a separate one: previously all three shared one
          // try whose catch reset candidates=[], discarding valid
          // lastFocused/initial candidates when the eager fallback threw.
          const tryUsable = (read: () => HTMLElement | null | undefined): HTMLElement | undefined => {
            try {
              const el = read();
              return usable(el) ? (el as HTMLElement) : undefined;
            } catch { return undefined; }
          };
          let tabbableFallback: HTMLElement | undefined;
          try { tabbableFallback = tabbableIn(topDialog)[0]; } catch { tabbableFallback = undefined; }
          const candidates: Array<HTMLElement | undefined> = [
            tryUsable(() => topRemaining?.lastFocused),
            tryUsable(() => topRemaining?.initialFocusRef?.current),
            tabbableFallback,
          ];
          // Attempt each candidate and VERIFY the focus landed (deep
          // active element, across shadow hosts): a no-op focus() on the
          // first usable-looking target falls through to the next instead
          // of stranding focus on <body> with the fallback never run.
          let landed: HTMLElement | undefined;
          for (const candidate of candidates) {
            if (!candidate || candidate === landed) continue;
            try { candidate.focus(); } catch { continue; }
            let activeNow: Element | null = null;
            try { activeNow = deepActiveElement(document); } catch { activeNow = null; }
            // Guarded activeElement read: a throwing getter keeps the
            // deep-active verdict already computed instead of
            // escaping the candidate loop.
            let activeIsCandidate = activeNow === candidate;
            if (!activeIsCandidate) {
              try { activeIsCandidate = document.activeElement === candidate; } catch { activeIsCandidate = false; }
            }
            if (activeIsCandidate) { landed = candidate; break; }
          }
          if (!landed) {
            // Last resort inside a still-open scope: focus prev ONLY if it
            // is contained in the top scope — an unchecked prev.focus()
            // here escapes the trap to wherever prev lives. Otherwise land
            // on the first tabbable in the scope, then (the initial/rescue
            // paths' fallback) the dialog container itself when
            // programmatically focusable, else its first -1 descendant —
            // each verified, so a no-op focus() falls through instead of
            // stranding focus on <body>.
            const prevInTop = safeIsConnected(prev) && prev !== cleanupBody && prev !== cleanupDocumentElement
              && insideTopDialog(prev);
            const lastResort: Array<HTMLElement | undefined> = [];
            if (prevInTop && prev) lastResort.push(prev);
            try { lastResort.push(tabbableIn(topDialog)[0]); } catch { /* no tabbable */ }
            try { if (isProgrammaticallyFocusable(topDialog)) lastResort.push(topDialog); } catch { /* not focusable */ }
            try {
              for (const el of flatElements(topDialog)) {
                if (el === topDialog) continue;
                const hel = el as HTMLElement;
                if (parsedTabIndex(hel) === -1 && isProgrammaticallyFocusable(hel)) { lastResort.push(hel); break; }
              }
            } catch { /* no -1 descendant */ }
            for (const candidate of lastResort) {
              if (!candidate) continue;
              try { candidate.focus(); } catch { continue; }
              try {
                if (deepActiveElement(document) === candidate || document.activeElement === candidate) break;
              } catch { /* keep trying */ }
            }
          }
        } else if (!prevLanded && !topRemaining) {
          // Final restore, reached only when NO scope remains open (a
          // remaining top scope owns focus even when its dialog element
          // read null above — focusing prev then would escape its trap).
          // The tracker fallback defers only while the component is
          // still mounted with its dialog present (an active-flip exit
          // animation defers to its exit-complete owner instead of
          // stealing focus mid-exit; a real unmount restores now).
          const focusTrackerIfDialogGone = (): void => {
            try {
              const closingDialog = safeDialogRefElement(dialogRef);
              // Defer ONLY while still mounted with the dialog present
              // (an active-flip exit animation — its exit-complete
              // owner restores focus): a real unmount (layout cleanup
              // already marked unmounted, dialog element may still be
              // connected at passive-cleanup time) or a disconnected
              // dialog restores to the tracker now.
              // safeIsConnected: a throwing isConnected getter reads
              // as disconnected (restore now) instead of escaping
              // into the catch and stranding the tracker fallback.
              if (modalMountedRef.current && safeIsConnected(closingDialog)) return;
              // Verified final restore (round-54): the tracker
              // candidate is focusability-gated by the fallback read
              // above; focus() it and VERIFY the focus landed (deep
              // active element) — a silent no-op falls through by
              // clearing the stale tracked candidate so it cannot
              // shadow the next modal's restore either.
              const trackerCandidate = focusOutsideDialogFallback(closingDialog);
              if (!trackerCandidate) return;
              try { trackerCandidate.focus(); } catch {
                // Focus throw clears the candidate (round-55): a
                // throwing focus() is a stale/unusable tracked opener —
                // keeping it would shadow the next modal's restore and
                // re-throw at every later final restore (silent no-op
                // parity with the landed check below).
                if (lastFocusOutsideDialog === trackerCandidate) lastFocusOutsideDialog = null;
                return;
              }
              let trackerLanded = false;
              try { trackerLanded = deepActiveElement(document) === trackerCandidate || document.activeElement === trackerCandidate; } catch { trackerLanded = false; }
              if (!trackerLanded && lastFocusOutsideDialog === trackerCandidate) lastFocusOutsideDialog = null;
            } catch { /* stranded: best-effort tracker */ }
          };
          if (!prev || prev === cleanupBody || prev === cleanupDocumentElement) {
            // Body capture must not shadow the tracker: the captured
            // previous is <body> (opener click landed on body / focus
            // dropped there before mount), so restoring to it strands
            // focus — prefer the tracker's last real opener instead.
            focusTrackerIfDialogGone();
          } else if (safeIsConnected(prev)) {
            // Guarded + landed-verified like every candidate above, and
            // gated on prev still being outside the closing dialog and
            // programmatically focusable NOW; a prev that fails either
            // check (or whose focus() silently no-ops) falls back to
            // the tracked pre-mount opener instead of stranding focus
            // on <body>.
            let prevFinalOk = false;
            try {
              const closingDialog = safeDialogRefElement(dialogRef);
              const outsideClosing = !closingDialog || !composedContains(closingDialog, prev);
              prevFinalOk = outsideClosing && focusableNow(prev);
            } catch { prevFinalOk = false; }
            if (prevFinalOk) {
              try { prev.focus(); } catch { /* fall through to the tracker */ }
              let landedFinal = false;
              try { landedFinal = deepActiveElement(document) === prev || document.activeElement === prev; } catch { landedFinal = false; }
              if (!landedFinal) focusTrackerIfDialogGone();
            } else {
              focusTrackerIfDialogGone();
            }
          } else {
            // Disconnected prev (round-50): a captured opener that has
            // since unmounted can never take focus — fall through to
            // the tracker fallback like the body/null branch above
            // instead of stranding focus on <body> with no restore.
            focusTrackerIfDialogGone();
          }
        }
      }
    };
  }, [active, dialogRef, initialFocusRef]);
}
