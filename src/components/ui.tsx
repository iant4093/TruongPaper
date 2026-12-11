import React, { useEffect, useRef, useState } from 'react';
import { Image as ImageIcon } from 'lucide-react';
import { toAssetUrl } from '../lib/format';

export const ViewHeader: React.FC<{ title: string; subtitle?: string; actions?: React.ReactNode }> = ({ title, subtitle, actions }) => (
  // tabIndex -1: programmatic focus target when the control holding focus unmounts
  // (e.g. the last load-error card), so focus lands on the heading, not <body>.
  <div className="view-header"><div><h2 tabIndex={-1}>{title}</h2>{subtitle && <div className="view-subtitle">{subtitle}</div>}</div>{actions && <div className="view-actions">{actions}</div>}</div>
);
export const SectionTitle: React.FC<{ children: React.ReactNode }> = ({ children }) => <h3 className="section-title">{children}</h3>;
export const Badge: React.FC<{ children: React.ReactNode; tone?: 'cyan' | 'muted' | 'warn' }> = ({ children, tone }) => (
  <span className={`badge${tone === 'warn' ? ' badge-warn' : tone === 'cyan' ? ' badge-cyan' : tone === 'muted' ? ' badge-muted' : ''}`}>{children}</span>
);

/** A missing thumbnail remains neutral; a URL that failed once on this
 *  component is remembered, so cycling A→B→A does not retry A (and flicker
 *  the placeholder) on every return. */
