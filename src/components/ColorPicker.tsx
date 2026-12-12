import { useEffect, useId, useRef, useState, type ReactNode } from 'react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { rustTrim } from '../lib/format';

type Hsl = { hue: number; saturation: number; lightness: number };

export function normalizeHex(input: string): string | null {
  // Rust trim (backend parity): JS trim() strips U+FEFF but not U+0085.
  const hex = rustTrim(input).replace(/^#/, '');
  if (/^[0-9a-f]{3}$/i.test(hex)) {
    return `#${[...hex].map((digit) => digit.repeat(2)).join('').toUpperCase()}`;
  }
  return /^[0-9a-f]{6}$/i.test(hex) ? `#${hex.toUpperCase()}` : null;
}

function hexToHsl(hex: string): Hsl {
  const [red, green, blue] = [1, 3, 5].map((offset) => parseInt(hex.slice(offset, offset + 2), 16) / 255);
  const max = Math.max(red, green, blue);
  const min = Math.min(red, green, blue);
  const delta = max - min;
  const lightness = (max + min) / 2;
  if (delta === 0) return { hue: 0, saturation: 0, lightness: lightness * 100 };
  const sector = max === red ? (green - blue) / delta
    : max === green ? (blue - red) / delta + 2
      : (red - green) / delta + 4;
  return {
    hue: (sector * 60 + 360) % 360,
    saturation: delta / (1 - Math.abs(2 * lightness - 1)) * 100,
    lightness: lightness * 100,
  };
}

export function hslToHex({ hue, saturation, lightness }: Hsl): string {
  const h = ((Number.isFinite(hue) ? hue : 0) % 360 + 360) % 360;
  const s = Math.min(100, Math.max(0, Number.isFinite(saturation) ? saturation : 0)) / 100;
  const light = Math.min(100, Math.max(0, Number.isFinite(lightness) ? lightness : 0)) / 100;
  const chroma = (1 - Math.abs(2 * light - 1)) * s;
  // CSS HSL->RGB via f(n): n + h/30 rotates each channel through the hue wheel.
  const channel = (offset: number) => {
    const k = (offset + h / 30) % 12;
    const value = light - chroma * Math.max(-1, Math.min(k - 3, Math.min(9 - k, 1))) / 2;
    return Math.round(Math.min(1, Math.max(0, value)) * 255).toString(16).padStart(2, '0');
  };
  return `#${channel(0)}${channel(8)}${channel(4)}`.toUpperCase();
}

export function ColorPicker({ label, labelText, value, onChange, disabled = false }: {
  /** Visible label (may be rendered markdown); `labelText` is its plain-text
   *  form for the trigger's aria-label when `label` is not a string. */
  label: ReactNode;
  labelText?: string;
  value: string;
  onChange: (hex: string) => void;
  disabled?: boolean;
}) {
  const id = useId();
  const current = normalizeHex(value) ?? '#FFFFFF';
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState(current);
  const [hsl, setHsl] = useState(() => hexToHsl(current));
  const panel = useRef<HTMLFormElement>(null);
  const valid = normalizeHex(draft);
  const preview = valid ?? hslToHex(hsl);
  useEffect(() => {
    if (open) panel.current?.scrollIntoView?.({ block: 'nearest' });
  }, [open]);
  // Disabling closes the panel (its trigger is inert, so an open panel would be trapped).
  useEffect(() => { if (disabled) setOpen(false); }, [disabled]);
  // Resync the draft when the value changes underneath an open panel (e.g. a preset apply).
  const previousCurrent = useRef(current);
  useEffect(() => {
    if (open && previousCurrent.current !== current) {
      setDraft(current);
      setHsl(hexToHsl(current));
    }
    previousCurrent.current = current;
  }, [current, open]);
  const setChannel = (channel: keyof Hsl, value: number) => {
    const next = { ...hsl, [channel]: value };
    setHsl(next);
    setDraft(hslToHex(next));
  };
  const setHex = (value: string) => {
    setDraft(value);
    const hex = normalizeHex(value);
    if (hex) setHsl(hexToHsl(hex));
  };
  const close = () => {
    setOpen(false);
    document.getElementById(`${id}-trigger`)?.focus();
  };

  // Escape via a native document capture listener (not React synthetic, which
  // is delegated at the app root and loses to a modal's own document-capture
  // handler on the way down), layer-ordered through the shared escape stack:
  // the topmost layer (modal, dropdown, another picker) answers, whatever
  // the capture registration order is — so simultaneous pickers don't all
  // close on one Escape. Works with focus on the trigger too.
  useEffect(() => {
    if (!open) return;
    const layer = pushEscapeLayer(panel.current ?? document.getElementById(`${id}-trigger`));
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      // A picker left open inside a drawer that has since been hidden/inert
      // (the details drawer closes over it) must not consume Escape: close
      // silently and let the key reach its real owner. Hidden detection
      // walks the ancestor chain (the anchor's own style does not reflect
      // an ancestor's display:none/[hidden]/visibility collapse/
      // content-visibility — same walk useModalFocus applies), and the
      // escape layer is popped synchronously BEFORE the silent close so a
      // newer layer's handler later in this same keypress already sees
      // itself as top (effect cleanup would pop only after this dispatch).
      const anchor = panel.current ?? document.getElementById(`${id}-trigger`);
      let hiddenOrInert = !!anchor?.closest?.('[inert]');
      if (!hiddenOrInert && anchor) {
        try {
          let node: HTMLElement | null = anchor;
          let childOnPath: HTMLElement | null = null;
          let visibilityDecided = false;
          while (node && !hiddenOrInert) {
            if (childOnPath && node.tagName === 'DETAILS' && !node.hasAttribute('open')) {
              const firstSummary = [...node.children].find((child) => child.tagName === 'SUMMARY');
              if (firstSummary !== childOnPath) hiddenOrInert = true;
            }
            const style = getComputedStyle(node) as CSSStyleDeclaration & { contentVisibility?: string };
            if (style.contentVisibility === 'hidden') hiddenOrInert = true;
            else if (style.display === 'none') hiddenOrInert = true;
            else if (node.hasAttribute('hidden') && style.display === '') hiddenOrInert = true;
            else if (!visibilityDecided && style.visibility) {
              if (style.visibility === 'hidden' || style.visibility === 'collapse') hiddenOrInert = true;
              visibilityDecided = true;
            }
            childOnPath = node;
            node = node.parentElement;
          }
        } catch { /* keep the computed verdict so far */ }
      }
      if (hiddenOrInert) { popEscapeLayer(layer); setOpen(false); return; }
      if (!isTopEscapeLayer(layer)) return;
      // IME guard only after the hidden/inert and top-layer verdicts above:
      // an Escape ending (or swallowed by) an IME composition must not
      // close the picker out from under the composing user (keyCode 229 is
      // the composition keydown in engines that do not set isComposing),
      // but it also must not be preventDefault'ed — the browser needs the
      // event to run its own IME cancel. stopImmediatePropagation alone
      // keeps the key from co-layer handlers on this node without that.
      if (event.isComposing || event.keyCode === 229) {
        event.stopImmediatePropagation();
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      close();
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, id]);

  return (
    <div className="property-field">
      <span id={`${id}-label`}>{label}</span>
      <button
        type="button"
        className="property-color button"
        id={`${id}-trigger`}
        aria-label={`${labelText ?? (typeof label === 'string' ? label : '')}: ${open ? preview : current}`}
        aria-expanded={open}
        aria-controls={open ? `${id}-picker` : undefined}
        disabled={disabled}
        onClick={(event) => {
          // Mouse-open may not focus the trigger in WKWebView: focus it explicitly.
          event.currentTarget.focus();
          if (open) close();
          else {
            setHex(current);
            setOpen(true);
          }
        }}
      >
        <span className="color-picker-swatch" style={{ background: open ? preview : current }} />
        <span className="property-value">{open ? preview : current}</span>
      </button>
      {open && (
        <form
          ref={panel}
          className="color-picker"
          id={`${id}-picker`}
          aria-labelledby={`${id}-label`}
          onSubmit={(event) => {
            event.preventDefault();
            if (!valid) return;
            if (valid !== current) onChange(valid);
            close();
          }}
        >
          <label className="color-picker-channel">
            Hue
            <input type="range" min={0} max={359} disabled={disabled} value={Math.floor(hsl.hue)}
              style={{ background: 'linear-gradient(to right, red, yellow, lime, cyan, blue, magenta, red)' }}
              onChange={(event) => setChannel('hue', Number(event.target.value))} />
          </label>
          <label className="color-picker-channel">
            Saturation
            <input type="range" min={0} max={100} disabled={disabled} value={Math.round(hsl.saturation)}
              style={{ background: `linear-gradient(to right, hsl(${hsl.hue} 0% ${hsl.lightness}%), hsl(${hsl.hue} 100% ${hsl.lightness}%))` }}
              onChange={(event) => setChannel('saturation', Number(event.target.value))} />
          </label>
          <label className="color-picker-channel">
            Lightness
            <input type="range" min={0} max={100} disabled={disabled} value={Math.round(hsl.lightness)}
              style={{ background: `linear-gradient(to right, black, hsl(${hsl.hue} ${hsl.saturation}% 50%), white)` }}
              onChange={(event) => setChannel('lightness', Number(event.target.value))} />
          </label>
          <label className="color-picker-hex">
            Hex
            <input type="text" className="button" value={draft} maxLength={7} spellCheck={false} disabled={disabled}
              aria-invalid={!valid} onChange={(event) => setHex(event.target.value)} />
          </label>
          <div className="color-picker-actions">
            <button type="button" className="button" disabled={disabled} onClick={close}>Cancel</button>
            <button type="submit" className="button button-primary" disabled={!valid || disabled}>Apply</button>
          </div>
        </form>
      )}
    </div>
  );
}
