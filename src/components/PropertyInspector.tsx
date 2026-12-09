import { Dropdown } from './Dropdown';
// src/components/PropertyInspector.tsx
import React, { useEffect, useMemo, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { ColorPicker, normalizeHex } from './ColorPicker';
import { FIT_MODE_LABEL } from '../lib/format';
import { adjustmentWriteKey, propertyWriteKey, wallpaperWrites } from '../lib/writeQueue';
import type {
  FitMode,
  ProjectJsonSchema,
  UniversalAdjustments,
} from '../types/ipc';

const SCENE_FIT_OPTIONS = Object.entries(FIT_MODE_LABEL) as [FitMode, string][];

/**
 * Converts Wallpaper Engine normalized float color string ("0.15 0.45 0.85")
 * into standard 6-digit hex ("#2673d9").
 */
export function weColorToHex(weColor: string | undefined): string {
  if (!weColor) return '#ffffff';
  const trimmed = weColor.trim();
  if (trimmed.startsWith('#')) return normalizeHex(trimmed)?.toLowerCase() ?? '#ffffff';
  // Space- or comma-separated floats; anything malformed falls back to white.
  const parts = trimmed.split(/[\s,]+/).filter(Boolean).map(Number);
  if (parts.length < 3 || parts.some((n) => !Number.isFinite(n))) return '#ffffff';
  const toByte = (n: number) => {
    // Some older wallpapers store 0..255 integers instead of 0..1 floats
    const normalized = parts.some((p) => p > 1.0) ? n / 255.0 : n;
    return Math.max(0, Math.min(255, Math.round(normalized * 255)))
      .toString(16)
      .padStart(2, '0');
  };
  return `#${toByte(parts[0])}${toByte(parts[1])}${toByte(parts[2])}`;
}

/**
 * Converts "#2673d9" back to Wallpaper Engine's "0.14902 0.45098 0.85098" string.
 */
export function hexToWeColor(hex: string): string {
  const clean = hex.trim().replace(/^#/, '');
  if (!/^[0-9a-f]{6}$/i.test(clean)) return '1.00000 1.00000 1.00000';
  const r = (parseInt(clean.slice(0, 2), 16) / 255).toFixed(5);
  const g = (parseInt(clean.slice(2, 4), 16) / 255).toFixed(5);
  const b = (parseInt(clean.slice(4, 6), 16) / 255).toFixed(5);
  return `${r} ${g} ${b}`;
}

/**
 * Scene-texture (and directory) values are resolved by the backend relative to the
 * wallpaper's install folder, so an absolute pick inside that folder is stored relative.
 * Picks outside the folder are left as-is for the backend to accept or refuse.
 */
export function relativizeToInstallDir(selected: string, installDir: string | undefined): string {
  if (!installDir) return selected;
  const norm = (p: string) => p.replace(/\\/g, '/').replace(/\/+$/, '');
  const sel = norm(selected);
  const base = norm(installDir);
  if (sel.toLowerCase() === base.toLowerCase()) return '.';
  if (sel.toLowerCase().startsWith(`${base.toLowerCase()}/`)) return sel.slice(base.length + 1);
  return selected;
}

/** Wallpaper Engine bools arrive as boolean, 0/1 numbers, or 'true'/'false' strings. */
export function propertyBoolValue(value: string | number | boolean | undefined): boolean {
  return value === true || value === 1 || value === 'true' || value === '1';
}

/**
 * Safely evaluates Wallpaper Engine property visibility conditions such as:
 *   "schemecolor.value == true"
 *   "weather_mode.value == 2 && rain_intensity.value > 0.5"
 *   "!disable_particles.value"
 * without using eval() or new Function().
 */
export function evaluatePropertyCondition(
  condition: string | undefined,
  currentValues: Record<string, string | number | boolean>
): boolean {
  if (!condition || condition.trim() === '') return true;

  // Split by logical OR (||) first
  const orClauses = condition.split('||');
  return orClauses.some((orClause) => {
    // Split by logical AND (&&)
    const andClauses = orClause.split('&&');
    return andClauses.every((rawAtom) => {
      let atom = rawAtom.trim();
      // Strip outer parentheses if present
      while (atom.startsWith('(') && atom.endsWith(')')) {
        atom = atom.slice(1, -1).trim();
      }
      if (atom === 'true' || atom === '1') return true;
      if (atom === 'false' || atom === '0') return false;

      // Match comparison operators: ==, !=, >=, <=, >, <
      const match = atom.match(
        /^(!?)([a-zA-Z0-9_]+)(?:\.value)?\s*(?:(==|!=|>=|<=|>|<)\s*(.+))?$/
      );
      if (!match) return true; // Fail open so controls are never accidentally hidden

      const [, negated, propKey, op, rhsRaw] = match;
      const lhsVal = currentValues[propKey];

      if (!op) {
        const truthy = Boolean(lhsVal) && lhsVal !== 'false' && lhsVal !== 0;
        return negated === '!' ? !truthy : truthy;
      }

      const rhsClean = rhsRaw.trim().replace(/^['"]|['"]$/g, '');
      let rhsVal: string | number | boolean = rhsClean;
      if (rhsClean === 'true') rhsVal = true;
      else if (rhsClean === 'false') rhsVal = false;
      else if (!isNaN(Number(rhsClean)) && rhsClean !== '') rhsVal = Number(rhsClean);

      let result = false;
      switch (op) {
        case '==':
          result = String(lhsVal) === String(rhsVal);
          break;
        case '!=':
          result = String(lhsVal) !== String(rhsVal);
          break;
        case '>=':
          result = Number(lhsVal) >= Number(rhsVal);
          break;
        case '<=':
          result = Number(lhsVal) <= Number(rhsVal);
          break;
        case '>':
          result = Number(lhsVal) > Number(rhsVal);
          break;
        case '<':
          result = Number(lhsVal) < Number(rhsVal);
          break;
      }
      return negated === '!' ? !result : result;
    });
  });
}

/**
 * Resolves localized labels (e.g. "ui_browse_properties_scheme_color") from project.json.
 */
export function resolveLocalizedText(
  rawText: string | undefined,
  project: ProjectJsonSchema,
  locale = 'en-us'
): string {
  if (rawText === undefined || rawText === null) return '';
  if (typeof rawText !== 'string') return String(rawText).replace(/<[^>]+>/g, '').trim();
  if (!rawText) return '';
  const localization = project.general?.localization;
  const translated = localization?.[locale]?.[rawText] ?? localization?.['en-us']?.[rawText];
  const text = (translated ?? rawText).replace(/<[^>]+>/g, '').trim();
  if (!translated && /^ui_browse_properties_[a-z0-9_]+$/i.test(text)) {
    return text.replace(/^ui_browse_properties_/i, '').split('_').filter(Boolean)
      .map((word) => word.charAt(0).toUpperCase() + word.slice(1)).join(' ');
  }
  return text;
}

interface PropertyInspectorProps {
  wallpaperId: string;
  project: ProjectJsonSchema;
  /** Wallpaper folder, used to relativize scene-texture/directory picks inside it. */
  installDir?: string;
  values: Record<string, string | number | boolean>;
  adjustments: UniversalAdjustments;
  onPropertyChange: (key: string, value: string | number | boolean) => void;
  onAdjustmentChange: (next: UniversalAdjustments) => void;
  /** Called when a debounced save fails; the owner should re-sync from the backend. */
  onWriteError?: (error: unknown) => void;
}

export const PropertyInspector: React.FC<PropertyInspectorProps> = ({
  wallpaperId,
  project,
  installDir,
  values,
  adjustments,
  onPropertyChange,
  onAdjustmentChange,
  onWriteError,
}) => {
  const sortedProperties = useMemo(() => {
    const propsMap = project.general?.properties ?? {};
    return Object.entries(propsMap)
      .map(([key, prop]) => ({ key, ...prop }))
      .sort((a, b) => (a.order ?? 999) - (b.order ?? 999));
  }, [project]);

  // Conditions must see each property's default when the user has not set it yet: a property
  // whose default satisfies the condition (e.g. `enable_rain` defaults true) must show.
  const effectiveValues = useMemo(() => {
    const out: Record<string, string | number | boolean> = { ...values };
    for (const prop of sortedProperties) {
      if (out[prop.key] === undefined && prop.value !== undefined) out[prop.key] = prop.value;
    }
    return out;
  }, [sortedProperties, values]);

  const onWriteErrorRef = useRef(onWriteError);
  onWriteErrorRef.current = onWriteError;
  const adjustmentsRef = useRef(adjustments);
  adjustmentsRef.current = adjustments;

  // Send anything still waiting in the debounce window when the inspector goes away.
  useEffect(() => () => {
    wallpaperWrites.flush(`prop:${wallpaperId}:`);
    wallpaperWrites.flush(adjustmentWriteKey(wallpaperId));
  }, [wallpaperId]);

  const flushWrites = () => {
    wallpaperWrites.flush(`prop:${wallpaperId}:`);
    wallpaperWrites.flush(adjustmentWriteKey(wallpaperId));
  };
  const flushHandlers = { onPointerUp: flushWrites, onBlur: flushWrites, onKeyUp: flushWrites };

  /** Update the UI now; the backend write is debounced (immediately flushed for discrete controls). */
  const handleChange = (key: string, val: string | number | boolean, immediate = true) => {
    onPropertyChange(key, val);
    const writeKey = propertyWriteKey(wallpaperId, key);
    wallpaperWrites
      .schedule(writeKey, () => invoke('monitor_update_property', { wallpaperId, propKey: key, propValue: val }))
      .catch((error) => onWriteErrorRef.current?.(error));
    if (immediate) wallpaperWrites.flush(writeKey);
  };

  const handleAdjustmentChange = (patch: Partial<UniversalAdjustments>, immediate = false) => {
    // Build on the latest local value so rapid ticks never overwrite each other.
    const next = { ...adjustmentsRef.current, ...patch };
    adjustmentsRef.current = next;
    onAdjustmentChange(next);
    const writeKey = adjustmentWriteKey(wallpaperId);
    wallpaperWrites
      .schedule(writeKey, () => invoke('monitor_update_adjustments', { wallpaperId, adjustments: next }))
      .catch((error) => onWriteErrorRef.current?.(error));
    if (immediate) wallpaperWrites.flush(writeKey);
  };

  return (
    <div className="property-inspector">
      {project.type === 'scene' && (
        <section>
          <h4>Framing</h4>
          <Dropdown
            label="Scene fit mode"
            value={adjustments.fitMode}
            options={SCENE_FIT_OPTIONS}
            onChange={(fitMode) => handleAdjustmentChange({ fitMode }, true)}
          />
        </section>
      )}
      <section>
        <h4>Playback &amp; audio</h4>
        <label className="property-field">
          <span className="property-row">
            <span>Master Volume</span>
            <span className="property-value" aria-hidden="true">{Math.round(adjustments.volume * 100)}%</span>
          </span>
          <input
            type="range"
            className="slider"
            min={0}
            max={1}
            step={0.01}
            value={adjustments.volume}
            onChange={(e) => handleAdjustmentChange({ volume: Number(e.target.value) })}
            {...flushHandlers}
          />
        </label>
        <label className="property-field">
          <span className="property-row">
            <span>Playback Speed</span>
            <span className="property-value" aria-hidden="true">{adjustments.playbackSpeed.toFixed(2)}x</span>
          </span>
          <input
            type="range"
            className="slider"
            min={0.1}
            max={Math.max(2, adjustments.playbackSpeed)}
            step={0.05}
            value={adjustments.playbackSpeed}
            onChange={(e) => handleAdjustmentChange({ playbackSpeed: Number(e.target.value) })}
            {...flushHandlers}
          />
        </label>
      </section>

      {/* Auto-Generated project.json Properties */}
      {sortedProperties.length > 0 && <section>
        <h4>Wallpaper properties</h4>
        {sortedProperties.map((prop) => {
          const isVisible = evaluatePropertyCondition(prop.condition, effectiveValues);
          if (!isVisible) return null;

          const label = resolveLocalizedText(prop.text, project) || prop.key;
          const currentVal = values[prop.key] ?? prop.value;

          if (prop.type === 'group') {
            return (
              <div key={prop.key} className="property-group">
                {label}
              </div>
            );
          }

          if (prop.type === 'slider') {
            const num = (v: unknown, fallback: number) => { const n = Number(v); return Number.isFinite(n) ? n : fallback; };
            const min = num(prop.min, 0);
            const max = Math.max(min, num(prop.max, 100));
            const range = max - min;
            const stepRaw = Number(prop.step);
            const step = Number.isFinite(stepRaw) && stepRaw > 0 ? stepRaw : (prop.fraction && range > 0 ? range / 100 : 1);
            const rawValue = Number(currentVal);
            const sliderValue = Math.min(max, Math.max(min, Number.isFinite(rawValue) ? rawValue : num(prop.value, min)));
            return (
              <label key={prop.key} className="property-field">
                <span className="property-row">
                  <span>{label}</span>
                  <span className="property-value" aria-hidden="true">
                    {sliderValue.toFixed(prop.fraction ? 2 : 0)}
                  </span>
                </span>
                <input
                  type="range"
                  className="slider"
                  min={min}
                  max={max}
                  step={step}
                  value={sliderValue}
                  onChange={(e) => handleChange(prop.key, Number(e.target.value), false)}
                  {...flushHandlers}
                />
              </label>
            );
          }

          if (prop.type === 'bool') {
            const checked = propertyBoolValue(currentVal as string | number | boolean | undefined);
            return (
              <label key={prop.key} className="property-field property-row">
                <span>{label}</span>
                <input
                  type="checkbox"
                  checked={checked}
                  onChange={(e) => handleChange(prop.key, e.target.checked)}
                />
              </label>
            );
          }

          if (prop.type === 'color') {
            return (
              <ColorPicker
                key={prop.key}
                label={label}
                value={weColorToHex(String(currentVal))}
                onChange={(hex) => handleChange(prop.key, hexToWeColor(hex))}
              />
            );
          }

          if (prop.type === 'combo') {
            const comboOptions = (prop.options ?? []).filter((option) => option && option.value !== undefined && option.value !== null);
            return (
              <div key={prop.key} className="property-field">
                <span>{label}</span>
                <Dropdown label={label} value={String(currentVal ?? '')}
                  options={comboOptions.map((option) => [String(option.value), resolveLocalizedText(option.label, project) || String(option.value)])}
                  onChange={(value) => {
                    // Send the option's original (often numeric) value: the backend's
                    // enum encoding is numeric for combos, not the picker's string form.
                    const option = comboOptions.find((o) => String(o.value) === value);
                    handleChange(prop.key, option ? option.value : value);
                  }} />
              </div>
            );
          }

          if (prop.type === 'file' || prop.type === 'scenetexture' || prop.type === 'directory') {
            return (
              <div key={prop.key} className="property-field">
                <span>{label}</span>
                <button
                  type="button"
                  className="button"
                  aria-label={`Choose file for ${label}`}
                  onClick={async () => {
                    try {
                      const selected = await open({
                        directory: prop.type === 'directory',
                        multiple: false,
                      });
                      if (typeof selected === 'string') {
                        const value = prop.type === 'scenetexture' || prop.type === 'directory'
                          ? relativizeToInstallDir(selected, installDir)
                          : selected;
                        handleChange(prop.key, value);
                      }
                    } catch (err) {
                      onWriteErrorRef.current?.(err);
                    }
                  }}
                >
                  {currentVal ? String(currentVal).split(/[\\/]/).pop() : 'Choose File...'}
                </button>
              </div>
            );
          }

          return (
            <label key={prop.key} className="property-field">
              <span>{label}</span>
              <input
                type="text"
                className="button"
                value={String(currentVal ?? '')}
                onChange={(e) => handleChange(prop.key, e.target.value, false)}
                onBlur={flushWrites}
              />
            </label>
          );
        })}
      </section>}
    </div>
  );
};
