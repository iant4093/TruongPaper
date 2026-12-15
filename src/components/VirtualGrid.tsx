// A responsive card grid with roving arrow-key navigation. Large lists are windowed: only the
// rows near the viewport are in the DOM. Small lists (or environments without layout) render fully.
import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';

/** Above this many items the grid renders only the visible rows. */
export const VIRTUALIZE_ABOVE = 60;
const ROW_GAP = 20;
const COL_GAP = 16;
const INFO_HEIGHT = 112; // keep in sync with .wallpaper-info
const OVERSCAN_ROWS = 2;
/** Cards mounted before the grid has been measured. */
export const FIRST_RENDER_CAP = 24;
/** Scroll offsets are kept in steps of this many pixels; the overscan rows cover the gap. */
const SCROLL_STEP = 64;

/** Escape a value for a double-quoted CSS attribute selector (CSS.escape
 *  when available, else manual quote/backslash/LF/CR/FF/control escaping). */
const escapeCssAttributeValue = (value: string): string => {
  try {
    const css = (globalThis as { CSS?: { escape?: unknown } }).CSS;
    if (css && typeof css.escape === 'function') return (css.escape as (v: string) => string)(value);
  } catch { /* fall through to manual */ }
  let out = '';
  for (const ch of value) {
    if (ch === '\n') out += '\\a ';
    else if (ch === '\r') out += '\\d ';
    else if (ch === '\f') out += '\\c ';
    else if (ch === '"' || ch === '\\') out += `\\${ch}`;
    else {
      const code = ch.codePointAt(0) ?? 0;
      out += code < 0x20 || code === 0x7f ? `\\${code.toString(16)} ` : ch;
    }
  }
  return out;
};

/** Guarded DOM reads: a throwing `document.activeElement`/`document.body`
 *  getter or `closest`/`contains` reads as no element / not-body /
 *  not-contained instead of escaping the away/pending/rewindow/blur
 *  trackers. Recovery only fires on a POSITIVE body verdict. */
const safeActiveElement = (): unknown => {
  try { return document.activeElement; } catch { return null; }
};
const safeDocumentBody = (): unknown => {
  try { return document.body; } catch { return null; }
};
const safeFocusIsBody = (): boolean => {
  try { return document.body !== null && document.activeElement === document.body; } catch { return false; }
};
const safeClosestElement = (el: unknown, selector: string): Element | null => {
  try { return el instanceof Element ? el.closest?.(selector) ?? null : null; } catch { return null; }
};
const safeContains = (container: unknown, node: unknown): boolean => {
  try { return container instanceof Node && node instanceof Node && container.contains(node); } catch { return false; }
};
const safeMatchesElement = (el: unknown, selector: string): boolean => {
  try { return el instanceof Element ? !!el.matches?.(selector) : false; } catch { return false; }
};
/** Guarded layout number: a throwing/non-finite/non-number read
 *  (scroll/client sizes, scrollTop, rect tops) reads as the fallback
 *  instead of escaping measure()/move(). */
const safeLayoutNumber = (read: () => unknown, fallback = 0): number => {
  try {
    const value: unknown = read();
    return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
  } catch { return fallback; }
};
const safeRectTop = (el: unknown): number =>
  safeLayoutNumber(() => (el as HTMLElement | null)?.getBoundingClientRect?.()?.top, 0);
/** Guarded focus: a throwing/non-function focus() reads as not landed
 *  so callers preserve their pending/had-focus rights on failure. */
const safeFocusElement = (el: unknown): boolean => {
  try {
    if (!el || typeof (el as { focus?: unknown }).focus !== 'function') return false;
    (el as HTMLElement).focus();
    return true;
  } catch { return false; }
};

