import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import type { CSSProperties, KeyboardEvent } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';

type Option<T> = readonly [value: T, label: string];

export function Dropdown<T extends string | number>({
  label, value, options, onChange, placeholder = 'Select…', className = '', disabled = false,
}: {
  label: string;
  value: T;
  options: ReadonlyArray<Option<T>>;
  onChange: (value: T) => void;
  placeholder?: string;
  className?: string;
  disabled?: boolean;
}) {
  const id = useId();
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLUListElement>(null);
  const search = useRef({ prefix: '', time: 0 });
  // Last real pointer position over the menu: an item scrolling under a
  // STATIONARY cursor (keyboard navigation) fires mouseenter with unchanged
  // coordinates and must not drag the active option to wherever the cursor
  // happens to sit.
  const lastPointerRef = useRef<{ x: number; y: number } | null>(null);
  // Row the pointer last entered (by mouseenter or mousemove): mousemove
  // activation is entry-only, so within-row moves never drag the highlight.
  const lastHoveredRowRef = useRef<number | null>(null);
  const [open, setOpen] = useState(false);
  // Seed lastPointerRef with the last known pointer position instead of
  // clearing it on open: track mousemove continuously so a stationary
  // cursor (item scrolling under it on reopen/keyboard nav) is recognized.
  useEffect(() => {
    const track = (event: MouseEvent) => { lastPointerRef.current = { x: event.clientX, y: event.clientY }; };
    window.addEventListener('mousemove', track, { passive: true });
    return () => window.removeEventListener('mousemove', track);
  }, []);
  const [active, setActive] = useState(0);
  // True while the active option is being driven by keyboard: a stationary
  // cursor hovering a different row must not paint it as hovered (the CSS
  // rule keyed off this attribute suppresses that row's hover background).
  const [keyboardDriven, setKeyboardDriven] = useState(false);
  const [position, setPosition] = useState<CSSProperties>({});
  const positionRef = useRef<CSSProperties>({});
  // Whether this open episode has measured a non-zero trigger rect yet:
  // a zero-size rect only counts as "hidden" after real layout was seen
  // (a never-laid-out trigger — still attaching, or no-layout env — is not).
  const hasMeasuredRef = useRef(false);
  // Reset placement on close: a stale position surviving into the next open
  // would pass the scroll-into-view guard before fresh placement commits,
  // scrolling to the previous open's spot.
  useEffect(() => {
    if (!open) {
      positionRef.current = {}; setPosition({}); hasMeasuredRef.current = false;
      // Every close path (including forced closes from placement/reconcile
      // that never touch the type-ahead buffer) starts the next open clean.
      search.current = { prefix: '', time: 0 };
      lastHoveredRowRef.current = null;
      setKeyboardDriven(false);
    }
  }, [open]);
  const selected = options.findIndex(([key]) => key === value);

  const choose = (index: number) => {
    const option = options[index];
    if (option && option[0] !== value) onChange(option[0]);
    search.current = { prefix: '', time: 0 };
    setKeyboardDriven(false);
    setOpen(false);
    trigger.current?.focus();
  };

  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const rect = trigger.current?.getBoundingClientRect();
      if (!rect) return;
      // Trigger hidden (display/visibility none, or an inert ancestor —
      // e.g. the closed details drawer): a menu anchored to it is as
      // detached as one scrolled off-screen, so close.
      const triggerEl = trigger.current;
      if (triggerEl) {
        let hidden = false;
        try {
          if ((triggerEl as HTMLElement).inert || triggerEl.hasAttribute?.('inert')) hidden = true;
          else {
            const style = getComputedStyle(triggerEl);
            if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') hidden = true;
            else {
              let ancestor = triggerEl.parentElement;
              while (ancestor && !hidden) {
                if ((ancestor as HTMLElement).inert || ancestor.hasAttribute?.('inert')) hidden = true;
                else if (getComputedStyle(ancestor).display === 'none') hidden = true;
                ancestor = ancestor.parentElement;
              }
            }
          }
        } catch { /* computed style unavailable: keep the geometry checks below */ }
        if (hidden) { setOpen(false); return; }
      }
      // Zero-size after real layout was measured means the trigger
      // collapsed/hid without a display change: close. Before the first
      // real measurement a zero rect is just "not laid out yet".
      if (rect.width === 0 && rect.height === 0) {
        if (hasMeasuredRef.current) setOpen(false);
        return;
      }
      hasMeasuredRef.current = true;
      // Trigger fully scrolled out of the viewport: close rather than
      // leaving a detached menu floating over unrelated content. A
      // degenerate (zero-size, no-layout) rect never closes.
      if ((rect.width > 0 || rect.height > 0) && (rect.bottom <= 0 || rect.top >= window.innerHeight || rect.right <= 0 || rect.left >= window.innerWidth)) {
        setOpen(false);
        return;
      }
      // Fully scrolled out of a scroll CONTAINER (drawer, modal, pane) is as
      // detached as out of the window, even while still inside the viewport:
      // clip by the intersection of every scrollable ancestor's rect.
      let clipTop = 0;
      let clipLeft = 0;
      let clipBottom = window.innerHeight;
      let clipRight = window.innerWidth;
      let ancestor = trigger.current?.parentElement ?? null;
      while (ancestor) {
        try {
          const style = getComputedStyle(ancestor);
          if (/auto|scroll|overlay|hidden|clip/.test(style.overflowY) || /auto|scroll|overlay|hidden|clip/.test(style.overflowX)) {
            const cr = ancestor.getBoundingClientRect();
            if (cr.width > 0 || cr.height > 0) {
              clipTop = Math.max(clipTop, cr.top);
              clipLeft = Math.max(clipLeft, cr.left);
              clipBottom = Math.min(clipBottom, cr.bottom);
              clipRight = Math.min(clipRight, cr.right);
            }
          }
        } catch { /* computed style unavailable: window clip only */ }
        ancestor = ancestor.parentElement;
      }
      if ((rect.width > 0 || rect.height > 0) && (rect.bottom <= clipTop || rect.top >= clipBottom || rect.right <= clipLeft || rect.left >= clipRight)) {
        setOpen(false);
        return;
      }
      const inset = 8;
      const gap = 5;
      const below = window.innerHeight - rect.bottom - inset - gap;
      const above = rect.top - inset - gap;
      const upwards = below < Math.min(options.length * 34 + 12, 240) && above > below;
      const width = Math.min(window.innerWidth - 2 * inset, Math.max(148, rect.width));
      const nextPosition: CSSProperties = {
        left: Math.max(inset, Math.min(rect.left, window.innerWidth - width - inset)),
        width,
        maxHeight: Math.max(0, Math.min(256, upwards ? above : below)),
        ...(upwards ? { bottom: window.innerHeight - rect.top + gap } : { top: rect.bottom + gap }),
      };
      // Skip no-op placements: an identical position must not mint a new
      // state object (the scroll-into-view effect below keys off position,
      // and re-running it on every placement pass would fight scrolling).
      const prev = positionRef.current;
      if (prev.left === nextPosition.left && prev.width === nextPosition.width
        && prev.maxHeight === nextPosition.maxHeight && prev.top === nextPosition.top
        && prev.bottom === nextPosition.bottom) return;
      positionRef.current = nextPosition;
      setPosition(nextPosition);
    };
    place();
    // Scroll events can fire many times a frame; place once per frame.
    let frame = 0;
    const schedule = () => { cancelAnimationFrame(frame); frame = requestAnimationFrame(place); };
    window.addEventListener('resize', schedule);
    window.addEventListener('scroll', schedule, true);
    // Placement-change-detected frames: a frame loop still polls (layout
    // changes from transforms fire neither scroll/resize nor RO), but the
    // full place() pass — ancestor clip walk, computed styles — runs only
    // when the trigger's rect/visibility signature actually changed.
    // RO on the trigger/parent plus scroll/resize cover the common cases
    // without waiting for the next frame.
    let lastSignature = '';
    const loop = () => {
      const el = trigger.current;
      if (el) {
        const r = el.getBoundingClientRect();
        let display = '';
        let visibility = '';
        try {
          const cs = getComputedStyle(el);
          display = cs.display;
          visibility = cs.visibility;
        } catch { /* signature falls back to geometry alone */ }
        let inert = (el as HTMLElement).inert || el.hasAttribute?.('inert');
        // Scroll/clip ancestors' rects+overflows join the signature: an
        // ancestor scrolling/resizing or changing overflow clips the menu
        // even when the trigger's own rect is unchanged.
        let clipSignature = '';
        {
          let ancestor = el.parentElement;
          while (ancestor) {
            if (!inert) inert = (ancestor as HTMLElement).inert || ancestor.hasAttribute?.('inert');
            try {
              const style = getComputedStyle(ancestor);
              if (/auto|scroll|overlay|hidden|clip/.test(style.overflowY) || /auto|scroll|overlay|hidden|clip/.test(style.overflowX)) {
                const cr = ancestor.getBoundingClientRect();
                clipSignature += `|${cr.left},${cr.top},${cr.width},${cr.height},${style.overflowX},${style.overflowY}`;
              }
            } catch { /* geometry falls back to the trigger signature alone */ }
            ancestor = ancestor.parentElement;
          }
        }
        const signature = `${r.left}|${r.top}|${r.width}|${r.height}|${display}|${visibility}|${inert ? 1 : 0}${clipSignature}`;
        if (signature !== lastSignature) {
          lastSignature = signature;
          place();
        }
      }
      raf = requestAnimationFrame(loop);
    };
    let raf = requestAnimationFrame(loop);
    let resizeObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined' && trigger.current) {
      resizeObserver = new ResizeObserver(schedule);
      resizeObserver.observe(trigger.current);
      if (trigger.current.parentElement) resizeObserver.observe(trigger.current.parentElement);
      // Scroll ancestors too: their resize moves the clip rect (their own
      // scroll fires the window scroll listener, but a resize does not).
      let ancestor = trigger.current.parentElement;
      while (ancestor) {
        try {
          const style = getComputedStyle(ancestor);
          if (/auto|scroll|overlay|hidden|clip/.test(style.overflowY) || /auto|scroll|overlay|hidden|clip/.test(style.overflowX)) {
            resizeObserver.observe(ancestor);
          }
        } catch { /* skip this ancestor */ }
        ancestor = ancestor.parentElement;
      }
    }
    return () => {
      cancelAnimationFrame(frame);
      cancelAnimationFrame(raf);
      resizeObserver?.disconnect();
      window.removeEventListener('resize', schedule);
      window.removeEventListener('scroll', schedule, true);
    };
  }, [open, options.length]);

  useEffect(() => {
    if (!open) return;
    const dismiss = (event: Event) => {
      if (event.target instanceof Node && !trigger.current?.contains(event.target) &&
          !menu.current?.contains(event.target)) {
        search.current = { prefix: '', time: 0 };
        setKeyboardDriven(false);
        setOpen(false);
      }
    };
    document.addEventListener('pointerdown', dismiss);
    document.addEventListener('focusin', dismiss);
    return () => {
      document.removeEventListener('pointerdown', dismiss);
      document.removeEventListener('focusin', dismiss);
    };
  }, [open]);

  // Scroll the active option into view when the menu opens, the active index
  // changes, or the placement commits. Placement setState lands a commit
  // after the open commit, so depending on position re-runs this once the
  // menu is actually positioned (the open-commit run is guarded off by the
  // not-yet-placed check). No-op placements are deduped in place() above, so
  // scroll/resize placement passes that don't move the menu don't retrigger.
  useLayoutEffect(() => {
    if (!open) return;
    if (!position.top && !position.bottom) return; // placement not committed yet
    menu.current?.children[active]?.scrollIntoView?.({ block: 'nearest' });
  }, [active, open, position]);

  // Escape closes only the TOP layer (shared escape stack with the modals'
  // useModalFocus, the context menu and the color picker): registration
  // order at the capture node must not decide which layer answers. Opening
  // pushes this dropdown's layer after any modal already open, so it closes
  // first; a confirm opened over the dropdown pushes after it and takes the
  // key instead, leaving this dropdown alone.
  const escapeLayerRef = useRef<symbol | null>(null);
  // True from an Enter/Space-choose (or an Escape close) until that key
  // press ends (keyup): closes the hole where the repeat guards key off the
  // CURRENT open state, which the choose/close just flipped to closed — a
  // held repeat (or the keyup activation) must not reopen/re-trigger.
  const enterChooseHeldRef = useRef(false);
  const spaceChooseHeldRef = useRef(false);
  const escapeHeldRef = useRef(false);
  useEffect(() => {
    if (!open) return;
    const layer = pushEscapeLayer(trigger.current);
    escapeLayerRef.current = layer;
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      if (!isTopEscapeLayer(layer)) return;
      // Repeat swallow: a held Escape's repeats are prevented always while
      // this layer is top, so they cannot fall through to close the layer
      // UNDERNEATH once this one has closed.
      if (event.repeat) {
        event.preventDefault();
        event.stopPropagation();
        event.stopImmediatePropagation();
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      escapeHeldRef.current = true;
      search.current = { prefix: '', time: 0 };
      setKeyboardDriven(false);
      setOpen(false);
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      if (escapeLayerRef.current === layer) escapeLayerRef.current = null;
    };
  }, [open]);

  // Keep open/active reconciled with the options and disabled state. The
  // active option is tracked by VALUE identity across options changes: an
  // insert/remove/reorder before the active row must move the highlight
  // (and aria-activedescendant / Enter's choice) with the same option, not
  // leave the index pointing at whatever now sits there. The previous
  // commit's options+active are snapshotted after this reconcile runs.
  const prevOptionsRef = useRef<ReadonlyArray<Option<T>> | null>(null);
  const prevActiveRef = useRef(0);
  useEffect(() => {
    if (disabled || options.length === 0) { setOpen(false); return; }
    const prevOptions = prevOptionsRef.current;
    const prevValue = prevOptions && prevActiveRef.current < prevOptions.length
      ? prevOptions[prevActiveRef.current]?.[0]
      : undefined;
    const found = prevValue !== undefined ? options.findIndex(([key]) => key === prevValue) : -1;
    if (found >= 0) setActive(found);
    else setActive((current) => Math.min(current, options.length - 1));
  }, [options, disabled]);
  useEffect(() => {
    prevOptionsRef.current = options;
    prevActiveRef.current = active;
  }, [options, active]);
  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const { key } = event;
    const last = options.length - 1;
    // Enter/Space auto-repeat guard at the TOP, capturing open state before
    // any branch closes the menu: a repeat arriving while the menu was open
    // at keydown must not re-choose (or re-trigger the button's native
    // click activation, which would reopen it).
    const wasOpen = open;
    if (wasOpen && event.repeat && (key === 'Enter' || key === ' ')) { event.preventDefault(); return; }
    // BEFORE any open-state branch: an Enter/Space repeat of the very press
    // that just chose (menu now closed) is still that press — always
    // suppress it, so the button's native repeat/keyup activation cannot
    // reopen the menu. Space mirrors Enter via its held flag.
    if (event.repeat && key === 'Enter' && enterChooseHeldRef.current) { event.preventDefault(); return; }
    if (event.repeat && key === ' ' && spaceChooseHeldRef.current) { event.preventDefault(); return; }
    // Escape repeat swallow: repeats of the press that just closed this
    // menu are always prevented here, never falling through to the layer
    // underneath.
    if (event.repeat && key === 'Escape' && escapeHeldRef.current) { event.preventDefault(); event.stopPropagation(); return; }
    if (key === 'Escape' && open) {
      // Gated on the shared escape stack like the document handler: a newer
      // layer (modal/confirm over this dropdown) owns Escape, and this
      // trigger handler must not close the dropdown underneath it.
      if (escapeLayerRef.current && !isTopEscapeLayer(escapeLayerRef.current)) return;
      event.preventDefault();
      event.stopPropagation();
      escapeHeldRef.current = true;
      search.current = { prefix: '', time: 0 };
      setKeyboardDriven(false);
      setOpen(false);
    } else if (key === 'Tab') {
      search.current = { prefix: '', time: 0 };
      setKeyboardDriven(false);
      setOpen(false);
    } else if (key === 'ArrowDown' || key === 'ArrowUp' || key === 'Home' || key === 'End') {
      event.preventDefault();
      search.current = { prefix: '', time: 0 };
      setKeyboardDriven(true);
      const step = key === 'ArrowDown' ? 1 : -1;
      const start = selected < 0 ? (step === 1 ? 0 : last) : selected;
      setActive(key === 'Home' ? 0 : key === 'End' ? last
        : open ? Math.min(last, Math.max(0, active + step)) : start);
      setOpen(true);
    } else if (open && (key === 'Enter' || key === ' ')) {
      // Holding Enter/Space must not re-choose on auto-repeat.
      if (event.repeat) { event.preventDefault(); return; }
      event.preventDefault();
      if (key === 'Enter') enterChooseHeldRef.current = true;
      if (key === ' ') spaceChooseHeldRef.current = true;
      choose(active);
    } else if (key.length === 1 && key !== ' ' && !event.metaKey && !event.ctrlKey && !event.altKey) {
      const now = Date.now();
      const letter = key.toLocaleLowerCase();
      const previous = now - search.current.time < 650 ? search.current.prefix : '';
      const prefix = previous + letter;
      search.current = { prefix, time: now };
      // Standard type-ahead: repeating the same letter cycles through its matches
      // instead of accumulating an unmatchable prefix like "aaa".
      const repeated = prefix.length > 1 && [...prefix].every((c) => c === letter);
      const term = repeated ? letter : prefix;
      let match = -1;
      if (repeated && options.length > 0) {
        for (let step = 1; step <= options.length; step += 1) {
          const idx = (active + step) % options.length;
          if (options[idx][1].toLocaleLowerCase().startsWith(term)) { match = idx; break; }
        }
      } else {
        match = options.findIndex(([, text]) => text.toLocaleLowerCase().startsWith(term));
      }
      if (match >= 0) {
        event.preventDefault();
        setKeyboardDriven(true);
        setActive(match);
        setOpen(true);
      }
    }
  };

  return (
    <div className={`dropdown ${className}`}>
      <button
        ref={trigger}
        type="button"
        className="button dropdown-trigger"
        role="combobox"
        aria-label={label}
        aria-expanded={open}
        aria-controls={open ? id : undefined}
        aria-activedescendant={open && options[active] ? `${id}-${active}` : undefined}
        disabled={disabled || options.length === 0}
        onClick={(event) => {
          // Seed the stationary-pointer guard with the click position: an
          // item appearing under a stationary cursor on this open fires
          // mouseenter with these coordinates and must not count as hover.
          // Synthetic clicks (detail 0 / 0,0 — programmatic .click()) carry
          // no real pointer position: ignore them for the seed.
          if (event.detail !== 0 && !(event.clientX === 0 && event.clientY === 0)) {
            lastPointerRef.current = { x: event.clientX, y: event.clientY };
          }
          // A mouse open may not focus the trigger in WKWebView (buttons there
          // do not take focus on click): focus it explicitly so keyboard and
          // Escape handling have a home.
          trigger.current?.focus();
          setActive(Math.max(0, selected));
          search.current = { prefix: '', time: 0 };
          setKeyboardDriven(false);
          setOpen(!open);
        }}
        onKeyDown={onKeyDown}
        onKeyUp={(event) => {
          if (event.key === 'Enter') enterChooseHeldRef.current = false;
          else if (event.key === ' ') {
            // Keyup activation guard: the Space press that chose/closed via
            // keydown must not fire the button's native keyup click (which
            // would reopen the menu) — prevent it while held, then clear.
            if (spaceChooseHeldRef.current) { event.preventDefault(); spaceChooseHeldRef.current = false; }
          }
          else if (event.key === 'Escape') escapeHeldRef.current = false;
        }}
      >
        <span>{options[selected]?.[1] ?? placeholder}</span>
        <ChevronDown size={14} aria-hidden="true" />
      </button>
      {open && createPortal(
        <ul ref={menu} id={id} role="listbox" aria-label={label} className="dropdown-menu" style={position}
          data-keyboard-active={keyboardDriven || undefined}
          onMouseMove={(event) => {
            const pos = { x: event.clientX, y: event.clientY };
            const last = lastPointerRef.current;
            const moved = !last || last.x !== pos.x || last.y !== pos.y;
            lastPointerRef.current = pos;
            // Entering a row by real pointer movement: the row under the
            // pointer becomes active and stops being keyboard-driven — but
            // ONLY on entry (a different row than last entered). Within-row
            // moves only update the tracker: they must not drag the
            // keyboard-driven highlight to the stationary row. A stationary
            // pointer (menu scrolled under it) never counts as entering.
            const row = (event.target as HTMLElement).closest?.('[data-dropdown-index]') as HTMLElement | null;
            if (!row) return;
            const idx = Number(row.dataset.dropdownIndex);
            if (!Number.isFinite(idx)) return;
            const entered = lastHoveredRowRef.current !== idx;
            lastHoveredRowRef.current = idx;
            if (!moved || disabled || !entered) return;
            setKeyboardDriven(false); setActive(idx);
          }}>
          {options.map(([key, text], index) => (
            <li
              key={key}
              data-dropdown-index={index}
              id={`${id}-${index}`}
              role="option"
              aria-selected={key === value}
              className={index === active ? 'is-highlighted' : undefined}
              onMouseDown={(event) => event.preventDefault()}
              onMouseEnter={(event) => {
                const pos = { x: event.clientX, y: event.clientY };
                const last = lastPointerRef.current;
                lastPointerRef.current = pos;
                lastHoveredRowRef.current = index;
                // Same coordinates as the last real pointer position: this
                // item moved under the cursor (keyboard scroll), not the
                // pointer onto it — keep the keyboard's active option.
                if (last && last.x === pos.x && last.y === pos.y) return;
                if (!disabled) { setKeyboardDriven(false); setActive(index); }
              }}
              onClick={() => choose(index)}
            >
              <span>{text}</span>
              {key === value && <Check size={14} aria-hidden="true" />}
            </li>
          ))}
        </ul>,
        document.body,
      )}
    </div>
  );
}