export const Thumb: React.FC<{
  src: string | null | undefined;
  alt: string;
  height?: number | 'auto';
  contain?: boolean;
  lazy?: boolean;
}> = ({ src, alt, height = 120, contain = false, lazy = false }) => {
  const [failedUrls, setFailedUrls] = useState<ReadonlySet<string>>(new Set());
  const url = toAssetUrl(src);
  return <div className={contain ? 'thumbnail thumbnail-contain' : 'thumbnail'} style={{ height }}>
    {url && !failedUrls.has(url)
      ? <img src={url} data-thumb-url={url} alt={alt} decoding="async" loading={lazy ? 'lazy' : 'eager'} draggable={false} onError={(event) => {
          // Guard by the URL keyed on the element at dispatch: a stale-src
          // error (the element already moved to a newer URL) must not mark
          // the CURRENT url failed.
          if (event.currentTarget.dataset.thumbUrl !== url) return;
          setFailedUrls((prev) => prev.has(url) ? prev : new Set(prev).add(url));
        }} />
      : alt
        ? <div className="thumbnail-placeholder" role="img" aria-label={alt}><ImageIcon size={22} strokeWidth={1.2} /></div>
        : <div className="thumbnail-placeholder" aria-hidden="true"><ImageIcon size={22} strokeWidth={1.2} /></div>}
  </div>;
};
export const ToggleRow: React.FC<{ label: string; description?: string; checked: boolean; disabled?: boolean; onChange: (next: boolean) => void }> = ({ label, description, checked, disabled = false, onChange }) => {
  const inputRef = useRef<HTMLInputElement>(null);
  const hadFocusRef = useRef(false);
  const wasDisabledRef = useRef(disabled);
  // Set during render when disabled, i.e. BEFORE the commit applies the
  // attribute: Blink/WebKit fire a synchronous blur (relatedTarget null) at
  // that moment, and the handler below must not treat losing focus to our own
  // disable as the user leaving — hadFocus survives until re-enable.
  const disablingRef = useRef(false);
  disablingRef.current = disabled;
  // Native `disabled` drops focus to <body> while a save is in flight; when the control
  // is re-enabled, give focus back to the toggle the user was on.
  useEffect(() => {
    const wasDisabled = wasDisabledRef.current;
    wasDisabledRef.current = disabled;
    // Only reclaim focus when it was actually lost to the disabled state (focus on
    // <body>): if the user has since moved focus elsewhere, stealing it back is wrong.
    if (wasDisabled && !disabled && hadFocusRef.current && document.activeElement === document.body) inputRef.current?.focus();
    // Focus that moved elsewhere during the disabled window (the blur above
    // is suppressed while disabling) ends recovery rights on re-enable,
    // like SegmentedControl: never reclaim it back for this toggle.
    else if (wasDisabled && !disabled && hadFocusRef.current
      && document.activeElement !== document.body && document.activeElement !== inputRef.current) {
      hadFocusRef.current = false;
    }
  }, [disabled]);
  // Pointer-away during the disabled window ends recovery rights: focus
  // lost to our own disable sits on <body>, and a click on a non-focusable
  // element elsewhere fires no focusin to clear hadFocus — without this,
  // re-enable would steal focus back from wherever the user went.
  useEffect(() => {
    const outside = (event: Event) => {
      const target = event.target;
      return !(target instanceof Node && inputRef.current?.parentElement?.contains(target));
    };
    const onPointerDown = (event: Event) => {
      if (!disablingRef.current) return;
      if (outside(event)) hadFocusRef.current = false;
    };
    // Wheel / touch-scroll / page-scroll (scrollbar drags fire scroll on
    // the scroller, which may be the document itself) during the disabled
    // window are moves away too (focus may sit on <body> through all of
    // them): any of them cancels the reclaim regardless of target — even a
    // wheel over the disabled toggle itself is the user scrolling away
    // from this control's context. Keyboard-scroll / focusin outside
    // during the disabled window cancel too.
    const onWheel = () => {
      if (!disablingRef.current) return;
      hadFocusRef.current = false;
    };
    const onKeyDown = (event: Event) => {
      if (!disablingRef.current) return;
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (outside(event)) hadFocusRef.current = false;
    };
    const onFocusIn = (event: Event) => {
      if (!disablingRef.current) return;
      if (outside(event)) hadFocusRef.current = false;
    };
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('wheel', onWheel, true);
    document.addEventListener('touchmove', onWheel, true);
    document.addEventListener('scroll', onWheel, true);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('wheel', onWheel, true);
      document.removeEventListener('touchmove', onWheel, true);
      document.removeEventListener('scroll', onWheel, true);
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  return (
    <label className="toggle-row">
      <span>{label}{description && <div className="toggle-description">{description}</div>}</span>
      <input ref={inputRef} className="toggle-switch" type="checkbox" checked={checked} disabled={disabled}
        onFocus={() => { hadFocusRef.current = true; }}
        onBlur={(e) => {
          if (disablingRef.current) return;
          if (!e.currentTarget.parentElement?.contains(e.relatedTarget as Node)) hadFocusRef.current = false;
        }}
        onChange={(e) => onChange(e.target.checked)} />
    </label>
  );
};
export function SegmentedControl<T extends string>({ value, options, onChange, disabled = false, label }: { value: T; options: ReadonlyArray<readonly [T, string]>; onChange: (next: T) => void; disabled?: boolean; label?: string }) {
  const containerRef = useRef<HTMLDivElement>(null);
  const pendingRefocusRef = useRef<string | null>(null);
  const wasDisabledRef = useRef(disabled);
  // As in ToggleRow: set during render (before the disabling commit), so the
  // synchronous relatedTarget-null blur our own disable causes does not clear
  // the pending refocus before re-enable.
  const disablingRef = useRef(false);
  disablingRef.current = disabled;
  useEffect(() => {
    const wasDisabled = wasDisabledRef.current;
    wasDisabledRef.current = disabled;
    if (!wasDisabled || disabled) return;
    const wanted = pendingRefocusRef.current;
    if (wanted === null) return;
    // Same rule as ToggleRow: only reclaim focus lost to the disabled state. Focus that
    // has moved elsewhere in the meantime stays where the user put it.
    if (document.activeElement !== document.body) { pendingRefocusRef.current = null; return; }
    const escaped = typeof CSS !== 'undefined' && CSS.escape ? CSS.escape(wanted) : wanted.replace(/["\\]/g, '\\$&');
    containerRef.current?.querySelector<HTMLElement>(`[data-segment-value="${escaped}"]`)?.focus();
    // Any reclaim attempt consumes the pending refocus (found or not): a
    // stale value must not resurrect on a later disabled cycle. A fresh
    // focus on a segment re-records it via onFocusCapture.
    pendingRefocusRef.current = null;
  }, [disabled]);
  // Pointer-away during the disabled window ends the pending refocus (see
  // ToggleRow): a click on a non-focusable element fires no focusin/blur
  // to clear it, and the body-only reclaim check alone would steal focus.
  useEffect(() => {
    const outside = (event: Event) => {
      const target = event.target;
      return !(target instanceof Node && containerRef.current?.contains(target));
    };
    const onPointerDown = (event: Event) => {
      if (!disablingRef.current) return;
      if (outside(event)) pendingRefocusRef.current = null;
    };
    // Wheel / touch-scroll / page-scroll during the disabled window cancel
    // the pending refocus too, regardless of target (see ToggleRow).
    const onWheel = () => {
      if (!disablingRef.current) return;
      pendingRefocusRef.current = null;
    };
    const onKeyDown = (event: Event) => {
      if (!disablingRef.current) return;
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (outside(event)) pendingRefocusRef.current = null;
    };
    const onFocusIn = (event: Event) => {
      if (!disablingRef.current) return;
      if (outside(event)) pendingRefocusRef.current = null;
    };
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('wheel', onWheel, true);
    document.addEventListener('touchmove', onWheel, true);
    document.addEventListener('scroll', onWheel, true);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('wheel', onWheel, true);
      document.removeEventListener('touchmove', onWheel, true);
      document.removeEventListener('scroll', onWheel, true);
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  return (
    <div ref={containerRef} className="segmented-control" role="group" aria-label={label}
      onPointerDownCapture={(e) => {
        // Mouse path: WKWebView buttons take no focus on mousedown, so the
        // focus-capture record below never fires for a mouse pick — record
        // the pressed segment here so a later disable/settle can still
        // hand focus back to it.
        const target = (e.target as HTMLElement).closest?.('[data-segment-value]') as HTMLElement | null;
        if (target) pendingRefocusRef.current = target.dataset?.segmentValue ?? null;
      }}
      onFocusCapture={(e) => {
        const target = e.target as HTMLElement;
        pendingRefocusRef.current = target.dataset?.segmentValue ?? null;
      }}
      onBlurCapture={(e) => {
        if (disablingRef.current) return;
        if (!containerRef.current?.contains(e.relatedTarget as Node)) pendingRefocusRef.current = null;
      }}>
      {options.map(([key, optionLabel]) => (
        <button key={key} type="button" className="button" data-segment-value={key}
          aria-pressed={value === key} disabled={disabled} onClick={() => { if (key !== value) onChange(key); }}>{optionLabel}</button>
      ))}
    </div>
  );
}
export const cardGrid: React.CSSProperties = { display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(min(100%, 200px), 1fr))', gap: 16 };
