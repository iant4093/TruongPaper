import { useEffect, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react';
import { clamp } from './model';
type Side = 'layers' | 'inspector';
const pref = 'truongpaper.creator.layout';
const initial = { layers: 220, inspector: 280 };
export function usePanels() {
  const [sizes, set] = useState(() => {
    try {
      const saved = JSON.parse(localStorage.getItem(pref) ?? 'null');
      if (Number.isFinite(saved?.layers) && Number.isFinite(saved?.inspector))
        return saved as typeof initial;
    } catch {
      /* layout is optional */
    }
    return initial;
  });
  const [width, resize] = useState(window.innerWidth);
  useEffect(() => {
    const sync = () => resize(window.innerWidth);
    window.addEventListener('resize', sync);
    return () => window.removeEventListener('resize', sync);
  }, []);
  useEffect(() => {
    try {
      localStorage.setItem(pref, JSON.stringify(sizes));
    } catch {
      /* private storage */
    }
  }, [sizes]);
  const min = { layers: 184, inspector: 246 };
  const layers = sizes.layers
    ? clamp(
        sizes.layers,
        min.layers,
        Math.min(400, width - 370 - (sizes.inspector ? min.inspector : 0)),
      )
    : 0;
  const inspector = sizes.inspector
    ? clamp(sizes.inspector, min.inspector, Math.min(440, width - 370 - layers))
    : 0;
  const current = { layers, inspector };
  const drag = useRef<{ x: number; start: number } | null>(null);
  function handle(side: Side) {
    const sign = side === 'layers' ? 1 : -1;
    const other = side === 'layers' ? inspector : layers;
    const max = Math.min(side === 'layers' ? 400 : 440, width - 370 - other);
    const update = (size: number) =>
      set((prev) => ({ ...prev, [side]: clamp(size, min[side], max) }));
    return (
      <div
        className={'cr-resize ' + side}
        role="separator"
        aria-orientation="vertical"
        aria-label={'Resize ' + side}
        aria-valuemin={min[side]}
        aria-valuemax={max}
        aria-valuenow={current[side]}
        tabIndex={0}
        title="Drag to resize. Double-click to reset."
        onKeyDown={(e: KeyboardEvent) => {
          if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
          e.preventDefault();
          e.stopPropagation();
          update(current[side] + (e.key === 'ArrowLeft' ? -1 : 1) * sign * 10);
        }}
        onDoubleClick={() => update(initial[side])}
        onPointerDown={(e: PointerEvent) => {
          if (e.button !== 0) return;
          e.currentTarget.setPointerCapture(e.pointerId);
          drag.current = { x: e.clientX, start: current[side] };
        }}
        onPointerMove={(e: PointerEvent) => {
          if (drag.current && e.currentTarget.hasPointerCapture(e.pointerId))
            update(drag.current.start + sign * (e.clientX - drag.current.x));
        }}
        onLostPointerCapture={() => {
          drag.current = null;
        }}
      />
    );
  }
  const last = useRef(initial);
  function toggle(side: Side) {
    if (sizes[side]) last.current = { ...last.current, [side]: sizes[side] };
    set({ ...sizes, [side]: sizes[side] ? 0 : last.current[side] });
  }
  return {
    layers,
    inspector,
    toggle,
    handle,
    style: { gridTemplateColumns: layers + 'px minmax(0,1fr) ' + inspector + 'px' },
  };
}