function scrollParent(node: HTMLElement | null): HTMLElement | null {
  let el: HTMLElement | null = null;
  try { el = node?.parentElement ?? null; } catch { el = null; }
  while (el) {
    // Guarded computed-style read: getComputedStyle can throw on a hostile/
    // detached ancestor — that ancestor reads as a non-scroller and the
    // walk continues instead of escaping measure()/move().
    let overflowY = '';
    try { overflowY = getComputedStyle(el).overflowY; } catch { overflowY = ''; }
    // Guarded scroll/client sizes: a throwing/non-finite read reads as
    // not-scrollable for this ancestor and the walk continues.
    let canScroll = false;
    try {
      const scrollHeight: unknown = el.scrollHeight;
      const clientHeight: unknown = el.clientHeight;
      canScroll = typeof scrollHeight === 'number' && Number.isFinite(scrollHeight)
        && typeof clientHeight === 'number' && Number.isFinite(clientHeight)
        && scrollHeight > clientHeight;
    } catch { canScroll = false; }
    // An overflow:auto/scroll ancestor that cannot actually scroll right
    // now (content fits) is not the scroller — keep walking to an ancestor
    // that is scrollable, or the window-scroll fallback.
    if ((overflowY === 'auto' || overflowY === 'scroll') && canScroll) return el;
    try { el = el.parentElement; } catch { return null; }
  }
  return null;
}

/** Whether `el` is the ROOT scroller (html/body/document scrolling
 *  element): its rect shifts WITH the scroll (top ≈ -scrollTop), unlike
 *  an inner scroller whose border box stays fixed in the viewport. */
function isRootScroller(el: HTMLElement): boolean {
  try {
    return el === document.documentElement || el === document.body || el === document.scrollingElement;
  } catch { return false; }
}

/** The node's offset within the scroller's CONTENT. For an inner scroller
 *  that's rect-delta + scrollTop; for the root scroller the rect delta
 *  already IS the document offset (both rects shifted by the same
 *  scroll), so adding scrollTop would double-count it. */
function scrollerContentOffsetTop(node: HTMLElement, scroller: HTMLElement): number {
  // Guarded rects/scrollTop: a throwing getBoundingClientRect (or a
  // non-finite rect top / scrollTop) reads as 0 for that term instead
  // of escaping measure()/move().
  const delta = safeRectTop(node) - safeRectTop(scroller);
  return isRootScroller(scroller) ? delta : delta + safeLayoutNumber(() => scroller.scrollTop, 0);
}

export interface GridCell { index: number; tabIndex: 0 | -1 }

