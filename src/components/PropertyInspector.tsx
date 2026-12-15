import { Dropdown } from './Dropdown';
// src/components/PropertyInspector.tsx
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import { open as openExternal } from '@tauri-apps/plugin-shell';
import { ColorPicker, normalizeHex } from './ColorPicker';
import { anyModalOpenInDom, useAnyModalOpen } from './WallpaperCard';
import { FIT_MODE_LABEL, rustTrim } from '../lib/format';
import { toast } from '../store/feedback';
import { adjustmentWriteKey, propertyWriteKey, wallpaperWrites } from '../lib/writeQueue';
import type {
  FitMode,
  ProjectJsonProperty,
  ProjectJsonSchema,
  UniversalAdjustments,
} from '../types/ipc';

const SCENE_FIT_OPTIONS = Object.entries(FIT_MODE_LABEL) as [FitMode, string][];

/**
 * Converts Wallpaper Engine normalized float color string ("0.15 0.45 0.85")
 * into standard 6-digit hex ("#2673d9").
 */
export function weColorToHex(weColor: string | undefined): string {
  if (typeof weColor !== 'string' || !weColor) return '#ffffff';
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
  if (typeof hex !== 'string') return '1.00000 1.00000 1.00000';
  let clean = hex.trim().replace(/^#/, '');
  // 3-digit shorthand expands each nibble ('f00' is red only, not malformed).
  if (/^[0-9a-f]{3}$/i.test(clean)) clean = [...clean].map((d) => d + d).join('');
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
  if (typeof selected !== 'string') return selected;
  if (typeof installDir !== 'string' || !installDir) return selected;
  const norm = (p: string) => p.replace(/\\/g, '/').replace(/\/+$/, '');
  const sel = norm(selected);
  const base = norm(installDir);
  if (sel.toLowerCase() === base.toLowerCase()) return '.';
  if (sel.toLowerCase().startsWith(`${base.toLowerCase()}/`)) return sel.slice(base.length + 1);
  return selected;
}

/** Wallpaper Engine bools arrive as boolean, 0/1 numbers, or 'true'/'false' strings
 *  in any case/whitespace ('True', ' FALSE '). */
export function propertyBoolValue(value: string | number | boolean | undefined): boolean {
  // Same encodings as the condition evaluator's asBool (below): numeric
  // spellings count too, so '1.0' / ' 1.00 ' are on, '0.0' is off.
  return asBool(value) ?? false;
}

/** Guarded numeric conversion (round-50): `Number()` THROWS on Symbols
 *  (and on objects with throwing valueOf/Symbol.toPrimitive) — slider
 *  min/max/step/precision/display and sort-order conversions of a
 *  foreign-seeded value must degrade to the caller's fallback instead
 *  of throwing out of render. Non-finite results also read fallback. */
const safeNumber = (value: unknown, fallback: number): number => {
  // Explicit null reads the CALLER's fallback, not 0 (round-56):
  // Number(null) === 0 would pose a null min/max/order/step as a real
  // zero conversion instead of the absent-value ruling the caller asked
  // for (e.g. a null max must read the 100 fallback, not clamp to min).
  if (value === null) return fallback;
  try {
    const n = Number(value);
    return Number.isFinite(n) ? n : fallback;
  } catch { return fallback; }
};

/** Guarded String() (round-51): `String(value)` THROWS on Symbols-adjacent
 *  hostile values (throwing toString/Symbol.toPrimitive) — combo/file
 *  display conversions of a foreign-seeded current value must degrade to
 *  '' instead of throwing out of render. Nullish reads '' (the callers'
 *  `value ?? ''` parity). */
const safeString = (value: unknown): string => {
  if (value === null || value === undefined) return '';
  try { return String(value); } catch { return ''; }
};

/** Per-field guarded read for plain prop snapshots / foreign records:
 *  one throwing getter reads as absent instead of escaping its caller. */
const safeFieldRead = (obj: unknown, key: string): unknown => {
  try { return (obj as Record<string, unknown> | null | undefined)?.[key]; } catch { return undefined; }
};

/** Color-value validity (shared by the sanitation below): a non-empty
 *  trimmed string that is either a valid hex color or carries at
 *  least three finite numeric components (WE `r g b` floats). */
const isValidColorValue = (v: unknown): boolean => {
  if (typeof v !== 'string') return false;
  try {
    const t = v.trim();
    if (t === '') return false;
    if (t.startsWith('#')) return normalizeHex(t) !== null;
    const parts = t.split(/[\s,]+/).filter(Boolean).map(Number);
    return parts.length >= 3 && parts.every((n) => Number.isFinite(n));
  } catch { return false; }
};

/** Shared stored-value sanitation (round-50): ONE normalization used by
 *  BOTH `effectiveValues` (what visibility conditions judge) and the
 *  controls (what the user sees), so display and conditions can never
 *  disagree about a stored/default value:
 *  - slider: Number('') === 0 clamped into [min, max]; a finite value
 *    clamped into [min, max] (the control's clamped thumb); anything
 *    else (null/undefined/non-numeric/Symbol) the definition value
 *    clamped, or min when the definition is non-numeric too.
 *  - bool: propertyBoolValue's WE-encoding parse (junk reads false).
 *  - color: a valid color string verbatim, else the white picker
 *    fallback in WE format ('1 1 1').
 *  - textinput: scalar stringified (the textbox displays
 *    String(value)); null/object/Symbol reads empty.
 *  - combo/file/usershortcut (round-54 defaults parity): a valid
 *    stored value verbatim (combo: the matching option's typed
 *    value, typed-match first then string-match like the picker;
 *    file: string/scalar-stringified; shortcut: non-empty string),
 *    anything else falls back to the definition default under the
 *    same validity rule, then to '' — the implicit empty the
 *    controls display. Previously these types returned undefined,
 *    so conditions judged the raw stored/default value while the
 *    controls displayed their normalized form.
 *  Other types return `undefined` ("no sanitation": keep the value). */
type SanitizePropShape = { type?: unknown; min?: unknown; max?: unknown; value?: unknown; options?: unknown };
/** The picker's combo snapshot ruling (round-56): `undefined` = caller
 *  supplied none (legacy guarded re-read of prop.options); `null` = the
 *  snapshot read a non-array/unreadable options list ("no ruling"); an
 *  array is the snapshot's backend-legal option values. */
type ComboOptionValuesSnapshot = Array<string | number | boolean> | null;
const sanitizeStoredValue = (prop: SanitizePropShape, value: unknown, comboOptionValues?: ComboOptionValuesSnapshot): string | number | boolean | undefined => {
  const type: unknown = safeFieldRead(prop, 'type');
  if (type === 'slider') {
    const min = safeNumber(safeFieldRead(prop, 'min'), 0);
    const max = Math.max(min, safeNumber(safeFieldRead(prop, 'max'), 100));
    if (value === '') return Math.min(max, Math.max(min, 0));
    if (value !== null && value !== undefined) {
      const n = safeNumber(value, NaN);
      if (Number.isFinite(n)) return Math.min(max, Math.max(min, n));
    }
    const def = safeNumber(safeFieldRead(prop, 'value'), NaN);
    return Math.min(max, Math.max(min, Number.isFinite(def) ? def : min));
  }
  if (type === 'bool') {
    return propertyBoolValue(value as string | number | boolean | undefined);
  }
  if (type === 'color') {
    return isValidColorValue(value) ? (value as string) : '1 1 1';
  }
  if (type === 'textinput') {
    return typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean' ? String(value) : '';
  }
  if (type === 'combo') {
    const scalarOf = (v: unknown): string | number | boolean | undefined =>
      typeof v === 'string' || typeof v === 'boolean' || (typeof v === 'number' && Number.isFinite(v)) ? v : undefined;
    // Option values: the caller may supply the picker's ONE snapshot
    // (round-56 — conditions sanitize from the same single read the
    // picker rendered, with label-throwing/function-valued options
    // already dropped there). No snapshot supplied keeps the legacy
    // guarded per-option read below: an unreadable options list reads
    // as "no options ruling" (null) and a scalar then passes verbatim.
    let optionValues: Array<string | number | boolean> | null =
      comboOptionValues === undefined ? null : comboOptionValues === null ? null : [...comboOptionValues];
    const rawOptions: unknown = comboOptionValues === undefined ? safeFieldRead(prop, 'options') : undefined;
    // Guarded Array.isArray (round-55): it THROWS on a revoked proxy,
    // which must read as "no options ruling" (null) here instead of
    // escaping sanitizeStoredValue into render/visibility checks.
    let rawOptionsIsArray = false;
    try { rawOptionsIsArray = comboOptionValues === undefined && Array.isArray(rawOptions); } catch { rawOptionsIsArray = false; }
    if (rawOptionsIsArray) {
      optionValues = [];
      const optionsList = rawOptions as unknown[];
      let optLength = 0;
      try { optLength = optionsList.length; } catch { optLength = 0; }
      // Infinity length caps at 10000 (round-55): a hostile length
      // getter reading +Infinity is a LARGE list verdict (capped),
      // not an empty one — the old finite-only leg read it as zero
      // options and let every scalar pass verbatim.
      const optCount = optLength === Infinity ? 10000
        : typeof optLength === 'number' && Number.isFinite(optLength)
          ? Math.min(10000, Math.max(0, Math.floor(optLength))) : 0;
      for (let optIndex = 0; optIndex < optCount; optIndex += 1) {
        let opt: unknown;
        try { opt = optionsList[optIndex]; } catch { continue; }
        let optValue: unknown;
        try { optValue = (opt as { value?: unknown } | null)?.value; } catch { continue; }
        const scalar = scalarOf(optValue);
        if (scalar === undefined) continue;
        // Backend-legal scalars only (round-55, picker parity): string
        // options past the 4096-code-point cap and numbers past
        // f32::MAX are DROPPED from the ruling — a stored value matching
        // only a dropped option must not sanitize as a
        // picker/backend-legal option.
        if (typeof scalar === 'string') {
          let codePoints = 0;
          let overCap = false;
          for (let i = 0; i < scalar.length;) {
            i += (scalar.codePointAt(i) ?? 0) > 0xffff ? 2 : 1;
            codePoints += 1;
            if (codePoints > 4096) { overCap = true; break; }
          }
          if (overCap) continue;
        } else if (typeof scalar === 'number' && Math.abs(scalar) > 3.4028234663852886e38) {
          // f32::MAX band (round-56): the old fround-finiteness leg kept
          // magnitudes in (f32::MAX, f32-overflow-threshold] — they round
          // to a finite f32 but exceed f32::MAX as doubles, so the picker
          // (abs <= f32::MAX) drops them while sanitize ruled them valid.
          continue;
        }
        optionValues.push(scalar);
      }
    }
    const matchOption = (v: unknown): string | number | boolean | undefined => {
      const scalar = scalarOf(v);
      if (scalar === undefined) return undefined;
      if (optionValues === null) return scalar;
      const typed = optionValues.find((o) => typeof o === typeof scalar && o === scalar);
      if (typed !== undefined) return typed;
      return optionValues.find((o) => safeString(o) === safeString(scalar));
    };
    return matchOption(value) ?? matchOption(safeFieldRead(prop, 'value')) ?? '';
  }
  if (type === 'file' || type === 'scenetexture' || type === 'directory') {
    if (typeof value === 'string') return value;
    if (typeof value === 'number' || typeof value === 'boolean') return String(value);
    const def: unknown = safeFieldRead(prop, 'value');
    if (typeof def === 'string') return def;
    if (typeof def === 'number' || typeof def === 'boolean') return String(def);
    return '';
  }
  if (type === 'usershortcut') {
    if (typeof value === 'string' && value !== '') return value;
    const def: unknown = safeFieldRead(prop, 'value');
    return typeof def === 'string' && def !== '' ? def : '';
  }
  return undefined;
};

/** ONE combo-options snapshot per memo generation (round-56), shared by
 *  the picker render and the conditions sanitize: value AND label are
 *  each read ONCE into a plain copy — a throwing getter drops only that
 *  option, a function/non-object option drops, and a label-throwing
 *  option drops CONSISTENTLY (the old conditions re-read ruled such an
 *  option valid while the picker dropped it). Only backend-legal scalar
 *  values survive: strings past the 4096-code-point cap and numbers
 *  non-finite or past f32::MAX are dropped. Index-looped over a guarded
 *  snapshot (revoked-proxy arrays, hostile lengths) like the picker
 *  always was. A non-array/unreadable options list reads `isArray:
 *  false` ("no ruling") so a stored scalar keeps the verbatim semantics.
 *  A per-read-varying getter can no longer pair one read's option set
 *  (conditions) with another read's (picker) in the same render. */
type ComboOptionSnapshot = { isArray: boolean; options: Array<{ value: string | number | boolean; label: unknown }> };
const snapshotComboOptions = (prop: SanitizePropShape): ComboOptionSnapshot => {
  const rawOptions: unknown = safeFieldRead(prop, 'options');
  let isArray = false;
  try { isArray = Array.isArray(rawOptions); } catch { isArray = false; }
  if (!isArray) return { isArray: false, options: [] };
  const list = rawOptions as unknown[];
  let length = 0;
  try {
    const rawLength: unknown = list.length;
    length = typeof rawLength === 'number' && !Number.isNaN(rawLength)
      ? Math.min(10000, Math.max(0, Math.floor(rawLength)))
      : 0;
  } catch { length = 0; }
  const options: ComboOptionSnapshot['options'] = [];
  for (let index = 0; index < length; index += 1) {
    try {
      const option: unknown = list[index];
      if (!option || typeof option !== 'object') continue;
      const value: unknown = (option as { value?: unknown }).value;
      let valueOk = false;
      if (typeof value === 'string') {
        let chars = 0;
        valueOk = true;
        for (let i = 0; i < value.length;) {
          i += (value.codePointAt(i) ?? 0) > 0xffff ? 2 : 1;
          chars += 1;
          if (chars > 4096) { valueOk = false; break; }
        }
      } else if (typeof value === 'boolean') valueOk = true;
      else if (typeof value === 'number') valueOk = Number.isFinite(value) && Math.abs(value) <= 3.4028234663852886e38;
      if (!valueOk) continue;
      let label: unknown;
      try { label = (option as { label?: unknown }).label; } catch { continue; }
      options.push({ value: value as string | number | boolean, label });
    } catch { /* drop only this option */ }
  }
  return { isArray: true, options };
};

/** Validated scene fit mode: only the four known spellings pass;
 *  anything else (foreign/invalid/missing) reads the 'fill' default. */
const safeFitModeValue = (value: unknown): FitMode =>
  value === 'fill' || value === 'fit_blur' || value === 'fit_black' || value === 'stretch' ? value : 'fill';

const ADJUSTMENT_DEFAULTS: UniversalAdjustments = {
  volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill',
  zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
};

/** Guarded PLAIN copy of an adjustments record (round-50): every known
 *  field is read in its own guarded leg (finite-number else default,
 *  boolean else false, fitMode validated else 'fill', with per-field
 *  safe reads for volume/playbackSpeed/fitMode) — a null/non-object
 *  record, a throwing getter, or a hostile extra field can neither
 *  throw nor ride a spread into the next adjustment write. */
const plainAdjustmentsCopy = (raw: unknown): UniversalAdjustments => {
  const out: UniversalAdjustments = { ...ADJUSTMENT_DEFAULTS };
  if (!raw || typeof raw !== 'object') return out;
  const numField = (key: string, fallback: number): number => {
    try {
      const v: unknown = (raw as Record<string, unknown>)[key];
      return typeof v === 'number' && Number.isFinite(v) ? v : fallback;
    } catch { return fallback; }
  };
  out.volume = numField('volume', 1);
  out.audioSensitivity = numField('audioSensitivity', 1);
  out.playbackSpeed = numField('playbackSpeed', 1);
  out.zoom = numField('zoom', 1);
  out.offsetX = numField('offsetX', 0);
  out.offsetY = numField('offsetY', 0);
  out.brightness = numField('brightness', 0);
  out.contrast = numField('contrast', 1);
  out.saturation = numField('saturation', 1);
  out.hueShift = numField('hueShift', 0);
  try {
    const m: unknown = (raw as { muted?: unknown }).muted;
    out.muted = typeof m === 'boolean' ? m : false;
  } catch { out.muted = false; }
  try { out.fitMode = safeFitModeValue((raw as { fitMode?: unknown }).fitMode); } catch { out.fitMode = 'fill'; }
  return out;
};

/**
 * Safely evaluates Wallpaper Engine property visibility conditions such as:
 *   "schemecolor.value == true"
 *   "weather_mode.value == 2 && rain_intensity.value > 0.5"
 *   "!disable_particles.value"
 * without using eval() or new Function().
 */
/** Evaluated values also include `string[]` from a `.split(..)` text call,
 *  so a following `.length` counts split parts rather than re-stringifying. */
type ConditionValue = string | number | boolean | string[] | undefined;

/** Parse-failure sentinel for the condition evaluator. Distinct from every
 *  real value — in particular from `null` (a null-valued prop at runtime) and
 *  from `undefined` (a missing prop): conflating failure with null made a
 *  null-valued property fail the whole condition open instead of evaluating
 *  with that property as a plain (falsy) value. */
const PARSE_FAILURE: unique symbol = Symbol('property-condition-parse-failure');

/** Per-evaluation memo for `asBool` string operands (installed by
 *  `evaluatePropertyCondition` for the duration of one parse): a 1MB
 *  numeric string rescanned (trim/toLowerCase/Number) at every use in a
 *  400-term chain cost ~471ms — memoizing by the operand string itself
 *  collapses that to one scan per distinct operand within the evaluation.
 *  Null outside an evaluation (plain single calls compute directly). */
let asBoolStringCache: Map<string, boolean | null> | null = null;

/** Per-evaluation memo for `conditionNumber` (installed alongside the
 *  asBool cache by `evaluatePropertyCondition`): the old body ran
 *  `Number(value)` up to twice PER CALL (the -0 probe plus the fallback),
 *  bypassing the asBool memo, and the `+` path called it twice per operand
 *  (NaN probe in `applyArithCharged`, then again in `applyArithmetic`) — a
 *  1MB numeric string in a long arithmetic chain rescanned per operator.
 *  Keyed by operand identity (string value / array reference) for the
 *  duration of one evaluation; null outside an evaluation. */
let conditionNumberStringCache: Map<string, number> | null = null;
let conditionNumberArrayCache: WeakMap<object, number> | null = null;

/** Per-evaluation charging for the remaining SCALAR string scans, installed
 *  alongside the asBool cache by `evaluatePropertyCondition`:
 *  conditionTruthy's trim, conditionEquals' String() compare and
 *  conditionRelational's lexicographic compare each scan their string
 *  operands in full, and none of that work was charged — a chain over
 *  distinct megabyte operands rescanned unbounded under MAX_STEPS (the
 *  array paths already charge their join length at the parse sites).
 *  The charger is the evaluator's length-scaled chargeScan; charging is
 *  PER DISTINCT OPERAND per evaluation (the shared seen-set below), so
 *  repeats of one operand — whose asBool/conditionNumber scans the memos
 *  above already collapse — are charged once, exactly like the memoized
 *  scans they price. A rejected charge latches
 *  `conditionScanBudgetExceeded`; the parse sites check it (and the
 *  relational path returns null) to fail open via PARSE_FAILURE. */
let conditionTruthyStringCache: Map<string, boolean> | null = null;
let conditionScanCharger: ((inputLength: number) => boolean) | null = null;
let conditionChargedStringOperands: Set<string> | null = null;
let conditionScanBudgetExceeded = false;
const chargeDistinctConditionString = (value: string): boolean => {
  const charger = conditionScanCharger;
  if (!charger) return true;
  const seen = conditionChargedStringOperands;
  if (seen) {
    if (seen.has(value)) return !conditionScanBudgetExceeded;
    seen.add(value);
  }
  if (charger(value.length)) return true;
  conditionScanBudgetExceeded = true;
  return false;
};

/** Charge ONE actual string scan (trim/Number/String) length-scaled, on
 *  EVERY execution — unlike chargeDistinctConditionString, repeats are NOT
 *  free: when a string cache is full (or thrashing), a repeated megabyte
 *  operand really is rescanned, up to ~4x per arithmetic addition, and
 *  uncharged rescans froze render. A rejected charge latches the budget
 *  flag (parse sites fail open) and callers skip the scan itself. */
const chargeStringScan = (value: string): boolean => {
  const charger = conditionScanCharger;
  if (!charger) return true;
  if (conditionScanBudgetExceeded) return false;
  if (charger(value.length)) return true;
  conditionScanBudgetExceeded = true;
  return false;
};

/** Bounded-ring set for the per-evaluation string caches: past the cap the
 *  oldest entry (insertion order) is evicted for the new one, so a hot
 *  operand stays memoized instead of every repeat rescanning once the
 *  cache fills. Charging (chargeStringScan) still bounds the thrash case
 *  where distinct operands cycle past the cap. */
const STRING_CACHE_MAX = 1024;
function setBoundedStringCache<V>(cache: Map<string, V>, key: string, value: V): void {
  if (!cache.has(key) && cache.size >= STRING_CACHE_MAX) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  cache.set(key, value);
}

/** Bool encodings Wallpaper Engine mixes freely: true, 1, '1', 'true' (and their falses),
 *  with strings compared trimmed and case-folded (' True ', 'FALSE'). */
function asBool(value: ConditionValue): boolean | null {
  if (typeof value === 'string') {
    const cache = asBoolStringCache;
    if (cache) {
      const hit = cache.get(value);
      if (hit !== undefined || cache.has(value)) return hit ?? null;
    }
    // Cache miss = a real trim/Number scan of this operand: charge it
    // length-scaled on every miss (even cache-full repeats), so rescans
    // exhaust the step budget and fail open instead of running uncharged.
    if (!chargeStringScan(value)) return null;
    let result: boolean | null;
    const trimmed = value.trim();
    if (trimmed === '') {
      result = false;
    } else if (trimmed.length <= 5) {
      // Only short strings can be the word spellings ('true'/'false');
      // case-fold just those instead of lowercasing a megabyte operand.
      const normalized = trimmed.toLowerCase();
      if (normalized === 'true' || normalized === '1') result = true;
      else if (normalized === 'false' || normalized === '0') result = false;
      else {
        // Numeric spellings of 0/1 ('0.0', '1.00', …) take the numeric
        // path: '0.0' is a false, not a non-empty truthy string. Other
        // numbers ('2') are NOT bool encodings and stay null here.
        const numeric = Number(normalized);
        result = numeric === 0 ? false : numeric === 1 ? true : null;
      }
    } else {
      // Long strings can only be bool encodings via the numeric path
      // ('1.000…', '0e0…'): Number() is case-insensitive for the 0/1
      // spellings that matter, so skip the toLowerCase copy entirely.
      const numeric = Number(trimmed);
      result = numeric === 0 ? false : numeric === 1 ? true : null;
    }
    if (cache) setBoundedStringCache(cache, value, result);
    return result;
  }
  if (value === true || value === 1) return true;
  if (value === false || value === 0) return false;
  return null;
}

function conditionTruthy(value: ConditionValue): boolean {
  if (typeof value === 'string') {
    // Memoized per distinct operand (like asBool above): the trim scan
    // runs once per distinct string per evaluation, and that one scan is
    // charged once (chargeDistinctConditionString). Outside an evaluation
    // both caches/charger are null and this computes directly, as before.
    const cache = conditionTruthyStringCache;
    if (cache) {
      const hit = cache.get(value);
      if (hit !== undefined) return hit;
    }
    if (!chargeDistinctConditionString(value)) return false;
    const bool = asBool(value);
    if (conditionScanBudgetExceeded) return false;
    let result: boolean;
    if (bool !== null) {
      result = bool;
    } else {
      // The trim below is its own full scan on every cache miss (a repeat
      // operand past a full cache rescans it): charge it per execution.
      if (!chargeStringScan(value)) return false;
      result = value.trim() !== '';
    }
    if (cache) setBoundedStringCache(cache, value, result);
    return result;
  }
  const bool = asBool(value);
  if (bool !== null) return bool;
  // JS truthiness for numbers: ±Infinity is nonzero (truthy); only 0/-0 and NaN
  // are falsy. (Number.isFinite would wrongly make Infinity falsy.)
  if (typeof value === 'number') return value !== 0 && !Number.isNaN(value);
  if (Array.isArray(value)) return true;
  return false;
}

/** Equality with bool-encoding normalization: 1, '1' and true are the same value here. */
function conditionEquals(a: ConditionValue, b: ConditionValue): boolean {
  // Missing (undefined) only equals missing, and null only equals null: the
  // String() fallbacks below would otherwise make missing == 'undefined' (and
  // a null prop == the literal 'null').
  if (a === undefined || b === undefined) return a === undefined && b === undefined;
  if ((a as unknown) === null || (b as unknown) === null) return (a as unknown) === null && (b as unknown) === null;
  // Length-scaled scan charge per distinct scalar string operand (array
  // operands are charged their join length at the parse sites): the
  // String()/asBool scans below read these operands in full. A rejected
  // charge fails the parse open at the equality site (flag checked there).
  if (typeof a === 'string' && !chargeDistinctConditionString(a)) return false;
  if (typeof b === 'string' && !chargeDistinctConditionString(b)) return false;
  // Array (ToPrimitive) equality: array==array is REFERENCE equality in JS
  // (distinct split results are never equal — String() comparison here
  // wrongly equated them by their joined text); array vs a scalar goes
  // through join(',') first, and array==bool/number is the NUMERIC
  // conversion of that joined string ([1]==true, [0]==false, [1,2]==true → false).
  if (Array.isArray(a) && Array.isArray(b)) return a === b;
  if (Array.isArray(a) || Array.isArray(b)) {
    const arr = (Array.isArray(a) ? a : b) as string[];
    const other = Array.isArray(a) ? b : a;
    const prim = arr.join(',');
    // Bool operands compare through the same bool-encoding normalization as
    // the RELATIONAL path (which joins first, then asBool-normalizes both
    // sides): a split ['true'] is >= true and > false there, so == true
    // here too — Number('true') === 1 made equality say false while the
    // relational operators said true. Same for a 0/1 number operand.
    const primBool = asBool(prim);
    if (typeof other === 'boolean' && primBool !== null) return primBool === other;
    if (typeof other === 'number' && primBool !== null) return (primBool ? 1 : 0) === other;
    if (typeof other === 'boolean') return conditionNumber(prim) === (other ? 1 : 0);
    if (typeof other === 'number') return conditionNumber(prim) === other;
    // Same bool normalization as the scalar path: a split result joined to
    // 'true'/'1' is bool-encoded, so compare through asBool on BOTH sides
    // (['true'] == '1' is true, like scalar true == 1) instead of falling
    // through to a raw string compare that said false while the relational
    // operators (which normalize) said true.
    const otherBool = asBool(other);
    if (primBool !== null && otherBool !== null) return primBool === otherBool;
    return prim === String(other);
  }
  const ab = asBool(a);
  const bb = asBool(b);
  if (conditionScanBudgetExceeded) return false;
  if (ab !== null && bb !== null) return ab === bb;
  if (ab !== null || bb !== null) {
    // Only one side is bool-encoded: fall back to plain/numeric equality (true vs 2 is false).
    if (typeof a === 'number' || typeof b === 'number') return conditionNumber(a) === conditionNumber(b);
    return String(a) === String(b);
  }
  if (typeof a === 'number' || typeof b === 'number') {
    // Through the per-evaluation numeric memo (both operands are
    // non-bool-encoded here, so conditionNumber is exactly Number()).
    const na = conditionNumber(a); const nb = conditionNumber(b);
    // NaN compares false to everything (the != negation in the parser then
    // yields true): never fall through to String() equality, where
    // String(NaN) === String(NaN) would make NaN == NaN.
    if (Number.isNaN(na) || Number.isNaN(nb)) return false;
    return na === nb;
  }
  return String(a) === String(b);
}

/** Relational comparison: two string operands compare lexicographically
 *  (not numerically, which would make '10' > '2' false-by-accident via NaN);
 *  everything else compares numerically with bool encodings normalized. */
function conditionRelational(op: string, lhs: ConditionValue, rhs: ConditionValue): boolean | null {
  // Length-scaled scan charge per distinct scalar string operand (array
  // operands are charged their join length at the parse site): the
  // lexicographic/asBool scans below read these operands in full. A
  // rejected charge returns null, which the parse site already maps to
  // PARSE_FAILURE (fail open).
  if (typeof lhs === 'string' && !chargeDistinctConditionString(lhs)) return null;
  if (typeof rhs === 'string' && !chargeDistinctConditionString(rhs)) return null;
  // ToPrimitive first: an array operand compares as its join(',') string
  // (array vs string is then lexicographic; array vs number numeric on
  // Number(join)) — Number(array) on the raw array skipped the string path.
  if (Array.isArray(lhs)) lhs = lhs.join(',');
  if (Array.isArray(rhs)) rhs = rhs.join(',');
  // Bool encodings normalize on BOTH sides first (so 'True' > 'false', '1' >=
  // 'true', ' 0.0 ' < '1' compare as bools), instead of falling into the raw
  // lexicographic string path below.
  const lhsBool = asBool(lhs);
  const rhsBool = asBool(rhs);
  if (conditionScanBudgetExceeded) return null;
  if (lhsBool !== null && rhsBool !== null) {
    const a = lhsBool ? 1 : 0;
    const b = rhsBool ? 1 : 0;
    switch (op) {
      case '>=': return a >= b;
      case '<=': return a <= b;
      case '>': return a > b;
      case '<': return a < b;
      default: return null;
    }
  }
  if (typeof lhs === 'string' && typeof rhs === 'string') {
    switch (op) {
      case '>=': return lhs >= rhs;
      case '<=': return lhs <= rhs;
      case '>': return lhs > rhs;
      case '<': return lhs < rhs;
      default: return null;
    }
  }
  const a = conditionNumber(lhs);
  const b = conditionNumber(rhs);
  switch (op) {
    case '>=': return a >= b;
    case '<=': return a <= b;
    case '>': return a > b;
    case '<': return a < b;
    default: return null;
  }
}

function conditionNumber(value: ConditionValue): number {
  // Numbers are identity (preserves -0, whose asBool collapse to +0 would
  // flip later divisions/unary signs: 1/-0 is -Infinity); bools are 1/0.
  if (typeof value === 'number') return value;
  if (typeof value === 'boolean') return value ? 1 : 0;
  if (typeof value === 'string') {
    const cache = conditionNumberStringCache;
    if (cache) {
      const hit = cache.get(value);
      if (hit !== undefined || cache.has(value)) return hit as number;
    }
    // One Number() per distinct string operand per evaluation (cached
    // below): the -0 probe and the fallback share this single conversion.
    // Charge that scan length-scaled on every miss — past a full cache a
    // repeat operand rescans Number() uncharged (the `+` probe plus the
    // applyArithmetic call made it up to 4x per addition); the charge makes
    // those rescans exhaust the budget -> fail open.
    if (!chargeStringScan(value)) return NaN;
    const numeric = Number(value);
    let result: number;
    if (Object.is(numeric, -0)) {
      // Preserve a -0 sign: asBool('-0') is false (=== 0), which would
      // collapse -0 to +0 and flip later divisions/unary signs.
      result = -0;
    } else {
      const bool = asBool(value);
      result = bool !== null ? (bool ? 1 : 0) : numeric;
    }
    if (cache) setBoundedStringCache(cache, value, result);
    return result;
  }
  if (Array.isArray(value)) {
    const cache = conditionNumberArrayCache;
    if (cache) {
      const hit = cache.get(value);
      if (hit !== undefined) return hit;
    }
    // Same bool-word encoding as the string branch, applied to the
    // joined primitive: Number(['true']) is NaN (the old raw conversion),
    // but a split result "true" is the bool encoding 1 in arithmetic
    // (and "false" is 0), exactly as for the scalar string. Recursing
    // through the string branch gives the identical -0/bool/memo
    // semantics for the joined text (Number([]) === Number('') === 0,
    // Number(['-0']) preserves -0, multi-element joins stay NaN).
    const result = conditionNumber(value.join(','));
    cache?.set(value, result);
    return result;
  }
  const bool = asBool(value);
  if (bool !== null) return bool ? 1 : 0;
  return Number(value);
}

/** Arithmetic/bitwise on condition operands, using the evaluator's numeric
 *  coercion (bool encodings normalized). `+` concatenates only when a string
 *  operand is not numeric/bool-coercible (the JS string case); numeric and
 *  bool-encoded strings add numerically, matching equality/relational. */
function applyArithmetic(op: string, lhs: ConditionValue, rhs: ConditionValue): ConditionValue {
  const a = conditionNumber(lhs);
  const b = conditionNumber(rhs);
  switch (op) {
    case '+':
      // JS `+` with an array operand stringifies it via join(','):
      // array+array and array+string are joined-string concatenations.
      if (Array.isArray(lhs) || Array.isArray(rhs)) {
        const jsString = (v: ConditionValue): string => (Array.isArray(v) ? v.join(',') : String(v));
        return jsString(lhs) + jsString(rhs);
      }
      // JS `+` with a string operand concatenates with String() coercion,
      // including 'undefined'/'null' for missing/null operands — excluding
      // them here silently turned `'a' + missing` into NaN instead.
      if ((typeof lhs === 'string' || typeof rhs === 'string') && (Number.isNaN(a) || Number.isNaN(b))) return String(lhs) + String(rhs);
      return a + b;
    case '-': return a - b;
    case '*': return a * b;
    case '/': return a / b;
    case '%': return a % b;
    case '**': return a ** b;
    case '&': return a & b;
    case '|': return a | b;
    case '^': return a ^ b;
    case '<<': return a << b;
    case '>>': return a >> b;
    case '>>>': return a >>> b;
    default: return NaN;
  }
}

/** Property names a condition actually references, from its tokens (string
 *  literals are value tokens, never prop references). Used instead of a
 *  regex over the raw condition string, which matched inside literals. */
function conditionPropNames(condition: string | undefined): Set<string> {
  const names = new Set<string>();
  if (typeof condition !== 'string') return names;
  const tokens = tokenizeConditionCached(condition);
  if (!tokens) return names;
  for (const tok of tokens) if (tok.kind === 'prop') names.add(tok.name);
  return names;
}

type ConditionToken =
  // A lexical error deferred as a token (instead of failing the whole
  // condition at tokenize time): the parser fails open when it REACHES one
  // on a live path, but lazy dead-branch skipping consumes it harmlessly —
  // the on-demand equivalent for conditions tokenized up front.
  | { kind: 'lexerror' }
  | { kind: 'op'; op: string }
  | { kind: 'arith'; op: string }
  | { kind: 'not' | 'and' | 'or' | 'lparen' | 'rparen' | 'question' | 'colon' | 'comma' | 'lbracket' | 'rbracket' }
  | { kind: 'prop'; name: string }
  | { kind: 'member'; member: 'length' | 'startsWith' | 'endsWith' | 'includes' | 'indexOf' | 'split' | 'toLowerCase' | 'toUpperCase' | 'trim' | 'replace' | 'join' }
  | { kind: 'value'; value: ConditionValue };

/** Tokenization is memoized per condition string: the same conditions are
 *  re-evaluated for every property on every render, and re-tokenizing (plus the
 *  parser's paren backtracking) was the exponential path. Bounded (round-53):
 *  by ENTRY count AND by TOTAL cached tokens — a few hundred huge token
 *  lists must not be retained just because the entry count is small.
 *  A condition past the length cap fails OPEN (null → the evaluator
 *  shows the control) without tokenizing at all: the tokenizer slices
 *  the remainder per token, so a megabyte condition is quadratic work
 *  for a result the parser's step caps would discard anyway. Over-long
 *  conditions are not cached either (the huge key itself is the cost). */
const MAX_CONDITION_LENGTH = 10000;
const MAX_CACHED_CONDITION_ENTRIES = 512;
const MAX_CACHED_CONDITION_TOKENS = 10000;
const conditionTokenCache = new Map<string, ConditionToken[] | null>();
let conditionTokenCacheTotalTokens = 0;
function tokenizeConditionCached(condition: string): ConditionToken[] | null {
  if (typeof condition !== 'string' || condition.length > MAX_CONDITION_LENGTH) return null;
  const hit = conditionTokenCache.get(condition);
  if (hit !== undefined) return hit;
  const tokens = tokenizeCondition(condition);
  const tokenCount = tokens ? tokens.length : 0;
  // A single list past the total budget is returned but never cached.
  if (tokenCount > MAX_CACHED_CONDITION_TOKENS) return tokens;
  if (conditionTokenCache.size > MAX_CACHED_CONDITION_ENTRIES
    || conditionTokenCacheTotalTokens + tokenCount > MAX_CACHED_CONDITION_TOKENS) {
    conditionTokenCache.clear();
    conditionTokenCacheTotalTokens = 0;
  }
  conditionTokenCache.set(condition, tokens);
  conditionTokenCacheTotalTokens += tokenCount;
  return tokens;
}

/**
 * Identifier character classes for the word tokenizer. Property names are
 * JS identifiers in WE projects, so the start class is `$`, `_`, or a
 * Unicode ID_Start code point and the continue class adds ID_Continue
 * (plus ZWNJ/ZWJ, which JS allows in IdentifierPart) — an ASCII-only
 * class rejected `$`-prefixed and non-ASCII names (`café`, `über`) as
 * lex errors. Built via the RegExp constructor with a unicode flag and
 * guarded: an engine without `\p{...}` falls back to ASCII + `$`.
 */
const buildIdentifierRegexes = (): { word: RegExp; valueRef: RegExp } => {
  try {
    const start = '[$_\\p{ID_Start}]';
    const cont = '[$_\\u200C\\u200D\\p{ID_Continue}]';
    // Third alternative: digit-led continuations that are ID_Continue
    // ONLY (combining marks, ZWJ/ZWNJ after the digit — `3\u0301x`,
    // `3\u200Dmode`): they are not ID_Start, so the `\d+${start}` branch
    // missed them and the token lex-errored instead of reading as one
    // digit-led identifier (the number branch already defers these via
    // its ID_Continue lookahead, so the word branch must own them here,
    // including their `.value` suffix below).
    const word = new RegExp(`^(${start}${cont}*|\\d+${start}${cont}*|\\d+${cont}+)(?:\\s*\\.\\s*value(?!(?:${cont})))?`, 'u');
    const valueRef = new RegExp(`\\.\\s*value(?!(?:${cont}))`, 'u');
    return { word, valueRef };
  } catch {
    return {
      word: /^([$A-Za-z_][$A-Za-z0-9_]*|\d+[$A-Za-z_][$A-Za-z0-9_]*|\d+(?:[\u200C\u200D\u0300-\u036F][$A-Za-z0-9_\u200C\u200D\u0300-\u036F]*))(?:\s*\.\s*value(?![A-Za-z0-9_$]))?/,
      valueRef: /\.\s*value(?![A-Za-z0-9_$])/,
    };
  }
};
const IDENT_REGEXES = buildIdentifierRegexes();

/** Whether the code point at `index` in `text` continues an identifier:
 *  the same continue set as `numBlockedByIdentContinue` ($ _ ZWNJ ZWJ
 *  ID_Continue), read code-point-aware via codePointAt so an astral
 *  continue char counts as one unit, not two surrogates. */
const identContinueAt = (text: string, index: number): boolean => {
  const cp = text.codePointAt(index);
  return cp !== undefined && /[$_\u200C\u200D\p{ID_Continue}]/u.test(String.fromCodePoint(cp));
};

/** Tokenizes a condition, keeping quoted strings (which may contain operators) intact. */
function tokenizeCondition(condition: string): ConditionToken[] | null {
  const tokens: ConditionToken[] = [];
  let i = 0;
  while (i < condition.length) {
    const ch = condition[i];
    if (/\s/.test(ch)) { i += 1; continue; }
    if (condition.startsWith('&&', i)) { tokens.push({ kind: 'and' }); i += 2; continue; }
    if (condition.startsWith('||', i)) { tokens.push({ kind: 'or' }); i += 2; continue; }
    if (condition.startsWith('===', i) || condition.startsWith('!==', i)) {
      // Strict equality stays distinct from loose ==/!=: ===/!== apply JS
      // strict semantics in the parser (no bool/numeric coercion).
      tokens.push({ kind: 'op', op: condition.slice(i, i + 3) }); i += 3; continue;
    }
    if (condition.startsWith('==', i) || condition.startsWith('!=', i) || condition.startsWith('>=', i) || condition.startsWith('<=', i)) {
      tokens.push({ kind: 'op', op: condition.slice(i, i + 2) }); i += 2; continue;
    }
    if (condition.startsWith('>>>', i)) { tokens.push({ kind: 'arith', op: '>>>' }); i += 3; continue; }
    if (condition.startsWith('**', i) || condition.startsWith('<<', i) || condition.startsWith('>>', i)) {
      tokens.push({ kind: 'arith', op: condition.slice(i, i + 2) }); i += 2; continue;
    }
    // Maximal munch: adjacent ++/-- are single JS tokens (pre/post-increment),
    // which this evaluator cannot honor — tokenizing them as two unary signs
    // would silently reinterpret `a-- - 1` as `a - (-1)`. Tokenize them as
    // one operator token instead of failing the whole condition: an
    // evaluated ++/-- still fails open in the parser, but one inside a
    // lazily skipped dead branch (untaken &&/||/?: side) is simply skipped
    // token by token and cannot null the whole condition. Spaced signs
    // (`a + +b`) are unaffected: only truly adjacent pairs match.
    if ((ch === '+' || ch === '-') && condition[i + 1] === ch) { tokens.push({ kind: 'arith', op: condition.slice(i, i + 2) }); i += 2; continue; }
    if ('&|^~+-*/%'.includes(ch)) { tokens.push({ kind: 'arith', op: ch }); i += 1; continue; }
    if (ch === ',') { tokens.push({ kind: 'comma' }); i += 1; continue; }
    if (ch === '[') { tokens.push({ kind: 'lbracket' }); i += 1; continue; }
    if (ch === ']') { tokens.push({ kind: 'rbracket' }); i += 1; continue; }
    if (ch === '>' || ch === '<') { tokens.push({ kind: 'op', op: ch }); i += 1; continue; }
    if (ch === '!') { tokens.push({ kind: 'not' }); i += 1; continue; }
    if (ch === '(') { tokens.push({ kind: 'lparen' }); i += 1; continue; }
    if (ch === ')') { tokens.push({ kind: 'rparen' }); i += 1; continue; }
    if (ch === '?') { tokens.push({ kind: 'question' }); i += 1; continue; }
    if (ch === ':') { tokens.push({ kind: 'colon' }); i += 1; continue; }
    if (ch === '"' || ch === "'") {
      let j = i + 1;
      let text = '';
      while (j < condition.length && condition[j] !== ch) {
        if (condition[j] === '\\' && j + 1 < condition.length) {
          // Decode escapes to the characters they denote (\n, \t, \uXXXX, …),
          // so a literal compares against the real runtime string; an
          // unrecognized escape keeps the escaped character itself.
          const esc = condition[j + 1];
          if (esc === 'n') { text += '\n'; j += 2; }
          else if (esc === 't') { text += '\t'; j += 2; }
          else if (esc === 'r') { text += '\r'; j += 2; }
          else if (esc === 'b') { text += '\b'; j += 2; }
          else if (esc === 'f') { text += '\f'; j += 2; }
          else if (esc === 'v') { text += '\v'; j += 2; }
          else if (esc >= '0' && esc <= '7') {
            // Legacy octal escapes: \101 → 'A', \00 → NUL, \08 → NUL + '8'.
            // A leading 0-3 takes up to 3 octal digits, 4-7 up to 2 (JS rules).
            const maxDigits = esc <= '3' ? 3 : 2;
            let digits = esc;
            while (digits.length < maxDigits && condition[j + 2 + (digits.length - 1)] >= '0' && condition[j + 2 + (digits.length - 1)] <= '7') {
              digits += condition[j + 2 + (digits.length - 1)];
            }
            text += String.fromCharCode(parseInt(digits, 8));
            j += 1 + digits.length;
          }
          else if (esc === '\n') { j += 2; }
          // Escaped LS/PS are line continuations too (dropped, like \<LF>).
          else if (esc === '\u2028' || esc === '\u2029') { j += 2; }
          else if (esc === '\r') { j += condition[j + 2] === '\n' ? 3 : 2; }
          else if (esc === 'u') {
            if (condition[j + 2] === '{') {
              // Long leading-zero runs are allowed (round-51): skip the
              // zero run first, then cap the SIGNIFICANT hex digits at 6
              // (a code point needs at most 6) — a fixed 64-char window
              // rejected valid escapes like \u{000…00041}. The scan stays
              // linear (each character is visited once) instead of the
              // quadratic whole-remainder indexOf for unterminated escapes.
              let p = j + 3;
              while (condition[p] === '0') p += 1;
              const sigStart = p;
              while (p < condition.length && /[0-9a-fA-F]/.test(condition[p] as string)) p += 1;
              const sigHex = condition.slice(sigStart, p);
              const hasDigits = p > j + 3;
              const cp = sigHex === '' ? 0 : parseInt(sigHex, 16);
              if (hasDigits && condition[p] === '}' && sigHex.length <= 6 && Number.isFinite(cp) && cp <= 0x10ffff) {
                text += String.fromCodePoint(cp);
                j = p + 1;
              }
              else { tokens.push({ kind: 'lexerror' }); j += 2; }
            } else {
              const hex = condition.slice(j + 2, j + 6);
              if (/^[0-9a-fA-F]{4}$/.test(hex)) { text += String.fromCharCode(parseInt(hex, 16)); j += 6; }
              else { tokens.push({ kind: 'lexerror' }); j += 2; }
            }
          }
          else if (esc === 'x') {
            const hex = condition.slice(j + 2, j + 4);
            if (/^[0-9a-fA-F]{2}$/.test(hex)) { text += String.fromCharCode(parseInt(hex, 16)); j += 4; }
            else { tokens.push({ kind: 'lexerror' }); j += 2; }
          }
          else { text += esc; j += 2; }
        }
        else {
          // An unescaped line terminator (LF/CR/LS/PS) inside a string
          // literal is a syntax error in JS: fail open instead of
          // silently accepting the literal.
          const code = condition.charCodeAt(j);
          if (code === 10 || code === 13 || code === 0x2028 || code === 0x2029) tokens.push({ kind: 'lexerror' });
          text += condition[j]; j += 1;
        }
      }
      if (j >= condition.length) tokens.push({ kind: 'lexerror' });
      tokens.push({ kind: 'value', value: text });
      i = j + 1;
      continue;
    }
    // Numbers support exponent notation, but a digit-led token that continues with
    // identifier characters is an identifier (3d_mode), not a number prefix: the
    // exponent form must end at a non-identifier character to count as a number.
    const numMatch = /^(?:0[xX][0-9a-fA-F](?:_?[0-9a-fA-F])*|0[bB][01](?:_?[01])*|0[oO][0-7](?:_?[0-7])*|(?:\d(?:_?\d)*(?:\.(?:\d(?:_?\d)*)?)?|\.\d(?:_?\d)*)(?:[eE][+-]?\d(?:_?\d)*)?)(?![A-Za-z0-9_])/.exec(condition.slice(i));
    // The ASCII lookahead above is not the whole identifier boundary: a
    // digit-led token continuing with `$` or a Unicode ID_Continue char
    // (`3$mode`, `3é…`) is a digit-led IDENTIFIER (the word branch below
    // owns it), not a number prefix — preempting it here misread the
    // number and stranded the rest as a lex error. Mirror the identifier
    // continue set (buildIdentifierRegexes: $ _ ZWNJ ZWJ ID_Continue).
    const numNextCp = numMatch ? condition.codePointAt(i + numMatch[0].length) : undefined;
    const numBlockedByIdentContinue = numNextCp !== undefined
      && /[$_\u200C\u200D\p{ID_Continue}]/u.test(String.fromCodePoint(numNextCp));
    const num = numBlockedByIdentContinue ? null : numMatch;
    if (num) {
      let numText = num[0];
      // A trailing dot is not consumed when followed by space+member/`value`:
      // `1. value` is the spaced form of the `1.value` property reference
      // below, and `42. length` the spaced form of `42.length` — neither is
      // the number `42.` followed by a stray word (which used to fail the
      // whole condition open). The strip-back applies to every numeric form
      // (underscored `1_0. value` too, not only all-digit prefixes): leaving
      // the dot to the next iteration tokenizes the member / `.value` suffix.
      const afterDotText = condition.slice(i + numText.length);
      const afterDotMember = /^\s*(?:value|length|startsWith|endsWith|includes|indexOf|split|toLowerCase|toUpperCase|trim|replace|join)/.exec(afterDotText);
      if (numText.endsWith('.') && afterDotMember
        && !identContinueAt(afterDotText, afterDotMember[0].length)) {
        numText = numText.slice(0, -1);
      }
      // Digit-led literal-shaped property names referenced as `<name>.value`
      // (`123.value`, `1_0.value`, `0x10.value`, `1e2.value`) tokenize as
      // property references, not a number followed by a stray member (which
      // used to fail the whole condition open). Checked BEFORE the JS
      // literal-validity rules below: as a WE property reference the name
      // is mine to resolve, whatever JS would make of the bare literal.
      const valueSuffix = /^\s*\.\s*value/.exec(condition.slice(i + numText.length));
      if (valueSuffix && !identContinueAt(condition, i + numText.length + valueSuffix[0].length) && /^\d/.test(numText) && !numText.includes('.')) {
        tokens.push({ kind: 'prop', name: numText });
        i += numText.length + valueSuffix[0].length;
        continue;
      }
      // A numeric separator in a leading-zero integer part is a JS syntax
      // error (`0_7`): defer a lexerror (the parser fails open on a live
      // path; a lazily skipped dead branch is unaffected) instead of
      // reading it as an octal (hex/binary/octal-prefixed forms exempt).
      const intPart = numText.split(/[.eE]/)[0];
      if (intPart.length > 1 && intPart[0] === '0' && intPart.includes('_') && !/^0[xXbBoO]/.test(intPart)) tokens.push({ kind: 'lexerror' });
      const rawNumber = numText.replace(/_/g, '');
      // A legacy-octal integer part (leading zero, all octal digits) with a
      // fraction, exponent, or trailing dot (`010.5`, `010e2`, `010.`) is a
      // JS syntax error — defer a lexerror instead of reading it as a
      // decimal. (Leading-zero parts containing 8/9 are NonOctal decimals
      // and stay valid: `019.5`, `08e2`.)
      const decIntPart = rawNumber.split(/[.eE]/)[0];
      if (rawNumber.length > decIntPart.length && decIntPart.length > 1 && /^0[0-7]+$/.test(decIntPart)) tokens.push({ kind: 'lexerror' });
      // JS legacy-octal semantics: a plain leading-zero integer of octal
      // digits is octal (010 === 8); one containing 8/9 (08, 019) or with
      // a fraction/exponent is decimal.
      const numberValue = /^0[0-7]+$/.test(rawNumber) ? parseInt(rawNumber, 8) : Number(rawNumber);
      tokens.push({ kind: 'value', value: numberValue });
      i += numText.length;
      continue;
    }
    // Documented WE text members: `.value.length`, `.value.startsWith(..)`,
    // `.endsWith(..)`, `.includes(..)` — the `.value` is consumed by the
    // word branch below, the member arrives here on the next iteration.
    if (ch === '.') {
      const member = /^\.\s*(length|startsWith|endsWith|includes|indexOf|split|toLowerCase|toUpperCase|trim|replace|join)/.exec(condition.slice(i));
      if (member && !identContinueAt(condition, i + member[0].length)) {
        tokens.push({ kind: 'member', member: member[1] as 'length' | 'startsWith' | 'endsWith' | 'includes' | 'indexOf' | 'split' | 'toLowerCase' | 'toUpperCase' | 'trim' | 'replace' | 'join' });
        i += member[0].length;
        continue;
      }
    }
    // Whitespace-tolerant `.value`: `a . value`, `a. value` and `a .value`
    // are the same property reference as `a.value`.
    const word = IDENT_REGEXES.word.exec(condition.slice(i));
    if (word) {
      const name = word[1];
      const lowered = name.toLowerCase();
      // Consumed as a `.value` reference (`True.value`, `null.value`): a
      // property literally named true/null/NaN/… resolves as that property,
      // never as the JS literal. Literal classification below applies only
      // to a bare word with no `.value` suffix.
      const consumedValueRef = IDENT_REGEXES.valueRef.test(word[0]);
      // JS literal words are values, not property references: without this,
      // `x.value == null` looked up a prop named "null" (missing → undefined)
      // and `x.value == Infinity`/`NaN` never matched a real value.
      tokens.push(consumedValueRef ? { kind: 'prop', name }
        : lowered === 'true' || lowered === 'false' ? { kind: 'value', value: lowered === 'true' }
        : lowered === 'null' ? { kind: 'value', value: null as unknown as ConditionValue }
        : lowered === 'undefined' ? { kind: 'value', value: undefined }
        : lowered === 'infinity' ? { kind: 'value', value: Infinity }
        : lowered === 'nan' ? { kind: 'value', value: NaN }
        : { kind: 'prop', name });
      i += word[0].length;
      continue;
    }
    // Unknown character: defer a lexerror token (consumed harmlessly by
    // dead-branch skipping, fail-open on a live path) and resync past it.
    tokens.push({ kind: 'lexerror' });
    i += 1;
  }
  return tokens;
}

/**
 * Small recursive-descent evaluator: `||` binds loosest, then `&&`, then `!`/parens,
 * then comparisons (`prop.value == literal`, bare `prop.value`, literals). Property
 * references resolve against `currentValues`; unknown values are falsy. Anything that
 * does not parse fails open (true) so controls are never accidentally hidden.
 */
export function evaluatePropertyCondition(
  condition: string | undefined,
  currentValues: Record<string, string | number | boolean>
): boolean {
  // Malformed project.json can put anything in `condition`; calling .trim() on a
  // non-string here would throw before the fail-open parser below ever runs.
  if (typeof condition !== 'string' || condition.trim() === '') return true;
  const tokens = tokenizeConditionCached(condition);
  if (!tokens || tokens.length === 0) return true;
  let pos = 0;
  // Bounds against pathological conditions: the paren backtracking in
  // parseOperand re-parses subtrees, which is exponential in nesting depth
  // without a cap (tokenization is memoized above; this caps the parse too).
  // Past either bound the parse fails open (PARSE_FAILURE → true at the top).
  const MAX_DEPTH = 32;
  const MAX_STEPS = 4096;
  let steps = 0;
  // Materialization budget: EVERY string-producing member/arithmetic op is
  // charged proportionally to the length it produces BEFORE it runs (split /
  // join / replace / case / trim / '+' concat), and total materialized chars
  // are capped — chained `.split('').join('aa')` or `replace(x, "$'")` must
  // fail open (PARSE_FAILURE) instead of exponentially materializing strings.
  let materialized = 0;
  const MAX_MATERIALIZED = MAX_STEPS * 1024;
  const chargeProduced = (producedLength: number): boolean => {
    const len = Number.isFinite(producedLength) && producedLength > 0 ? producedLength : 0;
    materialized += len;
    steps += Math.max(1, Math.ceil(len / 1024));
    return materialized <= MAX_MATERIALIZED && steps <= MAX_STEPS;
  };
  const chargeScan = (inputLength: number): boolean => {
    steps += Math.max(1, Math.ceil((Number.isFinite(inputLength) && inputLength > 0 ? inputLength : 0) / 1024));
    return steps <= MAX_STEPS;
  };
  // Per-evaluation memo for the RAW Number() conversions in numArg below
  // (startsWith/endsWith/indexOf/includes 2nd argument, split limit): a
  // megabyte numeric-string operand reparsed hundreds of times by the
  // paren backtracking rescanned Number() uncharged under MAX_STEPS and
  // froze render. Keyed by the operand string itself (bounded ring, like
  // the other per-evaluation string caches), charged length-scaled on
  // each miss via chargeScan — the R34 string-scan path. RAW Number()
  // semantics are preserved (NOT conditionNumber's bool normalization:
  // Number('true') is NaN, which the native methods then treat per JS).
  const numArgStringCache = new Map<string, number>();
  const arrayJoinLength = (arr: readonly unknown[], sepLen = 1): number =>
    arr.reduce<number>((sum, v) => sum + String(v).length, 0) + sepLen * Math.max(0, arr.length - 1);
  // Replacement chars actually examined by the last expandReplaceLength
  // call (set at every return, incl. the early exits): the estimator's OWN
  // scan work is charged against the step budget by estimateReplaceLength
  // below, so repeated/chained replaces cannot rescan a huge replacement
  // (or haystack) for free when the produced length itself stays small —
  // e.g. `$&`×50k on an empty pattern produces only the haystack (match
  // length 0) but still scans 100k replacement chars per call.
  let expandScanned = 0;
  const expandReplaceLength = (replacement: string, matchLen: number, prefixLen: number, suffixLen: number): number => {
    let out = 0;
    for (let i = 0; i < replacement.length; i += 1) {
      // Scan-work budget: examining more replacement characters than the
      // materialization cap fails open (the >cap return makes
      // chargeProduced reject) WITHOUT scanning the rest — an estimator
      // must never do unbounded work just to price a replacement.
      if (i > MAX_MATERIALIZED) { expandScanned = i; return MAX_MATERIALIZED + 1; }
      if (replacement[i] !== '$' || i + 1 >= replacement.length) { out += 1; continue; }
      const next = replacement[i + 1];
      if (next === '$') { out += 1; i += 1; }
      else if (next === '&') { out += matchLen; i += 1; }
      else if (next === '`') { out += prefixLen; i += 1; }
      else if (next === "'") { out += suffixLen; i += 1; }
      else { out += 1; }
      if (out > MAX_MATERIALIZED) { expandScanned = i + 1; return out; }
    }
    expandScanned = replacement.length;
    return out;
  };
  // Exact produced length for String.replace with a STRING pattern (no
  // captures: $n stays literal), computed arithmetically with early exit
  // past the cap so "$'"-style expansion never materializes first.
  // FIRST-MATCH-ONLY semantics, mirroring the actual
  // `haystack.replace(pattern, replacement)` below (a string pattern
  // replaces only the first occurrence): the old replace-all model
  // overcharged `$'`/`$`` expansions into false PARSE_FAILUREs, and for
  // an empty pattern rescanned replacement×haystack uncharged
  // (3.9s on a 20k haystack × 50k `$&` replacement).
  const estimateReplaceLength = (haystack: string, pattern: string, replacement: string): number => {
    // Charge the estimator's own scan (the indexOf reach + replacement
    // chars examined) against the step budget: returning >cap here makes
    // the caller's chargeProduced fail open. The expand scan itself stays
    // bounded by its early exits (past-cap output / past-cap examined
    // chars), so a single estimate never scans replacement×haystack —
    // first-match-only arithmetic, incl. $&/$`/$' at the first match.
    const chargeEstimateScan = (haystackScanned: number): boolean => {
      const scanned = haystackScanned + expandScanned;
      return scanned <= 1024 || chargeScan(scanned);
    };
    if (pattern === '') {
      // Empty pattern matches once at index 0 ($& = '', $` = '', $' = all).
      expandScanned = 0;
      const expanded = expandReplaceLength(replacement, 0, 0, haystack.length);
      if (!chargeEstimateScan(0)) return MAX_MATERIALIZED + 1;
      return haystack.length + expanded;
    }
    const at = haystack.indexOf(pattern);
    if (at < 0) {
      expandScanned = 0;
      if (!chargeEstimateScan(haystack.length)) return MAX_MATERIALIZED + 1;
      return haystack.length;
    }
    expandScanned = 0;
    const expanded = expandReplaceLength(replacement, pattern.length, at, haystack.length - (at + pattern.length));
    if (!chargeEstimateScan(at + pattern.length)) return MAX_MATERIALIZED + 1;
    return haystack.length - pattern.length + expanded;
  };
  // Whether the most recently parsed operand was a bare unary expression
  // (!x, -x, +x, ~x — not parenthesized): `**` rejects a unary left operand
  // in JS (`-2 ** 2` is a SyntaxError), so parsePower fails open on it.
  let operandWasUnary = false;
  const peek = () => tokens[pos];
  // An operand is a literal/property, a `!`-negated operand (negation binds to the
  // operand, not to a following comparison: `!a.value > 0` is `(!a.value) > 0`), a
  // parenthesized operand `(a.value)`, or a parenthesized boolean expression used as
  // an operand (e.g. the right side of a chained comparison: `a == (b > 0)`).
  // Postfix text members (WE syntax): `.length` and the string methods
  // startsWith/endsWith/includes with a single operand argument, applied
  // to whatever operand precedes them (prop, literal, or parenthesized).
  const applyMembers = (base: ConditionValue, depth: number): ConditionValue | typeof PARSE_FAILURE => {
    let value: ConditionValue = base;
    for (;;) {
      // Bracket indexing: `b.value[0]`, `b.value.split(',')[1]`, `arr['length']`.
      // JS indexing semantics on strings/arrays; a missing/null base indexes
      // to undefined (never a prototype member: functions are not values here).
      if (peek()?.kind === 'lbracket') {
        pos += 1;
        const index = parseConditionalValue(depth + 1);
        if (index === PARSE_FAILURE || peek()?.kind !== 'rbracket') return PARSE_FAILURE;
        pos += 1;
        if (value === undefined || value === null) { value = undefined; continue; }
        const indexed: unknown = (value as unknown as Record<string, unknown>)[index as string];
        value = (typeof indexed === 'string' || typeof indexed === 'number' || typeof indexed === 'boolean' || Array.isArray(indexed))
          ? indexed as ConditionValue
          : undefined;
        continue;
      }
      if (peek()?.kind !== 'member') break;
      const member = (peek() as { member: 'length' | 'startsWith' | 'endsWith' | 'includes' | 'indexOf' | 'split' | 'toLowerCase' | 'toUpperCase' | 'trim' | 'replace' | 'join' }).member;
      pos += 1;
      if (member === 'length') {
        // Charge per .length member AND scan length-scaled: the paren
        // backtracking in parseOperand re-parses a chain ~1000x, and an
        // uncharged .length loop let that reparse work run unbounded
        // under MAX_STEPS (consuming the token is the work being
        // repeated). The length-scaled scan charge prices reading the
        // input's length per reparse like the other members' scans, so
        // a huge operand re-parsed in a backtracking nest exhausts the
        // budget proportionally instead of after a fixed token count.
        const inputLength = value === undefined || value === null ? 0
          : Array.isArray(value) ? value.length : String(value).length;
        steps += 1;
        if (steps > MAX_STEPS) return PARSE_FAILURE;
        if (!chargeScan(inputLength)) return PARSE_FAILURE;
        value = inputLength;
        continue;
      }
      // Method members require call parens: a bare reference (`.trim` with no
      // `()`) is not a call — fail open instead of silently applying it.
      if (peek()?.kind !== 'lparen') return PARSE_FAILURE;
      pos += 1;
      // Multi-argument calls: full value expressions separated by commas
      // (ternary/logical/comparison inside each argument). Zero args allowed.
      const args: ConditionValue[] = [];
      if (peek()?.kind === 'rparen') {
        pos += 1;
      } else {
        for (;;) {
          const arg = parseConditionalValue(depth + 1);
          if (arg === PARSE_FAILURE) return PARSE_FAILURE;
          args.push(arg);
          // Trailing comma allowed (`f(a,)` is JS).
          if (peek()?.kind === 'comma') { pos += 1; if (peek()?.kind === 'rparen') { pos += 1; break; } continue; }
          if (peek()?.kind === 'rparen') { pos += 1; break; }
          return PARSE_FAILURE;
        }
      }
      // JS argument coercion for string methods: a missing/null argument
      // coerces to "undefined"/"null" (String(undefined)), NOT to ''. A
      // missing argument altogether (startsWith()) likewise passes undefined.
      const jsArg = (i: number): string => String(args[i]);
      // Charged + memoized raw Number() for the numeric-position argument:
      // PARSE_FAILURE when the length-scaled scan charge exhausts the step
      // budget (callers fail open) instead of rescanning for free.
      const numArg = (i: number): number | undefined | typeof PARSE_FAILURE => {
        if (i >= args.length || args[i] === undefined) return undefined;
        const arg = args[i];
        if (typeof arg === 'number') return arg;
        if (typeof arg === 'boolean') return Number(arg);
        if (typeof arg === 'string') {
          const hit = numArgStringCache.get(arg);
          if (hit !== undefined || numArgStringCache.has(arg)) return hit as number;
          if (!chargeScan(arg.length)) return PARSE_FAILURE;
          const numeric = Number(arg);
          setBoundedStringCache(numArgStringCache, arg, numeric);
          return numeric;
        }
        if (Array.isArray(arg)) {
          // Number(array) is Number(array.join(',')): memoize/charge by the
          // joined operand string, exactly like the scalar string case.
          const joined = arg.join(',');
          const hit = numArgStringCache.get(joined);
          if (hit !== undefined || numArgStringCache.has(joined)) return hit as number;
          if (!chargeScan(joined.length)) return PARSE_FAILURE;
          const numeric = Number(joined);
          setBoundedStringCache(numArgStringCache, joined, numeric);
          return numeric;
        }
        return Number(arg);
      };
      if (member === 'join') {
        if (!Array.isArray(value)) return PARSE_FAILURE;
        const sep = args[0] === undefined ? ',' : jsArg(0);
        if (!chargeProduced(arrayJoinLength(value, sep.length))) return PARSE_FAILURE;
        value = value.join(args[0] === undefined ? undefined : sep);
        continue;
      }
      if (Array.isArray(value) && (member === 'indexOf' || member === 'includes')) {
        if (!chargeScan(value.length)) return PARSE_FAILURE;
        const fromIndex = numArg(1);
        if (fromIndex === PARSE_FAILURE) return PARSE_FAILURE;
        value = member === 'indexOf'
          ? value.indexOf(args[0] as unknown as string, fromIndex)
          : value.includes(args[0] as unknown as string, fromIndex);
        continue;
      }
      // Remaining members are string-only: on an array they do not exist
      // (length/join/indexOf/includes were handled above) — fail open
      // instead of silently stringifying the array.
      if (Array.isArray(value)) return PARSE_FAILURE;
      const haystack = value === undefined || value === null ? '' : String(value);
      // Charge by produced length BEFORE running: these iterations never
      // pass through a parse entry, so chained split/join/replace/concat
      // over a long string re-copied (or exponentially grew) it per render,
      // unbounded. Each charge approximates ~1KB of copying actually done.
      if (member === 'split') {
        const limit = numArg(1);
        if (limit === PARSE_FAILURE) return PARSE_FAILURE;
        const estParts = limit !== undefined && Number.isFinite(limit) && limit >= 0
          ? Math.min(Math.floor(limit), haystack.length + 1) : haystack.length + 1;
        if (!chargeProduced(haystack.length + estParts)) return PARSE_FAILURE;
        value = haystack.split(args[0] as unknown as string, limit);
        continue;
      }
      if (member === 'replace') {
        if (!chargeProduced(estimateReplaceLength(haystack, jsArg(0), jsArg(1)))) return PARSE_FAILURE;
        value = haystack.replace(jsArg(0), jsArg(1));
        continue;
      }
      if (member === 'toLowerCase' || member === 'toUpperCase' || member === 'trim') {
        if (!chargeProduced(haystack.length)) return PARSE_FAILURE;
        value = member === 'toLowerCase' ? haystack.toLowerCase()
          : member === 'toUpperCase' ? haystack.toUpperCase() : haystack.trim();
        continue;
      }
      // startsWith/endsWith/includes/indexOf produce no string, but the scan
      // reads the whole input: charge it against the step budget.
      if (!chargeScan(haystack.length + jsArg(0).length)) return PARSE_FAILURE;
      const position = numArg(1);
      if (position === PARSE_FAILURE) return PARSE_FAILURE;
      value = member === 'startsWith' ? haystack.startsWith(jsArg(0), position)
        : member === 'endsWith' ? haystack.endsWith(jsArg(0), position)
          : member === 'indexOf' ? haystack.indexOf(jsArg(0), position)
            : haystack.includes(jsArg(0), position);
    }
    return value;
  };
  const parseOperand = (depth = 0): ConditionValue | typeof PARSE_FAILURE => {
    if (depth > MAX_DEPTH || ++steps > MAX_STEPS) return PARSE_FAILURE;
    operandWasUnary = false;
    const tok = peek();
    if (!tok) return PARSE_FAILURE;
    if (tok.kind === 'not') {
      pos += 1;
      const inner = parseOperand(depth + 1);
      if (inner === PARSE_FAILURE) return PARSE_FAILURE;
      operandWasUnary = true;
      const innerTruthy = conditionTruthy(inner);
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
      return !innerTruthy;
    }
    if (tok.kind === 'arith' && (tok.op === '-' || tok.op === '+' || tok.op === '~')) {
      pos += 1;
      const inner = parseOperand(depth + 1);
      if (inner === PARSE_FAILURE) return PARSE_FAILURE;
      operandWasUnary = true;
      const n = conditionNumber(inner);
      return tok.op === '-' ? -n : tok.op === '+' ? n : ~n;
    }
    if (tok.kind === 'lparen') {
      const saved = pos;
      pos += 1;
      const grouped = parseOperand(depth + 1);
      if (grouped !== PARSE_FAILURE && peek()?.kind === 'rparen') {
        pos += 1;
        const visited = applyMembers(grouped, depth);
        operandWasUnary = false;
        return visited;
      }
      pos = saved + 1;
      // Value-space parse: a parenthesized operand preserves its values
      // through ||/&& (`(a || b) == 'x'` compares the selected operand,
      // not a booleanized result).
      const inner = parseConditionalValue(depth + 1);
      if (inner === PARSE_FAILURE || peek()?.kind !== 'rparen') return PARSE_FAILURE;
      pos += 1;
      const visited = applyMembers(inner, depth);
      operandWasUnary = false;
      return visited;
    }
    // A prop value passes through as-is: undefined stays missing, and a
    // runtime null stays null — neither is a parse failure. Own-property
    // lookup only: inherited Object.prototype members (constructor,
    // toString, __proto__) are missing values, not inherited functions.
    if (tok.kind === 'prop') {
      pos += 1;
      const visited = applyMembers(Object.hasOwn(currentValues, tok.name) ? currentValues[tok.name] : undefined, depth);
      operandWasUnary = false;
      return visited;
    }
    if (tok.kind !== 'value') return PARSE_FAILURE;
    pos += 1;
    const visited = applyMembers(tok.value, depth);
    operandWasUnary = false;
    return visited;
  };
  // Arithmetic/bitwise precedence (loosest last): ** (right-assoc), then
  // * / %, + -, shifts, &, ^, |. Comparison operands are these expressions,
  // so `a.value + 1 == 2` and `a.value * 2 > 3` parse as values, while a
  // bare arithmetic expression booleanizes at the primary level as before.
  // '+' string concatenation (incl. array join(',') coercion) materializes a
  // new string: charge its exact produced length before computing it.
  const applyArithCharged = (op: string, lhs: ConditionValue, rhs: ConditionValue): ConditionValue | typeof PARSE_FAILURE => {
    // A scan charged past the budget during an earlier probe/operand fails
    // the whole condition open here, so a long addition chain stops at the
    // budget instead of rescanning operands per operator.
    if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    if (op === '+') {
      let produced: number | null = null;
      if (Array.isArray(lhs) || Array.isArray(rhs)) {
        const lenOf = (v: ConditionValue): number => (Array.isArray(v) ? arrayJoinLength(v, 1) : String(v).length);
        produced = lenOf(lhs) + lenOf(rhs);
      } else if ((typeof lhs === 'string' || typeof rhs === 'string')
        && (Number.isNaN(conditionNumber(lhs)) || Number.isNaN(conditionNumber(rhs)))) {
        produced = String(lhs).length + String(rhs).length;
      }
      if (produced !== null && !chargeProduced(produced)) return PARSE_FAILURE;
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    }
    const merged = applyArithmetic(op, lhs, rhs);
    if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    return merged;
  };
  type ArithParseFn = (depth?: number) => ConditionValue | typeof PARSE_FAILURE;
  const parsePower: ArithParseFn = (depth = 0) => {
    const left = parseOperand(depth);
    if (left === PARSE_FAILURE) return PARSE_FAILURE;
    const leftWasUnary = operandWasUnary;
    if (peek()?.kind === 'arith' && (peek() as { op: string }).op === '**') {
      // A unary expression may not be the left operand of ** (`-2 ** 2` is
      // invalid, unlike `(-2) ** 2`): fail open for the whole condition.
      if (leftWasUnary) return PARSE_FAILURE;
      pos += 1;
      const right = parsePower(depth);
      if (right === PARSE_FAILURE) return PARSE_FAILURE;
      const powered = applyArithmetic('**', left, right);
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
      return powered;
    }
    return left;
  };
  const arithLevel = (next: ArithParseFn, ops: string[]): ArithParseFn => (depth = 0) => {
    let lhs: ConditionValue | typeof PARSE_FAILURE = next(depth);
    if (lhs === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'arith' && ops.includes((peek() as { op: string }).op)) {
      const op = (peek() as { op: string }).op;
      pos += 1;
      const rhs = next(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      const merged = applyArithCharged(op, lhs, rhs);
      if (merged === PARSE_FAILURE) return PARSE_FAILURE;
      lhs = merged;
    }
    return lhs;
  };
  const parseMultiplicative = arithLevel(parsePower, ['*', '/', '%']);
  const parseAdditive = arithLevel(parseMultiplicative, ['+', '-']);
  const parseShift = arithLevel(parseAdditive, ['<<', '>>', '>>>']);
  // JS precedence above the arithmetic chain: relational binds tighter
  // than equality, equality tighter than bitwise &, then ^, then | — so
  // bitwise binds LOOSER than comparisons (a & b == c is a & (b == c);
  // a == b & c is (a == b) & c), not tighter as a plain operand chain
  // would parse it. Each level consumes its own operators left-to-right
  // (chained comparisons feed their boolean result into the next).
  const parseRelationalValue: ArithParseFn = (depth = 0) => {
    let lhs: ConditionValue | typeof PARSE_FAILURE = parseShift(depth);
    if (lhs === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'op' && ['>', '>=', '<', '<='].includes((peek() as { op: string }).op)) {
      const op = (peek() as { op: string }).op;
      pos += 1;
      const rhs = parseShift(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      if (Array.isArray(lhs) || Array.isArray(rhs)) {
        const est = (Array.isArray(lhs) ? arrayJoinLength(lhs, 1) : 0) + (Array.isArray(rhs) ? arrayJoinLength(rhs, 1) : 0);
        if (est > 0 && !chargeProduced(est)) return PARSE_FAILURE;
      }
      const rel = conditionRelational(op, lhs, rhs);
      if (rel === null) return PARSE_FAILURE;
      lhs = rel;
    }
    return lhs;
  };
  const parseEqualityValue: ArithParseFn = (depth = 0) => {
    let lhs: ConditionValue | typeof PARSE_FAILURE = parseRelationalValue(depth);
    if (lhs === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'op' && ['==', '!=', '===', '!=='].includes((peek() as { op: string }).op)) {
      const op = (peek() as { op: string }).op;
      pos += 1;
      const rhs = parseRelationalValue(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      if (op === '==' || op === '!=') {
        if (Array.isArray(lhs) || Array.isArray(rhs)) {
          const est = (Array.isArray(lhs) ? arrayJoinLength(lhs, 1) : 0) + (Array.isArray(rhs) ? arrayJoinLength(rhs, 1) : 0);
          if (est > 0 && !chargeProduced(est)) return PARSE_FAILURE;
        }
      }
      // ===/!== are strict: plain JS equality on the raw values, with no
      // bool-encoding/numeric coercion (1 !== true, '1' !== 1).
      lhs = op === '==' ? conditionEquals(lhs, rhs)
        : op === '!=' ? !conditionEquals(lhs, rhs)
        : op === '===' ? lhs === rhs
        : lhs !== rhs;
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    }
    return lhs;
  };
  const bitwiseLevel = (next: ArithParseFn, op: string): ArithParseFn => (depth = 0) => {
    let lhs: ConditionValue | typeof PARSE_FAILURE = next(depth);
    if (lhs === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'arith' && (peek() as { op: string }).op === op) {
      pos += 1;
      const rhs = next(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      const merged = applyArithCharged(op, lhs, rhs);
      if (merged === PARSE_FAILURE) return PARSE_FAILURE;
      lhs = merged;
    }
    return lhs;
  };
  const parseBitwiseAndValue = bitwiseLevel(parseEqualityValue, '&');
  const parseBitwiseXorValue = bitwiseLevel(parseBitwiseAndValue, '^');
  const parseBitwiseOrValue = bitwiseLevel(parseBitwiseXorValue, '|');
  const parsePrimaryInternal = (depth = 0, asValue = false): ConditionValue | typeof PARSE_FAILURE => {
    const result = parseBitwiseOrValue(depth);
    if (result === PARSE_FAILURE) return PARSE_FAILURE;
    // Boolean contexts booleanize a bare operand; ternary branches keep
    // the operand value itself (so `(a ? n.value : 0) == 3` compares 3).
    // A comparison/bitwise result booleanizes identically, so no
    // separate compared-flag is needed.
    if (asValue) return result;
    const truthy = conditionTruthy(result);
    if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    return truthy;
  };
  const parsePrimary = (depth = 0): boolean | typeof PARSE_FAILURE => parsePrimaryInternal(depth) as boolean;
  const parseUnary = (depth = 0): boolean | typeof PARSE_FAILURE => parsePrimary(depth);
  // Lazy short-circuit skipping: `&&`/`||`/`?:` must not evaluate (or fail on)
  // the untaken branch. When the outcome is already decided, skip the untaken
  // operand's tokens instead of parsing them: consume up to the first
  // terminator at nesting depth 0 (leaving it for the enclosing parser),
  // tracking parens/brackets so delimiters inside calls/groups don't end it.
  // `includeAndChain` for an OR's untaken operand: that operand is a whole
  // AND expression (`a || b && c` skips `b && c`), so `&&` must not stop
  // the skip — stopping there stranded the rest of the AND chain and
  // failed the whole condition open. An AND's untaken operand is a single
  // unary operand, so the default stops at `&&` (the next operand).
  // Skip scans are CHARGED to the step budget (one step per token
  // examined): the paren backtracking in parseOperand re-parses subtrees, so
  // an uncharged dead-branch rescan multiplied per reparse (10 nested parens
  // over a dead branch ≈267ms). Charging every examined token makes the
  // total skip work across all reparses of one evaluation bounded by
  // MAX_STEPS; exceeding it fails open (callers return PARSE_FAILURE).
  const skipLogicalOperand = (includeAndChain = false): boolean => {
    let depth = 0;
    for (;;) {
      const tok = peek();
      if (!tok) return true;
      if (++steps > MAX_STEPS) return false;
      if (tok.kind === 'lparen' || tok.kind === 'lbracket') { depth += 1; pos += 1; continue; }
      if (tok.kind === 'rparen' || tok.kind === 'rbracket') {
        if (depth === 0) return true;
        depth -= 1; pos += 1; continue;
      }
      if (depth === 0 && ((tok.kind === 'and' && !includeAndChain) || tok.kind === 'or' || tok.kind === 'question'
        || tok.kind === 'colon' || tok.kind === 'comma')) return true;
      pos += 1;
    }
  };
  // Skip one ternary branch: like above, but nested `?`/`:` pairs inside the
  // branch are consumed (their colons don't end it) and the branch's own
  // terminating colon (at question-depth 0) is left for the caller.
  const skipTernaryBranch = (): boolean => {
    let depth = 0;
    let questions = 0;
    for (;;) {
      const tok = peek();
      if (!tok) return true;
      if (++steps > MAX_STEPS) return false;
      if (tok.kind === 'lparen' || tok.kind === 'lbracket') { depth += 1; pos += 1; continue; }
      if (tok.kind === 'rparen' || tok.kind === 'rbracket') {
        if (depth === 0) return true;
        depth -= 1; pos += 1; continue;
      }
      if (depth === 0) {
        if (tok.kind === 'question') { questions += 1; pos += 1; continue; }
        if (tok.kind === 'colon') {
          if (questions === 0) return true;
          questions -= 1; pos += 1; continue;
        }
        if (questions === 0 && tok.kind === 'comma') return true;
      }
      pos += 1;
    }
  };
  const parseAnd = (depth = 0): boolean | typeof PARSE_FAILURE => {
    let result = parseUnary(depth);
    if (result === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'and') {
      pos += 1;
      if (!result) { if (!skipLogicalOperand()) return PARSE_FAILURE; continue; }
      const rhs = parseUnary(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      result = result && rhs;
    }
    return result;
  };
  const parseOr = (depth = 0): boolean | typeof PARSE_FAILURE => {
    let result = parseAnd(depth);
    if (result === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'or') {
      pos += 1;
      if (result) { if (!skipLogicalOperand(true)) return PARSE_FAILURE; continue; }
      const rhs = parseAnd(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      result = result || rhs;
    }
    return result;
  };
  // Value-mode logical chains for ternary branches: &&/|| select operands
  // (JS-style) instead of booleanizing, comparisons still yield booleans.
  const parseAndValue = (depth = 0): ConditionValue | typeof PARSE_FAILURE => {
    let result = parsePrimaryInternal(depth, true);
    if (result === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'and') {
      pos += 1;
      const resultTruthy = conditionTruthy(result);
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
      if (!resultTruthy) { if (!skipLogicalOperand()) return PARSE_FAILURE; continue; }
      const rhs = parsePrimaryInternal(depth, true);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      result = rhs;
    }
    return result;
  };
  const parseOrValue = (depth = 0): ConditionValue | typeof PARSE_FAILURE => {
    let result = parseAndValue(depth);
    if (result === PARSE_FAILURE) return PARSE_FAILURE;
    while (peek()?.kind === 'or') {
      pos += 1;
      const resultTruthy = conditionTruthy(result);
      if (conditionScanBudgetExceeded) return PARSE_FAILURE;
      if (resultTruthy) { if (!skipLogicalOperand(true)) return PARSE_FAILURE; continue; }
      const rhs = parseAndValue(depth);
      if (rhs === PARSE_FAILURE) return PARSE_FAILURE;
      result = rhs;
    }
    return result;
  };
  const parseConditionalValue = (depth = 0): ConditionValue | typeof PARSE_FAILURE => {
    if (depth > MAX_DEPTH || ++steps > MAX_STEPS) return PARSE_FAILURE;
    const cond = parseOrValue(depth);
    if (cond === PARSE_FAILURE) return PARSE_FAILURE;
    if (peek()?.kind !== 'question') return cond;
    pos += 1;
    // Lazy branches: the untaken branch is skipped, not parsed, so a parse
    // failure there cannot fail the whole condition open.
    const taken = conditionTruthy(cond);
    if (conditionScanBudgetExceeded) return PARSE_FAILURE;
    let consequent: ConditionValue = undefined;
    if (taken) {
      const parsed = parseConditionalValue(depth + 1);
      if (parsed === PARSE_FAILURE || peek()?.kind !== 'colon') return PARSE_FAILURE;
      consequent = parsed;
    } else {
      if (!skipTernaryBranch()) return PARSE_FAILURE;
      if (peek()?.kind !== 'colon') return PARSE_FAILURE;
    }
    pos += 1;
    if (taken) { if (!skipTernaryBranch()) return PARSE_FAILURE; return consequent; }
    const alternate = parseConditionalValue(depth + 1);
    if (alternate === PARSE_FAILURE) return PARSE_FAILURE;
    return alternate;
  };
  // Ternary `cond ? a : b` (documented WE syntax): loosest binding, right
  // associative; the condition is a boolean expression, the branches are
  // value expressions (so `(a ? b : c) == x` compares the chosen value).
  const parseConditional = (depth = 0): ConditionValue | typeof PARSE_FAILURE => {
    if (depth > MAX_DEPTH || ++steps > MAX_STEPS) return PARSE_FAILURE;
    const cond = parseOr(depth);
    if (cond === PARSE_FAILURE) return PARSE_FAILURE;
    if (peek()?.kind !== 'question') return cond;
    pos += 1;
    let consequent: ConditionValue = undefined;
    if (cond) {
      const parsed = parseConditionalValue(depth + 1);
      if (parsed === PARSE_FAILURE || peek()?.kind !== 'colon') return PARSE_FAILURE;
      consequent = parsed;
    } else {
      if (!skipTernaryBranch()) return PARSE_FAILURE;
      if (peek()?.kind !== 'colon') return PARSE_FAILURE;
    }
    pos += 1;
    if (cond) { if (!skipTernaryBranch()) return PARSE_FAILURE; return consequent; }
    const alternate = parseConditionalValue(depth + 1);
    if (alternate === PARSE_FAILURE) return PARSE_FAILURE;
    return alternate;
  };
  const prevAsBoolCache = asBoolStringCache;
  const prevNumberStringCache = conditionNumberStringCache;
  const prevNumberArrayCache = conditionNumberArrayCache;
  const prevTruthyStringCache = conditionTruthyStringCache;
  const prevScanCharger = conditionScanCharger;
  const prevChargedOperands = conditionChargedStringOperands;
  const prevScanExceeded = conditionScanBudgetExceeded;
  asBoolStringCache = new Map();
  conditionNumberStringCache = new Map();
  conditionNumberArrayCache = new WeakMap();
  conditionTruthyStringCache = new Map();
  conditionScanCharger = chargeScan;
  conditionChargedStringOperands = new Set();
  conditionScanBudgetExceeded = false;
  try {
    const result = parseConditional();
    if (result === PARSE_FAILURE || pos !== tokens.length) return true;
    if (conditionScanBudgetExceeded) return true;
    const finalTruthy = conditionTruthy(result);
    return conditionScanBudgetExceeded ? true : finalTruthy;
  } catch {
    return true;
  } finally {
    asBoolStringCache = prevAsBoolCache;
    conditionNumberStringCache = prevNumberStringCache;
    conditionNumberArrayCache = prevNumberArrayCache;
    conditionTruthyStringCache = prevTruthyStringCache;
    conditionScanCharger = prevScanCharger;
    conditionChargedStringOperands = prevChargedOperands;
    conditionScanBudgetExceeded = prevScanExceeded;
  }
}

/** Single-pass tag strip (same match shape as /<[^>]+>/g, incl. keeping a
 *  literal `<>`): each '<' either consumes through its '>' or ends the
 *  scan with the rest literal — O(n) total, where the regex rescanned the
 *  suffix at every '<' (~4s on a 100k '<' flood). */
function stripTagsSinglePass(s: string): string {
  let out = '';
  let i = 0;
  while (i < s.length) {
    const lt = s.indexOf('<', i);
    if (lt < 0) { out += s.slice(i); break; }
    out += s.slice(i, lt);
    const gt = s.indexOf('>', lt + 1);
    if (gt < 0) { out += s.slice(lt); break; }
    if (gt === lt + 1) { out += '<'; i = lt + 1; continue; } // '<>' is not a tag match
    i = gt + 1;
  }
  return out;
}

/** Label bound for resolved localized text (mirrors the markdown
 *  renderer's MARKDOWN_MAX_LENGTH): a resolved label never exceeds it, so
 *  the visual render and the plain/aria form bound the SAME text the same
 *  way on every render. Truncation is idempotent (a truncated label
 *  re-resolves to itself: it is already tag-stripped/trimmed and within
 *  the bound), and never splits a surrogate pair at the cut. */
const LOCALIZED_LABEL_MAX_LENGTH = 4096;
const boundLocalizedLabel = (s: string): string => {
  if (s.length <= LOCALIZED_LABEL_MAX_LENGTH) return s;
  const cut = s.slice(0, LOCALIZED_LABEL_MAX_LENGTH);
  const lastCode = cut.charCodeAt(cut.length - 1);
  return lastCode >= 0xd800 && lastCode <= 0xdbff ? cut.slice(0, -1) : cut;
};
/** Bounded memoization for resolveLocalizedText, keyed BY VALUE (locale +
 *  raw text + the resolved localized/en-us candidate strings), never by
 *  project identity: a changed translation changes the key and resolves
 *  fresh, while the per-render rescans of the tag strip over long labels
 *  are served from cache. The cache is size-capped (oldest entry evicted)
 *  so a stream of distinct labels cannot grow it without bound. */
const LOCALIZED_LABEL_CACHE_MAX = 512;
/** Total cache-key bytes bound (round-54): the entry-count cap alone
 *  let 512 keys of unbounded length (megabyte raw/label strings) grow
 *  the cache without limit — evict oldest-first until the summed key
 *  lengths fit, and never cache a single key past the bound. */
const LOCALIZED_LABEL_CACHE_MAX_KEY_BYTES = 1024 * 1024;
const localizedLabelCache = new Map<string, string>();
let localizedLabelCacheKeyBytes = 0;

/**
 * Resolves localized labels (e.g. "ui_browse_properties_scheme_color") from project.json.
 */
export function resolveLocalizedText(
  rawText: string | undefined,
  project: ProjectJsonSchema,
  locale = 'en-us'
): string {
  if (rawText === undefined || rawText === null) return '';
  // A non-string OBJECT label (malformed project.json: {}, [], a nested
  // locale map) has no usable text: return '' so the caller's fallback
  // fires (prop.key for labels, the option value for combo labels)
  // instead of String()-ifying to '[object Object]'.
  if (typeof rawText === 'object') return '';
  if (typeof rawText !== 'string') return boundLocalizedLabel(stripTagsSinglePass(safeString(rawText)).trim());
  if (!rawText) return '';
  // Guarded localization read (round-50): a null/non-object project (or
  // a throwing `general`/`localization` getter) degrades to "no
  // localization" (raw-text fallback below) instead of throwing.
  const localization: Record<string, Record<string, string>> | undefined = ((): Record<string, Record<string, string>> | undefined => {
    try {
      const general: unknown = (project as { general?: unknown } | null | undefined)?.general;
      if (!general || typeof general !== 'object') return undefined;
      const loc: unknown = (general as { localization?: unknown }).localization;
      return loc && typeof loc === 'object' ? loc as Record<string, Record<string, string>> : undefined;
    } catch { return undefined; }
  })();
  // Own-property, string-only lookup: rawText like "constructor"/"toString" would otherwise
  // resolve through Object.prototype to a function and throw on .replace below.
  const lookup = (map: Record<string, string> | undefined): string | undefined => {
    try {
      // Single read (round-54): the entry is read ONCE — a per-read-
      // varying getter that passed the typeof check on one read and
      // returned a different (or throwing) value on the old second
      // read can no longer pair one read's validity with another's.
      if (!map || !Object.hasOwn(map, rawText)) return undefined;
      const value: unknown = map[rawText];
      return typeof value === 'string' ? value : undefined;
    } catch { return undefined; }
  };
  // Empty-after-strip counts as MISSING: a whitespace/tag-only translation
  // kept by `??` produced an empty label and the fallback chain (en-us →
  // raw key → caller's prop.key) never fired, stranding the internal key
  // or a blank. Walk locale → en-us → raw, first non-empty stripped wins.
  const strip = (s: string): string => stripTagsSinglePass(s).trim();
  // Locale-keyed reads guarded (round-51): `localization[locale]` itself
  // can throw (a hostile locale key coercion, or a Proxy localization map)
  // BEFORE lookup's own try runs — evaluate the subscript inside the try.
  const localized = ((): string | undefined => {
    try { return lookup(localization?.[locale]); } catch { return undefined; }
  })();
  const english = ((): string | undefined => {
    if (locale !== 'en-us') {
      try { return lookup(localization?.['en-us']); } catch { return undefined; }
    }
    return undefined;
  })();
  // Cache key BY VALUE over every input that can change the result.
  let cacheKey = '';
  try { cacheKey = JSON.stringify([locale, rawText, localized ?? null, english ?? null]); } catch { cacheKey = ''; }
  if (cacheKey) {
    try {
      const hit = localizedLabelCache.get(cacheKey);
      if (hit !== undefined) return hit;
    } catch { /* cache unreadable: resolve fresh below */ }
  }
  const candidates: Array<{ text: string; fromRaw: boolean }> = [];
  if (localized !== undefined) candidates.push({ text: strip(localized), fromRaw: false });
  if (english !== undefined) candidates.push({ text: strip(english), fromRaw: false });
  candidates.push({ text: strip(rawText), fromRaw: true });
  const winner = candidates.find((c) => c.text !== '');
  let result = '';
  if (winner) {
    const text = winner.text;
    result = winner.fromRaw && /^ui_browse_properties_[a-z0-9_]+$/i.test(text)
      ? text.replace(/^ui_browse_properties_/i, '').split('_').filter(Boolean)
        .map((word) => word.charAt(0).toUpperCase() + word.slice(1)).join(' ')
      : text;
    result = boundLocalizedLabel(result);
  }
  if (cacheKey) {
    try {
      // Total key-bytes bound (round-54): replacing a key refunds its
      // bytes; a key larger than the whole bound is never cached;
      // otherwise evict oldest-first until both the entry-count cap
      // and the summed key-bytes bound admit the new entry.
      if (localizedLabelCache.has(cacheKey)) {
        localizedLabelCache.delete(cacheKey);
        localizedLabelCacheKeyBytes = Math.max(0, localizedLabelCacheKeyBytes - cacheKey.length);
      }
      if (cacheKey.length <= LOCALIZED_LABEL_CACHE_MAX_KEY_BYTES) {
        while (localizedLabelCache.size > 0
          && (localizedLabelCache.size >= LOCALIZED_LABEL_CACHE_MAX
            || localizedLabelCacheKeyBytes + cacheKey.length > LOCALIZED_LABEL_CACHE_MAX_KEY_BYTES)) {
          const oldest = localizedLabelCache.keys().next().value;
          if (oldest === undefined) break;
          localizedLabelCache.delete(oldest);
          localizedLabelCacheKeyBytes = Math.max(0, localizedLabelCacheKeyBytes - oldest.length);
        }
        localizedLabelCache.set(cacheKey, result);
        localizedLabelCacheKeyBytes += cacheKey.length;
      }
    } catch { /* cache write is best-effort */ }
  }
  return result;
}

/**
 * Wallpaper Engine's simple Markdown for titles/descriptions: **bold**,
 * *italic*, ~~strikethrough~~, [label](url) links and line breaks, with
 * backslash escapes for \*, \~, \[, \], \(, \) and \\. Rendered to React
 * elements only (never innerHTML): text stays text, HTML shows literally,
 * and links are allowed only for http(s)/www./single-recipient mailto:/
 * Workshop-item steam: targets — anything else renders as plain label text.
 */
/** External-link click routing: a bare `<a target="_blank">` is dead in the
 *  packaged Tauri webview (new windows are denied and nothing intercepts
 *  them), so clicks go through the shell opener instead, falling back to
 *  `window.open` where the plugin IPC is unavailable (plain-browser dev).
 *  The anchor keeps its href/target for no-JS paths. */
function openExternalLink(event: React.MouseEvent, href: string): void {
  // Modified primary clicks (Cmd/Ctrl/Shift/Alt+click) route through the
  // shell opener TOO: their native meaning (new tab/window via
  // target=_blank) is exactly what is dead in the packaged webview, so
  // letting the default happen strands them as no-ops. Middle-click
  // arrives as `auxclick` (no click event fires): route button 1 through
  // the shell opener likewise; other aux buttons (right-click menu)
  // pass through.
  if (event.type === 'auxclick') {
    if (event.button !== 1) return;
  } else {
    if (event.button !== 0) return;
  }
  event.preventDefault();
  void Promise.resolve()
    .then(() => openExternal(href))
    .catch(() => {
      try { window.open(href, '_blank', 'noopener,noreferrer'); } catch { /* opener unavailable */ }
    });
}

function markdownLinkHref(rawUrl: string): string | null {
  const url = rawUrl.trim();
  // Balanced parens are allowed (Wikipedia-style `Foo_(bar)` destinations,
  // whose closer search is paren-balanced): the URL must still have no
  // whitespace and its parens must nest without going negative.
  const balancedParens = (s: string): boolean => {
    // Escape-aware: \( and \) are literal parens in the destination (the
    // closer search already skips them) and must not count toward balance.
    let depth = 0;
    for (let i = 0; i < s.length; i += 1) {
      const c = s[i];
      if (c === '\\') { i += 1; continue; }
      if (c === '(') depth += 1;
      else if (c === ')') { depth -= 1; if (depth < 0) return false; }
    }
    return depth === 0;
  };
  // Decode destination escapes in the RETURNED href: \( / \) / \\ are
  // literal characters in the destination (balancedParens already treats
  // them escape-aware) — returning them intact navigates to a backslash
  // path instead of the intended URL.
  const decodeEscaped = (s: string): string => s.replace(/\\([()\\])/g, '$1');
  if (/^https?:\/\/[^\s]+$/i.test(url) && balancedParens(url)) return decodeEscaped(url);
  if (/^www\.[^\s]+$/i.test(url) && balancedParens(url)) return `https://${decodeEscaped(url)}`;
  // Single recipient only, literally: no query (`?cc=`/subject headers),
  // no percent-encoded separators (`%40`/`%2C`/`%3F`… decode to a second
  // recipient or a query once opened), no separators or slashes at all.
  if (/^mailto:[^@\s,;?%\/\\#]+@[^@\s,;?%\/\\#]+$/i.test(url)) return url;
  if (/^steam:\/\/url\/CommunityFilePage\/\d+$/i.test(url)) return url;
  return null;
}

/** Plain-text form of a markdown-lite label, for aria-labels / menu text /
 *  accessible names where raw syntax (**Storm**, [label](url), ![alt](src))
 *  would be spoken literally: emphasis markers stripped (inner text kept),
 *  links/images reduced to their label text, backslash escapes resolved. */
export function markdownPlainText(text: string): string {
  // Cap input (mirroring the renderer's MARKDOWN_MAX_LENGTH, which degrades
  // oversized text to plain verbatim): past the cap no closer searches run
  // at all, so 100k-star floods stay bounded instead of quadratic.
  if (text.length > 4096) return text.replace(/\s+/g, ' ').trim();
  const escapable = '*~[]()\\';
  // Closer searches are windowed at 1024 exactly like renderMarkdownLite
  // (MARKDOWN_SCAN_WINDOW below): a closer farther than that from its
  // opener is literal in the visual render, so the aria/plain form must
  // not strip it either — aria == visual.
  const MARKDOWN_SCAN_WINDOW = 1024;
  // Paired-marker stripping with LINEAR scans: only PAIRED emphasis
  // markers strip (unpaired * / ~ are literal text — '2*3', 'a * b',
  // '~5' keep their markers for aria/combo names), closers are found
  // escape-aware (odd backslash run = escaped, never a closer), and an
  // unmatched '[' ends the link scan with the rest literal instead of
  // rescanning the suffix per '[' (quadratic on a 100k '[' flood). A
  // failed ']' candidate is cached so a run of '[' before it stays O(n).
  const parse = (s: string, depth: number): string => {
    if (depth > 8) return s;
    const isEscapedAt = (idx: number): boolean => {
      let bs = 0;
      for (let b = idx - 1; b >= 0 && s[b] === '\\'; b -= 1) bs += 1;
      return bs % 2 === 1;
    };
    // Failed-search memoization for the plain needle search: a search that
    // reached the end with no match is failed for every later start at/after
    // it, so an unmatched run costs one suffix scan total instead of one per
    // candidate. (The single-star search below deliberately has NO such
    // memo — see findSingleClose.)
    const closeFailFrom = new Map<string, number>();
    let strongFailFrom = Number.POSITIVE_INFINITY;
    // Unescaped-star index for this parse string: findSingleClose walks
    // these positions (bounded by star runs) instead of rescanning with
    // indexOf from every start.
    const starPositions: number[] = [];
    for (let p = 0; p < s.length; p += 1) {
      if (s[p] === '*' && !isEscapedAt(p)) starPositions.push(p);
    }
    const findCloseFrom = (needle: string, from: number): number => {
      if ((closeFailFrom.get(needle) ?? Number.POSITIVE_INFINITY) <= from) return -1;
      const limit = Math.min(s.length, from + MARKDOWN_SCAN_WINDOW);
      let pos = from;
      let exhausted = false;
      while (pos < limit) {
        const at = s.indexOf(needle[0], pos);
        if (at < 0) { exhausted = true; break; }
        if (at >= limit) break;
        if (!isEscapedAt(at) && s.startsWith(needle, at)) return at;
        pos = at + 1;
      }
      // Only an exhaustive failure (searched to the end) memoizes: a
      // window cutoff is failed only for THIS start — a later start's
      // window may still reach a closer beyond this window's end.
      if (exhausted) closeFailFrom.set(needle, Math.min(closeFailFrom.get(needle) ?? Number.POSITIVE_INFINITY, from));
      return -1;
    };
    const findStrongClose = (from: number): number => {
      if (strongFailFrom <= from) return -1;
      const limit = Math.min(s.length, from + MARKDOWN_SCAN_WINDOW);
      let pos = from;
      let italicOpen = false;
      let exhausted = false;
      while (pos < limit) {
        const at = s.indexOf('*', pos);
        if (at < 0) { exhausted = true; break; }
        if (at >= limit) break;
        if (isEscapedAt(at)) { pos = at + 1; continue; }
        if (s[at + 1] === '*') {
          if (s[at + 2] === '*' && italicOpen) { italicOpen = false; pos = at + 1; continue; }
          return at;
        }
        italicOpen = !italicOpen;
        pos = at + 1;
      }
      // Window cutoffs do not memoize (see findCloseFrom).
      if (exhausted) strongFailFrom = Math.min(strongFailFrom, from);
      return -1;
    };
    const findSingleClose = (from: number): number => {
      // No failed-position memo: a failed scan from an earlier start may
      // have SKIPPED a `**...**` span (pairClose jump) that contains a valid
      // single close for a later start inside that span — memoizing the
      // failure would wrongly veto it (renderer parity: '*a****' → '*a**',
      // '*****' → '***'). Failed positions are recomputed per start, walking
      // the precomputed unescaped-star positions so each step advances over
      // a star (run) instead of rescanning the text between stars.
      const limit = from + MARKDOWN_SCAN_WINDOW;
      let idx = 0;
      while (idx < starPositions.length && starPositions[idx] < from) idx += 1;
      while (idx < starPositions.length) {
        const at = starPositions[idx];
        if (at >= limit) return -1;
        if (s[at + 1] === '*') {
          const pairClose = findCloseFrom('**', at + 2);
          const nextPos = pairClose < 0 ? at + 2 : pairClose + 2;
          idx += 1;
          while (idx < starPositions.length && starPositions[idx] < nextPos) idx += 1;
          continue;
        }
        return at;
      }
      return -1;
    };
    // Destination-scan failure cache: matching parens are precomputed ONCE
    // per parse string (escape-aware stack, same skip rule as the old
    // per-'[' depth scan), so a flood of '[' with unterminated destinations
    // is O(n) total instead of rescanning the suffix at every '['. The
    // matching ')' for a destination opener is exactly the first depth-0
    // closer its depth-1 scan would find; -1 when there is none.
    let destMatchCache: Map<number, number> | null = null;
    const destEndFor = (openIdx: number): number => {
      if (!destMatchCache) {
        destMatchCache = new Map<number, number>();
        const stack: number[] = [];
        for (let p = 0; p < s.length; p += 1) {
          const c = s[p];
          if (c === '\\') { p += 1; continue; }
          if (c === '(') stack.push(p);
          else if (c === ')' && stack.length > 0) {
            const open = stack.pop() as number;
            destMatchCache.set(open, p);
          }
        }
      }
      return destMatchCache.get(openIdx) ?? -1;
    };
    // Label-close memoization: the unescaped `]` positions of THIS label
    // string, computed once (escape-aware sequential walk, so the array
    // is bounded by the string length — itself capped at 4096 above) and
    // reused for every `[` by binary search on the offset. A window miss
    // is then memoized per label string + offset instead of rescanning
    // up to MARKDOWN_SCAN_WINDOW chars at every `[` in a flood (the
    // per-`[` window rescan was quadratic on `[` * 4096 with the `]`
    // past the window). Positions from a sequential walk from 0 agree
    // with a scan from labelStart at every `[`: labelStart always sits
    // on a walk boundary (the `[` before it is never a backslash).
    let labelClosePositions: number[] | null = null;
    const labelCloseFrom = (from: number, limit: number): number => {
      if (!labelClosePositions) {
        labelClosePositions = [];
        for (let p = 0; p < s.length;) {
          if (s[p] === '\\' && p + 1 < s.length && escapable.includes(s[p + 1])) { p += 2; continue; }
          if (s[p] === ']') labelClosePositions.push(p);
          p += 1;
        }
      }
      let lo = 0;
      let hi = labelClosePositions.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (labelClosePositions[mid] < from) lo = mid + 1;
        else hi = mid;
      }
      const at = labelClosePositions[lo];
      return at !== undefined && at < limit ? at : -1;
    };
    let out = '';
    let i = 0;
    let failedLinkClose = -1;
    while (i < s.length) {
      const ch = s[i];
      if (ch === '\\' && i + 1 < s.length && escapable.includes(s[i + 1])) { out += s[i + 1]; i += 2; continue; }
      // No image handling here, mirroring the renderer (which has none):
      // `![alt](url)` renders as a literal `!` plus the linked alt text, so
      // the accessible name keeps the `!` instead of dropping it as an
      // image-alt reduction would.
      if (ch === '[') {
        const labelStart = i + 1;
        let j = failedLinkClose >= labelStart ? failedLinkClose : -1;
        if (j < 0) {
          const labelLimit = Math.min(s.length, labelStart + MARKDOWN_SCAN_WINDOW);
          // Memoized label-close lookup (labelCloseFrom above): the same
          // first-unescaped-']' answer the old per-'[' window scan found,
          // without rescanning the window at every '['.
          j = labelCloseFrom(labelStart, labelLimit);
          // Unmatched '[': emit it literally and CONTINUE parsing the
          // remainder (mirroring the renderer's recovery) instead of
          // aborting to the literal rest — later emphasis/links after
          // the '[' still strip. A ']' past the scan window is NOT a
          // global failure (a later '[' has a later window that may
          // reach it), so only the no-']'-at-all case records
          // failedLinkClose=∞ to keep a '[' flood O(n); a window miss is
          // answered from the memoized positions instead of a rescan.
          if (j < 0) {
            if (labelLimit >= s.length) failedLinkClose = Number.POSITIVE_INFINITY;
            out += '['; i += 1; continue;
          }
        }
        if (s[j + 1] === '(') {
          const end = destEndFor(j + 1);
          // Destination window parity: the renderer's findLinkDestEnd
          // searches at most 1024 past the destination start.
          if (end >= 0 && end < j + 2 + MARKDOWN_SCAN_WINDOW) { out += parse(s.slice(labelStart, j), depth + 1); i = end + 1; failedLinkClose = -1; continue; }
        }
        failedLinkClose = j;
        out += ch; i += 1; continue;
      }
      // Failed closers FALL THROUGH like the renderer instead of consuming
      // the marker literally: `***x**` / `**x*` still parse as strong/single
      // emphasis in the renderer, so the plain form must try `**`, then `*`,
      // for the same spans (consuming `***`/`**` here made aria diverge).
      if (s.startsWith('***', i)) {
        const close = findCloseFrom('***', i + 3);
        if (close > i + 3) { out += parse(s.slice(i + 3, close), depth + 1); i = close + 3; continue; }
      }
      if (s.startsWith('**', i)) {
        const close = findStrongClose(i + 2);
        if (close > i + 2) { out += parse(s.slice(i + 2, close), depth + 1); i = close + 2; continue; }
      }
      if (s.startsWith('~~', i)) {
        const close = findCloseFrom('~~', i + 2);
        if (close > i + 2) { out += parse(s.slice(i + 2, close), depth + 1); i = close + 2; continue; }
      }
      if (ch === '*') {
        const close = findSingleClose(i + 1);
        if (close > i + 1) { out += parse(s.slice(i + 1, close), depth + 1); i = close + 1; continue; }
        out += '*'; i += 1; continue;
      }
      out += ch; i += 1;
    }
    return out;
  };
  return parse(text, 0).replace(/\s+/g, ' ').trim();
}

/** Bounds for the markdown-lite renderer: past the length cap the text
 *  degrades to plain text, recursion (nested emphasis/links) is depth-
 *  capped, and every closer search is windowed — without these, repeated
 *  `[` rescanned the whole suffix per char (quadratic freeze) and deep
 *  nesting overflowed the stack on crafted project.json text. */
const MARKDOWN_MAX_LENGTH = 4096;
const MARKDOWN_MAX_DEPTH = 8;
const MARKDOWN_SCAN_WINDOW = 1024;

function renderMarkdownLite(text: string, depth = 0): React.ReactNode {
  if (depth > MARKDOWN_MAX_DEPTH || text.length > MARKDOWN_MAX_LENGTH) return <>{text}</>;
  // Escape-aware closer search: a backslash-escaped character (\*, \], \\…)
  // never matches a closer — an escaped \* inside emphasis used to close it
  // early (and render a stray literal backslash), and a \] killed links.
  const findClose = (needle: string, from: number): number => {
    const limit = Math.min(text.length, from + MARKDOWN_SCAN_WINDOW);
    for (let j = from; j < limit; j += 1) {
      if (text[j] === '\\' && j + 1 < text.length && '*~[]()\\'.includes(text[j + 1])) { j += 1; continue; }
      if (text.startsWith(needle, j)) return j;
    }
    return -1;
  };
  // `**` closer search that parses nesting: `**bold *italic***` — the first
  // `*` of the trailing `***` closes the inner single-* emphasis, leaving
  // the remaining `**` to close the strong span. A naive first-`**` search
  // ended the strong span at the italic's closer star, breaking the italic.
  const findStrongClose = (from: number): number => {
    let pos = from;
    let italicOpen = false;
    const limit = Math.min(text.length, from + MARKDOWN_SCAN_WINDOW);
    while (pos < limit) {
      if (text[pos] === '\\' && pos + 1 < text.length && '*~[]()\\'.includes(text[pos + 1])) { pos += 2; continue; }
      if (text[pos] === '*') {
        if (text[pos + 1] === '*') {
          // Triple-star only when a THIRD live star follows (mirroring
          // markdownPlainText): the previous char being `*` also fires
          // after an escaped `\*` the loop skipped over, misreading the
          // live `**` after it as a triple continuation and losing the
          // strong close (`**a *b\***`).
          if (text[pos + 2] === '*' && italicOpen) { italicOpen = false; pos += 1; continue; }
          return pos;
        }
        italicOpen = !italicOpen;
        pos += 1;
        continue;
      }
      pos += 1;
    }
    return -1;
  };
  // Single-`*` closer search that SKIPS `**` pairs (and the `**` span they
  // open): the first `*` of an inner `**bold**` must not end — or, via the
  // old not-followed-by-`*` guard, veto — the search, or `*it **bold** it*`
  // loses its italic entirely. Later closers are tried instead.
  const findSingleClose = (from: number): number => {
    let pos = from;
    const limit = Math.min(text.length, from + MARKDOWN_SCAN_WINDOW);
    while (pos < limit) {
      if (text[pos] === '\\' && pos + 1 < text.length && '*~[]()\\'.includes(text[pos + 1])) { pos += 2; continue; }
      const star = text.indexOf('*', pos);
      if (star === -1 || star >= limit) return -1;
      // indexOf jumps over backslashes: a star preceded by an ODD run of
      // backslashes is escaped (\*) and must not close — skip it and keep
      // scanning (an even run means the backslashes escape each other and
      // the star is live).
      let backslashes = 0;
      for (let b = star - 1; b >= from && text[b] === '\\'; b -= 1) backslashes += 1;
      if (backslashes % 2 === 1) { pos = star + 1; continue; }
      if (text[star + 1] === '*') {
        const pairClose = findClose('**', star + 2);
        pos = pairClose === -1 ? star + 2 : pairClose + 2;
        continue;
      }
      return star;
    }
    return -1;
  };
  // Balanced-paren link destination end: nested parens (Wikipedia's
  // `Foo_(bar)`) must not terminate the destination at the first `)`,
  // which truncated the URL and stranded the rest as stray text.
  const findLinkDestEnd = (from: number): number => {
    let depth = 1;
    const limit = Math.min(text.length, from + MARKDOWN_SCAN_WINDOW);
    for (let j = from; j < limit; j += 1) {
      const c = text[j];
      if (c === '\\') { j += 1; continue; }
      if (c === '(') depth += 1;
      else if (c === ')') { depth -= 1; if (depth === 0) return j; }
    }
    return -1;
  };
  // Label-close memoization (markdownPlainText parity): the unescaped
  // `]` positions of THIS text, computed once (bounded by the capped
  // text length above) and reused for every `[` by binary search on the
  // offset, so a `[` flood with its `]` past the scan window pays one
  // walk total instead of a 1024-char rescan per `[` (window-miss
  // memoized per label string + offset; the sorted positions array is
  // the bounded cache). The label search was `findClose`'s only `]` use.
  let labelClosePositions: number[] | null = null;
  const labelCloseFrom = (from: number): number => {
    if (!labelClosePositions) {
      labelClosePositions = [];
      for (let p = 0; p < text.length;) {
        if (text[p] === '\\' && p + 1 < text.length && '*~[]()\\'.includes(text[p + 1])) { p += 2; continue; }
        if (text[p] === ']') labelClosePositions.push(p);
        p += 1;
      }
    }
    const limit = Math.min(text.length, from + MARKDOWN_SCAN_WINDOW);
    let lo = 0;
    let hi = labelClosePositions.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (labelClosePositions[mid] < from) lo = mid + 1;
      else hi = mid;
    }
    const at = labelClosePositions[lo];
    return at !== undefined && at < limit ? at : -1;
  };
  const nodes: React.ReactNode[] = [];
  let buffer = '';
  let key = 0;
  const flush = () => { if (buffer) { nodes.push(buffer); buffer = ''; } };
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (ch === '\\' && i + 1 < text.length && '*~[]()\\'.includes(text[i + 1])) { buffer += text[i + 1]; i += 2; continue; }
    if (ch === '\r' || ch === '\n') {
      if (ch === '\r' && text[i + 1] === '\n') i += 1;
      flush();
      nodes.push(<br key={key++} />);
      i += 1;
      continue;
    }
    if (text.startsWith('***', i)) {
      const close = findClose('***', i + 3);
      if (close > i + 3) { flush(); nodes.push(<strong key={key++}><em>{renderMarkdownLite(text.slice(i + 3, close), depth + 1)}</em></strong>); i = close + 3; continue; }
    }
    if (text.startsWith('**', i)) {
      const close = findStrongClose(i + 2);
      if (close > i + 2) { flush(); nodes.push(<strong key={key++}>{renderMarkdownLite(text.slice(i + 2, close), depth + 1)}</strong>); i = close + 2; continue; }
    }
    if (text.startsWith('~~', i)) {
      const close = findClose('~~', i + 2);
      if (close > i + 2) { flush(); nodes.push(<del key={key++}>{renderMarkdownLite(text.slice(i + 2, close), depth + 1)}</del>); i = close + 2; continue; }
    }
    if (ch === '*') {
      const close = findSingleClose(i + 1);
      if (close > i + 1) { flush(); nodes.push(<em key={key++}>{renderMarkdownLite(text.slice(i + 1, close), depth + 1)}</em>); i = close + 1; continue; }
    }
    if (ch === '[') {
      const labelEnd = labelCloseFrom(i + 1);
      if (labelEnd > i && text[labelEnd + 1] === '(') {
        const urlEnd = findLinkDestEnd(labelEnd + 2);
        if (urlEnd > labelEnd) {
          const href = markdownLinkHref(text.slice(labelEnd + 2, urlEnd));
          const inner = text.slice(i + 1, labelEnd);
          flush();
          if (href) nodes.push(<a key={key++} href={href} target="_blank" rel="noreferrer" onClick={(e) => openExternalLink(e, href)} onAuxClick={(e) => openExternalLink(e, href)}>{renderMarkdownLite(inner, depth + 1)}</a>);
          else nodes.push(<React.Fragment key={key++}>{renderMarkdownLite(inner, depth + 1)}</React.Fragment>);
          i = urlEnd + 1;
          continue;
        }
      }
    }
    buffer += ch;
    i += 1;
  }
  flush();
  return <>{nodes}</>;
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
  /** Called when the file picker itself fails to open. Separate from
   *  onWriteError: a dialog failure wrote nothing, so it must not trigger
   *  the save-failure recovery re-list. Defaults to a toast. */
  onDialogError?: (error: unknown) => void;
  /** Alias for onDialogError (file-picker-specific spelling). */
  onFilePickerError?: (error: unknown) => void;
  /** False while the hosting drawer is closed (inert but mounted): the
   *  usershortcut key capture must disarm instead of listening globally. */
  active?: boolean;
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
  onDialogError,
  onFilePickerError,
  active = true,
}) => {
  const sortedProperties = useMemo(() => {
    // Guarded map read (round-50): a null/non-object project, a
    // throwing `general`/`properties` getter, or a non-object
    // properties value degrades to "no properties" instead of
    // throwing out of render.
    let propsMap: Record<string, unknown> = {};
    try {
      const general: unknown = (project as { general?: unknown } | null | undefined)?.general;
      const props: unknown = general && typeof general === 'object' && !Array.isArray(general)
        ? (general as { properties?: unknown }).properties
        : undefined;
      if (props && typeof props === 'object' && !Array.isArray(props)) propsMap = props as Record<string, unknown>;
    } catch { propsMap = {}; }
    // Per-entry materialization (round-51): Object.entries reads EVERY
    // value in one pass — one throwing value getter (Proxy/hostile map)
    // discarded the WHOLE property list. Read keys once, then each value
    // in its own guarded leg: a throwing read drops only that entry.
    let entryKeys: string[] = [];
    try { entryKeys = Object.keys(propsMap); } catch { entryKeys = []; }
    const entries: Array<[string, unknown]> = [];
    for (const entryKey of entryKeys) {
      try { entries.push([entryKey, propsMap[entryKey]]); } catch { /* drop only this entry */ }
    }
    const mapped: Array<ProjectJsonProperty & { key: string }> = [];
    for (const [key, prop] of entries) {
      try {
        if (!prop || typeof prop !== 'object' || Array.isArray(prop)) {
          // Non-object prop: only the authoritative map key survives
          // (renders as a plain heading downstream, never a crash).
          mapped.push({ key } as ProjectJsonProperty & { key: string });
          continue;
        }
        // Spread FIRST, explicit key LAST: a crafted prop's own `key` field
        // must not overwrite the authoritative map key (wrong read/write key
        // and duplicate React keys downstream).
        try {
          mapped.push({ ...prop, key } as ProjectJsonProperty & { key: string });
        } catch {
          // Per-field snapshot fallback: one throwing getter loses
          // only its own field, not the whole property (or list).
          const plain: Record<string, unknown> = { key };
          for (const field of ['type', 'text', 'value', 'order', 'min', 'max', 'step', 'fraction', 'precision', 'options', 'condition', 'image', 'url', 'alignment', 'style', 'color', 'hue', 'alerttype', 'fileType', 'mode']) {
            try { plain[field] = (prop as Record<string, unknown>)[field]; } catch { /* field unreadable: absent */ }
          }
          mapped.push(plain as unknown as ProjectJsonProperty & { key: string });
        }
      } catch {
        try { mapped.push({ key } as ProjectJsonProperty & { key: string }); } catch { /* unreadable entry skipped */ }
      }
    }
    // Order conversion via safeNumber (round-50): a Symbol/non-numeric
    // order falls back to 999 instead of throwing in the comparator.
    return mapped.sort((a, b) => safeNumber(a.order, 999) - safeNumber(b.order, 999));
  }, [project]);

  // Conditions must see each property's default when the user has not set it yet: a property
  // whose default satisfies the condition (e.g. `enable_rain` defaults true) must show.
  // Single values snapshot per memo generation (round-54): every
  // prop's stored entry is hasOwn+read ONCE here into a plain record
  // (guarded per prop), and BOTH effectiveValues (conditions) and the
  // controls' currentVal below read this same snapshot — a per-read-
  // varying `values` getter can no longer pair the value conditions
  // judge with a different value its control displays in one render.
  const valuesSnapshot = useMemo(() => {
    const snapshot: Record<string, unknown> = {};
    for (const snapshotProp of sortedProperties) {
      try {
        if (!values || typeof values !== 'object') break;
        if (!Object.hasOwn(values, snapshotProp.key)) continue;
        const storedEntry: unknown = (values as Record<string, unknown>)[snapshotProp.key];
        if (storedEntry === undefined) continue;
        Object.defineProperty(snapshot, snapshotProp.key, {
          value: storedEntry, enumerable: true, configurable: true, writable: true,
        });
      } catch { /* unreadable stored entry: absent from the snapshot */ }
    }
    return snapshot;
  }, [sortedProperties, values]);

  // Single combo-options snapshot per properties generation (round-56):
  // built ONCE here from the same sortedProperties the picker renders,
  // and read by BOTH effectiveValues (conditions sanitize — the snapshot
  // ruling rides along) and the combo picker below, so conditions and
  // display can never judge different option sets in one render.
  const comboOptionsByKey = useMemo(() => {
    const byKey = new Map<string, ComboOptionSnapshot>();
    for (const comboProp of sortedProperties) {
      try {
        if (comboProp.type !== 'combo') continue;
      } catch { continue; }
      byKey.set(comboProp.key, snapshotComboOptions(comboProp));
    }
    return byKey;
  }, [sortedProperties]);

  const effectiveValues = useMemo(() => {
    // Build from PROP KEYS via the single snapshot above
    // (round-54) instead of re-reading `values` here: a null/
    // non-object values record (or one with a throwing getter /
    // throwing ownKeys trap) snapshot as empty, and an unreadable/
    // absent entry falls through to the default substitution below.
    // `__proto__` keys land as own entries via defineProperty.
    const out: Record<string, string | number | boolean> = {};
    // Conditions sanitize from the picker's ONE combo snapshot
    // (round-56): the ruling values ride into every sanitize call below,
    // so a label-throwing/function-valued option drops here exactly as
    // the picker drops it (no per-read-varying re-read of prop.options).
    const comboRulingFor = (p: (typeof sortedProperties)[number]): ComboOptionValuesSnapshot | undefined => {
      const snap = comboOptionsByKey.get(p.key);
      return snap ? (snap.isArray ? snap.options.map((o) => o.value) : null) : undefined;
    };
    for (const buildProp of sortedProperties) {
      try {
        if (!Object.hasOwn(valuesSnapshot, buildProp.key)) continue;
        const storedEntry: unknown = valuesSnapshot[buildProp.key];
        if (storedEntry === undefined) continue;
        Object.defineProperty(out, buildProp.key, {
          value: storedEntry as string | number | boolean, enumerable: true, configurable: true, writable: true,
        });
      } catch { /* unreadable stored entry: substitution below judges this prop */ }
    }
    // Displayed slider value for an empty-string source: the control
    // reads Number('') === 0 and clamps it into [min, max] — conditions
    // must judge THAT, not the min substitution below.
    const sliderClampedZero = (minRaw: unknown, maxRaw: unknown): number => {
      // safeNumber (round-50): Symbol/throwing min/max degrade to the
      // 0/100 fallbacks instead of throwing Number() out of the memo.
      const min = safeNumber(minRaw, 0);
      const max = Math.max(min, safeNumber(maxRaw, 100));
      return Math.min(max, Math.max(min, Number('')));
    };
    for (const prop of sortedProperties) {
      // A stored null evaluates to null here while the controls below show
      // the default via `??`: substitute the default for null too, so the
      // visibility conditions judge the value the user actually sees.
      // Own-property check: an inherited Object.prototype member under the
      // prop key must not pose as a stored value and block the default.
      // A stored '' for color/slider is likewise substituted: the controls
      // display their white / clamped-0 fallback for '' (currentVal wins
      // over the definition), so conditions must judge that displayed
      // value, not '' and not the definition default.
      let storedHas = false;
      let storedVal: unknown;
      try {
        storedHas = Object.hasOwn(out, prop.key);
        storedVal = storedHas ? out[prop.key] : undefined;
      } catch { storedHas = false; storedVal = undefined; }
      const storedEmptyColorSlider = storedHas && storedVal === '' && (prop.type === 'color' || prop.type === 'slider');
      if (!storedHas || storedVal === undefined || (storedVal as unknown) === null || storedEmptyColorSlider) {
        // Explicit default first; otherwise the implicit default the control
        // itself displays (bool unchecked, slider at its min, text/file/
        // combo empty) — conditions must judge that displayed value, not a
        // missing prop. A stored null with no default and no implicit form
        // drops to missing (undefined), mirroring `currentVal`'s `??` below.
        let substitute: string | number | boolean | undefined;
        let hasSubstitute = false;
        // An explicit `"value": null` (raw project.json) is NO default, not a
        // real substitute: it must fall through to the implicit defaults
        // below (bool false / slider min / text '') instead of bypassing them.
        // An explicit `"value": ""` is likewise NO default for color/slider:
        // the controls display their white / clamped-0 fallback for an
        // empty value, so conditions must judge that displayed default,
        // not '' (and for slider not the min substitution either).
        if (storedEmptyColorSlider) {
          // Stored '' wins over the definition (currentVal `??` keeps ''),
          // exactly as the controls display it: color judges the white
          // fallback '1 1 1', slider judges Number('') === 0 clamped.
          if (prop.type === 'color') substitute = '1 1 1';
          else substitute = sliderClampedZero(prop.min, prop.max);
          hasSubstitute = true;
        } else if (prop.value !== undefined && (prop.value as unknown) !== null
          && !(prop.value === '' && (prop.type === 'color' || prop.type === 'slider'))) {
          // Shared sanitation (round-50): an explicit default judges
          // in the same normalized form its control displays (color
          // invalid -> white '1 1 1', slider out-of-range -> clamped,
          // textinput scalar -> string); types sanitizeStoredValue
          // does not handle keep the raw default.
          substitute = sanitizeStoredValue(prop, prop.value, comboRulingFor(prop)) ?? prop.value;
          hasSubstitute = true;
        } else if (prop.type === 'bool') {
          substitute = false;
          hasSubstitute = true;
        } else if (prop.type === 'slider') {
          // Definition '' (reaching here via the exclusion above) displays
          // clamped Number('') === 0 in the control — replace the min
          // substitution with that displayed value for the '' case only;
          // a genuinely absent default still displays at min.
          if (prop.value === '') {
            substitute = sliderClampedZero(prop.min, prop.max);
          } else {
            substitute = safeNumber(prop.min, 0);
          }
          hasSubstitute = true;
        } else if (prop.type === 'text' || prop.type === 'textinput' || prop.type === 'file'
          || prop.type === 'scenetexture' || prop.type === 'directory' || prop.type === 'combo'
          || prop.type === 'usershortcut') {
          substitute = '';
          hasSubstitute = true;
        } else if (prop.type === 'color') {
          // No implicit color default was substituted, so conditions
          // judged a missing prop while the picker displays its white
          // fallback (weColorToHex(undefined) === '#ffffff'): substitute
          // that displayed fallback in stored WE format ('1 1 1').
          substitute = '1 1 1';
          hasSubstitute = true;
        }
        if (hasSubstitute) {
          // defineProperty (not assignment): a literal `__proto__` key must
          // become an own entry, not invoke the prototype setter (round-10 pin).
          Object.defineProperty(out, prop.key, {
            value: substitute, enumerable: true, configurable: true, writable: true,
          });
        } else if ((out[prop.key] as unknown) === null) {
          delete out[prop.key];
        }
      }
      // Invalid stored/definition sanitation (round-47): a PRESENT but
      // malformed value (foreign seeded state) that the branch above
      // kept verbatim must judge the value its control DISPLAYS —
      // slider: a non-numeric value displays the definition clamped
      // into [min, max] (or min when the definition is non-numeric
      // too); bool: a non-boolean value displays propertyBoolValue's
      // parse (WE spellings count, junk reads unchecked/false);
      // color: an invalid value displays the white picker fallback
      // ('1 1 1'). Applies equally to a substituted definition default.
      let finalHas = false;
      let finalVal: unknown;
      try {
        finalHas = Object.hasOwn(out, prop.key);
        finalVal = finalHas ? out[prop.key] : undefined;
      } catch { finalHas = false; finalVal = undefined; }
      if (finalHas && (prop.type === 'slider' || prop.type === 'bool' || prop.type === 'color' || prop.type === 'textinput'
        || prop.type === 'combo' || prop.type === 'file' || prop.type === 'scenetexture'
        || prop.type === 'directory' || prop.type === 'usershortcut')) {
        // Shared sanitizeStoredValue (round-50, extended round-54):
        // the SAME normalization the controls display — slider
        // clamped/fallback, bool parsed, color white fallback,
        // textinput stringified, combo/file/shortcut defaults-parity
        // — so conditions judge exactly the value on screen.
        // `undefined` means the type carries no sanitation (verbatim).
        const sanitized = sanitizeStoredValue(prop, finalVal, comboRulingFor(prop));
        if (sanitized !== undefined) {
          Object.defineProperty(out, prop.key, {
            value: sanitized, enumerable: true, configurable: true, writable: true,
          });
        }
      }
    }
    return out;
  }, [sortedProperties, valuesSnapshot, comboOptionsByKey]);

  const onWriteErrorRef = useRef(onWriteError);
  onWriteErrorRef.current = onWriteError;
  const onDialogErrorRef = useRef(onDialogError);
  onDialogErrorRef.current = onDialogError;
  const onFilePickerErrorRef = useRef(onFilePickerError);
  onFilePickerErrorRef.current = onFilePickerError;
  // File-picker failures report on the dialog channel (callback, else a
  // "Could not open file picker" toast) — never onWriteError, whose
  // recovery re-list would re-sync the library over a dialog that simply
  // never opened (and nothing was written).
  const reportDialogError = (err: unknown): void => {
    const callback = onDialogErrorRef.current ?? onFilePickerErrorRef.current;
    if (callback) { try { callback(err); } catch { /* parent callback threw: swallowed */ } }
    else toast.error(err, 'Could not open file picker');
  };
  // Coalesced-write error reporting, deduped per rejection batch: every
  // slider/text tick attaches to its own schedule() promise, but the queue
  // coalesces them into ONE final write whose failure rejects all their
  // waiters with the SAME error — reporting per tick fired onWriteError
  // once per keystroke (a recovery re-list per tick). Report once per
  // (key, error) batch; the batch marker clears in a microtask queued
  // behind the already-enqueued duplicate handlers, so a later distinct
  // failure (even with a reused error object) reports again.
  const reportedWriteErrorsRef = useRef(new Map<string, Set<unknown>>());
  const attachWriteError = (writeKey: string, promise: Promise<void>) => {
    promise.catch((error) => {
      let reported = reportedWriteErrorsRef.current.get(writeKey);
      if (!reported) { reported = new Set(); reportedWriteErrorsRef.current.set(writeKey, reported); }
      if (reported.has(error)) return;
      reported.add(error);
      const batch = reported;
      queueMicrotask(() => {
        batch.delete(error);
        if (batch.size === 0 && reportedWriteErrorsRef.current.get(writeKey) === batch) {
          reportedWriteErrorsRef.current.delete(writeKey);
        }
      });
      // Guarded: a throwing parent callback must not escape this catch
      // as an unhandled rejection (the write failure is already logged
      // by the queue drain path; the callback is only a notification).
      try { onWriteErrorRef.current?.(error); } catch { /* parent callback threw: swallowed */ }
    });
  };
  // The usershortcut property currently capturing a key assignment, if any.
  const [capturingShortcutKey, setCapturingShortcutKey] = useState<string | null>(null);
  // Enter/Space key whose press ASSIGNED a shortcut: its held repeats and
  // its keyup arrive after capture disarmed, when the assign BUTTON's
  // native activation would re-arm capture and overwrite the assignment
  // in a machine-gun loop. The button's key handlers check this ref.
  const assignKeyHeldRef = useRef<string | null>(null);
  // Load-failed image properties (key -> src that failed): a loadable-looking
  // src that fails to load falls back to the placeholder instead of a
  // broken glyph. Keyed by src so a changed image retries.
  const [failedImageSrcByKey, setFailedImageSrcByKey] = useState<Record<string, string>>({});
  const modalOpenPresent = useAnyModalOpen();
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
    attachWriteError(writeKey, wallpaperWrites
      .schedule(writeKey, () => invoke('monitor_update_property', { wallpaperId, propKey: key, propValue: val })));
    if (immediate) wallpaperWrites.flush(writeKey);
  };

  // Latest handleChange for the shortcut-capture handler (round-52):
  // the capture effect below subscribes once per arm and must invoke
  // the CURRENT render's handler (current wallpaperId/onPropertyChange),
  // not the closure captured when capture was armed.
  const handleChangeRef = useRef(handleChange);
  handleChangeRef.current = handleChange;

  const handleAdjustmentChange = (patch: Partial<UniversalAdjustments>, immediate = false) => {
    // Build on the latest local value so rapid ticks never overwrite each other.
    // Guarded plain copy (round-50): spread a per-field-safe copy of
    // adjustmentsRef (volume/speed/fitMode safe-read with defaults)
    // instead of the raw record — a null/foreign ref or a throwing
    // getter must not throw here or smuggle hostile fields into the
    // write; the patch then applies on the plain base.
    const next = { ...plainAdjustmentsCopy(adjustmentsRef.current), ...patch };
    adjustmentsRef.current = next;
    onAdjustmentChange(next);
    const writeKey = adjustmentWriteKey(wallpaperId);
    attachWriteError(writeKey, wallpaperWrites
      .schedule(writeKey, () => invoke('monitor_update_adjustments', { wallpaperId, adjustments: next })));
    if (immediate) wallpaperWrites.flush(writeKey);
  };

  // Key capture for usershortcut assignments: the next non-modifier keydown
  // writes "<modifiers>+<key>" to the property; Escape cancels the capture
  // (and is swallowed at capture phase so it cannot also close the drawer).
  // While the drawer is closed the inspector stays mounted (inert), so an
  // armed capture would keep listening globally: disarm it on close instead
  // of letting the next keypress anywhere assign the shortcut.
  useEffect(() => {
    if (!active) setCapturingShortcutKey(null);
  }, [active]);
  // A wallpaper switch reuses this inspector instance (no remount):
  // an armed capture belongs to the PREVIOUS wallpaper's property, so
  // disarm on wallpaperId change instead of assigning the next key
  // into the new wallpaper (round-52).
  useEffect(() => {
    setCapturingShortcutKey(null);
  }, [wallpaperId]);
  // A modal opening over the (still active) drawer disarms capture too:
  // the top layer owns the keyboard, and the next keydown belongs to it.
  useEffect(() => {
    if (modalOpenPresent) setCapturingShortcutKey(null);
  }, [modalOpenPresent]);
  useEffect(() => {
    // Null sentinel (round-54): an empty-string property key is a
    // valid armed capture — only `null` means "not capturing", so a
    // falsy check here would leave ''-keyed shortcuts unarmable.
    if (capturingShortcutKey === null || !active) return;
    const onKeyDown = (event: KeyboardEvent) => {
      // Hidden/unmounted capture target or a modal now on top: disarm
      // instead of hijacking this keydown into the shortcut. The capture
      // button unmounts when its property is condition-hidden (or the
      // inspector itself hides), and any open modal owns the key press.
      if (anyModalOpenInDom()
        || ![...document.querySelectorAll<HTMLElement>('[data-usershortcut-key]')]
          .some((el) => el.dataset.usershortcutKey === capturingShortcutKey)) {
        setCapturingShortcutKey(null);
        return;
      }
      // IME-composing keydowns are not a chosen shortcut yet: ignore them
      // (capture stays armed for the real key choice).
      if (event.isComposing || event.keyCode === 229) return;
      // Held-key auto-repeat must never re-fire an assignment: repeats of
      // the assigning press (and of modifier/dead presses that stayed
      // armed) are swallowed here, at capture phase, outright.
      if (event.repeat) {
        event.preventDefault();
        event.stopPropagation();
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setCapturingShortcutKey(null);
        return;
      }
      if (event.key === 'Control' || event.key === 'Shift' || event.key === 'Alt' || event.key === 'Meta'
        || event.key === 'AltGraph' || event.key === 'CapsLock' || event.key === 'NumLock'
        || event.key === 'ScrollLock' || event.key === 'Process') return;
      // Dead-key compositions and unidentified keys are not a chosen
      // shortcut: ignore them and stay armed for the real key choice.
      if (event.key === 'Dead' || event.key === 'Unidentified') return;
      event.preventDefault();
      event.stopPropagation();
      const keyName = event.key === ' ' ? 'space' : event.key.toLowerCase();
      const shortcut = [event.ctrlKey && 'ctrl', event.altKey && 'alt', event.shiftKey && 'shift', event.metaKey && 'meta', keyName]
        .filter(Boolean)
        .join('+');
      if (event.key === 'Enter' || event.key === ' ') assignKeyHeldRef.current = event.key;
      handleChangeRef.current(capturingShortcutKey, shortcut);
      setCapturingShortcutKey(null);
    };
    // Pointer focus change + window blur disarm (in addition to the
    // drawer-close/modal/keydown paths): a pointer press or focus move
    // away from the capture button ends the capture — the next keydown
    // belongs to whatever now has focus, not to this assignment. A press
    // ON the button itself is excluded (its click toggles capture) and
    // focus landing on the button is the armed state, not a move away.
    const onCaptureButton = (target: EventTarget | null): boolean => {
      try {
        return target instanceof Element
          && [...document.querySelectorAll<HTMLElement>('[data-usershortcut-key]')]
            .some((el) => el.dataset.usershortcutKey === capturingShortcutKey && (el === target || el.contains(target as Node)));
      } catch { return false; }
    };
    const disarmOnAway = (event: Event) => {
      if (!onCaptureButton(event.target)) setCapturingShortcutKey(null);
    };
    const onWindowBlur = () => setCapturingShortcutKey(null);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('pointerdown', disarmOnAway, true);
    document.addEventListener('focusin', disarmOnAway, true);
    window.addEventListener('blur', onWindowBlur);
    return () => {
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('pointerdown', disarmOnAway, true);
      document.removeEventListener('focusin', disarmOnAway, true);
      window.removeEventListener('blur', onWindowBlur);
    };
    // handleChange is recreated per render; the handler reaches the latest
    // via handleChangeRef (round-52), so the effect only re-subscribes on capture changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [capturingShortcutKey, active]);

  // Active group visibility for the render loop below: a `group` entry hides
  // every following property until the next `group`/`groupend` when its own
  // condition is false. Reinitialized per render and mutated only by the
  // sequential map, so a double render stays deterministic. Properties the
  // group condition itself reads stay visible (they are the section's
  // controls; hiding them would strand the section off with no way back on).
  let activeGroupVisible = true;
  let activeGroupRefs = new Set<string>();
  // Group members built ONCE per render in a single pass over
  // sortedProperties (key -> property lookup), then each group resolves
  // its condition refs by lookup in that map — the old per-group
  // `sortedProperties.filter(...)` rescanned every property per group
  // (O(groups × properties) on crafted project.json files).
  const propertyByKey = new Map<string, (typeof sortedProperties)[number]>();
  const groupRefsByKey = new Map<string, Set<string>>();
  for (const prop of sortedProperties) {
    if (!propertyByKey.has(prop.key)) propertyByKey.set(prop.key, prop);
    if ((prop.type as string) === 'group') {
      groupRefsByKey.set(prop.key, conditionPropNames(typeof prop.condition === 'string' ? prop.condition : undefined));
    }
  }
  const groupMembersByKey = new Map<string, Set<string>>();
  for (const [groupKey, groupRefs] of groupRefsByKey) {
    const members = new Set<string>();
    for (const ref of groupRefs) {
      if (propertyByKey.has(ref)) members.add(ref);
    }
    groupMembersByKey.set(groupKey, members);
  }

  // Guarded adjustment numerics (round-49, display clamping round-50):
  // a foreign adjustments object (non-numeric playbackSpeed/volume, a
  // throwing getter, a null record) must render with numeric
  // fallbacks instead of throwing on `.toFixed` or posing a
  // non-numeric slider value. The DISPLAYED values clamp to their
  // slider ranges — volume to [0, 1] (the % readout and thumb agree),
  // speed to the slider's own [0.1, max(2, speed)] range (a stored
  // speed above 2 still shows in full, per the slider's expanding
  // max; a below-min speed displays at the min it renders at).
  const safeVolume: number = ((): number => {
    try {
      const v: unknown = (adjustments as { volume?: unknown } | null | undefined)?.volume;
      const n = typeof v === 'number' && Number.isFinite(v) ? v : 1;
      return Math.min(1, Math.max(0, n));
    } catch { return 1; }
  })();
  const safePlaybackSpeed: number = ((): number => {
    try {
      const v: unknown = (adjustments as { playbackSpeed?: unknown } | null | undefined)?.playbackSpeed;
      const n = typeof v === 'number' && Number.isFinite(v) ? v : 1;
      return Math.min(Math.max(2, n), Math.max(0.1, n));
    } catch { return 1; }
  })();
  // Guarded fit mode (round-50): adjustments.fitMode read through the
  // validator — a null adjustments record, a throwing getter, or an
  // unknown spelling renders the 'fill' default instead of throwing
  // or posing a Dropdown value outside its options.
  const safeFitMode: FitMode = ((): FitMode => {
    try { return safeFitModeValue((adjustments as { fitMode?: unknown } | null | undefined)?.fitMode); } catch { return 'fill'; }
  })();
  // Guarded project type (round-50): a null/non-object project (or a
  // throwing `type` getter) simply is not a scene project.
  const isSceneProject: boolean = ((): boolean => {
    try {
      const t: unknown = (project as { type?: unknown } | null | undefined)?.type;
      return typeof t === 'string' && rustTrim(t).toLowerCase() === 'scene';
    } catch { return false; }
  })();

  return (
    <div className="property-inspector">
      {isSceneProject && (
        <section>
          <h4>Framing</h4>
          <Dropdown
            label="Scene fit mode"
            value={safeFitMode}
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
            <span className="property-value" aria-hidden="true">{Math.round(safeVolume * 100)}%</span>
          </span>
          <input
            type="range"
            className="slider"
            min={0}
            max={1}
            step={0.01}
            value={safeVolume}
            onChange={(e) => handleAdjustmentChange({ volume: Number(e.target.value) })}
            {...flushHandlers}
          />
        </label>
        <label className="property-field">
          <span className="property-row">
            <span>Playback Speed</span>
            <span className="property-value" aria-hidden="true">{safePlaybackSpeed.toFixed(2)}x</span>
          </span>
          <input
            type="range"
            className="slider"
            min={0.1}
            max={Math.max(2, safePlaybackSpeed)}
            step={0.05}
            value={safePlaybackSpeed}
            onChange={(e) => handleAdjustmentChange({ playbackSpeed: Number(e.target.value) })}
            {...flushHandlers}
          />
        </label>
      </section>

      {/* Auto-Generated project.json Properties */}
      {sortedProperties.length > 0 && <section>
        <h4>Wallpaper properties</h4>
        {sortedProperties.map((prop) => {
          const propType = prop.type as string;
          const isVisible = evaluatePropertyCondition(prop.condition, effectiveValues);

          // Group end is a pure layout marker (its condition, if any, does
          // not apply): it closes the section and renders nothing.
          if (propType === 'groupend') {
            activeGroupVisible = true;
            activeGroupRefs = new Set();
            return null;
          }
          if (propType === 'group') {
            activeGroupVisible = isVisible;
            // Token-based members from the once-per-render map above: a
            // key named inside a string literal in the group condition is
            // a value token, not a reference to that property.
            activeGroupRefs = groupMembersByKey.get(prop.key) ?? new Set<string>();
            if (!isVisible) return null;
            const groupLabel = resolveLocalizedText(prop.text, project) || prop.key;
            return (
              <div key={prop.key} className="property-group">
                {renderMarkdownLite(markdownPlainText(groupLabel) ? groupLabel : prop.key)}
              </div>
            );
          }
          if (!isVisible || (!activeGroupVisible && !activeGroupRefs.has(prop.key))) return null;

          const resolvedLabel = resolveLocalizedText(prop.text, project) || prop.key;
          // Fall back to the key when the STRIPPED label is empty (`** **`,
          // `[]()`): the pre-strip fallback above never fired for those,
          // leaving blank names.
          const label = markdownPlainText(resolvedLabel) ? resolvedLabel : prop.key;
          // Lazy plain label: only the aria-label branches (color, combo,
          // file/directory, usershortcut) need the markdown-stripped form;
          // computing it unconditionally rescanned every label on every
          // render for branches that never use it.
          const plainLabel = (propType === 'color' || propType === 'combo' || propType === 'file'
            || propType === 'scenetexture' || propType === 'directory' || propType === 'usershortcut')
            ? markdownPlainText(label) : '';
          // Guarded stored read (round-50): a null/non-object `values`
          // record or a throwing hasOwn/value getter degrades to the
          // definition value instead of throwing Object.hasOwn(null)
          // out of the render loop. Stored null/undefined still falls
          // through to prop.value via `??`, as before.
          const currentVal = ((): string | number | boolean | undefined => {
            // Single snapshot (round-54): the SAME per-render values
            // snapshot effectiveValues judged — never a fresh read of
            // the raw `values` record, which a per-read-varying getter
            // could answer differently than the conditions saw.
            let stored: unknown;
            try {
              if (Object.hasOwn(valuesSnapshot, prop.key)) {
                stored = valuesSnapshot[prop.key];
              }
            } catch { stored = undefined; }
            return ((stored ?? prop.value) as string | number | boolean | undefined);
          })();

          // Title entries are layout headings: display-only static text,
          // never an editable textbox. WE `text` entries are likewise
          // display-only descriptions — they routinely carry `"value": ""`,
          // which must not turn the description into an editable empty
          // box. Only the WE `textinput` spelling is an editable input.
          if (propType === 'title' || propType === 'text') {
            return (
              <div key={prop.key} className="property-group">
                {renderMarkdownLite(label)}
              </div>
            );
          }

          // Layout elements render as elements, not as a heading showing
          // the entry's key: a divider is a rule, an image is an image
          // (or a placeholder when its value is not a loadable URL — WE
          // values are install-relative paths the webview cannot fetch).
          if (propType === 'divider') {
            return <hr key={prop.key} className="property-divider" aria-hidden="true" />;
          }
          if (propType === 'image') {
            const imageAlt = markdownPlainText(resolveLocalizedText(prop.text, project));
            // WE image entries carry their image in the `image` field (the
            // `value` is typically ''), so read prop.image — currentVal's
            // empty value always produced the placeholder.
            const imageRaw = (prop as unknown as { image?: unknown }).image;
            const imageValue = typeof imageRaw === 'string' && imageRaw !== '' ? imageRaw : currentVal;
            const src = typeof imageValue === 'string' && /^(?:https?:|data:)/i.test(imageValue) ? imageValue : null;
            // Accessible-name fallback: a linked image with no text gets
            // its filename rather than an empty name (the link's name
            // would vanish entirely in a screen reader list).
            // data: URIs have no filename — deriving one from the base64
            // payload produced a gibberish accessible name; skip it there.
            const srcNameRaw = typeof imageValue === 'string' && imageValue !== '' && !/^data:/i.test(imageValue)
              ? (() => {
                  const base = imageValue.split(/[?#]/)[0].replace(/[\\/]+$/, '').split(/[\\/]/).pop() ?? '';
                  try { return decodeURIComponent(base); } catch { return base; }
                })()
              : '';
            // Trimmed alt fallback (round-54): a whitespace-only
            // filename (or %20-decoded padding) must not pose as the
            // accessible name — trim before the fallback chain so a
            // blank-after-trim name falls through to the placeholder.
            const srcName = srcNameRaw.trim();
            const effectiveAlt = imageAlt || srcName || 'Wallpaper image';
            // WE image entries carry an optional URL that opens on click:
            // wrap the image (or its placeholder) in a link when a safe one
            // is present, and render it plain otherwise.
            const rawUrl = (prop as unknown as { url?: unknown }).url;
            const linkHref = typeof rawUrl === 'string' ? markdownLinkHref(rawUrl) : null;
            const imageLoadFailed = !!src && failedImageSrcByKey[prop.key] === src;
            const imageEl = src && !imageLoadFailed
              ? <img className="property-image" src={src} alt={effectiveAlt}
                  onError={() => setFailedImageSrcByKey((prev) => (prev[prop.key] === src ? prev : { ...prev, [prop.key]: src }))} />
              : <div className="property-image-placeholder" role="img" aria-label={effectiveAlt} />;
            return linkHref
              ? <a key={prop.key} href={linkHref} target="_blank" rel="noreferrer" onClick={(e) => openExternalLink(e, linkHref)} onAuxClick={(e) => openExternalLink(e, linkHref)}>{imageEl}</a>
              : <React.Fragment key={prop.key}>{imageEl}</React.Fragment>;
          }

          if (prop.type === 'slider') {
            // safeNumber conversions (round-50): Symbol/throwing
            // min/max/step/precision degrade to fallbacks instead of
            // throwing Number() out of render.
            const min = safeNumber(prop.min, 0);
            const max = Math.max(min, safeNumber(prop.max, 100));
            const range = max - min;
            const stepRaw = safeNumber(prop.step, NaN);
            const step = Number.isFinite(stepRaw) && stepRaw > 0 ? stepRaw : (prop.fraction && range > 0 ? range / 100 : 1);
            // Shared sanitizeStoredValue (round-50): the displayed
            // slider value IS the normalized value conditions judge —
            // '' -> clamped 0, finite -> clamped, invalid/null ->
            // definition clamped or min.
            const sliderValue = sanitizeStoredValue(prop, currentVal) as number;
            // WE stores `precision` as decimal places + 1: display that many
            // fewer places (precision 2 = 1 place). Without the field, a
            // fraction slider shows 2 places and an integer slider none.
            const precisionRaw = safeNumber(safeFieldRead(prop, 'precision'), NaN);
            // Clamp to toFixed's 0..100 range: a huge precision value would
            // make toFixed throw a RangeError at render.
            const sliderDecimals = Number.isFinite(precisionRaw) && precisionRaw >= 1
              ? Math.min(100, Math.max(0, Math.floor(precisionRaw) - 1))
              : prop.fraction ? 2 : 0;
            return (
              <label key={prop.key} className="property-field">
                <span className="property-row">
                  <span>{renderMarkdownLite(label)}</span>
                  <span className="property-value" aria-hidden="true">
                    {sliderValue.toFixed(sliderDecimals)}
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
            // Shared sanitizeStoredValue (round-50): the checkbox
            // state is the same normalized bool conditions judge.
            const checked = sanitizeStoredValue(prop, currentVal) === true;
            return (
              <label key={prop.key} className="property-field property-row">
                <span>{renderMarkdownLite(label)}</span>
                <input
                  type="checkbox"
                  checked={checked}
                  onChange={(e) => handleChange(prop.key, e.target.checked)}
                />
              </label>
            );
          }

          if (prop.type === 'color') {
            // Shared sanitizeStoredValue (round-50): the picker shows
            // the same normalized color conditions judge (invalid ->
            // white '1 1 1' -> #ffffff; valid verbatim -> its hex).
            const colorDisplayValue = sanitizeStoredValue(prop, currentVal) ?? currentVal;
            return (
              <ColorPicker
                key={prop.key}
                label={renderMarkdownLite(label)}
                labelText={plainLabel}
                value={weColorToHex(String(colorDisplayValue))}
                onChange={(hex) => handleChange(prop.key, hexToWeColor(hex))}
              />
            );
          }

          if (prop.type === 'combo') {
            // Shared single-read snapshot (round-56): the SAME memo the
            // conditions sanitize judged — value+label read once per
            // generation into plain copies, backend-legal scalars only,
            // label-throwing/function-valued options dropped (see
            // snapshotComboOptions). A non-array read keeps the no-ruling
            // semantics below. (History: rounds 51-53 per-option guarded
            // snapshot lived inline here; round-56 hoisted it so the
            // picker and conditions share one read.)
            const comboSnap = comboOptionsByKey.get(prop.key);
            const comboOptions: Array<{ value: string | number | boolean; label: unknown }> = comboSnap?.options ?? [];
            const comboOptionsIsArray = comboSnap?.isArray ?? false;
            // Typed identity for combo values: `1` and `'1'` stringify
            // identically, so keying the Dropdown by String(value)
            // collapsed them (duplicate keys, the later one unreachable,
            // selection mapping back to the first). Encode each option
            // value as `${typeof}:${String(value)}` internally and map
            // back to the original typed value on select. Exact typed
            // duplicates dedupe first-position-wins with the LATER
            // option's data, keeping it reachable under the unique key.
            const typedComboKey = (v: unknown): string => `${typeof v}:${safeString(v)}`;
            const dedupedComboOptions: typeof comboOptions = [];
            const comboKeyIndex = new Map<string, number>();
            for (const option of comboOptions) {
              const key = typedComboKey(option.value);
              const existingIndex = comboKeyIndex.get(key);
              if (existingIndex === undefined) {
                comboKeyIndex.set(key, dedupedComboOptions.length);
                dedupedComboOptions.push(option);
              } else {
                dedupedComboOptions[existingIndex] = option;
              }
            }
            // Sanitize parity from the SNAPSHOT options only (round-55):
            // sanitizeStoredValue re-reads prop.options, so a
            // per-read-varying options getter could pair the display
            // value with a DIFFERENT option set than the picker renders
            // below (this snapshot). Match the stored/default scalar
            // against the deduped snapshot values instead — typed match
            // first, then string match, like the sanitize ruling; a
            // non-array options read keeps the no-ruling verbatim
            // scalar semantics sanitize uses for unreadable options.
            const comboDisplayValue: string | number | boolean = ((): string | number | boolean => {
              const scalarOfCombo = (v: unknown): string | number | boolean | undefined =>
                typeof v === 'string' || typeof v === 'boolean' || (typeof v === 'number' && Number.isFinite(v)) ? v : undefined;
              const matchSnapshot = (v: unknown): string | number | boolean | undefined => {
                const scalar = scalarOfCombo(v);
                if (scalar === undefined) return undefined;
                if (!comboOptionsIsArray) return scalar;
                const typed = dedupedComboOptions.find((o) => typeof o.value === typeof scalar && o.value === scalar);
                if (typed !== undefined) return typed.value;
                return dedupedComboOptions.find((o) => safeString(o.value) === safeString(scalar))?.value;
              };
              return matchSnapshot(currentVal) ?? matchSnapshot(safeFieldRead(prop, 'value')) ?? '';
            })();
            const currentTypedKey = typedComboKey(comboDisplayValue ?? '');
            const typedCurrentOption = dedupedComboOptions.find((o) => typedComboKey(o.value) === currentTypedKey);
            const stringCurrentOption = typedCurrentOption ?? dedupedComboOptions.find((o) => safeString(o.value) === safeString(comboDisplayValue));
            return (
              <div key={prop.key} className="property-field">
                <span>{renderMarkdownLite(label)}</span>
                <Dropdown label={plainLabel} value={stringCurrentOption ? typedComboKey(stringCurrentOption.value) : currentTypedKey}
                  options={dedupedComboOptions.map((option) => [typedComboKey(option.value), markdownPlainText(resolveLocalizedText(option.label as string | undefined, project) || safeString(option.value)) || safeString(option.value)])}
                  onChange={(value) => {
                    // Send the option's original (often numeric) value: the backend's
                    // enum encoding is numeric for combos, not the picker's string form.
                    const option = dedupedComboOptions.find((o) => typedComboKey(o.value) === value);
                    handleChange(prop.key, option ? option.value : value);
                  }} />
              </div>
            );
          }

          if (prop.type === 'file' || prop.type === 'scenetexture' || prop.type === 'directory') {
            // Sanitize parity (round-54): display the same normalized
            // value conditions judge (invalid stored -> definition
            // default, else '').
            const fileSanitized = sanitizeStoredValue(prop, currentVal);
            const fileValueText = fileSanitized ? safeString(fileSanitized) : '';
            // Trailing-separator values ('folder/') pop to '' — trim the
            // separator tail first, then fall back to the full value. A
            // separator-ONLY value ('/' root) has no name segment at all:
            // fall back to the placeholder instead of a blank-ish '/' label.
            const poppedName = fileValueText.replace(/[\\/]+$/, '').split(/[\\/]/).pop() ?? '';
            const rawDisplayName = poppedName || (!/^[\\/]+$/.test(fileValueText) ? fileValueText : '');
            // Raw name, never decodeURIComponent'd: the stored value is a
            // filesystem path segment, not a URL — decoding would rename
            // a file literally called "a%20b.png" to "a b.png".
            const fileDisplayName = rawDisplayName;
            return (
              <div key={prop.key} className="property-field">
                <span>{renderMarkdownLite(label)}</span>
                <button
                  type="button"
                  className="button"
                  aria-label={`Choose ${prop.type === 'directory' ? 'folder' : 'file'} for ${plainLabel}${fileValueText ? `: ${fileValueText}` : ''}`}
                  onClick={async () => {
                    try {
                      // WE fileType restricts the picker: "image"/"video"
                      // map to WE's extension lists; a MISSING fileType takes
                      // WE's default (image) filter, and an UNKNOWN one (e.g.
                      // "audio") also falls back to the image list — never a
                      // bogus bare extension like ".audio". Directories take
                      // no filter.
                      const rawFileType = (prop as unknown as { fileType?: unknown }).fileType;
                      const fileType = typeof rawFileType === 'string' ? rawFileType.trim().toLowerCase() : '';
                      const extensions = fileType === 'video'
                        ? ['webm', 'ogg', 'ogv']
                        : ['jpg', 'jpeg', 'jfif', 'png', 'bmp', 'gif', 'svg', 'webp'];
                      let selected: string | string[] | null;
                      try {
                        selected = await open({
                          directory: prop.type === 'directory',
                          multiple: false,
                          ...(prop.type !== 'directory' && extensions.length > 0
                            ? { filters: [{ name: fileType === 'video' ? 'Video' : 'Image', extensions }] }
                            : {}),
                        });
                      } catch (err) {
                        // The picker itself failed to open: dialog channel,
                        // no recovery re-list (nothing was written).
                        reportDialogError(err);
                        return;
                      }
                      if (typeof selected === 'string' && rustTrim(selected) !== '') {
                        const value = prop.type === 'scenetexture' || prop.type === 'directory'
                          ? relativizeToInstallDir(selected, installDir)
                          : selected;
                        handleChange(prop.key, value);
                      }
                    } catch (err) {
                      reportDialogError(err);
                    }
                  }}
                >
                  {fileDisplayName || (prop.type === 'directory' ? 'Choose Folder...' : 'Choose File...')}
                </button>
              </div>
            );
          }

          // User shortcuts are assignable: a button that captures the next
          // key combination and writes it as the property value (see the
          // capture effect above), instead of a display-only heading.
          if (propType === 'usershortcut') {
            const capturing = capturingShortcutKey === prop.key;
            // Sanitize parity (round-54): show the same normalized
            // shortcut conditions judge (invalid stored -> definition
            // default, else unassigned '' -> null here).
            const shortcutSanitized = sanitizeStoredValue(prop, currentVal);
            const assigned = typeof shortcutSanitized === 'string' && shortcutSanitized !== '' ? shortcutSanitized : null;
            return (
              <div key={prop.key} className="property-field">
                <span>{renderMarkdownLite(label)}</span>
                <button type="button" className="button" data-usershortcut-key={prop.key}
                  aria-label={`Assign shortcut for ${plainLabel}${capturing ? ' (press a key)' : assigned ? `: ${assigned}` : ''}`} aria-pressed={capturing}
                  onKeyDown={(e) => {
                    if (e.key !== 'Enter' && e.key !== ' ') return;
                    if (e.repeat) {
                      // Repeats only SUPPRESS when the assigning press armed
                      // the ref (capture handler, genuine first keydown):
                      // they must never ARM it — marking on any repeat made
                      // a held Space on the idle button suppress its own
                      // keyup activation, so the button could never fire.
                      if (assignKeyHeldRef.current === e.key) e.preventDefault();
                      return;
                    }
                    // A genuine first press reaching the button was NOT the
                    // assigning press (capture stopPropagation swallows
                    // that one before it arrives here): clear any stale
                    // ref so this press can activate the button normally.
                    assignKeyHeldRef.current = null;
                  }}
                  onKeyUp={(e) => {
                    if (assignKeyHeldRef.current === e.key) {
                      assignKeyHeldRef.current = null;
                      e.preventDefault();
                    }
                  }}
                  onClick={() => { assignKeyHeldRef.current = null; setCapturingShortcutKey(capturing ? null : prop.key); }}>
                  {capturing ? 'Press a key… (Esc to cancel)' : assigned ?? 'Assign shortcut'}
                </button>
              </div>
            );
          }

          // Only genuine text inputs (`textinput`) are editable here.
          // `text` descriptions returned above; every other layout/unknown
          // type is display-only static text — never a textbox a user
          // could type an arbitrary value into.
          if (propType !== 'textinput') {
            return (
              <div key={prop.key} className="property-group">
                {renderMarkdownLite(label)}
              </div>
            );
          }

          return (
            <label key={prop.key} className="property-field">
              <span>{renderMarkdownLite(label)}</span>
              <input
                type="text"
                className="button"
                // Shared sanitizeStoredValue (round-50): the textbox
                // shows the same normalized string conditions judge.
                value={String(sanitizeStoredValue(prop, currentVal) ?? '')}
                // Cap at the backend's 4096 code points in the handler
                // (maxLength counts UTF-16 units): an uncapped paste was
                // written, rejected, and silently discarded on blur.
                onChange={(e) => {
                  // Truncate by iterating code points with an early exit:
                  // a full spread materialized the WHOLE pasted string
                  // (unbounded) before slicing to the cap.
                  let truncated = '';
                  let codePoints = 0;
                  for (const ch of e.target.value) {
                    if (codePoints >= 4096) break;
                    truncated += ch;
                    codePoints += 1;
                  }
                  handleChange(prop.key, truncated, false);
                }}
                onBlur={flushWrites}
              />
            </label>
          );
        })}
      </section>}
    </div>
  );
};