export function VirtualGrid<T>({ items, getKey, renderItem, label, minColumn = 220, className = '' }: {
  items: readonly T[];
  getKey: (item: T) => string;
  renderItem: (item: T, cell: GridCell) => React.ReactNode;
  label: string;
  minColumn?: number;
  className?: string;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  const [viewport, setViewport] = useState({ top: 0, height: 0 });
  // Focus is tracked by the item's stable key, not its index: filtering or reordering must
  // not strand the roving tab stop on whatever now sits at the old index.
  const [focusKey, setFocusKey] = useState<string | null>(null);
  const pendingFocus = useRef<string | null>(null);
  // True while focus is (or was last) on a tile in this grid: recovery may only
  // reclaim focus that was lost from the grid, never steal it from elsewhere.
  const hadFocusInGridRef = useRef(false);
  // Keyboard-jump target offset in the no-scroller case, kept apart from viewport.top so
  // a measure() pass cannot reset it to 0 and undo the jump before the tile renders.
  const jumpTopRef = useRef<number | null>(null);
  const clearPendingFocus = () => { pendingFocus.current = null; jumpTopRef.current = null; };
  const [focusTick, setFocusTick] = useState(0);

  // The stylesheet drops the grid minimum to 190px at ≤1150px viewport
  // width; the inline column count must derive from that responsive
  // minimum (by media query / viewport, or a container narrow enough to
  // only occur there), not override it with the desktop minimum.
  // Lazy-init from matchMedia itself (not the rounded innerWidth): the
  // media query sees fractional CSS widths the first render must already
  // agree with, instead of flashing the desktop column count at ≤1150px.
  const [narrowViewport, setNarrowViewport] = useState(() => {
    try {
      return window.matchMedia?.('(max-width: 1150px)').matches
        ?? (typeof window !== 'undefined' && typeof window.innerWidth === 'number' && window.innerWidth <= 1150);
    } catch {
      return typeof window !== 'undefined' && typeof window.innerWidth === 'number' && window.innerWidth <= 1150;
    }
  });
  useEffect(() => {
    if (typeof window === 'undefined') return;
    let media: MediaQueryList | null = null;
    try { media = window.matchMedia?.('(max-width: 1150px)') ?? null; } catch { media = null; }
    // The media query alone decides when it exists: it sees fractional
    // CSS widths (1150.5px is not ≤1150px) that the rounded innerWidth
    // would misjudge. innerWidth is only the no-matchMedia fallback.
    const update = () => setNarrowViewport(media ? media.matches : window.innerWidth <= 1150);
    update();
    window.addEventListener('resize', update);
    media?.addEventListener?.('change', update);
    return () => {
      window.removeEventListener('resize', update);
      media?.removeEventListener?.('change', update);
    };
  }, []);
  // Exact breakpoint (mirrors the stylesheet): ≤1150px viewport → 190px
  // minimum; wider → the desktop minimum. No container-width fallback.
  const effectiveMinColumn = narrowViewport
    ? Math.min(minColumn, 190)
    : minColumn;
  const cols = Math.max(1, Math.floor((width + COL_GAP) / (effectiveMinColumn + COL_GAP)));
  const colWidth = width > 0 ? (width - COL_GAP * (cols - 1)) / cols : 0;
  const rowHeight = colWidth * 0.625 + INFO_HEIGHT + ROW_GAP;
  const totalRows = Math.ceil(items.length / cols);
  // A measured width with a still-zero viewport height (no scroller found yet) must not
  // strand the grid on the pre-measure cap: use a nominal first-screen height instead.
  const effectiveHeight = viewport.height > 0 ? viewport.height
    : typeof window !== 'undefined' && window.innerHeight > 0 ? window.innerHeight : 600;
  const windowed = items.length > VIRTUALIZE_ABOVE && width > 0;
  // Before the first measure a big list shows only a first screenful, not every card.
  const unmeasured = items.length > VIRTUALIZE_ABOVE && width === 0;

  const measure = useCallback(() => {
    const node = ref.current;
    if (!node) return;
    // Guarded layout reads: a throwing/non-finite clientWidth/rect/
    // scrollTop/clientHeight reads as 0 for that term instead of
    // escaping the measure pass.
    setWidth(safeLayoutNumber(() => node.clientWidth, 0));
    const scroller = scrollParent(node);
    if (!scroller) {
      // No scroller element (document/window scrolls instead): derive the in-grid top
      // from the window position — unless a keyboard jump is pending, which wins and
      // must survive this measure instead of being reset to the top.
      const windowTop = Math.floor(Math.max(0, -safeRectTop(node)) / SCROLL_STEP) * SCROLL_STEP;
      const top = jumpTopRef.current ?? windowTop;
      // Include height in the change comparison (the window height, which
      // resize can change): bailing on top alone would strand a stale
      // effective height after a resize in the no-scroller case.
      const height = typeof window !== 'undefined' ? window.innerHeight : 0;
      setViewport((v) => (v.top === top && v.height === height ? v : { top, height }));
      return;
    }
    const offset = scrollerContentOffsetTop(node, scroller);
    const top = Math.floor(Math.max(0, safeLayoutNumber(() => scroller.scrollTop, 0) - offset) / SCROLL_STEP) * SCROLL_STEP;
    const next = { top, height: safeLayoutNumber(() => scroller.clientHeight, 0) };
    setViewport((v) => (v.top === next.top && v.height === next.height ? v : next));
  }, []);

  useLayoutEffect(() => {
    measure();
    const node = ref.current;
    let frame = 0;
    // The scroll container may differ from the mount-time one (or appear later): track
    // the bound scroller and rebind whenever a scheduled pass finds a different parent,
    // and also listen to window scroll for the document-scrolling case.
    let boundScroller = scrollParent(node);
    // Guarded rAF/cancel: a throwing animation-frame implementation must
    // not escape the scroll/resize/observer handler (or the unmount
    // cleanup) that scheduled through it.
    const safeCancelFrame = (id: number) => { try { cancelAnimationFrame(id); } catch { /* guarded */ } };
    const safeRequestFrame = (cb: FrameRequestCallback): number => {
      try { return requestAnimationFrame(cb); } catch { return 0; }
    };
    const schedule = () => {
      safeCancelFrame(frame);
      frame = safeRequestFrame(() => {
        const next = scrollParent(ref.current);
        if (next !== boundScroller) {
          boundScroller?.removeEventListener('scroll', schedule);
          boundScroller = next;
          boundScroller?.addEventListener('scroll', schedule, { passive: true });
        }
        measure();
      });
    };
    boundScroller?.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('scroll', schedule, { passive: true });
    window.addEventListener('resize', schedule);
    // Guarded ctor/observe/disconnect: a throwing ResizeObserver
    // constructor or observe() must not escape the effect (losing the
    // cleanup registration), and a throwing disconnect must not escape
    // unmount cleanup.
    let observer: ResizeObserver | null = null;
    try { observer = typeof ResizeObserver !== 'undefined' && node ? new ResizeObserver(schedule) : null; } catch { observer = null; }
    if (node && observer) {
      try { observer.observe(node); } catch { try { observer.disconnect(); } catch { /* guarded */ } observer = null; }
    }
    return () => {
      safeCancelFrame(frame);
      boundScroller?.removeEventListener('scroll', schedule);
      window.removeEventListener('scroll', schedule);
      window.removeEventListener('resize', schedule);
      try { observer?.disconnect(); } catch { /* guarded */ }
    };
  }, [measure]);

  let startRow = 0;
  let endRow = totalRows;
  if (windowed) {
    startRow = Math.max(0, Math.floor(viewport.top / rowHeight) - OVERSCAN_ROWS);
    endRow = Math.min(totalRows, Math.ceil((viewport.top + effectiveHeight) / rowHeight) + OVERSCAN_ROWS);
    // A stale viewport.top left over after the list shrinks must not blank the grid.
    startRow = Math.min(startRow, Math.max(0, totalRows - 1));
    endRow = Math.max(startRow, Math.min(totalRows, endRow));
  }
  const start = startRow * cols;
  const end = Math.min(items.length, unmeasured ? FIRST_RENDER_CAP : endRow * cols);
  const visible = useMemo(() => items.slice(start, end), [items, start, end]);

  const lastIndex = Math.max(0, items.length - 1);
  const focusIndex = focusKey === null ? -1 : items.findIndex((item) => getKey(item) === focusKey);
  const current = focusIndex >= 0 ? focusIndex : Math.min(lastIndex, start);
  const tabbableIndex = current >= start && current < end ? current : start;

  const tileForKey = (key: string) => {
    const escaped = escapeCssAttributeValue(key);
    // An invalid selector (exotic key) reads as "no tile", never a throw.
    try { return ref.current?.querySelector<HTMLElement>(`[data-grid-key="${escaped}"] [data-grid-select]`) ?? null; }
    catch { return null; }
  };

  // A pending jump: the only assignments that must not also clear a no-scroller
  // jump target are the no-scroller branches, which set jumpTopRef right after.
  const setPendingFocus = (key: string) => { pendingFocus.current = key; jumpTopRef.current = null; };
  const focusIsSelectTile = () => {
    try {
      const active = safeActiveElement();
      return active instanceof HTMLElement && !!safeClosestElement(active, '[data-grid-select]') && safeContains(ref.current, active);
    } catch { return false; }
  };

  // Recovery rights end when focus settles anywhere that is not a select
  // tile: a focusin outside the grid, or on a non-select in-grid control
  // (star/Apply), clears hadFocusInGrid — otherwise a later unmount of that
  // non-select control to <body> would leave a stale had-focus that a
  // rewindow could steal back to a tile.
  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (!(target instanceof Node) || !ref.current) return;
      if (!safeContains(ref.current, target)) { hadFocusInGridRef.current = false; return; }
      if (!safeClosestElement(target, '[data-grid-select]')) hadFocusInGridRef.current = false;
    };
    document.addEventListener('focusin', onFocusIn);
    return () => document.removeEventListener('focusin', onFocusIn);
  }, []);

  // Pending-focus recovery expires on user scroll input (wheel/touch/
  // scrollbar press, or a keyboard scroll with focus lost to <body>):
  // the user has taken scrolling back, so a tile rendering later must
  // not reclaim focus to the stale jump target. Tracked like
  // WallpaperCard's had-focus away clears. A press INSIDE the grid is
  // not a scrollbar away (tile focus capture clears pending itself);
  // programmatic scroller scrolls from move() emit no wheel/touch/
  // pointer input, so a jump's own scroll never expires it. Keyboard
  // navigation on a tile (focus not on <body>) sets a fresh pending
  // target via move() instead of clearing here.
  useEffect(() => {
    const onAwayInput = (event: Event) => {
      if (!pendingFocus.current) return;
      if (event.type === 'pointerdown') {
        if (event.target instanceof Node && safeContains(ref.current, event.target)) return;
      } else if (event.type === 'keydown') {
        const key = (event as KeyboardEvent).key;
        if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
          && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
        const activeEl = safeActiveElement();
        const bodyEl = safeDocumentBody();
        if (!(bodyEl !== null && activeEl === bodyEl)) return;
      }
      clearPendingFocus();
      // Away expiry abandons the jump entirely: also drop the roving
      // focus key and the had-focus rights. Leaving them behind let the
      // stale-key effect (which only fires for a previously-visible key)
      // miss the abandonment, and a later resize re-queue the abandoned
      // jump and steal focus back to it.
      setFocusKey(null);
      hadFocusInGridRef.current = false;
      // Recompute viewport.top from the ACTUAL scroll: the jump target in
      // jumpTopRef is gone, but viewport.top still holds the jumped-to
      // row until the next measure pass re-derives it.
      measure();
    };
    document.addEventListener('wheel', onAwayInput, true);
    document.addEventListener('touchmove', onAwayInput, true);
    document.addEventListener('pointerdown', onAwayInput, true);
    document.addEventListener('keydown', onAwayInput, true);
    window.addEventListener('wheel', onAwayInput, true);
    window.addEventListener('touchmove', onAwayInput, true);
    window.addEventListener('pointerdown', onAwayInput, true);
    return () => {
      document.removeEventListener('wheel', onAwayInput, true);
      document.removeEventListener('touchmove', onAwayInput, true);
      document.removeEventListener('pointerdown', onAwayInput, true);
      document.removeEventListener('keydown', onAwayInput, true);
      window.removeEventListener('wheel', onAwayInput, true);
      window.removeEventListener('touchmove', onAwayInput, true);
      window.removeEventListener('pointerdown', onAwayInput, true);
    };
  }, []);

  // After a keyboard jump into an unrendered row, focus the tile once it exists.
  useEffect(() => {
    const wanted = pendingFocus.current;
    if (wanted === null) return;
    const target = tileForKey(wanted);
    if (target) {
      // Recheck current focus before applying: if the user has since moved
      // focus to a real control outside the select tiles (search, a star/Apply
      // button, anywhere not lost to <body>), the pending jump has expired —
      // expire it instead of stealing focus back.
      const active = safeActiveElement();
      const bodyEl = safeDocumentBody();
      const focusOnBody = bodyEl !== null && active === bodyEl;
      // Expiry abandons the jump entirely (the away-input path above does
      // the same): also drop the roving focus key, or it stays parked at
      // the never-focused target and a later rewindow can resurrect it.
      if (!focusOnBody && !focusIsSelectTile()) { clearPendingFocus(); setFocusKey(null); measure(); return; }
      // Focus lost to <body> is reclaimable only if it was lost FROM this
      // grid: a pending jump whose focus was already abandoned (blur to
      // <body> cleared hadFocus) must expire, not steal focus back.
      if (focusOnBody && !hadFocusInGridRef.current) { clearPendingFocus(); setFocusKey(null); measure(); return; }
      // Guarded restore with rights preserved on throw: only a landed
      // focus consumes the pending jump — a throwing focus() keeps it
      // queued for the next window change instead of stranding focus.
      if (safeFocusElement(target)) clearPendingFocus();
      return;
    }
    // The wanted tile was filtered out of the list: forget it instead of pending forever.
    // Measure after the clear (other expiry branches parity): jumpTopRef is
    // gone, so viewport.top must be recomputed from the actual scroll
    // instead of holding the jumped-to row.
    if (!items.some((item) => getKey(item) === wanted)) { clearPendingFocus(); measure(); }
    // tileForKey reads the live DOM; re-check whenever the rendered window changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [start, end, items, focusTick]);

  // A column-count or row-height change re-windows the grid and can unmount the
  // focused tile: queue the focused key for recovery (the effect above refocuses
  // it once it renders again) and scroll its row into the window so it can render.
  // Only reclaim focus that was in this grid and lost to <body> (or is still in
  // the grid) — a stale focusKey after the user deliberately tabbed away (resize,
  // tab return) must not steal focus back.
  const prevColsRef = useRef(cols);
  const prevRowHeightRef = useRef(rowHeight);
  const prevHeightRef = useRef(effectiveHeight);
  // A focused tile that unmounts WITHOUT a rewindow (filtered out, scrolled
  // away by pointer/wheel, star/Apply replacing content) must not leave a
  // stale focusKey behind: a later rewindow's body fallback cannot tell that
  // unmount from a rewindow unmount and would steal focus back to it. Clear
  // the key (and any pending jump to it) on non-rewindow unmounts; a
  // rewindow commit (cols/rowHeight/window-height change) keeps it for the
  // recovery effect below. Runs before that effect, which owns prev* updates.
  const prevVisibleKeysRef = useRef<ReadonlySet<string>>(new Set());
  useEffect(() => {
    const rewindowed = prevColsRef.current !== cols || prevRowHeightRef.current !== rowHeight
      || prevHeightRef.current !== effectiveHeight;
    const nowKeys = new Set(visible.map((item) => getKey(item)));
    // A focusKey whose item left the filtered set entirely is stale even if
    // it was never rendered (a pending jump target filtered before it
    // mounted): clear it on the filter change instead of letting it linger
    // as the roving tab stop or resurrect on a later rewindow.
    if (focusKey && !items.some((item) => getKey(item) === focusKey)) {
      // clearPendingFocus also drops jumpTopRef — a stale no-scroller jump
      // target must not survive the stale-key clear and rewindow the grid
      // back to the abandoned row on the next measure. Measure right after
      // the clear so viewport.top falls back to the actual scroll now
      // (jump-expiry parity with the branches above).
      if (pendingFocus.current === focusKey) { clearPendingFocus(); measure(); }
      setFocusKey(null);
    } else if (focusKey && prevVisibleKeysRef.current.has(focusKey) && !nowKeys.has(focusKey) && !rewindowed) {
      if (pendingFocus.current === focusKey) { clearPendingFocus(); measure(); }
      setFocusKey(null);
    }
    prevVisibleKeysRef.current = nowKeys;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visible, focusKey, cols, rowHeight, effectiveHeight]);
  useEffect(() => {
    const rewindowed = prevColsRef.current !== cols || prevRowHeightRef.current !== rowHeight
      || prevHeightRef.current !== effectiveHeight;
    prevColsRef.current = cols;
    prevRowHeightRef.current = rowHeight;
    prevHeightRef.current = effectiveHeight;
    if (!rewindowed || !focusKey || !hadFocusInGridRef.current) return;
    const activeEl = safeActiveElement();
    const bodyEl = safeDocumentBody();
    const focusOnBody = bodyEl !== null && activeEl === bodyEl;
    // focusKey ownership counts only while focus is on a select tile (or lost
    // to <body>): a non-select control inside the grid (star, Apply) owns
    // focus and must not be overridden by the stale roving key.
    const inGrid = focusIsSelectTile();
    if (!focusOnBody && !inGrid) return;
    setPendingFocus(focusKey);
    // If the tile is not currently rendered, move the window/scroller to its row
    // so the pending-focus effect can find it (mirrors move()'s jump path).
    if (!tileForKey(focusKey) && windowed) {
      const index = items.findIndex((item) => getKey(item) === focusKey);
      if (index >= 0) {
        const node = ref.current;
        const scroller = scrollParent(node);
        if (node && scroller) {
          const offset = scrollerContentOffsetTop(node, scroller);
          try { scroller.scrollTop = offset + Math.floor(index / cols) * rowHeight - 24; } catch { /* guarded scrollTop write */ }
        } else {
          jumpTopRef.current = Math.floor(index / cols) * rowHeight;
          setViewport((v) => ({ ...v, top: jumpTopRef.current ?? 0 }));
        }
      }
    }
    setFocusTick((t) => t + 1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cols, rowHeight, effectiveHeight, focusKey]);

  const move = (to: number) => {
    const index = Math.min(lastIndex, Math.max(0, to));
    const item = items[index];
    if (!item) return;
    const key = getKey(item);
    setFocusKey(key);
    const target = tileForKey(key);
    if (target) {
      // Guarded focus with rights preserved on throw: a landed focus
      // clears the pending jump; a throwing focus() queues this key
      // as pending instead (the pending effect retries on the next
      // window change) and scrollIntoView is likewise contained.
      if (safeFocusElement(target)) clearPendingFocus();
      else setPendingFocus(key);
      try { target.scrollIntoView?.({ block: 'nearest' }); } catch { /* guarded */ }
      return;
    }
    setPendingFocus(key);
    const node = ref.current;
    const scroller = scrollParent(node);
    if (node && scroller && windowed) {
      const offset = scrollerContentOffsetTop(node, scroller);
      try { scroller.scrollTop = offset + Math.floor(index / cols) * rowHeight - 24; } catch { /* guarded scrollTop write */ }
    } else if (windowed) {
      // No scroller to scroll: move the window itself so the target row renders. The
      // offset lives in jumpTopRef too, so measure() preserves it across passes.
      jumpTopRef.current = Math.floor(index / cols) * rowHeight;
      setViewport((v) => ({ ...v, top: jumpTopRef.current ?? 0 }));
    }
  };

  const onKeyDown = (event: React.KeyboardEvent) => {
    // Guarded closest/dataset: a throwing closest (hostile target) or
    // dataset read reads as no select/cell instead of escaping the
    // grid's keydown handler.
    const select = safeClosestElement(event.target, '[data-grid-select]');
    const cell = safeClosestElement(select, '[data-grid-index]');
    if (!select || !cell || event.altKey || event.ctrlKey || event.metaKey) return;
    const rawIndex: unknown = (() => { try { return (cell as HTMLElement).dataset?.gridIndex; } catch { return undefined; } })();
    const index = Number(rawIndex);
    const delta: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -cols, ArrowDown: cols };
    if (Object.hasOwn(delta, event.key)) { event.preventDefault(); move(index + delta[event.key]); }
    else if (event.key === 'Home') { event.preventDefault(); move(0); }
    else if (event.key === 'End') { event.preventDefault(); move(lastIndex); }
    else if (event.key === 'PageDown' || event.key === 'PageUp') {
      // Keep focus on a tile: page by whole visible rows, through the same move path
      // that scrolls an unrendered target into view and refocuses it there.
      event.preventDefault();
      const visibleRows = Math.max(1, Math.floor(effectiveHeight / Math.max(1, rowHeight)));
      move(index + (event.key === 'PageDown' ? visibleRows : -visibleRows) * cols);
    }
  };

  const style: React.CSSProperties = {};
  if (width > 0) style.gridTemplateColumns = `repeat(${cols}, minmax(0, 1fr))`;
  if (windowed) {
    style.paddingTop = startRow * rowHeight;
    style.paddingBottom = (totalRows - endRow) * rowHeight;
    style.gridAutoRows = rowHeight - ROW_GAP;
  }

  return (
    <div ref={ref} role="group" aria-label={label} className={`wallpaper-grid ${className}`} style={style}
      onKeyDown={onKeyDown}
      onFocusCapture={(event) => {
        // Guarded closest/matches/dataset: a throwing read on a hostile
        // target reads as no select/cell instead of escaping capture.
        const target: unknown = event.target;
        const cell = safeClosestElement(target, '[data-grid-index]');
        if (safeMatchesElement(target, '[data-grid-select]') && cell) {
          const rawIndex: unknown = (() => { try { return (cell as HTMLElement).dataset?.gridIndex; } catch { return undefined; } })();
          const item = items[Number(rawIndex)];
          if (item) { clearPendingFocus(); hadFocusInGridRef.current = true; setFocusKey(getKey(item)); }
        } else if (cell) {
          // Focus on a non-select control in the grid (star, Apply, …):
          // tile recovery rights end here, so its later unmount-to-<body>
          // cannot resurrect them (see the focusin listener above).
          hadFocusInGridRef.current = false;
        }
      }}
      onBlurCapture={(event) => {
        // Focus moving to a specific control outside the grid ends recovery rights.
        // Focus lost to <body> with no related target (clicking a non-focusable
        // area outside, or the window losing focus) also ends them: a later
        // rewindow must not reclaim focus the user deliberately abandoned. (A
        // tile unmounting mid-rewindow drops focus without a blur capture on
        // this subtree, so recovery there is unaffected.)
        const next = event.relatedTarget as Node | null;
        if (next) {
          if (ref.current && !safeContains(ref.current, next)) hadFocusInGridRef.current = false;
        } else if (safeFocusIsBody()) {
          hadFocusInGridRef.current = false;
          clearPendingFocus();
          // Same jump-expiry recompute: viewport.top must fall back to
          // the actual scroll now that the jump target is dropped.
          measure();
        }
      }}>
      {visible.map((item, i) => (
        <div key={getKey(item)} data-grid-index={start + i} data-grid-key={getKey(item)} style={{ display: 'contents' }}>
          {renderItem(item, { index: start + i, tabIndex: start + i === tabbableIndex ? 0 : -1 })}
        </div>
      ))}
    </div>
  );
}
