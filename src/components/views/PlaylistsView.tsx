// src/components/views/PlaylistsView.tsx
// View 3: "Unified Playlists & Rotation" View
import React, { useRef, useState, useSyncExternalStore } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { adjustmentWriteKey, propertyWriteKey, wallpaperWrites } from '../../lib/writeQueue';
import { isAnyPlaylistsBusy, setPlaylistsBusy, usePlaylistsBusy } from '../playlistsBusy';
import { save as saveDialog } from '@tauri-apps/plugin-dialog';
import { Download, Pencil, Plus, Save, Trash2, Upload } from 'lucide-react';
import { parseCanonicalAlbumSlug, useAppStore } from '../../store/useAppStore';
import { PLAYLIST_MODE_LABEL, ROTATION_INTERVALS, plural, rustTrim } from '../../lib/format';
import { CancelledError, confirmAction, toast } from '../../store/feedback';
import type { Playlist, PlaylistTransition, WallpaperItem, WallpaperPreset } from '../../types/ipc';
import { SectionTitle, ViewHeader } from '../ui';
import { PlaylistEditor, playlistIsValid, type PlaylistModeStash } from '../PlaylistEditor';

export interface PlaylistExportFile {
  format: 'truongpaper-playlists';
  version: 1;
  exportedAt: number;
  playlists: Playlist[];
  presets: WallpaperPreset[];
  albumSlugs: string[];
  /** Entries dropped by validation, so the import can tell the user instead of staying silent. */
  droppedPlaylists?: number;
  droppedPresets?: number;
  /** Separate drop causes (the totals above remain for compatibility):
   *  invalid entries, duplicate playlist ids, and valid presets skipped
   *  over the aggregate property budget are NOT invalid entries. */
  invalidPlaylists?: number;
  duplicatePlaylists?: number;
  invalidPresets?: number;
  duplicatePresets?: number;
  overBudgetPresets?: number;
  /** Album sections dropped by the parser: a present-but-non-array
   *  `albumSlugs` section counts as one invalid/dropped entry instead of
   *  vanishing silently (its dropped count used to read 0). */
  droppedAlbumSlugs?: number;
  invalidAlbumSlugs?: number;
}

const newPlaylistId = () =>
  typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `pl-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;

const isPlainRecord = (v: unknown): v is Record<string, unknown> =>
  !!v && typeof v === 'object' && !Array.isArray(v);

/** Import caps: a playlist export is small; anything past these is not one of ours. */
export const MAX_PLAYLIST_IMPORT_BYTES = 5 * 1024 * 1024;
const MAX_IMPORT_PLAYLISTS = 1000;
const MAX_IMPORT_PRESETS = 1000;
const MAX_IMPORT_ALBUMS = 1000;
const MAX_PLAYLIST_ITEMS = 1000;
/** Per-preset property cap, mirroring the other import caps in this file:
 *  `db::save_preset` imposes no count bound itself, but the frontend restore
 *  writes every property through its own IPC call, so an unbounded preset
 *  from a crafted file must not turn an import into unbounded live writes. */
const MAX_PRESET_PROPERTIES = 1000;
/** Aggregate property budget across one whole import: the per-preset cap
 *  alone would allow 1000 presets × 1000 properties of live writes. */
const MAX_IMPORT_PRESET_PROPERTIES_TOTAL = 100_000;
const MAX_NAME_CHARS = 128;
const MAX_ID_CHARS = 512;
const charCount = (s: string) => [...s].length;

/** Adjustment ranges as documented on `UniversalAdjustments` (backend-clamped there). */
const ADJUSTMENT_RANGES: Record<string, readonly [number, number]> = {
  volume: [0, 1], audioSensitivity: [0, 5], playbackSpeed: [0.1, 2], zoom: [0.5, 2],
  offsetX: [-1, 1], offsetY: [-1, 1], brightness: [-0.5, 0.5], contrast: [0.5, 2],
  saturation: [0, 2], hueShift: [-3.1415927410125732, 3.1415927410125732],
};
const FIT_MODES = ['fill', 'fit_blur', 'fit_black', 'stretch'];

/** Fully validate adjustments before any live write: known keys only, finite in-range numbers. */
const isValidAdjustments = (a: unknown): boolean => {
  if (!isPlainRecord(a)) return false;
  const allowed = new Set([...Object.keys(ADJUSTMENT_RANGES), 'muted', 'fitMode']);
  if (!Object.keys(a).every((k) => allowed.has(k))) return false;
  if ('muted' in a && typeof a.muted !== 'boolean') return false;
  if ('fitMode' in a && !FIT_MODES.includes(a.fitMode as string)) return false;
  return Object.entries(ADJUSTMENT_RANGES).every(([key, [lo, hi]]) =>
    !(key in a) || (typeof a[key] === 'number' && Number.isFinite(a[key]) && (a[key] as number) >= lo && (a[key] as number) <= hi));
};

/** Mirror the backend's scalar property rules (`validate_property_update`) so a bad entry
 *  is dropped up front instead of failing after earlier live writes have landed. */
const isValidPropertyValue = (key: string, v: unknown): boolean => {
  const trimmed = rustTrim(key);
  if (trimmed === '' || charCount(trimmed) > MAX_NAME_CHARS) return false;
  if (typeof v === 'string') return charCount(v) <= 4096;
  if (typeof v === 'boolean') return true;
  return typeof v === 'number' && Number.isFinite(v) && Math.abs(v) <= 3.4028234663852886e38;
};

/** Mirror the backend `u64` interval: an integer in u64 range (serde rejects
 *  fractions, negatives and out-of-range values at deserialize). The bound
 *  must reject >= 2^64 exactly: the nearest double below 2^64 rounds to
 *  2^64 itself, so a float comparison against 2^64-1 would let 2^64 through
 *  — compare in BigInt instead. */
const isValidIntervalSeconds = (v: unknown): boolean =>
  typeof v === 'number' && Number.isInteger(v) && v >= 0 && BigInt(v) < (1n << 64n);

/** Backend interval sanitize (`save_playlist` / read path): 0 (never) is
 *  preserved, any other value clamps into 10..86400. Parse paths apply the
 *  same clamp so an imported/stored out-of-range interval reads exactly as
 *  the backend would persist it instead of round-tripping a raw value. */
const clampIntervalSeconds = (v: number): number => (v === 0 ? 0 : Math.min(86400, Math.max(10, v)));

/** Backend transition-duration sanitize: finite values clamp to 0.3..3.0.
 *  The backend field is f32 (`duration_seconds: f32`), so a double in the
 *  f32-overflow window (>= f32::MAX + 2^103, where round-to-nearest-even
 *  yields infinity) deserializes there as non-finite and takes the 1.2
 *  fallback — check the f32 rounding, not just double finiteness, so a
 *  huge finite double reads 1.2 here exactly as the backend persists it
 *  instead of clamping to 3.0. */
const clampTransitionDurationSeconds = (v: number): number =>
  Number.isFinite(Math.fround(v)) ? Math.min(3.0, Math.max(0.3, v)) : 1.2;

/** Backend transition canonicalization (`IpcTransitionType::from_setting`):
 *  legacy spellings alias to their canonical names, and any other string
 *  falls back to the `liquid_glass` default — the save/read sanitize paths
 *  accept all of these instead of rejecting the whole playlist. */
const canonicalTransitionType = (t: string): PlaylistTransition['type'] => {
  const mapped = t === 'smooth_crossfade' ? 'crossfade' : t === 'liquid_glass_morph' ? 'liquid_glass' : t;
  return mapped === 'crossfade' || mapped === 'blur_dissolve' || mapped === 'liquid_glass' ? mapped : 'liquid_glass';
};

/** Playlist mode as the backend deserializes it (`PlaylistMode`): a bare
 *  variant string or the single-key unit map (`{"mixed": null}`); a MISSING
 *  mode takes the serde default (`mixed`) instead of invalidating the entry. */
const canonicalPlaylistMode = (m: unknown): Playlist['mode'] | null => {
  if (m === undefined) return 'mixed';
  if (typeof m === 'string') return m === 'photos_only' || m === 'workshop_only' || m === 'mixed' ? m : null;
  if (m && typeof m === 'object' && !Array.isArray(m)) {
    const entries = Object.entries(m as Record<string, unknown>)
      .filter(([, v]) => v !== undefined && typeof v !== 'function' && typeof v !== 'symbol');
    if (entries.length === 1 && entries[0]?.[1] === null) {
      const variant = entries[0][0];
      if (variant === 'photos_only' || variant === 'workshop_only' || variant === 'mixed') return variant;
    }
  }
  return null;
};

/** One playlist item in map form or serde seq form (`[kind]` /
 *  `[kind, wallpaperId]` — the internally-tagged enum's seq encoding the
 *  backend accepts), canonicalized with the workshop id Rust-trimmed. */
const canonicalPlaylistItem = (i: unknown): Playlist['items'][number] | null => {
  try {
    if (Array.isArray(i)) {
      if (i.length === 1 && i[0] === 'photo_api_draw') return { kind: 'photo_api_draw' };
      if (i.length === 2 && i[0] === 'workshop' && typeof i[1] === 'string') {
        const wallpaperId = rustTrim(i[1]);
        if (wallpaperId !== '' && !/^workshop:$/i.test(wallpaperId) && charCount(wallpaperId) <= MAX_ID_CHARS) return { kind: 'workshop', wallpaperId };
      }
      return null;
    }
    if (!isPlainRecord(i)) return null;
    if (i.kind === 'photo_api_draw') return { kind: 'photo_api_draw' };
    if (i.kind === 'workshop' && typeof i.wallpaperId === 'string') {
      const wallpaperId = rustTrim(i.wallpaperId);
      if (wallpaperId !== '' && !/^workshop:$/i.test(wallpaperId) && charCount(wallpaperId) <= MAX_ID_CHARS) return { kind: 'workshop', wallpaperId };
    }
    return null;
  } catch { return null; }
};

/** Canonicalize one imported playlist the way the backend's serde +
 *  `save_playlist` sanitize accept it: map form or seq form
 *  (`[playlistId, name, mode, intervalSeconds, items, transition]`, missing
 *  trailing fields taking their defaults), missing `mode` → `mixed`,
 *  missing `intervalSeconds` → 900 (its serde default), legacy/unknown
 *  transition spellings canonicalized via `canonicalTransitionType`, and a
 *  seq-form transition (`[type, durationSeconds]`) accepted. Anything the
 *  backend would reject at deserialize/save (blank/over-cap id or name,
 *  wrong-typed interval, empty/over-cap items, no mode-allowed item,
 *  malformed transition) reads null instead. */
const canonicalizePlaylist = (p: unknown): Playlist | null => {
  try {
    let rec: Record<string, unknown> | null = null;
    if (Array.isArray(p)) {
      if (p.length > 6) return null;
      rec = {};
      (['playlistId', 'name', 'mode', 'intervalSeconds', 'items', 'transition'] as const)
        .forEach((key, index) => { if (index < p.length) rec![key] = p[index]; });
    } else if (isPlainRecord(p)) {
      rec = p;
    } else {
      return null;
    }
    const rawId = rec.playlistId;
    const rawName = rec.name;
    if (typeof rawId !== 'string' || typeof rawName !== 'string') return null;
    const playlistId = rustTrim(rawId);
    const name = rustTrim(rawName);
    if (playlistId === '' || charCount(playlistId) > MAX_ID_CHARS) return null;
    if (name === '' || charCount(name) > MAX_NAME_CHARS) return null;
    const mode = canonicalPlaylistMode(rec.mode);
    if (!mode) return null;
    let intervalSeconds = 900;
    if (rec.intervalSeconds !== undefined) {
      if (!isValidIntervalSeconds(rec.intervalSeconds)) return null;
      intervalSeconds = clampIntervalSeconds(rec.intervalSeconds as number);
    }
    const rawItems = rec.items;
    if (!Array.isArray(rawItems) || rawItems.length === 0 || rawItems.length > MAX_PLAYLIST_ITEMS) return null;
    const items: Playlist['items'] = [];
    for (const rawItem of rawItems) {
      const item = canonicalPlaylistItem(rawItem);
      if (!item) return null;
      items.push(item);
    }
    // Mirror `save_playlist`: at least one item the mode actually allows
    // (photos_only needs a photo draw; workshop_only needs a workshop item).
    if (!items.some((i) => mode === 'mixed' ? true : mode === 'photos_only' ? i.kind === 'photo_api_draw' : i.kind === 'workshop')) return null;
    let transition: Playlist['transition'];
    const rawTransition = rec.transition;
    if (rawTransition !== undefined && rawTransition !== null) {
      let typeRaw: unknown;
      let durationRaw: unknown;
      if (Array.isArray(rawTransition)) {
        if (rawTransition.length > 2) return null;
        typeRaw = rawTransition[0];
        durationRaw = rawTransition[1];
      } else if (isPlainRecord(rawTransition)) {
        typeRaw = rawTransition.type;
        durationRaw = rawTransition.durationSeconds;
      } else {
        return null;
      }
      if (typeof typeRaw !== 'string' || typeof durationRaw !== 'number' || !Number.isFinite(durationRaw)) return null;
      transition = { type: canonicalTransitionType(typeRaw), durationSeconds: clampTransitionDurationSeconds(durationRaw) };
    }
    return {
      playlistId,
      name,
      mode,
      intervalSeconds,
      items,
      ...(transition ? { transition } : {}),
    };
  } catch { return null; }
};

const isValidPlaylist = (p: unknown): p is Playlist => canonicalizePlaylist(p) !== null;

const isValidPreset = (p: unknown): p is WallpaperPreset => {
  // Exception-safe (a throwing getter / hostile properties map must read
  // as invalid, never throw out of the export validity scan).
  try {
    return isPlainRecord(p) &&
      typeof p.presetId === 'string' && rustTrim(p.presetId) !== '' &&
      typeof p.wallpaperId === 'string' && rustTrim(p.wallpaperId) !== '' && !/^workshop:$/i.test(rustTrim(p.wallpaperId)) &&
      typeof p.name === 'string' && rustTrim(p.name) !== '' && charCount(rustTrim(p.name)) <= MAX_NAME_CHARS &&
      isPlainRecord(p.properties) &&
      Object.keys(p.properties).length <= MAX_PRESET_PROPERTIES &&
      Object.entries(p.properties).every(([k, v]) => isValidPropertyValue(k, v)) &&
      isValidAdjustments(p.adjustments);
  } catch { return false; }
};

/** Slug form used everywhere albums are compared: the backend
 *  `parse_album_slug` canonicalization (the literal frontend port in the
 *  store): query/fragment cut, trailing-slash strip, segment after the
 *  last `/album/` (else after the last `/`), Rust-trim + lowercase. The
 *  old trim+lowercase-only form missed the duplicate check against a
 *  stored canonical slug when the file carried a URL (or vice versa),
 *  burning a redundant `addAlbum` (and its rate limiter) and
 *  double-counting the import. Non-canonicalizable inputs keep the old
 *  trimmed/lowercased form so comparisons stay total. */
export const normalizeAlbumSlug = (slug: string): string =>
  parseCanonicalAlbumSlug(slug) ?? rustTrim(slug).toLowerCase();

/** Canonical wallpaper-id MATCH key (round-49): every spelling of the
 *  same workshop wallpaper compares equal — Rust-trimmed, an optional
 *  `workshop:` prefix stripped, and purely numeric ids compared by
 *  value (leading zeros dropped, so `workshop:00123`, `00123` and `123`
 *  are one wallpaper). Non-numeric ids keep their trimmed spelling
 *  (prefix-stripped) so local ids still match themselves. */
const canonicalWallpaperIdKey = (id: unknown): string | null => {
  try {
    if (typeof id !== 'string') return null;
    let key = rustTrim(id);
    if (key === '') return null;
    if (/^workshop:/i.test(key)) key = rustTrim(key.slice('workshop:'.length));
    if (key === '') return null;
    if (/^\d+$/.test(key)) key = key.replace(/^0+(?=\d)/, '');
    return key;
  } catch { return null; }
};

/** Canonical numeric wallpaper-id VALUE for import parse (round-49,
 *  backend-resolvable spelling round-50): a purely numeric id
 *  (optionally `workshop:`-prefixed) is rewritten to the canonical
 *  `workshop:<digits>` spelling with leading zeros dropped, so the
 *  value written into an export file / downstream raw-id writes
 *  (`monitor_update_property`, preset save) resolves in the backend:
 *  its canonical-workshop equivalence requires the `workshop:` prefix
 *  (`canonical_workshop_wallpaper_id` strips exactly that prefix), so
 *  a BARE numeric spelling never equates with the stored
 *  `workshop:<id>` row there — bare numeric is only safe for the
 *  frontend-internal match key above. Any other id keeps its trimmed
 *  spelling. */
const canonicalWallpaperIdValue = (id: string): string | null => {
  try {
    const trimmed = rustTrim(id);
    // Mirror canonicalWallpaperIdKey's remainder-trim: the numeric check
    // runs on the RUST-TRIMMED remainder after any `workshop:` prefix, so
    // `workshop: 00123` (space after the colon) canonicalizes exactly like
    // `workshop:00123` instead of keeping its padded spelling.
    let remainder = trimmed;
    if (/^workshop:/i.test(remainder)) remainder = rustTrim(remainder.slice('workshop:'.length));
    // Non-numeric ids mirror canonicalWallpaperIdKey exactly: the
    // (case-insensitive) `workshop:` prefix is stripped and the
    // remainder Rust-trimmed, so `Workshop:  local-1 ` values to
    // `local-1` — the same key the match side compares by. An EMPTY
    // remainder (`workshop:`, `workshop:  `, or a blank id) is invalid
    // and values to null — never '' (an empty id would pose as a
    // usable pick/preset downstream and miss every stored row).
    if (remainder === '') return null;
    return /^\d+$/.test(remainder) ? `workshop:${remainder.replace(/^0+(?=\d)/, '')}` : remainder;
  } catch { return typeof id === 'string' && id !== '' ? id : null; }
};

/** Shape-guarded trimmed playlist id for STORE entries during import: a
 *  null / partial / throwing-getter entry (foreign seeded state) yields
 *  null instead of a TypeError from `rustTrim(entry.playlistId)` — the
 *  import loops skip such entries (counted) rather than losing the whole
 *  import summary. An empty trimmed id also reads as malformed (null
 *  OR '' both fail the caller's `!id` check). Seq-form store entries
 *  (round-49) resolve their id through `canonicalizePlaylist` (else the
 *  raw seq head) so an existing seq-form playlist is FOUND by the
 *  import prompt/live recheck instead of reading as malformed. */
const safeTrimmedPlaylistId = (entry: unknown): string | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    if (Array.isArray(entry)) {
      try {
        const canonical = canonicalizePlaylist(entry);
        if (canonical) return rustTrim(canonical.playlistId) || null;
      } catch { /* fall through to the raw seq head */ }
      try {
        const head: unknown = entry[0];
        return typeof head === 'string' ? rustTrim(head) || null : null;
      } catch { return null; }
    }
    const id = (entry as { playlistId?: unknown }).playlistId;
    return typeof id === 'string' ? rustTrim(id) : null;
  } catch { return null; }
};

/** Shape-guarded normalized album slug for STORE entries during import
 *  (see safeTrimmedPlaylistId): null/partial/throwing entries yield null
 *  instead of a TypeError from `normalizeAlbumSlug(entry.albumSlug)`. */
const safeStoredAlbumSlug = (entry: unknown): string | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    const slug = (entry as { albumSlug?: unknown }).albumSlug;
    return typeof slug === 'string' ? normalizeAlbumSlug(slug) : null;
  } catch { return null; }
};

/** Guarded JSON stringify for draft/store reconciliation: a circular or
 *  throwing-getter value yields undefined instead of throwing out of the
 *  save/open handlers (where it would escape as an unhandled rejection). */
const safeJsonStringify = (value: unknown): string | undefined => {
  try { return JSON.stringify(value); } catch { return undefined; }
};
/** Guarded error-message extraction for catch blocks: a throwing
 *  `message` getter or throwing String()/toString must never escape the
 *  catch (losing the Undo offer / import summary / rollback disclosure)
 *  — try the message, then String(err), then a generic fallback. */
const safeErrorMessageText = (err: unknown): string => {
  try {
    if (err instanceof Error) {
      try {
        const message: unknown = err.message;
        if (typeof message === 'string' && message.trim() !== '') return message;
      } catch { /* fall through to String(err) */ }
    }
  } catch { /* fall through to String(err) */ }
  try {
    const text = String(err);
    if (typeof text === 'string' && text.trim() !== '') return text;
  } catch { /* generic fallback below */ }
  return 'Unknown error';
};
/** Guarded tagged-count read (missingKeys/duplicateKeys on a thrown
 *  preset error): a throwing getter for the count must not escape the
 *  import's per-preset catch and lose the whole summary — an unreadable
 *  or non-number count reads as 0. */
const readTaggedCount = (err: unknown, key: string): number => {
  try {
    if (!err || typeof err !== 'object') return 0;
    const value: unknown = (err as Record<string, unknown>)[key];
    return typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : 0;
  } catch { return 0; }
};
const cloneViaJson = <T,>(value: T): T => {
  const text = safeJsonStringify(value);
  if (text === undefined) return value;
  try { return JSON.parse(text) as T; } catch { return value; }
};
/** Shape-guarded stored-playlist lookup: a non-array list (foreign seeded
 *  state) reads as "no such playlist" (exists === false), and a
 *  null/partial/throwing-getter entry is skipped instead of throwing a
 *  TypeError out of `.find`/`.some` in the draft handlers. */
const storedPlaylistsList = (): unknown[] | null => {
  try {
    const list = useAppStore.getState().playlists;
    return Array.isArray(list) ? list : null;
  } catch { return null; }
};
const findStoredPlaylist = (playlistId: unknown): unknown => {
  try {
    if (typeof playlistId !== 'string') return undefined;
    // Trim-equivalent match (rustTrim BOTH sides): a padded draft id must
    // find a padded stored id (and vice versa) — an exact compare missed
    // the store copy, so the save reconciliation read it as deleted/new.
    let targetId: string;
    try { targetId = rustTrim(playlistId); } catch { return undefined; }
    if (targetId === '') return undefined;
    const list = storedPlaylistsList();
    if (!list) return undefined;
    return list.find((entry) => {
      try {
        // Seq-aware (round-50): seq-form store entries carry no
        // `playlistId` property — resolve through
        // safeTrimmedPlaylistId (canonicalizePlaylist / raw seq head)
        // so a seq-form stored playlist is FOUND here (draft-open
        // existence + save reconciliation) instead of reading as
        // deleted/new.
        return safeTrimmedPlaylistId(entry) === targetId;
      } catch { return false; }
    });
  } catch { return undefined; }
};
const storedPlaylistExists = (playlistId: unknown): boolean => findStoredPlaylist(playlistId) !== undefined;

/** Render snapshot for one STORE playlist entry: a null/partial/
 *  throwing-getter entry (foreign seeded state) must never throw the
 *  row render (the error boundary would replace the tab's repair UI).
 *  Entries without a string id carry no Edit/Delete target and are
 *  filtered out; every other field degrades to a default read in its
 *  own guarded pass, and items keep only plain valid picks. */
const snapshotPlaylistRow = (entry: unknown): Playlist | null => {
  try {
    if (!entry || typeof entry !== 'object') return null;
    // Canonicalize FIRST (round-49): a fully valid entry in ANY accepted
    // spelling (seq-form playlist/items `['workshop', id]` / seq
    // transition, object-form mode `{photos_only: null}`) snapshots to
    // its canonical copy, reaching `canonicalizePlaylist` parity
    // instead of degrading seq items/transition/object-mode away. The
    // guarded snapshot below remains the fallback for partial entries
    // the canonicalizer rejects (blank name, bad interval, over-cap),
    // which still render repairable rows.
    try {
      const canonical = canonicalizePlaylist(entry);
      if (canonical) return canonical;
    } catch { /* fall through to the guarded snapshot */ }
    const rec = entry as { playlistId?: unknown; name?: unknown; mode?: unknown; intervalSeconds?: unknown; items?: unknown; transition?: unknown };
    // Seq-form field extraction (canonicalizer-rejected partials): the
    // `[playlistId, name, mode, intervalSeconds, items, transition]`
    // positions, each read guarded like the map fields below.
    const seqField = (index: number): unknown => {
      try { return Array.isArray(entry) ? entry[index] : undefined; } catch { return undefined; }
    };
    let rawId: unknown;
    try { rawId = Array.isArray(entry) ? seqField(0) : rec.playlistId; } catch { return null; }
    if (typeof rawId !== 'string' || rustTrim(rawId) === '') return null;
    let name: unknown;
    try { name = Array.isArray(entry) ? seqField(1) : rec.name; } catch { name = undefined; }
    let mode: unknown;
    try { mode = Array.isArray(entry) ? seqField(2) : rec.mode; } catch { mode = undefined; }
    let intervalSeconds: unknown;
    try { intervalSeconds = Array.isArray(entry) ? seqField(3) : rec.intervalSeconds; } catch { intervalSeconds = undefined; }
    let rawItems: unknown;
    try { rawItems = Array.isArray(entry) ? seqField(4) : rec.items; } catch { rawItems = undefined; }
    const items: Playlist['items'] = [];
    try {
      if (Array.isArray(rawItems)) {
        for (const item of rawItems) {
          // Backend item cap: stop collecting past the limit (the row
          // truncates there too) instead of building an unbounded list.
          if (items.length >= MAX_PLAYLIST_ITEMS) break;
          try {
            // Canonical item parity (round-49): map form AND seq form
            // (`['workshop', id]` / `['photo_api_draw']`) canonicalize
            // alike — blank-after-trim and over-cap (>512 chars)
            // workshop ids canonicalize to null and drop instead of
            // being kept as dead items the save path would reject.
            const canonicalItem = canonicalPlaylistItem(item);
            if (canonicalItem) items.push(canonicalItem);
          } catch { /* skip the malformed item */ }
        }
      }
    } catch { /* unreadable items read as empty */ }
    let transition: Playlist['transition'];
    try {
      const rawTransition: unknown = Array.isArray(entry) ? seqField(5) : rec.transition;
      // Seq-form transition parity (round-49): `[type, durationSeconds]`
      // reads like the map form below.
      let typeRaw: unknown;
      let durationRaw: unknown;
      if (Array.isArray(rawTransition)) {
        typeRaw = rawTransition[0];
        durationRaw = rawTransition[1];
      } else if (rawTransition && typeof rawTransition === 'object') {
        const tr = rawTransition as { type?: unknown; durationSeconds?: unknown };
        typeRaw = tr.type;
        durationRaw = tr.durationSeconds;
      }
      // Backend sanitize parity: legacy transition spellings
      // canonicalize (smooth_crossfade -> crossfade,
      // liquid_glass_morph -> liquid_glass, unknown -> liquid_glass)
      // instead of dropping the transition outright.
      if (typeof typeRaw === 'string'
        && typeof durationRaw === 'number' && Number.isFinite(durationRaw)) {
        transition = { type: canonicalTransitionType(typeRaw), durationSeconds: clampTransitionDurationSeconds(durationRaw) };
      }
    } catch { transition = undefined; }
    // Backend read-sanitize parity (`playlist_from_row`): name is
    // Rust-trimmed and capped at 128 chars with an "Untitled" fallback
    // for a blank/non-string stored name; the interval must be an
    // integer >= 0 (u64 range) or it reads as 0, and a valid nonzero
    // interval clamps into the backend's 10..86400 range (0 preserved);
    // items are capped at the backend limit; and a mode none of the
    // surviving items is allowed in falls back to mixed (only when
    // items are non-empty).
    let safeName = 'Untitled';
    try {
      if (typeof name === 'string') {
        const trimmedName = rustTrim(name);
        if (trimmedName !== '') safeName = [...trimmedName].slice(0, MAX_NAME_CHARS).join('');
      }
    } catch { safeName = 'Untitled'; }
    const safeItems = items.length > MAX_PLAYLIST_ITEMS ? items.slice(0, MAX_PLAYLIST_ITEMS) : items;
    // Object-form mode parity (round-49): `{photos_only: null}` reads
    // as its variant (a missing/invalid mode still falls back to mixed
    // in this partial-entry snapshot).
    // Guarded (round-52): a mode object whose entries throw (hostile
    // `Object.entries` getter) must fall back to mixed here instead of
    // escaping snapshotPlaylistRow's callers as a filtered-out row.
    const safeMode: Playlist['mode'] = ((): Playlist['mode'] => {
      try { return canonicalPlaylistMode(mode) ?? 'mixed'; } catch { return 'mixed'; }
    })();
    const effectiveMode: Playlist['mode'] = safeItems.length > 0
      && !safeItems.some((i) => safeMode === 'mixed' ? true : safeMode === 'photos_only' ? i.kind === 'photo_api_draw' : i.kind === 'workshop')
      ? 'mixed'
      : safeMode;
    return {
      playlistId: rustTrim(rawId),
      name: safeName,
      mode: effectiveMode,
      intervalSeconds: isValidIntervalSeconds(intervalSeconds) ? clampIntervalSeconds(intervalSeconds as number) : 0,
      items: safeItems,
      ...(transition ? { transition } : {}),
    };
  } catch { return null; }
};

/** Shape-guarded playlist rows for render: the yielded prefix survives
 *  a mid-array throw (like the handlers' distrust), and iteration is
 *  bounded so a foreign infinite list cannot freeze the tab. */
const safePlaylistRows = (list: unknown): Playlist[] => {
  const out: Playlist[] = [];
  // Dedupe first-wins by trimmed id: duplicate-id store entries rendered
  // twice with the same key (and duplicate Edit/Delete targets).
  const seenIds = new Set<string>();
  try {
    if (!Array.isArray(list)) return out;
    let examined = 0;
    for (const entry of list) {
      examined += 1;
      if (examined > 10_000) break;
      const row = snapshotPlaylistRow(entry);
      if (!row) continue;
      let dedupeKey = '';
      try { dedupeKey = rustTrim(row.playlistId); } catch { dedupeKey = ''; }
      if (dedupeKey) {
        if (seenIds.has(dedupeKey)) continue;
        seenIds.add(dedupeKey);
      }
      out.push(row);
    }
  } catch { /* preserve the yielded prefix */ }
  return out;
};

export function parsePlaylistExport(raw: string): PlaylistExportFile {
  const data = JSON.parse(raw.replace(/^\uFEFF/, '')) as Partial<PlaylistExportFile> | null;
  // Null / non-object roots (a bare `null`, number, string, or array file)
  // get the intended validation error, not a TypeError reading `.format`.
  if (!data || typeof data !== 'object' || Array.isArray(data)
    || data.format !== 'truongpaper-playlists' || !Array.isArray(data.playlists)) {
    throw new Error('Not a TruongPaper playlist export file');
  }
  if (data.playlists.length > MAX_IMPORT_PLAYLISTS) throw new Error(`Too many playlists in the file (limit ${MAX_IMPORT_PLAYLISTS})`);
  if (Array.isArray(data.presets) && data.presets.length > MAX_IMPORT_PRESETS) throw new Error(`Too many presets in the file (limit ${MAX_IMPORT_PRESETS})`);
  if (Array.isArray(data.albumSlugs) && data.albumSlugs.length > MAX_IMPORT_ALBUMS) throw new Error(`Too many albums in the file (limit ${MAX_IMPORT_ALBUMS})`);
  // Normalize ids/names the way the backend trims them, and dedupe by trimmed playlist id.
  const validPlaylistsRaw: Playlist[] = data.playlists
    .map((p) => canonicalizePlaylist(p))
    .filter((p): p is Playlist => p !== null);
  const seenIds = new Set<string>();
  const playlists: Playlist[] = [];
  for (const p of validPlaylistsRaw) {
    const playlistId = rustTrim(p.playlistId);
    if (seenIds.has(playlistId)) continue;
    seenIds.add(playlistId);
    // Imported workshop picks rewrite to the backend-resolvable
    // `workshop:<canonical digits>` spelling (round-50): a bare or
    // zero-padded numeric id would miss the stored `workshop:<id>`
    // row in backend raw-id writes. A pick whose id canonicalizes to
    // null (`workshop:` with an empty remainder) invalidates the
    // whole playlist — it is dropped (counted below), never imported
    // with an empty-string id.
    const mappedItems: Playlist['items'] = [];
    let itemsInvalid = false;
    for (const i of p.items) {
      if (i.kind === 'workshop') {
        const canonicalId = canonicalWallpaperIdValue(i.wallpaperId);
        if (canonicalId === null) { itemsInvalid = true; break; }
        mappedItems.push({ kind: 'workshop', wallpaperId: canonicalId });
      } else {
        mappedItems.push(i);
      }
    }
    if (itemsInvalid) continue;
    // Item cap rechecked on the REWRITTEN list (round-56): the count the
    // backend save path judges is the rewritten items', so a rewritten
    // list past the cap drops here (counted with the other drops below)
    // instead of reaching import only to be refused at save.
    if (mappedItems.length === 0 || mappedItems.length > MAX_PLAYLIST_ITEMS) continue;
    playlists.push({
      ...p,
      playlistId,
      name: rustTrim(p.name),
      items: mappedItems,
    });
  }
  // A present-but-non-array section is CORRUPT, not empty: coercing it to
  // [] made its dropped count read 0 and the section vanish silently.
  // Count it as one invalid/dropped entry so the import can disclose it.
  const invalidPresetsSection = (data.presets !== undefined && !Array.isArray(data.presets)) ? 1 : 0;
  const invalidAlbumsSection = (data.albumSlugs !== undefined && !Array.isArray(data.albumSlugs)) ? 1 : 0;
  const rawPresets = Array.isArray(data.presets) ? data.presets : [];
  // Trim ids/names like playlists above: padded values would miss their wallpaper
  // lookup (and the duplicate-name check) downstream.
  const validPresets: WallpaperPreset[] = rawPresets.filter(isValidPreset).flatMap((p) => {
    const wallpaperId = canonicalWallpaperIdValue(p.wallpaperId);
    return wallpaperId === null ? [] : [{ ...p, presetId: rustTrim(p.presetId), wallpaperId, name: rustTrim(p.name) }];
  });
  // Dedupe by trimmed presetId (first wins, playlist parity): exact and
  // padded duplicates count as dropped, never invalid.
  const seenPresetIds = new Set<string>();
  const dedupedPresets = validPresets.filter((p) => {
    if (seenPresetIds.has(p.presetId)) return false;
    seenPresetIds.add(p.presetId);
    return true;
  });
  // Aggregate budget: stop admitting presets once the total property count
  // would exceed the cap (the rest count as dropped, like invalid ones).
  let totalPresetProperties = 0;
  const presets = dedupedPresets.filter((p) => {
    const count = Object.keys(p.properties).length;
    if (totalPresetProperties + count > MAX_IMPORT_PRESET_PROPERTIES_TOTAL) return false;
    totalPresetProperties += count;
    return true;
  });
  const seenSlugs = new Set<string>();
  // Canonical-null slugs are DROPPED (round-55): normalizeAlbumSlug's
  // trimmed/lowercase fallback kept an unparseable slug ('a--b', '!!!',
  // a trailing '/album/') as a usable albumSlugs entry that addAlbum
  // would reject downstream — parseCanonicalAlbumSlug's null is the
  // drop verdict, and the droppedAlbumSlugs count below (raw length
  // minus kept) discloses it like every other per-entry drop.
  const albumSlugs = (Array.isArray(data.albumSlugs) ? data.albumSlugs : [])
    .filter((s): s is string => typeof s === 'string')
    .map((s) => parseCanonicalAlbumSlug(s))
    .filter((s): s is string => s !== null && s !== '' && !seenSlugs.has(s) && (seenSlugs.add(s), true));
  return {
    format: 'truongpaper-playlists',
    version: 1,
    exportedAt: Number(data.exportedAt ?? Date.now()),
    playlists,
    presets,
    albumSlugs,
    droppedPlaylists: data.playlists.length - playlists.length,
    droppedPresets: invalidPresetsSection + (rawPresets.length - presets.length),
    invalidPlaylists: data.playlists.length - validPlaylistsRaw.length,
    duplicatePlaylists: validPlaylistsRaw.length - playlists.length,
    invalidPresets: invalidPresetsSection + (rawPresets.length - validPresets.length),
    // Trimmed-presetId duplicates (valid-but-deduped, like duplicate
    // playlists): counted separately so the import summary can disclose
    // them in EVERY mix, not only when nothing else dropped.
    duplicatePresets: validPresets.length - dedupedPresets.length,
    overBudgetPresets: dedupedPresets.length - presets.length,
    droppedAlbumSlugs: invalidAlbumsSection + ((Array.isArray(data.albumSlugs) ? data.albumSlugs.length : 0) - albumSlugs.length),
    invalidAlbumSlugs: invalidAlbumsSection,
  };
}

export interface PlaylistsDraftState { draft: Playlist | null; original: Playlist | null; stash?: PlaylistModeStash | null; existed?: boolean }

/**
 * The live draft object, module-level so an async completion belonging to a
 * since-unmounted instance (tab switch remounts this view) re-reads the
 * CURRENT draft identity instead of its own frozen per-instance ref: a
 * completion must never close a newer draft opened by the remounted instance
 * just because the dead instance's frozen ref still matched its start object.
 * Every instance writes it on render; only one PlaylistsView is ever mounted.
 */
const livePlaylistsDraftRef: { current: Playlist | null } = { current: null };

type SliceStateLike = { loaded: boolean; loadFailed: boolean; playlistsLoaded: boolean } & Record<string, unknown>;
const sliceBooleanFlag = (rec: Record<string, unknown>, names: readonly string[]): boolean | undefined => {
  for (const name of names) {
    // Per-field guarded read: a throwing getter for ONE flag name skips
    // to the next candidate instead of throwing out of the selector /
    // gate that consulted it (render and the export/import gates must
    // degrade to the fallback flag, never crash).
    let value: unknown;
    try { value = rec?.[name]; } catch { continue; }
    if (typeof value === 'boolean') return value;
    if (typeof value === 'string') {
      const v = value.trim().toLowerCase();
      if (v === 'ready' || v === 'loaded' || v === 'success' || v === 'succeeded') return true;
      if (v === 'failed' || v === 'error' || v === 'failure') return false;
    }
  }
  return undefined;
};
/**
 * Export/import need the albums and presets slices loaded SUCCESSFULLY, not
 * just `playlistsLoaded`: those slices soft-fail to empty in the store's
 * full load (a failed `photo_list_albums` / `wallpaper_list_presets` leaves
 * `savedAlbums`/`presetsByWallpaper` empty/stale while `loaded` is true), so
 * an export gated only on playlists would silently omit those sections and
 * an import's existing-album/preset checks would miss entries. Per-slice
 * loaded/failed flags win when the store exposes them; otherwise fall back
 * to the general `loaded && !loadFailed` gate. The global `!loadFailed`
 * is required conjunctively either way (see below).
 */
const ALBUMS_LOADED_FLAG_NAMES: readonly string[] = ['savedAlbumsLoaded', 'albumsLoaded', 'savedAlbumsReady', 'albumsReady', 'photoAlbumsLoaded', 'savedAlbumsLoadState', 'albumsLoadState'];
const ALBUMS_FAILED_FLAG_NAMES: readonly string[] = ['savedAlbumsLoadFailed', 'albumsLoadFailed', 'savedAlbumsFailed', 'albumsFailed'];
const PRESETS_LOADED_FLAG_NAMES: readonly string[] = ['presetsLoaded', 'presetsByWallpaperLoaded', 'presetsReady', 'presetsLoadState'];
const PRESETS_FAILED_FLAG_NAMES: readonly string[] = ['presetsLoadFailed', 'presetsByWallpaperLoadFailed', 'presetsFailed'];
const sliceLoadReady = (s: SliceStateLike, loadedNames: readonly string[], failedNames: readonly string[]): boolean => {
  // The store's per-slice flags win conjunctively when present: a slice
  // that loaded-with-failure (`savedAlbumsLoaded`/`presetsLoaded` true
  // alongside its `*LoadFailed` flag) is NOT ready, so a present failed
  // flag vetoes a present loaded flag instead of being ignored. The
  // general `loaded && !loadFailed` gate is only the fallback for when
  // NEITHER per-slice flag is exposed (both undefined).
  const loadedFlag = sliceBooleanFlag(s, loadedNames);
  const failedFlag = sliceBooleanFlag(s, failedNames);
  if (loadedFlag === undefined && failedFlag === undefined) {
    try { return !!s.loaded && !s.loadFailed; } catch { return false; }
  }
  if (failedFlag === true) return false;
  if (loadedFlag !== undefined) return loadedFlag;
  return !failedFlag;
};
const albumsPresetsLoadReady = (s: SliceStateLike): boolean => {
  // The global loadFailed vetoes conjunctively even when per-slice flags
  // are present: after a successful load a FAILED REFRESH sets loadFailed
  // while the per-slice loaded flags stay true over the stale snapshot —
  // export/import must not present that snapshot as authoritative.
  try {
    return !!s.playlistsLoaded && !s.loadFailed
      && sliceLoadReady(s, ALBUMS_LOADED_FLAG_NAMES, ALBUMS_FAILED_FLAG_NAMES)
      && sliceLoadReady(s, PRESETS_LOADED_FLAG_NAMES, PRESETS_FAILED_FLAG_NAMES);
  } catch { return false; }
};
/** Which slices are not ready, named for the soft-failure alert: a generic
 *  "Could not load your playlists" over an albums/presets-only failure
 *  sends the user (and Retry) after the wrong slice. */
const softFailedSliceLabels = (s: SliceStateLike): string[] => {
  const labels: string[] = [];
  try { if (!s.playlistsLoaded) labels.push('playlists'); } catch { labels.push('playlists'); }
  if (!sliceLoadReady(s, ALBUMS_LOADED_FLAG_NAMES, ALBUMS_FAILED_FLAG_NAMES)) labels.push('albums');
  if (!sliceLoadReady(s, PRESETS_LOADED_FLAG_NAMES, PRESETS_FAILED_FLAG_NAMES)) labels.push('presets');
  return labels;
};

/**
 * Export in-flight flag, module-level like the busy registry above: the
 * export used to only CHECK the busy registry without reserving anything,
 * so the Export button stayed enabled while the save dialog / file write
 * was in flight and a second click started a concurrent export. The flag
 * is reserved synchronously at export start (before any await) and only
 * released in `finally`; the component subscribes so the button disables
 * (and a remount mid-export stays disabled instead of re-enabling).
 */
let exportingPlaylistsSnapshot = false;
const exportingPlaylistsListeners = new Set<() => void>();
const setExportingPlaylists = (value: boolean): void => {
  if (exportingPlaylistsSnapshot === value) return;
  exportingPlaylistsSnapshot = value;
  // Per-listener guarded notify over a snapshot (round-48): one throwing
  // subscriber must never escape the reserve/release (stranding the
  // module flag with no finally able to run) or starve the rest.
  for (const listener of [...exportingPlaylistsListeners]) {
    try { listener(); } catch { /* one bad listener must not block the rest */ }
  }
};
const subscribeExportingPlaylists = (listener: () => void): (() => void) => {
  exportingPlaylistsListeners.add(listener);
  return () => { exportingPlaylistsListeners.delete(listener); };
};
const getExportingPlaylistsSnapshot = (): boolean => exportingPlaylistsSnapshot;
const useExportingPlaylists = (): boolean =>
  useSyncExternalStore(subscribeExportingPlaylists, getExportingPlaylistsSnapshot, getExportingPlaylistsSnapshot);

/**
 * Saving/importing flags live in the shared module registry
 * (../playlistsBusy): this view unmounts on a tab switch, and per-instance
 * useState would reset both flags on remount — re-enabling Save/Import (and
 * allowing a duplicate save/import) while the still-running async work from
 * the dead instance is mid-flight. The details drawer's playlist panel
 * (SourceDetails) consults the same registry, so its delete cannot race a
 * save/import started here (nor vice versa).
 */

export const PlaylistsView: React.FC<{
  /** Draft lifted into App, so leaving this tab does not discard a dirty draft. */
  draftState?: PlaylistsDraftState | null;
  onDraftStateChange?: (state: PlaylistsDraftState | null) => void;
}> = ({ draftState = null, onDraftStateChange }) => {
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  // The playlist slice's own load flag: a SOFT playlist failure (loaded, not
  // loadFailed, playlistsLoaded false) must not present the stale/empty
  // list as authoritative — gate the failure/empty UI on it (below).
  const playlistsLoaded = useAppStore((s) => s.playlistsLoaded);
  // Albums + presets must ALSO have loaded successfully before export/import
  // (see albumsPresetsLoadReady): their soft-load failures otherwise export
  // as empty sections / miss existing-entry checks on import.
  const exportImportReady = useAppStore((s) => albumsPresetsLoadReady(s as unknown as SliceStateLike));
  const softFailedLabels = useAppStore((s) => softFailedSliceLabels(s as unknown as SliceStateLike).join(' and '));
  const exportImportReadyNow = (): boolean => albumsPresetsLoadReady(useAppStore.getState() as unknown as SliceStateLike);
  const monitors = useAppStore((s) => s.monitors);
  const playlists = useAppStore((s) => s.playlists);
  const settings = useAppStore((s) => s.settings);
  const savePlaylist = useAppStore((s) => s.savePlaylist);
  const exportPlaylistsFile = useAppStore((s) => s.exportPlaylists);
  const deletePlaylist = useAppStore((s) => s.deletePlaylist);
  const addAlbum = useAppStore((s) => s.addAlbum);
  const savePreset = useAppStore((s) => s.savePreset);
  const refreshAll = useAppStore((s) => s.refreshAll);

  /** Which displays currently play each playlist. Shape-guarded like
   *  the render below: a malformed monitor entry (missing/throwing
   *  `activeSource`) is skipped instead of throwing the row render. */
  const usedBy = (playlistId: string): string[] => {
    const out: string[] = [];
    try {
      if (!Array.isArray(monitors)) return out;
      // Trim-match (rustTrim BOTH sides): a padded stored playlistId
      // still counts as playing this playlist, like every other
      // playlist-id comparison in this file.
      let wantId: string | null = null;
      try { wantId = typeof playlistId === 'string' ? rustTrim(playlistId) : null; } catch { wantId = null; }
      if (wantId === null) return out;
      let examined = 0;
      for (const m of monitors) {
        examined += 1;
        if (examined > 10_000) break;
        try {
          if (!m || typeof m !== 'object') continue;
          const source = (m as { activeSource?: unknown }).activeSource;
          if (!source || typeof source !== 'object') continue;
          const src = source as { kind?: unknown; playlistId?: unknown };
          const srcId = typeof src.playlistId === 'string' ? rustTrim(src.playlistId) : null;
          if (src.kind !== 'playlist' || srcId !== wantId) continue;
          const name = (m as { name?: unknown }).name;
          out.push(typeof name === 'string' && name !== '' ? name : 'Display');
        } catch { /* skip the malformed monitor */ }
      }
    } catch { return out; }
    return out;
  };
  /** Shape-guarded rows for render (see safePlaylistRows): malformed
   *  store entries are filtered/defaulted here, never thrown over. */
  const playlistRows = safePlaylistRows(playlists);

  // Leaving the Playlists tab unmounts this view; the draft is lifted into App (which
  // stays mounted), so returning does not discard the user's edits.
  const [draft, setDraft] = useState<Playlist | null>(() => draftState?.draft ?? null);
  const [draftOriginal, setDraftOriginal] = useState<Playlist | null>(() => draftState?.original ?? null);
  const [draftStash, setDraftStash] = useState<PlaylistModeStash | null>(() => draftState?.stash ?? null);
  // Whether the draft's playlist already existed in the store when the draft was
  // opened (vs brand-new): a missing store copy at save means "deleted elsewhere"
  // only for the former — a new playlist legitimately has no store copy yet.
  const [draftExisted, setDraftExisted] = useState<boolean>(() => {
    // Shape-guarded (storedPlaylistExists): a non-array/throwing store
    // list or a throwing `original.playlistId` getter reads as not-existed
    // instead of throwing out of the initializer.
    try {
      // Store-existence fallback (round-55): a lifted draft WITHOUT its
      // original snapshot (original=null) derives existence from the
      // DRAFT's own id in the store — an existing playlist lifted that
      // way read existed=false, so its later absence looked like a
      // brand-new draft (delete-elsewhere guard bypassed, dirty checks
      // lost their store baseline).
      const fallbackId = draftState?.original?.playlistId ?? draftState?.draft?.playlistId;
      return draftState?.existed ?? (fallbackId ? storedPlaylistExists(fallbackId) : false);
    }
    catch { return false; }
  });
  // Saving/importing flags live in the module registry above, surviving a
  // tab-switch remount mid-flight instead of resetting to false on return.
  const playlistsBusy = usePlaylistsBusy();
  const savingDraft = playlistsBusy.savingDraft;
  const setSavingDraft = (value: boolean) => setPlaylistsBusy({ savingDraft: value });
  // An import in flight: the trigger stays disabled and re-entry is refused,
  // so a second file picked mid-import cannot interleave its writes.
  const importingPlaylists = playlistsBusy.importingPlaylists;
  const setImportingPlaylists = (value: boolean) => setPlaylistsBusy({ importingPlaylists: value });
  const deletingPlaylist = playlistsBusy.deletingPlaylist;
  const setDeletingPlaylist = (value: boolean) => setPlaylistsBusy({ deletingPlaylist: value });
  const exportingPlaylists = useExportingPlaylists();
  const anyPlaylistsBusy = (): boolean => isAnyPlaylistsBusy();
  // Editor/Save settle refocus (mirror SourceDetails): saving/importing/
  // deleting disables the editor and Save, dropping a focused control's
  // focus to <body>; on settle hand it back to the control that had it, or
  // to the editor's name field.
  const draftCardRef = useRef<HTMLDivElement>(null);
  const draftSaveBtnRef = useRef<HTMLButtonElement>(null);
  const draftSaveHadFocusRef = useRef(false);
  const draftPanelHadFocusRef = useRef(false);
  const draftBusyRenderRef = useRef(false);
  draftBusyRenderRef.current = savingDraft || importingPlaylists || deletingPlaylist;
  // Export settle refocus (like saving/importing above): disabling Export
  // while the dialog/write is in flight drops a focused button's focus to
  // <body>; on settle hand it back to Export (or the heading when Export
  // itself is still disabled, e.g. playlists unloaded meanwhile).
  const exportBtnRef = useRef<HTMLButtonElement>(null);
  const exportHadFocusRef = useRef(false);
  const exportingRenderRef = useRef(false);
  exportingRenderRef.current = exportingPlaylists;
  const prevExportingRef = useRef(exportingPlaylists);
  React.useEffect(() => {
    const was = prevExportingRef.current;
    prevExportingRef.current = exportingPlaylists;
    if (!was || exportingPlaylists) return;
    const hadFocus = exportHadFocusRef.current;
    exportHadFocusRef.current = false;
    // Heading fallback for ALL export-settle restores (editor-effect
    // parity below): invokers outside the Export button (mouse click in
    // WKWebView, which never foci the button) have no had-focus record,
    // and the disable still drops focus to <body> — landing on the view
    // heading beats stranding focus there.
    if (document.activeElement !== document.body) return;
    if (hadFocus) {
      const btn = exportBtnRef.current;
      if (btn && !btn.disabled) { btn.focus(); return; }
    }
    document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  }, [exportingPlaylists]);
  // Cancel / deleted-elsewhere close refocus: closing the draft unmounts
  // the focused Cancel/Save button with no busy-settle to recover it.
  // Armed only by those close paths (cancelDraft, the deleted-elsewhere
  // sync close in saveDraft); the draft→null effect below then lands the
  // dropped-to-<body> focus on the playlist's Edit button in the list, or
  // the view heading when there is none (new playlist / deleted row).
  const draftCloseRefocusRef = useRef(false);
  const draftCloseNameRef = useRef<string | null>(null);
  const draftCloseIdRef = useRef<string | null>(null);
  const armDraftCloseRefocus = () => {
    // Search by the STABLE playlist id (rows carry it as data-playlist-id),
    // never the live draft name: the rows are labelled with the STORED
    // name, so a rename (even a trailing space kept in the draft) missed
    // the match entirely, and two playlists sharing a stored name focused
    // the wrong row. The stored name is only a fallback for a row missing
    // its id (a new playlist has no row at all → heading fallback below).
    let closingId: string | null = null;
    try { closingId = livePlaylistsDraftRef.current?.playlistId ?? null; } catch { closingId = null; }
    draftCloseIdRef.current = closingId;
    draftCloseNameRef.current = null;
    if (closingId) {
      // Shape-guarded lookup: a non-array/throwing store list (or a
      // throwing `name` getter on the found entry) degrades to no name
      // fallback instead of throwing out of the close path.
      try {
        const stored = findStoredPlaylist(closingId) as { name?: unknown } | undefined;
        const storedName = stored?.name;
        draftCloseNameRef.current = typeof storedName === 'string' ? storedName : null;
      } catch { draftCloseNameRef.current = null; }
    }
    draftCloseRefocusRef.current = true;
  };
  React.useEffect(() => {
    if (draft || !draftCloseRefocusRef.current) return;
    draftCloseRefocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const name = draftCloseNameRef.current;
    const closingId = draftCloseIdRef.current;
    draftCloseNameRef.current = null;
    draftCloseIdRef.current = null;
    let btn: HTMLButtonElement | null | undefined;
    if (closingId) {
      // Attribute-value-safe matching (never interpolate the id into a
      // selector): an id carrying a newline/control char makes
      // querySelector throw SyntaxError, which would abort the whole
      // fallback chain below. Compare getAttribute values instead.
      btn = [...document.querySelectorAll<HTMLButtonElement>('button[data-playlist-id]')]
        .find((b) => b.getAttribute('data-playlist-id') === closingId && !b.disabled);
    }
    if (!btn && name) {
      btn = [...document.querySelectorAll<HTMLButtonElement>('button')].find((b) => b.getAttribute('aria-label') === `Edit ${name}` && !b.disabled);
    }
    if (btn) { btn.focus(); return; }
    document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  }, [draft]);
  const prevEditorBusyRef = useRef(savingDraft || importingPlaylists || deletingPlaylist);
  React.useEffect(() => {
    const busy = savingDraft || importingPlaylists || deletingPlaylist;
    const was = prevEditorBusyRef.current;
    prevEditorBusyRef.current = busy;
    if (!was || busy) return;
    const hadSave = draftSaveHadFocusRef.current;
    const hadPanel = draftPanelHadFocusRef.current;
    draftSaveHadFocusRef.current = false;
    draftPanelHadFocusRef.current = false;
    // Heading fallback for ALL busy-settle restores: invokers outside the
    // draft card (Import in the header, a row's Delete) have no Save/panel
    // record, and their disabling drops focus to <body> too — landing on
    // the view heading beats stranding focus there. (Only when focus was
    // actually lost to <body>; a real focus placement always wins.)
    if (document.activeElement !== document.body) return;
    if (hadSave) {
      const btn = draftSaveBtnRef.current;
      if (btn && !btn.disabled) { btn.focus(); return; }
    }
    if (hadPanel) {
      const nameInput = draftCardRef.current?.querySelector<HTMLElement>('input[aria-label="Playlist name"]:not(:disabled)');
      if (nameInput) { nameInput.focus(); return; }
    }
    // Heading fallback (draft card unmounted with the settle, or the invoker
    // was outside the draft card entirely): land on the view heading instead
    // of stranding focus on <body>.
    document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  }, [savingDraft, importingPlaylists, deletingPlaylist]);
  // Latest-value mirrors for async completions (save/import/remove) that must not
  // act on the draft captured when they started.
  const draftRef = useRef(draft);
  draftRef.current = draft;
  livePlaylistsDraftRef.current = draft;
  const draftExistedRef = useRef(draftExisted);
  draftExistedRef.current = draftExisted;
  React.useEffect(() => {
    onDraftStateChange?.(draft ? { draft, original: draftOriginal, stash: draftStash, existed: draftExisted } : null);
  }, [draft, draftOriginal, draftStash, draftExisted, onDraftStateChange]);
  // The initializers above only consume draftState once: sync when App's lifted
  // draft changes externally (cleared to null, or replaced by a new draft).
  const prevDraftStateRef = useRef(draftState);
  React.useEffect(() => {
    if (draftState === prevDraftStateRef.current) return;
    prevDraftStateRef.current = draftState;
    if (!draftState?.draft) {
      // Cleared externally (e.g. a prior instance's save/cancel completion called
      // onDraftStateChange(null)): clear unconditionally so no lingering
      // original/stash/existed from the dead draft can resurrect it.
      setDraft(null); setDraftOriginal(null); setDraftStash(null); setDraftExisted(false);
      return;
    }
    if (draftState.draft !== draftRef.current) {
      setDraft(draftState.draft);
      setDraftOriginal(draftState.original);
      setDraftStash(draftState.stash ?? null);
      // Store-existence fallback parity with the initializer (round-55):
      // an externally lifted draft with existed unset derives it from
      // the draft/original id in the store instead of reading false.
      setDraftExisted(draftState.existed ?? (() => {
        try {
          const fallbackId = draftState.original?.playlistId ?? draftState.draft?.playlistId;
          return fallbackId ? storedPlaylistExists(fallbackId) : false;
        } catch { return false; }
      })());
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [draftState]);
  const fileRef = useRef<HTMLInputElement | null>(null);

  // Dirty must include the mode stash, not just the draft JSON: picks made
  // for the OTHER mode (e.g. a wallpaper toggle while in Photos mode — the
  // draft view is unchanged) and explicit-photos changes live only in the
  // stash, and comparing the draft alone silently discarded them on
  // switch/cancel/import-overwrite. The stash is compared against the
  // ORIGINAL derived stash (the editor's seed from the original items:
  // kind-filtered lists, photosExplicit = any photo pick or a mixed mode);
  // a null/stale-playlist stash is that derived seed (no recorded changes).
  const draftDirty = ((): boolean => {
    if (!draft) return false;
    // Original=null compares against the STORE copy (round-55): a draft
    // lifted without its original snapshot (foreign/host-supplied draft
    // state) read clean unconditionally, so Cancel/Edit/import silently
    // discarded its edits with no discard prompt. The live store copy
    // is the baseline (saveDraft's effectiveOriginal derivation); no
    // store copy means no baseline to diverge from (a new draft).
    let effectiveOriginal: Playlist | null = draftOriginal;
    if (!effectiveOriginal) {
      try {
        const storeCopy = findStoredPlaylist(draft.playlistId) as Playlist | undefined;
        if (storeCopy) effectiveOriginal = storeCopy;
      } catch { effectiveOriginal = null; }
      if (!effectiveOriginal) return false;
    }
    // Guarded stringify (a circular/throwing-getter draft must never throw
    // out of render): an unstringifiable side can never read as unchanged,
    // so it counts dirty (the safe direction: discard prompts still fire).
    const draftJson = safeJsonStringify(draft);
    const originalJson = safeJsonStringify(effectiveOriginal);
    if (draftJson === undefined || originalJson === undefined) return true;
    if (draftJson !== originalJson) return true;
    // Guarded stash snapshot: read the stash fields ONCE here (a throwing
    // getter or a foreign stash object must never throw out of render).
    // A null/non-object stash, or one for a different playlist, is the
    // clean no-stash case; an UNREADABLE stash cannot prove the draft
    // clean, so it reads dirty (discard prompts still fire).
    let stashWorkshop: unknown;
    let stashPhotos: unknown;
    let stashPhotosExplicit: boolean | undefined;
    try {
      if (!draftStash || typeof draftStash !== 'object') return false;
      let stashPlaylistId: unknown;
      let originalPlaylistId: unknown;
      try { stashPlaylistId = draftStash.playlistId; } catch { return true; }
      try { originalPlaylistId = effectiveOriginal.playlistId; } catch { return true; }
      if (stashPlaylistId !== originalPlaylistId) return false;
      stashWorkshop = draftStash.workshop;
      stashPhotos = draftStash.photos;
      const explicitRaw: unknown = draftStash.photosExplicit;
      stashPhotosExplicit = typeof explicitRaw === 'boolean' ? explicitRaw : undefined;
    } catch { return true; }
    // Guarded items/mode access (round-49): a throwing `items`/`mode`
    // getter on the original cannot prove the stash clean against a
    // derived seed, so it reads dirty (with a stash present) instead
    // of throwing out of render. Both reads are snapshotted ONCE here.
    let originalItems: unknown;
    let originalMode: unknown;
    try { originalItems = effectiveOriginal.items; } catch { return true; }
    try { originalMode = effectiveOriginal.mode; } catch { return true; }
    if (!Array.isArray(originalItems)) return true;
    const itemKind = (i: unknown): unknown => { try { return (i as { kind?: unknown } | null)?.kind; } catch { return undefined; } };
    const derivedPhotosExplicit = originalItems.some((i) => itemKind(i) === 'photo_api_draw') || originalMode === 'mixed';
    // Normalize a lone synthetic fallback draw out of BOTH sides: going
    // workshop_only -> mixed inserts one forced draw (no real pick), and
    // returning mixed -> workshop_only captures that draw into the stash
    // as photos=[draw] / explicit. That pair is behaviourally identical
    // to the derived seed ([] / not explicit) — both re-enter mixed with
    // the same single fallback draw — so it must not read as a stash edit
    // (spurious discard prompts on a draft that is back to its original).
    // An explicit-zero stash ([] / explicit) stays distinct from the
    // normalized lone draw ([] / not explicit).
    const norm = (workshop: Playlist['items'], photos: Playlist['items'], photosExplicit: boolean | undefined) => {
      // Non-array stash lists read as empty (never throw on `.length`/
      // index reads in render); stringify guarded like the draft compare.
      const safeWorkshop = Array.isArray(workshop) ? workshop : [];
      const safePhotos = Array.isArray(photos) ? photos : [];
      let loneDraw = false;
      try { loneDraw = safePhotos.length === 1 && itemKind(safePhotos[0]) === 'photo_api_draw'; } catch { loneDraw = false; }
      return safeJsonStringify({
        workshop: safeWorkshop,
        photos: loneDraw ? [] : safePhotos,
        photosExplicit: loneDraw ? false : (photosExplicit ?? derivedPhotosExplicit),
      });
    };
    const stashNorm = norm(stashWorkshop as Playlist['items'], stashPhotos as Playlist['items'], stashPhotosExplicit);
    const derivedNorm = norm(
      originalItems.filter((i) => itemKind(i) === 'workshop') as Playlist['items'],
      originalItems.filter((i) => itemKind(i) === 'photo_api_draw') as Playlist['items'],
      derivedPhotosExplicit,
    );
    // An unstringifiable side can never prove the stash clean: dirty.
    return stashNorm === undefined || derivedNorm === undefined || stashNorm !== derivedNorm;
  })();
  const confirmDiscardDraft = () =>
    confirmAction('Discard unsaved changes?', 'Discard changes', 'Your edits to this playlist will be lost.');
  const openDraft = (playlist: Playlist) => {
    setDraft(playlist);
    setDraftOriginal(cloneViaJson(playlist));
    setDraftStash(null);
    // Shape-guarded existence (non-array store list reads false).
    try { setDraftExisted(storedPlaylistExists(playlist.playlistId)); } catch { setDraftExisted(false); }
  };
  // Clear through the App-level setter directly as well as local state: an async caller
  // finishing after this view unmounted (tab switch) would otherwise no-op its local
  // setState and the App-lifted draft would resurrect on return.
  const closeDraft = () => {
    setDraft(null);
    setDraftOriginal(null);
    setDraftStash(null);
    setDraftExisted(false);
    onDraftStateChange?.(null);
  };

  // Creating a playlist unmounts the focused New/Create button and opens
  // the editor below: land focus in the editor's name field (only for a
  // NEW draft, only from the stranded-<body> state the unmount leaves)
  // instead of dropping focus to <body> with the editor off-screen.
  const focusNewDraftRef = useRef(false);
  React.useEffect(() => {
    if (!draft || !focusNewDraftRef.current) return;
    focusNewDraftRef.current = false;
    if (document.activeElement !== document.body) return;
    const nameInput = draftCardRef.current?.querySelector<HTMLElement>('input[aria-label="Playlist name"]:not(:disabled)');
    if (nameInput) { nameInput.focus(); return; }
    // The name field is disabled/unavailable (a save/import/delete started
    // with the draft): the draft CARD div has no tabindex, so focusing it
    // silently no-ops and strands focus on <body> — fall back to the view
    // heading instead.
    document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
  }, [draft]);

  /** Live load gate for post-confirm rechecks: edit/delete confirm
   *  dialogs await the user, and a refresh failing meanwhile (the
   *  list going stale/unloaded) must stop the stale draft/delete
   *  from proceeding — the pre-confirm gate alone is not enough. */
  const playlistsLoadGateOk = (): boolean => {
    try {
      const live = useAppStore.getState() as unknown as SliceStateLike;
      return !!live.loaded && !!live.playlistsLoaded && !live.loadFailed;
    } catch { return false; }
  };

  const startNewPlaylist = () => {
    if (anyPlaylistsBusy()) return;
    focusNewDraftRef.current = true;
    try {
      // Guarded settings read: a foreign settings object whose
      // rotationIntervalSeconds getter throws (or carries a
      // non-number) must seed the default interval instead of
      // throwing out of the click with the focus flag still armed.
      let intervalSeconds = 1800;
      try {
        const configured: unknown = settings?.rotationIntervalSeconds;
        if (typeof configured === 'number' && Number.isFinite(configured)) intervalSeconds = Math.min(86400, Math.max(0, Math.trunc(configured)));
      } catch { intervalSeconds = 1800; }
      openDraft({
        playlistId: newPlaylistId(),
        name: 'New playlist',
        mode: 'mixed',
        intervalSeconds,
        items: [{ kind: 'photo_api_draw' }],
      });
    } catch (err) {
      // The draft never opened: clear the focus flag so a later
      // unrelated draft does not inherit the new-draft focus steal.
      focusNewDraftRef.current = false;
      throw err;
    }
  };

  const editPlaylist = async (playlist: Playlist) => {
    if (anyPlaylistsBusy()) return;
    // Load gate (like New/export): editing a stale list whose refresh
    // never landed would let a later save overwrite backend changes the
    // snapshot never saw. The row button is disabled in this state too;
    // the live recheck covers a dispatched click on the disabled row.
    // Guarded live reads: a throwing/null getState() fails CLOSED
    // (abort) instead of throwing out of the click handler.
    let editGateOk = false;
    try {
      const live = useAppStore.getState() as unknown as { playlistsLoaded?: unknown; loadFailed?: unknown } | null;
      editGateOk = !!playlistsLoaded && !loadFailed && !!live?.playlistsLoaded && !live?.loadFailed;
    } catch { editGateOk = false; }
    if (!editGateOk) return;
    if (draftDirty && !(await confirmDiscardDraft())) return;
    if (!playlistsLoadGateOk()) return;
    if (anyPlaylistsBusy()) return;
    // Target-existence recheck post-confirm: the playlist may have been
    // deleted while the discard prompt was up. Opening it anyway would
    // mark draftExisted=false (no store copy) and bypass the
    // deleted-elsewhere save guard, resurrecting it on save — abort
    // with a toast instead. Trimmed-id match (rows now carry trimmed
    // ids); an unreadable list/target fails OPEN (exists) so a merely
    // malformed store cannot block a legitimate edit — the save-time
    // reconciliation still owns the final verdict.
    const targetStillExists = ((): boolean => {
      try {
        const targetId = safeTrimmedPlaylistId(playlist);
        if (!targetId) return true;
        const rawPlaylists = useAppStore.getState().playlists;
        if (!Array.isArray(rawPlaylists)) return true;
        return rawPlaylists.some((existing) => safeTrimmedPlaylistId(existing) === targetId);
      } catch { return true; }
    })();
    if (!targetStillExists) {
      toast.error(new Error('This playlist was deleted elsewhere, so it was not opened for editing.'), 'Playlist deleted elsewhere');
      return;
    }
    openDraft(JSON.parse(JSON.stringify(playlist)) as Playlist);
  };

  const cancelDraft = async () => {
    if (draftDirty && !(await confirmDiscardDraft())) return;
    armDraftCloseRefocus();
    closeDraft();
  };

  const saveDraft = async () => {
    // Mutual exclusion with an import/delete: neither may write while another runs.
    if (!draft || anyPlaylistsBusy()) return;
    // Live load gate (edit/delete parity): saving from a stale/unloaded/
    // failed list would overwrite backend changes the snapshot never saw.
    // The Save button is disabled in this state too; the live recheck
    // covers a dispatched click on it.
    if (!playlistsLoadGateOk()) return;
    // Reconcile with the store first: the same playlist may have been edited in the
    // details drawer (or elsewhere) since this draft was opened. If the store copy no
    // longer matches the draft's base, refresh the draft from the store and abort —
    // saving the stale draft would silently overwrite those newer edits.
    // Shape-guarded lookup + stringify: a non-array store list reads as
    // no copy (the deleted-elsewhere branch below owns existed drafts),
    // and an unstringifiable copy/base can never read as "unchanged" —
    // it aborts the save instead of overwriting blind.
    const storePlaylist = findStoredPlaylist(draft.playlistId) as Playlist | undefined;
    // Guards work with original=null (round-54): a draft lifted without
    // its original snapshot (foreign/host-supplied draft state) still
    // needs the changed-elsewhere compare — derive the base snapshot
    // from the CURRENT store copy when the playlist existed, so the
    // compare runs (trivially equal: no provable else-change) instead
    // of being skipped entirely. New drafts (never existed) keep a
    // null base and the compare stays skipped as before.
    const effectiveOriginal: Playlist | null = draftOriginal
      ?? (draftExisted && storePlaylist ? storePlaylist : null);
    if (storePlaylist && effectiveOriginal) {
      // Compare SANITIZED snapshots (round-48): draftOriginal is the
      // snapshotPlaylistRow-normalized row the draft was opened from
      // (trimmed id/name, canonical transition, valid items, interval
      // fallback), while the raw store entry may carry padding, legacy
      // transition spellings or dead items that sanitize away — a raw
      // stringify read that as "changed elsewhere" and discarded the
      // user's edits over a no-op. Normalize BOTH sides through the
      // same sanitize (raw fallback only when a side cannot snapshot).
      const normalizedStore = snapshotPlaylistRow(storePlaylist);
      const normalizedBase = snapshotPlaylistRow(effectiveOriginal);
      const storeJson = safeJsonStringify(normalizedStore ?? storePlaylist);
      const baseJson = safeJsonStringify(normalizedBase ?? effectiveOriginal);
      if (storeJson === undefined || baseJson === undefined || storeJson !== baseJson) {
        const refreshed = normalizedStore ? cloneViaJson(normalizedStore) : undefined;
        if (!refreshed || safeJsonStringify(refreshed) === undefined) {
          toast.error(new Error('It was changed elsewhere, so this draft was not saved. Your unsaved edits were kept — edit again and save to apply them.'), 'Playlist changed elsewhere');
          return;
        }
        setDraft(refreshed);
        setDraftOriginal(cloneViaJson(normalizedStore as Playlist));
        // The refreshed draft IS the store copy now, so it existed
        // (round-53): a later deletion elsewhere must take the
        // deleted-elsewhere close below instead of resurrecting it
        // through a false draftExisted=false from a new-draft open.
        setDraftExisted(true);
        setDraftStash(null);
        toast.error(new Error('It was changed elsewhere, so this draft was refreshed to the saved version. Your unsaved edits were not saved — edit again and save to apply them.'), 'Playlist changed elsewhere');
        return;
      }
    }
    // Deleted elsewhere since this draft was opened: saving would resurrect it.
    // (A brand-new draft legitimately has no store copy — draftExisted is false.)
    // Work with original=null too (round-54): draftExisted alone proves
    // the playlist once had a store copy, so its absence is a deletion
    // regardless of whether the lifted draft state kept the snapshot.
    if (!storePlaylist && draftExisted) {
      armDraftCloseRefocus();
      closeDraft();
      toast.error(new Error('This playlist was deleted elsewhere, so this draft was closed instead of being saved again. Your unsaved edits were not saved.'), 'Playlist deleted elsewhere');
      return;
    }
    // Post-reconcile load-gate recheck (the edit/delete post-confirm
    // mirror): a refresh failing while this save was being prepared
    // must stop the stale draft from proceeding to the write.
    if (!playlistsLoadGateOk()) return;
    const draftAtStart = draft;
    setSavingDraft(true);
    try {
      // Trimmed only at SAVE time: the draft keeps raw typed text while
      // editing (trailing spaces included); the saved name is trimmed.
      const saved = await savePlaylist({ ...draft, name: rustTrim(draft.name) });
      // Only close the draft this save started from: a newer draft opened (or
      // adopted) during the flight must not be discarded by this completion.
      // Read the live (App-lifted, module-level) identity, not this instance's
      // ref: after a tab-switch remount this instance may be the dead one
      // whose frozen ref still matches, while the live draft is a newer one.
      if (livePlaylistsDraftRef.current === draftAtStart) closeDraft();
      // Guarded toast name: a malformed save result (null/non-object, a
      // non-string or throwing `name`) must not throw here and turn a
      // landed save into an error toast — fall back to the submitted
      // draft's trimmed name, then to a nameless success.
      let savedName: string | null = null;
      try {
        const returnedName: unknown = (saved as { name?: unknown } | null)?.name;
        if (typeof returnedName === 'string' && rustTrim(returnedName)) savedName = rustTrim(returnedName);
      } catch { savedName = null; }
      if (!savedName) {
        try {
          const draftName: unknown = (draftAtStart as { name?: unknown } | null)?.name;
          if (typeof draftName === 'string' && rustTrim(draftName)) savedName = rustTrim(draftName);
        } catch { savedName = null; }
      }
      toast.success(savedName ? `Saved playlist “${savedName}”. Set it from Library.` : 'Saved playlist. Set it from Library.');
    } catch (err) {
      toast.error(err);
    } finally {
      setSavingDraft(false);
    }
  };

  const removePlaylist = async (p: Playlist) => {
    // Registry check (synchronous, survives remounts): deleting during an
    // import/save would race its writes — a later import save (or this
    // delete's own Undo below) would resurrect the playlist over them.
    if (anyPlaylistsBusy()) return;
    // Load gate (like New/export): deleting from a stale list whose
    // refresh never landed could remove a playlist the backend has
    // already changed/replaced. The row button is disabled in this
    // state too; the live recheck covers a dispatched click on it.
    // Guarded live reads: a throwing/null getState() fails CLOSED
    // (abort) instead of throwing out of the click handler.
    let deleteGateOk = false;
    try {
      const live = useAppStore.getState() as unknown as { playlistsLoaded?: unknown; loadFailed?: unknown } | null;
      deleteGateOk = !!playlistsLoaded && !loadFailed && !!live?.playlistsLoaded && !live?.loadFailed;
    } catch { deleteGateOk = false; }
    if (!deleteGateOk) return;
    const draftAtDelete = livePlaylistsDraftRef.current;
    const users = usedBy(p.playlistId);
    // A dirty draft open for THIS playlist is closed by the delete below and
    // its edits are NOT what Undo restores (Undo re-saves the stored copy):
    // say so in the confirmation itself, not only in the playing note, so the
    // user does not delete expecting the draft to survive / come back.
    const dirtyDraftForPlaylist = ((): boolean => {
      try {
        const draftId = draft ? safeTrimmedPlaylistId(draft) : null;
        return !!draftId && draftId === safeTrimmedPlaylistId(p) && draftDirty;
      } catch { return false; }
    })();
    const deleteDetails = [
      users.length ? `${users.join(', ')} ${users.length === 1 ? 'is' : 'are'} playing it right now.` : null,
      dirtyDraftForPlaylist ? 'You have unsaved edits to this playlist open — deleting it will discard them, and Undo restores the saved version, not your edits.' : null,
    ].filter((part): part is string => part !== null);
    // Incarnation fingerprint captured AT CONFIRM time (round-48): the
    // sanitized content fingerprint of the LIVE store copy (falling
    // back to the clicked row). The post-confirm recheck below aborts
    // when the live copy's fingerprint changed while the confirm was
    // up (edited elsewhere, or deleted + recreated under the same id
    // with different content) instead of deleting the wrong
    // incarnation by id alone; undoDelete rechecks it too.
    const fingerprintOfPlaylist = (entry: unknown): string | undefined => {
      try {
        const snap = snapshotPlaylistRow(entry) ?? canonicalizePlaylist(entry);
        return snap ? safeJsonStringify(snap) : undefined;
      } catch { return undefined; }
    };
    const findLiveEntryForFingerprint = (): unknown => {
      try {
        const targetId = safeTrimmedPlaylistId(p);
        if (!targetId) return undefined;
        const list = storedPlaylistsList();
        if (!list) return undefined;
        for (const entry of list) {
          try {
            if (safeTrimmedPlaylistId(entry) === targetId) return entry;
            const cp = canonicalizePlaylist(entry);
            if (cp && rustTrim(cp.playlistId) === targetId) return entry;
          } catch { /* skip the unreadable entry */ }
        }
        return undefined;
      } catch { return undefined; }
    };
    let capturedDeleteFingerprint: string | undefined;
    try { capturedDeleteFingerprint = fingerprintOfPlaylist(findLiveEntryForFingerprint() ?? p); } catch { capturedDeleteFingerprint = undefined; }
    const ok = await confirmAction(`Delete the playlist “${p.name}”?`, 'Delete playlist',
      deleteDetails.length > 0 ? deleteDetails.join(' ') : undefined);
    if (!ok) return;
    if (!playlistsLoadGateOk()) return;
    if (anyPlaylistsBusy()) return;
    // Shape-guarded existence check (safeTrimmedPlaylistId): a null /
    // partial / non-string-id store entry is skipped instead of throwing
    // a TypeError out of rustTrim — in undoDelete that throw would lose
    // the Undo, and in the post-row failure check below it would escape
    // the catch entirely instead of offering Undo for a deleted row.
    // Fail CLOSED on an unreadable list (non-array, a throwing read, or
    // an unreadable target id): it cannot prove the playlist absent, so
    // it reads as EXISTS — undoDelete then refuses to overwrite a
    // possibly-recreated playlist (with a toast) instead of silently
    // clobbering it, mirroring the import's unreadable-list handling.
    const playlistStillExists = (): boolean => {
      try {
        const targetId = safeTrimmedPlaylistId(p);
        if (!targetId) return true;
        const rawPlaylists = useAppStore.getState().playlists;
        if (!Array.isArray(rawPlaylists)) return true;
        return rawPlaylists.some((existing) => safeTrimmedPlaylistId(existing) === targetId);
      } catch { return true; }
    };
    // Undo holds the busy registry for the whole savePlaylist (a bare
    // start-of-click busy check would let a save/import/delete started
    // DURING the undo write race / resurrect over it) and refuses to
    // overwrite a playlist recreated under the same id since the delete.
    const undoDelete = async () => {
      // Fail visibly while busy (throwing keeps the toast for a retry)
      // instead of silently returning and losing the Undo.
      if (anyPlaylistsBusy()) throw new Error('Saving, importing or deleting is in progress — undo is not available yet. Try again in a moment.');
      setDeletingPlaylist(true);
      try {
        if (playlistStillExists()) {
          throw new Error(`“${p.name}” already exists again, so undo did not overwrite it.`);
        }
        // Incarnation recheck (round-48): a live entry the id-only
        // check missed (e.g. seq-form, whose safeTrimmedPlaylistId
        // reads null) whose fingerprint differs from the content
        // captured at confirm is a different incarnation — undo must
        // not overwrite it with the deleted copy.
        let undoIncarnationBlocked = false;
        try {
          const liveEntryNow = findLiveEntryForFingerprint();
          if (liveEntryNow !== undefined && fingerprintOfPlaylist(liveEntryNow) !== capturedDeleteFingerprint) undoIncarnationBlocked = true;
        } catch { undoIncarnationBlocked = false; }
        if (undoIncarnationBlocked) {
          throw new Error(`“${p.name}” already exists again, so undo did not overwrite it.`);
        }
        // Live load gate before the write: a refresh failing while the
        // Undo toast sat up must stop the stale resurrect from overwriting
        // backend changes the snapshot never saw (throwing keeps the
        // toast for a retry once the list loads again).
        if (!playlistsLoadGateOk()) {
          throw new Error('Your playlists have not loaded yet — undo is not available yet. Try again in a moment.');
        }
        await savePlaylist(p);
      } finally { setDeletingPlaylist(false); }
    };
    // Post-confirm existence recheck: the playlist may have been deleted
    // elsewhere while the confirm was up (or deleted and recreated under
    // the same id). A provably-absent row aborts with a toast BEFORE the
    // backend delete instead of erroring on a missing id or deleting the
    // wrong incarnation. playlistStillExists fails closed (unreadable
    // list reads as exists), so this only aborts on a readable absence.
    if (!playlistStillExists()) {
      toast.error(new Error('This playlist was already deleted elsewhere, so it was not deleted again.'), 'Playlist deleted elsewhere');
      return;
    }
    // Incarnation recheck (round-48): content changed under the same
    // id while the confirm was up (edited elsewhere, or deleted +
    // recreated with different content) — abort instead of deleting
    // the new incarnation the user never confirmed against. An
    // unprovable fingerprint (undefined capture) keeps the plain
    // existence semantics above.
    if (capturedDeleteFingerprint !== undefined) {
      let liveFingerprint: string | undefined;
      try { liveFingerprint = fingerprintOfPlaylist(findLiveEntryForFingerprint()); } catch { liveFingerprint = undefined; }
      if (liveFingerprint !== capturedDeleteFingerprint) {
        toast.error(new Error('This playlist was changed elsewhere, so it was not deleted.'), 'Playlist changed elsewhere');
        return;
      }
    }
    setDeletingPlaylist(true);
    try {
      await deletePlaylist(p.playlistId);
      // Close only the exact draft object captured at delete start: a newer
      // draft object for the same playlist opened during the flight must
      // not be discarded by this completion.
      if (draftAtDelete && safeTrimmedPlaylistId(draftAtDelete) && safeTrimmedPlaylistId(draftAtDelete) === safeTrimmedPlaylistId(p) && livePlaylistsDraftRef.current === draftAtDelete) closeDraft();
      toast.info(`Deleted “${p.name}”`, undoDelete);
    } catch (err) {
      // Post-row backend failure ("Playlist deleted, but …" — the row is
      // gone and the store already repaired local state before rethrowing):
      // the playlist WAS deleted, so close its draft and offer Undo like
      // the success path instead of a plain "Could not delete" error.
      const message = safeErrorMessageText(err);
      const rowGone = !playlistStillExists();
      if (message.startsWith('Playlist deleted, but') && rowGone) {
        if (draftAtDelete && safeTrimmedPlaylistId(draftAtDelete) && safeTrimmedPlaylistId(draftAtDelete) === safeTrimmedPlaylistId(p) && livePlaylistsDraftRef.current === draftAtDelete) closeDraft();
        toast.info(message, undoDelete);
      } else {
        toast.error(err, 'Could not delete');
      }
    }
    finally { setDeletingPlaylist(false); }
  };

  const exportPlaylists = async () => {
    // No export snapshot mid save/import/delete: the file would capture a
    // half-written library (the button is disabled in those states too).
    if (anyPlaylistsBusy() || exportingPlaylistsSnapshot) return;
    // Load gate: during the initial load (or after a soft playlist-list
    // failure) the in-memory list is stale/empty — writing it to a file
    // with a success toast would clobber a good backup with an empty one.
    // The albums/presets slices soft-fail the same way (empty sections in
    // the export), so they gate the export too.
    let exportGateReady = false;
    try { exportGateReady = !!playlistsLoaded && !!useAppStore.getState().playlistsLoaded && exportImportReadyNow(); } catch { exportGateReady = false; }
    if (!exportGateReady) {
      toast.error(new Error('Your playlists have not loaded yet — try exporting again in a moment.'));
      return;
    }
    // Whole preflight + serialize runs inside this try: a corrupt/foreign
    // entry (null items, null preset/properties, a throwing getter) must
    // surface as a named "Could not save" toast, never a silent TypeError
    // no-op escaping the click handler. Shape guards below keep the caps
    // from dereferencing p.items / preset.properties before the validity
    // checks get to name the invalid entry.
    let contents = '';
    try {
    // Live slices, read AFTER the load gate above: the render closures
    // (`playlists`/`presetsByWallpaper`/`savedAlbums`) can lag a store
    // landing between render and click, and exporting that stale snapshot
    // would write a half-refreshed library behind a success toast. Every
    // use below reads these live copies instead of the closures.
    const liveState = useAppStore.getState();
    const livePlaylists: unknown = liveState.playlists;
    const livePresetsByWallpaper: unknown = liveState.presetsByWallpaper;
    const liveSavedAlbums: unknown = liveState.savedAlbums;
    const safePlaylistItems = (p: unknown): unknown[] => {
      try {
        const items = (p as { items?: unknown } | null)?.items;
        return Array.isArray(items) ? items : [];
      } catch { return []; }
    };
    const safePresetPropertyCount = (preset: unknown): number => {
      try {
        const props = (preset as { properties?: unknown } | null)?.properties;
        return props !== null && typeof props === 'object' && !Array.isArray(props) ? Object.keys(props).length : 0;
      } catch { return 0; }
    };
    if (!Array.isArray(livePlaylists)) {
      throw new Error('The playlists list itself is invalid, so no playlists file could be saved. Reload and try again.');
    }
    // Raw-length pre-check BEFORE any traversal (round-55): the cap
    // verdict below used to run only after canonicalizing every entry
    // (and gathering referenced presets), so an over-cap library paid
    // the full traversal — hostile entries included — before refusing.
    // The raw length alone decides it.
    if (livePlaylists.length > MAX_IMPORT_PLAYLISTS) {
      toast.error(new Error(`Too many playlists to export (${livePlaylists.length}, limit ${MAX_IMPORT_PLAYLISTS}): this file could not be loaded back. Remove some playlists first.`), 'Could not save the playlists');
      return;
    }
    // Canonicalize BEFORE anything reads ids/items (round-48): a
    // seq-form playlist/item (`[id, name, …, items, …]` /
    // `['workshop', wid]`) carries no `.playlistId`/`.kind` fields, so
    // raw reads missed its referenced presets (the backup silently
    // dropped them) and crashed the duplicate loop below. Canonical
    // copies (null for invalid entries — validity below names them)
    // drive the referenced-preset set, the item cap, the duplicate
    // loop, and the written file.
    // Index loop (round-49): `.map` preserves sparse holes as holes,
    // and for-of/filter then silently SKIPS them — a hole must read as
    // an invalid entry (canonical null, refused below), never vanish.
    const canonicalPlaylists: Array<Playlist | null> = [];
    for (let playlistIndex = 0; playlistIndex < livePlaylists.length; playlistIndex += 1) {
      let canonicalEntry: Playlist | null = null;
      try { canonicalEntry = canonicalizePlaylist(livePlaylists[playlistIndex]); } catch { canonicalEntry = null; }
      canonicalPlaylists.push(canonicalEntry);
    }
    const referenced = new Set<string>();
    for (const cp of canonicalPlaylists) {
      if (!cp) continue;
      for (const i of cp.items) {
        try {
          // Canonical numeric equivalence (round-49): `workshop:00123`
          // and `123` reference the same wallpaper's presets.
          if (i.kind === 'workshop') {
            const refKey = canonicalWallpaperIdKey(i.wallpaperId);
            if (refKey !== null) referenced.add(refKey);
          }
        } catch { /* item unreadable: validity below names its playlist */ }
      }
    }
    if (!livePresetsByWallpaper || typeof livePresetsByWallpaper !== 'object' || Array.isArray(livePresetsByWallpaper)) {
      throw new Error('The presets list is invalid, so no playlists file could be saved. Reload and try again.');
    }
    const exportPresets: WallpaperPreset[] = [];
    // Selection is the UNION of map-key and preset.wallpaperId-field
    // matching (both trimmed): a preset filed under a padded/mismatched
    // map key is still referenced by its own field, and one whose field
    // was padded/changed still counts under its key — key-only matching
    // dropped (or wrongly kept) presets whose two spellings diverged.
    const seenExportPresetRefs = new Set<unknown>();
    const pushExportPreset = (preset: unknown): void => {
      if (preset !== null && (typeof preset === 'object' || typeof preset === 'function')) {
        if (seenExportPresetRefs.has(preset)) return;
        seenExportPresetRefs.add(preset);
      }
      exportPresets.push(preset as WallpaperPreset);
    };
    for (const [id, list] of Object.entries(livePresetsByWallpaper)) {
      let keyMatches = false;
      try {
        const keyCanon = canonicalWallpaperIdKey(id);
        keyMatches = keyCanon !== null && referenced.has(keyCanon);
      } catch { keyMatches = false; }
      const presetMatches = (preset: unknown): boolean => {
        if (keyMatches) return true;
        try {
          const fieldId: unknown = (preset as { wallpaperId?: unknown } | null)?.wallpaperId;
          const fieldCanon = canonicalWallpaperIdKey(fieldId);
          return fieldCanon !== null && referenced.has(fieldCanon);
        } catch { return false; }
      };
      // A non-array list is preserved as one (invalid) entry so the
      // validity check below names it instead of silently dropping it.
      // Index loop (round-49): a sparse hole in a REFERENCED list reads
      // as an (invalid) undefined entry the validity check refuses,
      // instead of being silently omitted by for-of.
      if (Array.isArray(list)) {
        for (let presetIndex = 0; presetIndex < (list as unknown[]).length; presetIndex += 1) {
          const preset: unknown = (list as unknown[])[presetIndex];
          if (presetMatches(preset)) pushExportPreset(preset);
        }
      } else if (presetMatches(list)) pushExportPreset(list);
    }
    if (!Array.isArray(liveSavedAlbums)) {
      throw new Error('The albums list is invalid, so no playlists file could be saved. Reload and try again.');
    }
    // Raw-length pre-check BEFORE the album traversal (round-55, the
    // playlists pre-check above): an over-cap albums list refuses on
    // its raw length instead of after walking every entry.
    if (liveSavedAlbums.length > MAX_IMPORT_ALBUMS) {
      toast.error(new Error(`Too many albums to export (${liveSavedAlbums.length}, limit ${MAX_IMPORT_ALBUMS}): this file could not be loaded back. Remove some albums first.`), 'Could not save the playlists');
      return;
    }
    // Canonical-key set for the duplicate-slug refusal below: distinct
    // raw spellings ('Foo', 'foo', a URL ending '/album/Foo') canonicalize
    // to one slug and would dedupe on re-import, losing an entry.
    const seenCanonicalAlbumSlugs = new Set<string>();
    // Index loop (round-49): `.map` preserves sparse holes (JSON then
    // writes them as silent nulls) — a hole must hit the invalid-entry
    // refusal below instead of vanishing from the file.
    const exportAlbumSlugs: string[] = [];
    for (let i = 0; i < liveSavedAlbums.length; i += 1) {
      const a: unknown = liveSavedAlbums[i];
      let slug: unknown;
      try { slug = (a as { albumSlug?: unknown } | null)?.albumSlug; } catch { slug = undefined; }
      // Name the offending entry (display name, else the raw slug) in the
      // refusal below — an empty/whitespace slug itself says nothing.
      let label: string | null = null;
      try {
        const displayName = (a as { displayName?: unknown } | null)?.displayName;
        if (typeof displayName === 'string' && rustTrim(displayName)) label = rustTrim(displayName);
        else if (typeof slug === 'string' && rustTrim(slug)) label = rustTrim(slug);
      } catch { label = null; }
      // Canonical validity, not just typeof: an empty/whitespace or
      // unparseable slug is dropped (or fails) on re-import, so writing
      // it and toasting success would back up a lossy file. Refuse up
      // front, naming the entry, like the playlist/preset checks below.
      const canonicalAlbumSlug = typeof slug === 'string' ? parseCanonicalAlbumSlug(slug) : null;
      if (canonicalAlbumSlug === null) {
        throw new Error(`Album entry #${i + 1}${label ? ` “${label}”` : ''} is invalid, so it could not be saved to a file that can be loaded back. Fix or remove it first.`);
      }
      if (seenCanonicalAlbumSlugs.has(canonicalAlbumSlug)) {
        throw new Error(`Duplicate album slug “${canonicalAlbumSlug}”${label && label !== canonicalAlbumSlug ? ` (album entry #${i + 1} “${label}”)` : ''} could not be saved to a file that can be loaded back: albums with the same canonical slug would be deduped on load, losing one. Fix or remove it first.`);
      }
      seenCanonicalAlbumSlugs.add(canonicalAlbumSlug);
      exportAlbumSlugs.push(slug as string);
    }
    // Fail closed at the import caps (reused verbatim from parsePlaylistExport):
    // writing a full library past them would produce a file the import itself
    // rejects wholesale — a silent unimportable backup. Refuse with the reason
    // instead of opening the save dialog.
    if (livePlaylists.length > MAX_IMPORT_PLAYLISTS) {
      toast.error(new Error(`Too many playlists to export (${livePlaylists.length}, limit ${MAX_IMPORT_PLAYLISTS}): this file could not be loaded back. Remove some playlists first.`), 'Could not save the playlists');
      return;
    }
    if (exportPresets.length > MAX_IMPORT_PRESETS) {
      toast.error(new Error(`Too many presets to export (${exportPresets.length}, limit ${MAX_IMPORT_PRESETS}): this file could not be loaded back. Remove some presets first.`), 'Could not save the playlists');
      return;
    }
    if (exportAlbumSlugs.length > MAX_IMPORT_ALBUMS) {
      toast.error(new Error(`Too many albums to export (${exportAlbumSlugs.length}, limit ${MAX_IMPORT_ALBUMS}): this file could not be loaded back. Remove some albums first.`), 'Could not save the playlists');
      return;
    }
    // The remaining import caps bind just as hard on the way out: a playlist
    // over the per-playlist item cap, a preset over the per-preset property
    // cap, or presets whose properties together blow the aggregate budget
    // would each be rejected/dropped on re-import, so refuse the export
    // instead of toasting success over an unimportable file.
    // Guarded entry label for the cap/invalid refusals below (defined HERE,
    // before the caps, so every refusal names its entry the same guarded
    // way): trimmed name, else trimmed id, else its 1-based index — a
    // non-string/throwing name can neither crash the message nor pose as
    // a plausible-looking "[object Object]".
    const invalidEntryLabel = (entry: unknown, index: number): string => {
      try {
        const rec = entry as { name?: unknown; playlistId?: unknown; presetId?: unknown } | null;
        if (typeof rec?.name === 'string' && rustTrim(rec.name)) return rustTrim(rec.name);
        if (typeof rec?.playlistId === 'string' && rustTrim(rec.playlistId)) return rustTrim(rec.playlistId);
        if (typeof rec?.presetId === 'string' && rustTrim(rec.presetId)) return rustTrim(rec.presetId);
      } catch { /* unreadable entry: fall through to its index label */ }
      return `#${index + 1}`;
    };
    // Item count from the canonical copy when readable (seq-form items
    // have no `.items` to count raw); the raw count covers a canonical
    // null caused BY the over-cap length itself.
    const exportItemCount = (index: number): number => {
      try {
        const cp = canonicalPlaylists[index];
        if (cp) return cp.items.length;
        // Seq-form fallback (round-52): a canonical-null seq entry (e.g.
        // rejected BY the over-cap length itself) carries its items at
        // index 4 (`[playlistId, name, mode, intervalSeconds, items,
        // transition]`), not `.items` — count those so an over-cap seq
        // playlist is refused instead of slipping out as 0 items.
        const entry: unknown = livePlaylists[index];
        try {
          if (Array.isArray(entry)) {
            const seqItems: unknown = entry[4];
            return Array.isArray(seqItems) ? seqItems.length : 0;
          }
        } catch { return 0; }
        return safePlaylistItems(entry).length;
      } catch { return 0; }
    };
    const overItemCapIndex = livePlaylists.findIndex((_p, index) => exportItemCount(index) > MAX_PLAYLIST_ITEMS);
    if (overItemCapIndex >= 0) {
      const overItemCap = livePlaylists[overItemCapIndex];
      toast.error(new Error(`Playlist “${invalidEntryLabel(overItemCap, overItemCapIndex)}” has too many items to export (${exportItemCount(overItemCapIndex)}, limit ${MAX_PLAYLIST_ITEMS}): this file could not be loaded back. Remove some items first.`), 'Could not save the playlists');
      return;
    }
    const overPropertyCapIndex = exportPresets.findIndex((preset) => safePresetPropertyCount(preset) > MAX_PRESET_PROPERTIES);
    if (overPropertyCapIndex >= 0) {
      const overPropertyCap = exportPresets[overPropertyCapIndex];
      toast.error(new Error(`Preset “${invalidEntryLabel(overPropertyCap, overPropertyCapIndex)}” has too many properties to export (${safePresetPropertyCount(overPropertyCap)}, limit ${MAX_PRESET_PROPERTIES}): this file could not be loaded back. Remove some preset properties first.`), 'Could not save the playlists');
      return;
    }
    const totalPresetProperties = exportPresets.reduce((sum, preset) => sum + safePresetPropertyCount(preset), 0);
    if (totalPresetProperties > MAX_IMPORT_PRESET_PROPERTIES_TOTAL) {
      toast.error(new Error(`The presets have too many properties in total to export (${totalPresetProperties}, limit ${MAX_IMPORT_PRESET_PROPERTIES_TOTAL}): this file could not be loaded back. Remove some presets first.`), 'Could not save the playlists');
      return;
    }
    // Property keys colliding after trimming (congruent with the raw-key
    // counts above): the restore trims every key and collapses padded
    // duplicates last-wins, so a file carrying both 'rain' and ' rain '
    // loses all but one value on load behind a success toast. Refuse up
    // front, naming the preset and the colliding trimmed key. Reads are
    // guarded per preset: a malformed preset is left for the validity
    // check below to name instead of throwing here.
    let collidingPropertyKey: string | null = null;
    let collidingPresetLabel: string | null = null;
    for (let presetIndex = 0; presetIndex < exportPresets.length && collidingPropertyKey === null; presetIndex += 1) {
      const preset = exportPresets[presetIndex];
      try {
        const props = (preset as { properties?: unknown } | null)?.properties;
        if (!props || typeof props !== 'object' || Array.isArray(props)) continue;
        const seenTrimmedKeys = new Set<string>();
        for (const rawKey of Object.keys(props)) {
          let trimmedKey: string;
          try { trimmedKey = rustTrim(rawKey); } catch { continue; }
          if (seenTrimmedKeys.has(trimmedKey)) {
            collidingPropertyKey = trimmedKey;
            try {
              const presetName = (preset as { name?: unknown } | null)?.name;
              collidingPresetLabel = typeof presetName === 'string' && rustTrim(presetName) ? rustTrim(presetName) : `#${presetIndex + 1}`;
            } catch { collidingPresetLabel = `#${presetIndex + 1}`; }
            break;
          }
          seenTrimmedKeys.add(trimmedKey);
        }
      } catch { /* malformed preset: validity below names it */ }
    }
    if (collidingPropertyKey !== null) {
      toast.error(new Error(`Preset “${collidingPresetLabel ?? 'a preset'}” has property keys that collide after trimming (“${collidingPropertyKey}”): this file could not be loaded back without losing a value. Remove the duplicate property keys first.`), 'Could not save the playlists');
      return;
    }
    // Entry validity, not just counts: a legacy/corrupt row that fails the
    // import validators would be written to the file, toasted as saved, and
    // then silently dropped on re-import — refuse the export up front,
    // naming the offending entries, instead of backing up a lossy file.
    // Index loop (round-49): `.map(...).filter(...)` silently skips
    // sparse holes, so a hole playlist never reached the refusal.
    const invalidPlaylists: Array<{ p: unknown; i: number }> = [];
    for (let i = 0; i < livePlaylists.length; i += 1) {
      const p: unknown = livePlaylists[i];
      if (!isValidPlaylist(p)) invalidPlaylists.push({ p, i });
    }
    if (invalidPlaylists.length > 0) {
      const shown = invalidPlaylists.slice(0, 5).map(({ p, i }) => `“${invalidEntryLabel(p, i)}”`).join(', ');
      const extra = invalidPlaylists.length > 5 ? ` +${invalidPlaylists.length - 5} more` : '';
      toast.error(new Error(`${plural(invalidPlaylists.length, 'playlist')} could not be saved to a file that can be loaded back (${shown}${extra}): ${invalidPlaylists.length === 1 ? 'it is' : 'they are'} invalid. Fix or remove ${invalidPlaylists.length === 1 ? 'it' : 'them'} first.`), 'Could not save the playlists');
      return;
    }
    const invalidPresets: Array<{ p: unknown; i: number }> = [];
    for (let i = 0; i < exportPresets.length; i += 1) {
      const p: unknown = exportPresets[i];
      if (!isValidPreset(p)) invalidPresets.push({ p, i });
    }
    if (invalidPresets.length > 0) {
      const shown = invalidPresets.slice(0, 5).map(({ p, i }) => `“${invalidEntryLabel(p, i)}”`).join(', ');
      const extra = invalidPresets.length > 5 ? ` +${invalidPresets.length - 5} more` : '';
      toast.error(new Error(`${plural(invalidPresets.length, 'preset')} could not be saved to a file that can be loaded back (${shown}${extra}): ${invalidPresets.length === 1 ? 'it is' : 'they are'} invalid. Fix or remove ${invalidPresets.length === 1 ? 'it' : 'them'} first.`), 'Could not save the playlists');
      return;
    }
    // Cross-entry duplicates the import would silently dedupe (losing
    // data behind a success toast): playlists whose ids collide after
    // trimming (parsePlaylistExport keeps the first) and presets sharing
    // a trimmed name per wallpaper (restore skips later same-name ones).
    // Refuse up front, naming them, instead of backing up a lossy file.
    const seenPlaylistIds = new Set<string>();
    const duplicatePlaylistLabels: string[] = [];
    // Occurrence count, counted SEPARATELY from the deduped display
    // labels: three same-name same-id playlists dedupe to ONE label but
    // are TWO duplicate occurrences — the `+N more` tail and the
    // it/them pronoun must judge occurrences, not the label list.
    let duplicatePlaylistCount = 0;
    // Canonical copies (round-48): a seq-form playlist has no
    // `.playlistId`/`.name` to trim raw — validity above already
    // refused any null canonical copy, so every entry reads here.
    for (const p of canonicalPlaylists) {
      if (!p) continue;
      const trimmedId = rustTrim(p.playlistId);
      if (seenPlaylistIds.has(trimmedId)) {
        duplicatePlaylistCount += 1;
        const label = `“${rustTrim(p.name)}” (${trimmedId})`;
        if (!duplicatePlaylistLabels.includes(label)) duplicatePlaylistLabels.push(label);
      } else {
        seenPlaylistIds.add(trimmedId);
      }
    }
    if (duplicatePlaylistLabels.length > 0) {
      const shownLabels = duplicatePlaylistLabels.slice(0, 5);
      const shown = shownLabels.join(', ');
      // Tail over the DEDUPED labels actually shown (unique labels minus
      // shown labels), never over raw occurrences: three same-label
      // duplicates show ONE label and no "+N more" tail at all.
      const hiddenCount = Math.max(0, duplicatePlaylistLabels.length - shownLabels.length);
      const extra = hiddenCount > 0 ? ` +${hiddenCount} more` : '';
      toast.error(new Error(`Duplicate playlist ids could not be saved to a file that can be loaded back (${shown}${extra}): playlists with the same id would be deduped on load, losing one. Remove or rename ${duplicatePlaylistCount === 1 ? 'it' : 'them'} first.`), 'Could not save the playlists');
      return;
    }
    const seenPresetNames = new Set<string>();
    const duplicatePresetLabels: string[] = [];
    // Occurrence count, counted SEPARATELY from the deduped display
    // labels (playlist parity above).
    let duplicatePresetCount = 0;
    for (const preset of exportPresets) {
      const key = `${canonicalWallpaperIdKey(preset.wallpaperId) ?? rustTrim(preset.wallpaperId)}\u0000${rustTrim(preset.name)}`;
      if (seenPresetNames.has(key)) {
        duplicatePresetCount += 1;
        const label = `“${rustTrim(preset.name)}”`;
        if (!duplicatePresetLabels.includes(label)) duplicatePresetLabels.push(label);
      } else {
        seenPresetNames.add(key);
      }
    }
    if (duplicatePresetLabels.length > 0) {
      const shownLabels = duplicatePresetLabels.slice(0, 5);
      const shown = shownLabels.join(', ');
      // Tail over the DEDUPED labels actually shown (playlist parity):
      // unique labels minus shown labels, never raw occurrences.
      const hiddenCount = Math.max(0, duplicatePresetLabels.length - shownLabels.length);
      const extra = hiddenCount > 0 ? ` +${hiddenCount} more` : '';
      toast.error(new Error(`Duplicate preset names could not be saved to a file that can be loaded back (${shown}${extra}): presets with the same name for the same wallpaper would be deduped on load, losing one. Rename ${duplicatePresetCount === 1 ? 'it' : 'them'} first.`), 'Could not save the playlists');
      return;
    }
    // Duplicate presetIds (round-55): parsePlaylistExport dedupes by
    // TRIMMED presetId (first wins), so two presets sharing a trimmed
    // id — under different wallpapers/names the name check above cannot
    // see — would lose one on re-import behind a success toast. Key
    // the refusal on the trimmed presetId itself and refuse up front.
    const seenExportPresetIds = new Set<string>();
    const duplicatePresetIdLabels: string[] = [];
    let duplicatePresetIdCount = 0;
    for (const preset of exportPresets) {
      const trimmedPresetId = rustTrim(preset.presetId);
      if (seenExportPresetIds.has(trimmedPresetId)) {
        duplicatePresetIdCount += 1;
        const label = `“${rustTrim(preset.name)}” (${trimmedPresetId})`;
        if (!duplicatePresetIdLabels.includes(label)) duplicatePresetIdLabels.push(label);
      } else {
        seenExportPresetIds.add(trimmedPresetId);
      }
    }
    if (duplicatePresetIdLabels.length > 0) {
      const shownIdLabels = duplicatePresetIdLabels.slice(0, 5);
      const shown = shownIdLabels.join(', ');
      const hiddenCount = Math.max(0, duplicatePresetIdLabels.length - shownIdLabels.length);
      const extra = hiddenCount > 0 ? ` +${hiddenCount} more` : '';
      toast.error(new Error(`Duplicate preset ids could not be saved to a file that can be loaded back (${shown}${extra}): presets with the same id would be deduped on load, losing one. Remove or rename ${duplicatePresetIdCount === 1 ? 'it' : 'them'} first.`), 'Could not save the playlists');
      return;
    }
    // Index-looped file build (round-49): a null/hole slot must refuse
    // (throw into the outer catch's toast), never silently omit a
    // playlist from the backup via `.filter`.
    const filePlaylists: Playlist[] = [];
    for (let playlistIndex = 0; playlistIndex < canonicalPlaylists.length; playlistIndex += 1) {
      const canonicalEntry = canonicalPlaylists[playlistIndex];
      if (!canonicalEntry) {
        throw new Error(`Playlist entry #${playlistIndex + 1} is invalid, so it could not be saved to a file that can be loaded back. Fix or remove it first.`);
      }
      filePlaylists.push(canonicalEntry);
    }
    const file: PlaylistExportFile = {
      format: 'truongpaper-playlists',
      version: 1,
      exportedAt: Date.now(),
      // Canonical map-form playlists (round-48): the file carries the
      // same normalized copies the duplicate/cap checks judged, so a
      // seq-form store entry cannot round-trip differently than the
      // checks promised (validity above refused every null copy).
      playlists: filePlaylists,
      // Preset wallpaper ids carry the backend-resolvable canonical
      // spelling in the file (round-50): numeric zeros dropped, the
      // `workshop:` prefix kept/added — a bare numeric stored spelling
      // would miss the stored row on a backend restore.
      presets: exportPresets.map((preset) => {
        try {
          const wid: unknown = (preset as { wallpaperId?: unknown } | null)?.wallpaperId;
          if (typeof wid !== 'string') return preset;
          const canonicalId = canonicalWallpaperIdValue(wid);
          return canonicalId !== null ? { ...preset, wallpaperId: canonicalId } : preset;
        } catch { return preset; }
      }),
      albumSlugs: exportAlbumSlugs,
    };
    // Serialize ONCE, before the save dialog, and refuse an oversized file
    // there: the backend caps the export at MAX_PLAYLIST_IMPORT_BYTES, so
    // stringifying first and checking the byte length here (reusing this
    // exact string for the write) spares the user a completed save dialog
    // whose write the backend then rejects.
    contents = JSON.stringify(file, null, 2);
    const byteLength = typeof TextEncoder !== 'undefined'
      ? new TextEncoder().encode(contents).length
      : contents.length;
    if (byteLength > MAX_PLAYLIST_IMPORT_BYTES) {
      // One-decimal MB (with KB so a file over the limit reads by its
      // delta). When the rounded KB would be IDENTICAL to the limit's
      // (within rounding distance — e.g. a few hundred bytes over, where
      // both sides round to 5120 KB / 5.0 MB), append the EXACT byte
      // count to both sides so the pair never renders as identical
      // strings that hide how far over the file is.
      const formatSize = (bytes: number): string => {
        const base = bytes < 1024 * 1024
          ? `${Math.round(bytes / 1024)} KB`
          : `${(bytes / (1024 * 1024)).toFixed(1)} MB (${Math.round(bytes / 1024)} KB)`;
        const withinRoundingDistance = Math.abs(bytes - MAX_PLAYLIST_IMPORT_BYTES) < 1024 * 1024
          || Math.round(bytes / 1024) === Math.round(MAX_PLAYLIST_IMPORT_BYTES / 1024);
        return withinRoundingDistance ? `${base} (${bytes} bytes)` : base;
      };
      toast.error(new Error(`The playlists file would be too large to save (${formatSize(byteLength)}, limit ${formatSize(MAX_PLAYLIST_IMPORT_BYTES)}): this file could not be loaded back. Remove some playlists or presets first.`), 'Could not save the playlists');
      return;
    }
    } catch (err) {
      toast.error(err, 'Could not save the playlists');
      return;
    }
    // Reserve the in-flight flag BEFORE the dialog await: the Export
    // button disables from it and a concurrent click re-enters nothing.
    // Register in the SHARED playlists-busy registry for the whole
    // dialog+write too (the importingPlaylists claim restorePreset uses
    // when it is not already busy): the local exporting flag is invisible
    // to the drawer's save/delete and to this view's import/save/delete
    // guards, which all consult anyPlaylistsBusy() — an import started
    // while the export write is in flight would otherwise race it.
    // Reserve INSIDE the try (round-48): a throwing busy read/claim
    // between the reserve and the try used to strand the module
    // exporting flag forever (no finally could release it).
    let exportBusyClaimed = false;
    try {
      setExportingPlaylists(true);
      exportBusyClaimed = !isAnyPlaylistsBusy();
      if (exportBusyClaimed) setPlaylistsBusy({ importingPlaylists: true });
      const path = await saveDialog({
        defaultPath: 'truongpaper-playlists.json',
        filters: [{ name: 'TruongPaper playlists', extensions: ['json'] }],
        title: 'Save playlists',
      });
      if (!path) return;
      await exportPlaylistsFile(path, contents);
      toast.success('Playlists saved to a file');
    } catch (err) { toast.error(err, 'Could not save the playlists'); }
    finally {
      // Release BOTH flags in finally, each leg guarded (round-48): a
      // throwing release of the first must never skip the second (or
      // escape the click handler). Local flag first: its settle effect
      // refocuses Export before the shared-flag settle effect below can
      // heading-fallback.
      try { setExportingPlaylists(false); } catch { /* release is best-effort */ }
      try { if (exportBusyClaimed) setPlaylistsBusy({ importingPlaylists: false }); } catch { /* release is best-effort */ }
    }
  };

  /** Guarded duplicate-name check for preset restores: a non-array
   *  list for the wallpaper, or a malformed/throwing entry in it, is
   *  SKIPPED instead of throwing — an unguarded `.some` here threw
   *  after the imported writes had landed, forcing a rollback of a
   *  restore that should simply have proceeded (or skipped cleanly). */
  const presetNameAlreadySaved = (wallpaperId: string, name: string): boolean => {
    try {
      // Trim BOTH sides (Rust trim, guarded): the stored name may carry
      // surrounding whitespace the trimmed import name does not, and an
      // exact-string compare would then restore a duplicate preset.
      let targetName: unknown = name;
      try { targetName = typeof name === 'string' ? rustTrim(name) : name; } catch { targetName = name; }
      const lists = useAppStore.getState().presetsByWallpaper as unknown;
      if (!lists || typeof lists !== 'object') return false;
      // Trim-match the map key (both sides): a preset filed under a
      // padded key still counts as already saved for the trimmed id,
      // and padded spellings of the same key union their lists.
      let targetWallpaperId: unknown = wallpaperId;
      try { targetWallpaperId = typeof wallpaperId === 'string' ? rustTrim(wallpaperId) : wallpaperId; } catch { targetWallpaperId = wallpaperId; }
      if (typeof targetWallpaperId !== 'string' || targetWallpaperId === '') return false;
      // Canonical numeric equivalence (round-49): a preset filed under
      // `workshop:00123` counts as already saved for `123` (and vice
      // versa) — trim-only matching restored a duplicate.
      const targetCanon = canonicalWallpaperIdKey(targetWallpaperId);
      const matchingLists: unknown[] = [];
      for (const [mapKey, listValue] of Object.entries(lists as Record<string, unknown>)) {
        try {
          const mapCanon = canonicalWallpaperIdKey(mapKey);
          if (mapCanon !== null && targetCanon !== null ? mapCanon === targetCanon : rustTrim(mapKey) === targetWallpaperId) {
            if (Array.isArray(listValue)) matchingLists.push(listValue);
          }
        } catch { /* unreadable key: skip this list */ }
      }
      if (matchingLists.length === 0) return false;
      return matchingLists.some((list) => (list as unknown[]).some((entry) => {
        try {
          if (!entry || typeof entry !== 'object') return false;
          const entryName = (entry as { name?: unknown }).name;
          if (typeof entryName !== 'string') return false;
          let trimmedEntryName: string;
          try { trimmedEntryName = rustTrim(entryName); } catch { return false; }
          return trimmedEntryName === targetName;
        } catch { return false; }
      }));
    } catch { return false; }
  };

  /** Restore one preset: temporarily apply its values, save it, then put the wallpaper back.
   *  The rollback snapshot covers only the imported keys: previously-set keys get their old
   *  value back and newly-introduced keys get their project default (the backend has no
   *  property-delete, so a default is the precise behavioural restore available).
   *  Frontend-only limit: `savePreset` snapshots the wallpaper's whole live property row
   *  on the backend — there is no subset-create IPC — so unrelated overrides already live
   *  on the wallpaper at import time are unavoidably included in the saved preset. The
   *  next-best ordering (already used) is: flush pending writes, apply imported
   *  values, save, then roll back only the imported keys.
   *  Returns 'restored', 'restored-except' (saved and rolled back except keys with
   *  neither a prior value nor a project default — those stay live; there is no
   *  property-delete IPC), 'skipped' (not installed / already saved), or
   *  'rollback-failed' (the preset WAS saved, but the live wallpaper could not be
   *  put back). `missingKeys` counts the excepted keys. */
  const restorePresetInner = async (preset: WallpaperPreset): Promise<{ outcome: 'restored' | 'restored-except' | 'skipped' | 'rollback-failed'; missingKeys: number; duplicateKeys: number }> => {
    // Guarded wallpaper lookup: a non-array list (foreign seeded state)
    // reads as "not installed" (skipped), and a null/partial/
    // throwing-getter entry is skipped per-entry instead of throwing a
    // TypeError out of `.find` mid-restore. Accepts either the wallpapers
    // list itself or a state object carrying it (read inside the try).
    const findWallpaperById = (source: unknown, wallpaperId: unknown): WallpaperItem | undefined => {
      try {
        const list: unknown = Array.isArray(source)
          ? source
          : source && typeof source === 'object'
            ? (source as { wallpapers?: unknown }).wallpapers
            : undefined;
        if (!Array.isArray(list)) return undefined;
        // Trim-match BOTH sides: a padded stored wallpaperId still
        // matches its trimmed preset counterpart (and vice versa).
        // Canonical numeric equivalence (round-49): `workshop:00123`
        // in the file matches installed `123` (installed check).
        let targetWallpaperId: string | null = null;
        try { targetWallpaperId = typeof wallpaperId === 'string' ? rustTrim(wallpaperId) : null; } catch { targetWallpaperId = null; }
        if (!targetWallpaperId) return undefined;
        const targetCanon = canonicalWallpaperIdKey(targetWallpaperId);
        return list.find((w) => {
          try {
            if (!w || typeof w !== 'object') return false;
            const entryId: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
            if (typeof entryId !== 'string') return false;
            if (targetCanon !== null) {
              const entryCanon = canonicalWallpaperIdKey(entryId);
              if (entryCanon !== null) return entryCanon === targetCanon;
            }
            return rustTrim(entryId) === targetWallpaperId;
          }
          catch { return false; }
        }) as WallpaperItem | undefined;
      } catch { return undefined; }
    };
    const state = useAppStore.getState();
    let wallpaper = findWallpaperById(state, preset.wallpaperId);
    if (!wallpaper) return { outcome: 'skipped', missingKeys: 0, duplicateKeys: 0 };
    if (presetNameAlreadySaved(preset.wallpaperId, preset.name)) return { outcome: 'skipped', missingKeys: 0, duplicateKeys: 0 };
    // Flush pending debounced writes BEFORE applying the imported values:
    // savePreset flushes pending writes itself before snapshotting, so a
    // pre-restore slider write still debouncing would otherwise land AFTER
    // the imported writes (overwriting them) and be captured into the preset
    // instead of the file's values. Landing them first lets the imported
    // writes below win; the rollback snapshot then reads the landed state.
    // The drain loops until BOTH queues are quiescent in the same pass: each
    // prefix drain resolves the moment its own prefix is quiet, so a write
    // scheduled for the earlier prefix while the other was still draining
    // (e.g. during the adjustment drain) would slip past sequential drains.
    // Queue ops key on the INSTALLED row's stored id spelling
    // (round-52): pending writes are scheduled under that exact
    // spelling (`prop:<stored>:…` / the adjustment key for the stored
    // id), so flushing/draining/checking by the FILE's spelling
    // (`workshop:00123` vs installed `123`) missed every pending write.
    // Snapshot the stored spelling once per drain pass series; the
    // savePreset arg below uses the same installed spelling.
    // Memoized snapshot (round-53): ONE stored spelling per phase —
    // every queue op (drains, hasPending, generation checks), the
    // rewrite loop, savePreset and the rollback below read this same
    // snapshot instead of re-reading a per-read-varying `wallpaperId`
    // getter into different spellings mid-restore. The cache resets
    // when `wallpaper` is replaced by the post-drain refresh below.
    let installedWallpaperIdCache: string | undefined;
    const installedWallpaperId = (): string => {
      if (installedWallpaperIdCache !== undefined) return installedWallpaperIdCache;
      try {
        const installed: unknown = wallpaper?.wallpaperId;
        installedWallpaperIdCache = typeof installed === 'string' && installed !== '' ? installed : preset.wallpaperId;
      } catch { installedWallpaperIdCache = preset.wallpaperId; }
      return installedWallpaperIdCache;
    };
    const drainWritesQuiescent = async (): Promise<void> => {
      // Bounded (like the rollback loops below): a writer that keeps
      // rescheduling during every pass must fail honestly instead of
      // hanging the restore — and with it importingPlaylists — forever.
      const queueWallpaperId = installedWallpaperId();
      for (let attempt = 0; attempt < 25; attempt += 1) {
        wallpaperWrites.flush(`prop:${queueWallpaperId}:`);
        wallpaperWrites.flush(adjustmentWriteKey(queueWallpaperId));
        // A drain rejection propagates (like savePreset's own drain): a
        // pending write that never landed must abort the restore instead
        // of snapshotting over it.
        await Promise.all([
          wallpaperWrites.drain(`prop:${queueWallpaperId}:`),
          wallpaperWrites.drain(adjustmentWriteKey(queueWallpaperId)),
        ]);
        if (!wallpaperWrites.hasPending(`prop:${queueWallpaperId}:`)
          && !wallpaperWrites.hasPending(adjustmentWriteKey(queueWallpaperId))) return;
      }
      throw new Error(`Writes for “${preset.name}” kept changing, so its restore stopped instead of hanging — try again when nothing is adjusting this wallpaper`);
    };
    await drainWritesQuiescent();
    const refreshedWallpaper = findWallpaperById(useAppStore.getState(), preset.wallpaperId);
    // Gone during the drain: skip as not installed rather than writing
    // from the stale snapshot taken before it.
    if (!refreshedWallpaper) return { outcome: 'skipped', missingKeys: 0, duplicateKeys: 0 };
    wallpaper = refreshedWallpaper;
    installedWallpaperIdCache = undefined;
    // Duplicate-name recheck after the awaits: a preset with this name may
    // have been saved while the drain above was in flight.
    if (presetNameAlreadySaved(preset.wallpaperId, preset.name)) return { outcome: 'skipped', missingKeys: 0, duplicateKeys: 0 };
    // Trim keys everywhere: lookups, writes and rollback all use the trimmed form the
    // backend stores, so a padded key can't miss its prior value or default.
    // Null-prototype objects: a "__proto__" key must assign as an own
    // property, not mutate the prototype (and vanish from Object.entries).
    const importedProps: Record<string, string | number | boolean> = Object.create(null);
    // Keys differing only by padding collapse onto one trimmed key
    // (last-wins). Count every collapse so the import can disclose the
    // duplicates instead of silently discarding the earlier values.
    let duplicatePresetKeys = 0;
    for (const [rawKey, value] of Object.entries(preset.properties)) {
      const trimmedKey = rustTrim(rawKey);
      if (Object.hasOwn(importedProps, trimmedKey)) duplicatePresetKeys += 1;
      importedProps[trimmedKey] = value;
    }
    // Missing/non-object property maps read as {} priors, not a throw:
    // a wallpaper row seeded without userProperties/projectJson (or
    // with them null/non-object) simply has no prior values, so every
    // imported key falls through to missingKeys instead of crashing
    // the restore on Object.hasOwn(null, …) / null.general.
    const asStringKeyRecord = (value: unknown): Record<string, unknown> =>
      value !== null && typeof value === 'object' && !Array.isArray(value)
        ? value as Record<string, unknown>
        : {};
    const safeUserProperties = (owner: unknown): Record<string, unknown> => {
      try { return asStringKeyRecord((owner as { userProperties?: unknown } | null)?.userProperties); }
      catch { return {}; }
    };
    const safeProjectProperties = (owner: unknown): Record<string, unknown> => {
      try {
        const projectJson = asStringKeyRecord((owner as { projectJson?: unknown } | null)?.projectJson);
        const general = asStringKeyRecord(projectJson.general);
        return asStringKeyRecord(general.properties);
      } catch { return {}; }
    };
    const rollbackProps: Record<string, string | number | boolean> = Object.create(null);
    let missingKeys = 0;
    const wallpaperUserProperties = safeUserProperties(wallpaper);
    const wallpaperProjectProperties = safeProjectProperties(wallpaper);
    for (const key of Object.keys(importedProps)) {
      // Per-key guarded reads: a prior/default record with a throwing
      // getter (or a throwing hasOwn trap) for THIS key reads as
      // no-prior/no-default and counts missing, instead of throwing out
      // of the loop and aborting the whole restore — the remaining keys
      // still snapshot and roll back normally.
      let prior: unknown;
      try {
        // Own-property only: an inherited member (toString, constructor, …)
        // is not a prior value and must not pose as the rollback target.
        prior = Object.hasOwn(wallpaperUserProperties, key) ? wallpaperUserProperties[key] : undefined;
      } catch { prior = undefined; }
      // Scalar-only rollback target: a null/object/array prior (foreign
      // seeded userProperties) is not a writable property value — fall
      // through to the project-default/missing branch below instead of
      // posing as the rollback target.
      if (prior !== undefined && (typeof prior === 'string' || typeof prior === 'number' || typeof prior === 'boolean')) rollbackProps[key] = prior as string | number | boolean;
      else {
        let fallback: unknown;
        try { fallback = (wallpaperProjectProperties[key] as { value?: unknown } | null | undefined)?.value; }
        catch { fallback = undefined; }
        if (fallback !== undefined && ['string', 'number', 'boolean'].includes(typeof fallback)) rollbackProps[key] = fallback as string | number | boolean;
        else missingKeys += 1;
      }
    }
    // Guarded snapshot (round-53): a throwing/non-object `adjustments`
    // read (or a per-key throwing getter) must not abort the restore —
    // unreadable reads snapshot as {}, and a throwing key drops only
    // that key, keeping the accumulated copy.
    const snapshotAdjustments: Record<string, unknown> = ((): Record<string, unknown> => {
      try {
        const raw: unknown = wallpaper.adjustments;
        if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {};
        const out: Record<string, unknown> = {};
        for (const key of Object.keys(raw)) {
          try { out[key] = (raw as Record<string, unknown>)[key]; } catch { /* drop only this key */ }
        }
        return out;
      } catch { return {}; }
    })();
    // Partial file adjustments: unspecified keys keep the wallpaper's current
    // values instead of resetting to backend defaults when the (whole-object)
    // adjustments write lands — the saved preset must capture the file's
    // values for its keys and the live values for everything else.
    const filledAdjustments = { ...snapshotAdjustments, ...preset.adjustments };
    let rollbackMissingKeys = missingKeys;
    // Imported keys ACTUALLY WRITTEN (successful invoke) before any failure:
    // the rollback's remain-live recount must only include these — a key
    // writeProps never reached (after a throwing write) was never made
    // live, so counting it would disclose a phantom leftover.
    const writtenImportedKeys = new Set<string>();
    // During-restore edits captured at rewrite time (see the rewrite loop
    // below): an edit landing during restore-prep (after the snapshot
    // above, before savePreset) is overwritten in the BACKEND by the
    // imported-value rewrite that makes savePreset snapshot the file —
    // capturing it BY VALUE here lets the rollback re-apply it live
    // afterwards even when a later store refresh no longer shows it (the
    // rollback's fresh re-read alone would then see the imported value
    // and lose the edit). The preset still snapshots the file values;
    // the live wallpaper ends on the user's during-restore edit, and
    // keys preserved this way are never counted as missing (below).
    const preservedPropEdits: Record<string, string | number | boolean> = Object.create(null);
    const preservedAdjustmentEdits: Record<string, unknown> = Object.create(null);
    const writeProps = async (props: Record<string, string | number | boolean>, continueOnError = false) => {
      let firstError: unknown = null;
      let failed = false;
      for (const [propKey, propValue] of Object.entries(props)) {
        try {
          // Installed-row spelling (round-56): a bare/padded file spelling
          // would miss the stored row on this backend raw-id write.
          await invoke('monitor_update_property', { wallpaperId: installedWallpaperId(), propKey, propValue });
          writtenImportedKeys.add(propKey);
        } catch (err) {
          // Rollback attempts every key even when one fails, instead of
          // stranding the remaining keys at their imported values.
          if (!continueOnError) throw err;
          if (!failed) { failed = true; firstError = err; }
        }
      }
      if (failed) throw firstError;
    };
    // Re-snapshot at rollback time (after the savePreset flush): a value
    // changed DURING this restore — neither the imported value nor the
    // pre-restore snapshot — is a during-restore edit and must be preserved
    // instead of being clobbered by the stale snapshot. A fresh value equal
    // to the imported value (or still showing the pre-restore snapshot,
    // when the store has not applied the imported writes) rolls back to
    // the original target exactly as before.
    // Backend values round-trip through f32: a read-back of an imported or
    // snapshot double may differ in the last bits. Compare numbers by their
    // f32 rounding so a round-tripped imported value is not misread as a
    // during-restore edit (and preserved instead of rolled back).
    const sameValue = (a: unknown, b: unknown): boolean =>
      typeof a === 'number' && typeof b === 'number' ? Math.fround(a) === Math.fround(b) : a === b;
    // Capture edits landed during restore-prep into the preserved maps
    // above (called in the rewrite loop AFTER its drain, BEFORE the
    // imported-value rewrite): a fresh value differing from BOTH the
    // imported value and the pre-restore snapshot is a during-restore
    // edit. Later captures overwrite earlier ones for a key (newest edit
    // wins); keys no longer showing an edit keep their earlier capture.
    const capturePreservedEdits = (): void => {
      let fresh: ReturnType<typeof findWallpaperById>;
      try { fresh = findWallpaperById(useAppStore.getState(), preset.wallpaperId); } catch { return; }
      if (!fresh) return;
      try {
        const freshUserProperties = safeUserProperties(fresh);
        for (const key of Object.keys(importedProps)) {
          let freshValue: unknown;
          try { freshValue = Object.hasOwn(freshUserProperties, key) ? freshUserProperties[key] : undefined; } catch { continue; }
          if (freshValue !== undefined
            && (typeof freshValue === 'string' || typeof freshValue === 'number' || typeof freshValue === 'boolean')
            && !sameValue(freshValue, importedProps[key]) && !sameValue(freshValue, rollbackProps[key])) {
            preservedPropEdits[key] = freshValue as string | number | boolean;
          } else if (freshValue !== undefined
            && (sameValue(freshValue, importedProps[key]) || sameValue(freshValue, rollbackProps[key]))) {
            // Reverted to the imported or prior value: drop any earlier
            // capture for this key so the rollback cannot resurrect an
            // edit the user has since undone.
            delete preservedPropEdits[key];
          }
        }
      } catch { /* property capture is best-effort: the rollback re-read below still applies */ }
      try {
        const freshAdjustmentsRaw: unknown = (fresh as { adjustments?: unknown }).adjustments;
        const freshAdjustments = freshAdjustmentsRaw && typeof freshAdjustmentsRaw === 'object' && !Array.isArray(freshAdjustmentsRaw)
          ? freshAdjustmentsRaw as Record<string, unknown>
          : {};
        const snapshotRecord = snapshotAdjustments as unknown as Record<string, unknown>;
        const importedRecord = preset.adjustments as unknown as Record<string, unknown>;
        const keys = new Set([...Object.keys(snapshotRecord), ...Object.keys(importedRecord), ...Object.keys(freshAdjustments)]);
        for (const key of keys) {
          let freshValue: unknown;
          try { freshValue = freshAdjustments[key]; } catch { continue; }
          if (freshValue !== undefined && !sameValue(freshValue, importedRecord[key]) && !sameValue(freshValue, snapshotRecord[key])) {
            preservedAdjustmentEdits[key] = freshValue;
          } else if (freshValue !== undefined
            && (sameValue(freshValue, importedRecord[key]) || sameValue(freshValue, snapshotRecord[key]))) {
            // Reverted to the imported or snapshot value: drop any
            // earlier capture so the rollback merge cannot resurrect
            // an edit the user has since undone.
            delete preservedAdjustmentEdits[key];
          }
        }
      } catch { /* adjustment capture is best-effort: the rollback merge below still applies */ }
    };
    const rollback = async (): Promise<boolean> => {
      try {
        // Installed-row spelling snapshot for EVERY queue op below
        // (round-53): drains, scheduled-since checks and hasPending
        // must key on the stored spelling pending writes are
        // scheduled under — the memoized snapshot savePreset used —
        // never the file's `preset.wallpaperId` spelling.
        const rollbackQueueWallpaperId = installedWallpaperId();
        const fresh = findWallpaperById(useAppStore.getState(), preset.wallpaperId);
        const effectiveRollback: Record<string, string | number | boolean> = Object.create(null);
        for (const [k, v] of Object.entries(rollbackProps)) effectiveRollback[k] = v;
        // Edits captured at rewrite time outrank the pre-restore snapshot
        // (and count as restored, never missing, below): the fresh re-read
        // further down still wins when it shows an even newer edit.
        for (const [k, v] of Object.entries(preservedPropEdits)) effectiveRollback[k] = v;
        let effectiveMissing = 0;
        if (fresh) {
          for (const key of Object.keys(importedProps)) {
            // Only keys actually written before any failure can remain
            // live: never-reached keys (after a throwing writeProps) keep
            // their prior (absent) state and must not be recounted.
            if (!writtenImportedKeys.has(key)) continue;
            // Per-key guarded fresh read (round-54): a throwing
            // hasOwn/index leg for THIS key (hostile record) skips only
            // this key's re-read — the seeded rollback target stands —
            // instead of aborting the whole rollback.
            let freshValue: unknown;
            try {
              const freshUserProperties = safeUserProperties(fresh);
              freshValue = Object.hasOwn(freshUserProperties, key) ? freshUserProperties[key] : undefined;
            } catch {
              // Fresh-read throw counts the key missing (round-55): the
              // seeded target stands, and a written key with no seeded
              // rollback target keeps its imported value live — skipping
              // it here undercounted rollbackMissingKeys (the disclosure
              // and restored-except verdict both judge this count).
              if (!Object.hasOwn(effectiveRollback, key)) effectiveMissing += 1;
              continue;
            }
            if (freshValue !== undefined
              && (typeof freshValue === 'string' || typeof freshValue === 'number' || typeof freshValue === 'boolean')
              && !sameValue(freshValue, importedProps[key]) && !sameValue(freshValue, rollbackProps[key])) {
              effectiveRollback[key] = freshValue as string | number | boolean;
            } else {
              // Revert-to-imported/prior: a fresh value equal to either
              // clears any captured edit seeded above — reset to the
              // prior target (or drop the key when the imported value
              // simply stays live and counts as missing below).
              if (freshValue !== undefined
                && (sameValue(freshValue, importedProps[key]) || sameValue(freshValue, rollbackProps[key]))) {
                if (Object.hasOwn(rollbackProps, key)) effectiveRollback[key] = rollbackProps[key];
                else delete effectiveRollback[key];
              }
              if (!Object.hasOwn(effectiveRollback, key)) effectiveMissing += 1;
            }
          }
        } else {
          // No fresh wallpaper to re-read: a key with a captured
          // during-restore edit (seeded into effectiveRollback above)
          // is restored by the rollback writes, so it must NOT count
          // as missing — only written keys with no rollback target
          // AND no preserved edit remain live as imported values.
          effectiveMissing = [...writtenImportedKeys].filter((key) => !Object.hasOwn(effectiveRollback, key)).length;
        }
        rollbackMissingKeys = effectiveMissing;
        // Adjustments roll back PER KEY (not whole-object): a key edited
        // during the restore (fresh value differs from both the imported and
        // the snapshot value, f32-tolerantly) keeps its fresh value; every
        // other key returns to the snapshot. The merge is computed from a
        // FRESH adjustments read taken AFTER the property writes below —
        // an edit landing during those writes must be seen by the merge,
        // not clobbered by a whole-object invoke built from the stale read.
        const snapshotRecord = snapshotAdjustments as unknown as Record<string, unknown>;
        const importedRecord = preset.adjustments as unknown as Record<string, unknown>;
        const mergeAdjustments = (freshAdjustments: Record<string, unknown> | undefined): Record<string, unknown> => {
          const merged: Record<string, unknown> = { ...snapshotRecord };
          if (freshAdjustments) {
            const keys = new Set([...Object.keys(snapshotRecord), ...Object.keys(importedRecord), ...Object.keys(freshAdjustments)]);
            for (const key of keys) {
              // Per-key guarded fresh read (round-54): a throwing getter
              // for THIS key keeps the snapshot value instead of
              // aborting the whole adjustments merge/rollback.
              let freshValue: unknown;
              try { freshValue = freshAdjustments[key]; } catch { continue; }
              if (freshValue !== undefined && !sameValue(freshValue, importedRecord[key]) && !sameValue(freshValue, snapshotRecord[key])) {
                merged[key] = freshValue;
              } else if (!(key in snapshotRecord)) {
                delete merged[key];
              }
            }
          }
          // Edits captured at rewrite time outrank the merge above: a
          // fresh read that no longer shows them (store refreshed to the
          // imported adjustments) must not resurrect the imported value
          // over a during-restore edit. EXCEPT a fresh value that has
          // REVERTED to the imported or snapshot value: that capture
          // was undone, so the merge result (snapshot/deleted) stands.
          for (const [k, v] of Object.entries(preservedAdjustmentEdits)) {
            // Per-key guarded fresh read (round-54 parity with the loop
            // above): a throwing getter reads as no fresh value, so the
            // captured edit still applies instead of aborting the merge.
            let freshValue: unknown;
            try { freshValue = freshAdjustments ? freshAdjustments[k] : undefined; } catch { freshValue = undefined; }
            if (freshValue !== undefined
              && (sameValue(freshValue, importedRecord[k]) || sameValue(freshValue, snapshotRecord[k]))) continue;
            merged[k] = v;
          }
          return merged;
        };
        const readFreshAdjustments = (): Record<string, unknown> | undefined => {
          try {
            return findWallpaperById(useAppStore.getState(), preset.wallpaperId)?.adjustments as unknown as Record<string, unknown> | undefined;
          } catch { return undefined; }
        };
        // Property rollback, PER KEY with drain + generation recheck each
        // round: a debounced prop write scheduled during the rollback must
        // be drained and its fresh value re-read (a during-rollback edit is
        // preserved, exactly as the snapshot above preserves during-RESTORE
        // edits) before the next invoke for that key — a single whole-object
        // pass would let a write landing mid-pass resurrect the imported
        // value for its key after that key was already rolled back. Loops
        // until a round sees nothing scheduled during its invoke; if a key
        // never quiesces (bounded), the rollback honestly fails.
        const writePropRollbackPerKey = async (): Promise<void> => {
          let firstError: unknown = null;
          let failed = false;
          const noteError = (err: unknown): void => { if (!failed) { failed = true; firstError = err; } };
          for (const propKey of Object.keys(effectiveRollback)) {
            const fullKey = propertyWriteKey(rollbackQueueWallpaperId, propKey);
            let target = effectiveRollback[propKey];
            let keyFailed = false;
            let quiescent = false;
            // Whether this key currently counts in rollbackMissingKeys
            // as "imported value remains live" (revert adopted below
            // with no prior/default target); kept in sync per attempt.
            let revertMissingCounted = false;
            for (let attempt = 0; attempt < 25 && !quiescent; attempt += 1) {
              try { await wallpaperWrites.drain(`prop:${rollbackQueueWallpaperId}:`); }
              catch (err) { noteError(err); keyFailed = true; }
              const freshNow = findWallpaperById(useAppStore.getState(), preset.wallpaperId);
              // Per-key guarded fresh read (round-54): a throwing
              // hasOwn/index leg for THIS key skips this attempt's
              // adoption (the seeded target stands) instead of
              // aborting the whole per-key rollback.
              let freshValueNow: unknown;
              let freshHasNow = false;
              try {
                const freshNowUserProperties = freshNow ? safeUserProperties(freshNow) : {};
                freshHasNow = !!freshNow && Object.hasOwn(freshNowUserProperties, propKey);
                if (freshHasNow) freshValueNow = freshNowUserProperties[propKey];
              } catch { freshHasNow = false; }
              if (freshHasNow) {
                const freshValue = freshValueNow;
                if (freshValue !== undefined
                  && (typeof freshValue === 'string' || typeof freshValue === 'number' || typeof freshValue === 'boolean')
                  && !sameValue(freshValue, importedProps[propKey]) && !sameValue(freshValue, rollbackProps[propKey])) {
                  target = freshValue as string | number | boolean;
                  if (revertMissingCounted) { revertMissingCounted = false; rollbackMissingKeys = Math.max(0, rollbackMissingKeys - 1); }
                } else if (freshValue !== undefined
                  && (sameValue(freshValue, importedProps[propKey]) || sameValue(freshValue, rollbackProps[propKey]))) {
                  // Revert adoption: the user undid their during-restore
                  // edit (fresh now equals the imported or prior value)
                  // — adopt that fresh value and clear the seeded
                  // capture instead of resurrecting the undone edit as
                  // the rollback target for this key.
                  delete preservedPropEdits[propKey];
                  if (Object.hasOwn(rollbackProps, propKey)) {
                    target = rollbackProps[propKey];
                    if (revertMissingCounted) { revertMissingCounted = false; rollbackMissingKeys = Math.max(0, rollbackMissingKeys - 1); }
                  } else {
                    // No prior/default to restore: the imported value
                    // stays live (counted missing below), so write it
                    // back explicitly rather than the seeded edit.
                    target = importedProps[propKey];
                    if (!revertMissingCounted) { revertMissingCounted = true; rollbackMissingKeys += 1; }
                  }
                }
              }
              const generationBeforeInvoke = wallpaperWrites.scheduleGeneration();
              try {
                await invoke('monitor_update_property', { wallpaperId: rollbackQueueWallpaperId, propKey, propValue: target });
              } catch (err) { noteError(err); keyFailed = true; break; }
              // EXACT-key checks only: `fullKey` is the separator-terminated
              // `propertyWriteKey`, so prefix APIs on it match only THIS
              // property's writes, never a sibling property key (`rain` vs
              // `rainIntensity`) — and the pending leg's `includes(fullKey)`
              // can actually match the terminated key pending writes carry.
              const scheduledDuringInvoke = wallpaperWrites.scheduledSince(fullKey, generationBeforeInvoke)
                || wallpaperWrites.pendingKeys(fullKey).includes(fullKey);
              if (!scheduledDuringInvoke) quiescent = true;
            }
            if (!quiescent && !keyFailed) noteError(new Error(`Property “${propKey}” kept changing during rollback`));
          }
          if (failed) throw firstError;
        };
        // Adjustments roll back independently: a property-rollback failure
        // must not strand the (now imported) adjustments live as well.
        let rolledBack = true;
        try { await writePropRollbackPerKey(); } catch { rolledBack = false; }
        // Drain debounced adjustment writes (bounded passes), then re-read
        // adjustments AFTER the prop writes; invoke the merged whole object
        // only when no adjustment write was scheduled during the invoke's
        // own flight (generation recheck) — a write scheduled meanwhile
        // carries a pre-rollback whole-object snapshot that would land
        // after ours and resurrect the imported adjustments, so drain it
        // and re-invoke the recomputed merge (its edit stays preserved).
        try {
          // Loop until quiescent (generation rechecked every round), with a
          // generous bound: if adjustments never quiesce the rollback FAILS
          // honestly instead of reporting success over a still-scheduled
          // write that would resurrect the imported adjustments.
          let adjustmentsQuiescent = false;
          for (let pass = 0; pass < 100 && !adjustmentsQuiescent; pass += 1) {
            try { await wallpaperWrites.drain(adjustmentWriteKey(rollbackQueueWallpaperId)); } catch { /* best effort: the re-read below still sees local state */ }
            const generationBeforeInvoke = wallpaperWrites.scheduleGeneration();
            // Always the merge (never the bare snapshot): when no fresh
            // adjustments can be read, mergeAdjustments(undefined) still
            // applies the captured during-restore adjustment edits over
            // the snapshot instead of silently dropping them.
            await invoke('monitor_update_adjustments', { wallpaperId: rollbackQueueWallpaperId, adjustments: mergeAdjustments(readFreshAdjustments()) });
            const scheduledDuringInvoke = wallpaperWrites.keysScheduledSince(adjustmentWriteKey(rollbackQueueWallpaperId), generationBeforeInvoke).length > 0
              || wallpaperWrites.hasPending(adjustmentWriteKey(rollbackQueueWallpaperId));
            if (!scheduledDuringInvoke) adjustmentsQuiescent = true;
          }
          if (!adjustmentsQuiescent) rolledBack = false;
        } catch { rolledBack = false; }
        return rolledBack;
      } catch {
        return false;
      }
    };
    try {
      // Capture during-restore edits BEFORE the first imported-value
      // writes land: an edit already live against the snapshot must be
      // preserved by value here, because the writes below overwrite it
      // in the backend (and a later store refresh may no longer show
      // it by the time the rewrite-loop capture runs).
      capturePreservedEdits();
      await writeProps(importedProps);
      await invoke('monitor_update_adjustments', { wallpaperId: installedWallpaperId(), adjustments: filledAdjustments });
      // Drawer edits made DURING the restore are debounced writes that
      // savePreset's own flush would land (and snapshot) after the imported
      // writes. Drain them first, then re-write the file's values so the
      // preset snapshots the file, not a during-restore edit; the rollback
      // below still preserves those edits live via its re-snapshot. Loop
      // until a rewrite completes with nothing pending: a write scheduled
      // during the rewrite itself must be drained and overwritten too, so
      // that when savePreset flushes at its entry nothing is left to land
      // between the imported values and the snapshot invoke. The check,
      // the duplicate recheck below and the savePreset call then run in
      // one synchronous stretch (no await between them).
      // Bounded (like the rollback loops): a perpetual rescheduling writer
      // fails honestly through the catch below instead of hanging the
      // restore (and the whole import's busy flag) forever.
      let rewriteQuiescent = false;
      for (let attempt = 0; attempt < 25 && !rewriteQuiescent; attempt += 1) {
        await drainWritesQuiescent();
        // Capture edits that landed during restore-prep BEFORE the
        // imported-value rewrite below overwrites them in the backend:
        // the rollback re-applies these live (see preservedPropEdits), so
        // the rewrite never ultimately overwrites a during-restore edit
        // even though the preset must snapshot the file values here.
        capturePreservedEdits();
        // Quiescence includes debounce timers: a write scheduled during the
        // rewrite may debounce, land AND settle before the hasPending check
        // below (its entry leaving the pending maps while it overwrote the
        // imported value), so pending-only checks break too early. Snapshot
        // the write-generation counter before the rewrite and exit only when
        // a full drain+rewrite cycle saw zero pending AND no write was
        // scheduled for this wallpaper during the rewrite.
        const generationBeforeRewrite = wallpaperWrites.scheduleGeneration();
        await writeProps(importedProps);
        await invoke('monitor_update_adjustments', { wallpaperId: installedWallpaperId(), adjustments: filledAdjustments });
        // Installed-row spelling for the queue checks (round-52, drain
        // parity above): snapshot once for this attempt.
        const rewriteQueueWallpaperId = installedWallpaperId();
        const scheduledDuringRewrite = wallpaperWrites.keysScheduledSince(`prop:${rewriteQueueWallpaperId}:`, generationBeforeRewrite).length > 0
          || wallpaperWrites.keysScheduledSince(adjustmentWriteKey(rewriteQueueWallpaperId), generationBeforeRewrite).length > 0;
        if (!scheduledDuringRewrite
          && !wallpaperWrites.hasPending(`prop:${rewriteQueueWallpaperId}:`)
          && !wallpaperWrites.hasPending(adjustmentWriteKey(rewriteQueueWallpaperId))) rewriteQuiescent = true;
      }
      if (!rewriteQuiescent) throw new Error(`“${preset.name}” kept changing while it was being restored, so it was not saved`);
      // Duplicate-name recheck immediately before savePreset, after all the
      // awaits above: a same-name preset saved meanwhile must skip this one
      // (tagged so the catch rolls back and reports 'skipped', not a failure).
      if (presetNameAlreadySaved(preset.wallpaperId, preset.name)) {
        const duplicate = new Error('duplicate preset name') as Error & { presetRestoreSkipped?: boolean };
        duplicate.presetRestoreSkipped = true;
        throw duplicate;
      }
      // Installed row's stored spelling (round-52): savePreset flushes
      // and snapshots under that exact id, matching the queue keys above.
      await savePreset(installedWallpaperId(), preset.name);
    } catch (err) {
      if ((err as { presetRestoreSkipped?: unknown } | null)?.presetRestoreSkipped) {
        if (!(await rollback())) {
          const failed = new Error(`A preset named “${preset.name}” was saved while this one was being restored, so this preset was skipped — and the wallpaper could not be put back to how it was`);
          (failed as Error & { missingKeys?: number }).missingKeys = rollbackMissingKeys;
          (failed as Error & { duplicateKeys?: number }).duplicateKeys = duplicatePresetKeys;
          throw failed;
        }
        // The rollback landed except keys with no prior value/default: those
        // imported values remain live, so report them (not a bare 0) — the
        // caller counts them and refreshes the store to match.
        return { outcome: 'skipped', missingKeys: rollbackMissingKeys, duplicateKeys: duplicatePresetKeys };
      }
      // Surface a failed pre-save rollback distinctly instead of discarding it:
      // the wallpaper may now be showing the imported values.
      const baseMessage = safeErrorMessageText(err);
      // A CancelledError (the user declined savePreset's trust prompt) must
      // survive as CancelledError through BOTH wrapped paths below: wrapping
      // it in a plain Error defeated the toast layer's cancellation
      // suppression and toasted the cancellation as a failure. Tag the
      // counts onto the original error and rethrow it instead.
      let isCancelled = false;
      try { isCancelled = err instanceof CancelledError; } catch { isCancelled = false; }
      // Tagging must survive NON-Error rejections (backend string errors)
      // and frozen/non-extensible errors: assigning counts onto a string
      // throws (strict mode) and onto a frozen error throws — the old
      // best-effort catch swallowed both and the caller's duplicateKeys/
      // missingKeys disclosure lost the counts. Tag in place only when
      // the assignment verifiably takes; otherwise objectify the error
      // (preserving the message, and CancelledError identity for a
      // cancelled restore) and tag the object.
      const tagCounts = (e: unknown, withMissing: boolean): unknown => {
        const objectify = (): Error & { missingKeys?: number; duplicateKeys?: number } => {
          let tagged: Error & { missingKeys?: number; duplicateKeys?: number };
          if (isCancelled) {
            tagged = new CancelledError() as Error & { missingKeys?: number; duplicateKeys?: number };
          } else {
            tagged = new Error(baseMessage);
            try {
              const name = (e as { name?: unknown } | null)?.name;
              if (typeof name === 'string' && name) tagged.name = name;
            } catch { /* keep the default Error name */ }
          }
          if (withMissing) tagged.missingKeys = rollbackMissingKeys;
          tagged.duplicateKeys = duplicatePresetKeys;
          return tagged;
        };
        if (!e || typeof e !== 'object') return objectify();
        try {
          if (withMissing) (e as Error & { missingKeys?: number }).missingKeys = rollbackMissingKeys;
          (e as Error & { duplicateKeys?: number }).duplicateKeys = duplicatePresetKeys;
          const rec = e as Error & { missingKeys?: number; duplicateKeys?: number };
          if (rec.duplicateKeys !== duplicatePresetKeys || (withMissing && rec.missingKeys !== rollbackMissingKeys)) return objectify();
        } catch { return objectify(); }
        return e;
      };
      if (!(await rollback())) {
        if (isCancelled) throw tagCounts(err as Error, true);
        throw tagCounts(new Error(rollbackMissingKeys > 0
          ? `${baseMessage} — and the wallpaper could not be put back to how it was; ${plural(rollbackMissingKeys, 'imported key')} had no prior value or default to restore`
          : `${baseMessage} — and the wallpaper could not be put back to how it was`), true);
      }
      // Rollback landed except for keys with neither a prior value nor a
      // project default: those imported values stay live. Disclose them on
      // the throw path too (tagged so the caller can count them), instead of
      // reporting a bare pre-save failure that hides the leftover keys.
      if (rollbackMissingKeys > 0) {
        if (isCancelled) throw tagCounts(err as Error, true);
        const disclosed = new Error(`${baseMessage} — and ${plural(rollbackMissingKeys, 'imported key')} with no prior value or default remain live on the wallpaper`);
        (disclosed as Error & { missingKeys?: number }).missingKeys = rollbackMissingKeys;
        (disclosed as Error & { duplicateKeys?: number }).duplicateKeys = duplicatePresetKeys;
        throw disclosed;
      }
      throw tagCounts(err as Error, true);
    }
    // A failed rollback leaves the wallpaper showing the imported values: the preset
    // exists, but it was not cleanly restored — reported distinctly by the caller.
    if (!(await rollback())) return { outcome: 'rollback-failed', missingKeys: rollbackMissingKeys, duplicateKeys: duplicatePresetKeys };
    return { outcome: rollbackMissingKeys > 0 ? 'restored-except' : 'restored', missingKeys: rollbackMissingKeys, duplicateKeys: duplicatePresetKeys };
  };

  // Hold the shared busy registry for the whole restore+preset save (when
  // the import's own importing flag is not already holding it): a drawer
  // save started mid-restore checks the registry and waits instead of
  // writing between the imported rewrite and the savePreset snapshot.
  const restorePreset = async (preset: WallpaperPreset): Promise<{ outcome: 'restored' | 'restored-except' | 'skipped' | 'rollback-failed'; missingKeys: number; duplicateKeys: number }> => {
    const alreadyBusy = isAnyPlaylistsBusy();
    if (!alreadyBusy) setPlaylistsBusy({ importingPlaylists: true });
    try {
      return await restorePresetInner(preset);
    } finally {
      if (!alreadyBusy) setPlaylistsBusy({ importingPlaylists: false });
    }
  };

  const importPlaylists = async (fileList: FileList | null) => {
    const file = fileList?.[0];
    // Mutual exclusion with a save/delete: neither may write while another runs.
    // The busy return clears the input value too: leaving the picked file
    // in place would swallow the user's next pick of the SAME file (no
    // change event for an unchanged value) once the flight settles.
    if (!file || anyPlaylistsBusy()) {
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    // Load gate: with the playlist list not (successfully) loaded, the
    // overwrite prompt below judges against a stale/empty snapshot — an
    // imported playlist could silently overwrite a backend playlist that
    // is absent from the snapshot, with no prompt at all. The albums/
    // presets slices gate too: their existing-entry checks below would
    // otherwise judge against empty maps.
    let importGateReady = false;
    try { importGateReady = !!playlistsLoaded && !!useAppStore.getState().playlistsLoaded && exportImportReadyNow(); } catch { importGateReady = false; }
    if (!importGateReady) {
      toast.error(new Error('Your playlists have not loaded yet — try loading the file again in a moment.'));
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    setImportingPlaylists(true);
    try {
    if (file.size > MAX_PLAYLIST_IMPORT_BYTES) {
      toast.error(new Error(`That file is too large (limit ${Math.round(MAX_PLAYLIST_IMPORT_BYTES / (1024 * 1024))} MB).`), 'Could not load the playlist file');
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    // Safe trim for the draft id, guarded inside this catch-able flow: a
    // foreign draft whose playlistId is non-string (or whose getter
    // throws) must toast + abort the import here instead of escaping the
    // handler as a silent unhandled rejection with no summary at all.
    let draftIdAtImport: string | undefined;
    try {
      draftIdAtImport = draft ? rustTrim(draft.playlistId) : undefined;
    } catch (err) {
      toast.error(err, 'Could not load the playlist file');
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    const draftAtImport = draft;
    const draftDirtyAtImport = draftDirty;
    let parsed: PlaylistExportFile;
    try {
      parsed = parsePlaylistExport(await file.text());
    } catch (err) {
      toast.error(err, 'Could not load the playlist file');
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    // Malformed STORE entries (null/partial/throwing getters) are skipped
    // by the shape guards in the loops below and counted here, so the
    // summary at the end discloses them instead of a TypeError escaping
    // the handler and losing the whole import summary. `failures` is
    // declared up here (before the loops) so a loop-level catch can push
    // to it and still reach that summary.
    let malformedPlaylistEntries = 0;
    let malformedAlbumEntries = 0;
    const failures: unknown[] = [];
    try {
      // Snapshot the live copy of every imported playlist as the overwrite
      // prompt is shown: the per-playlist recheck below compares against this
      // to tell a playlist deleted/overwritten since the prompt (skip it)
      // from one still exactly as the user approved overwriting.
      const promptPlaylists = new Map<string, string>();
      try {
        // Index the store once (first entry per trimmed id wins, like the
        // old `.find`): malformed entries are counted HERE, once, instead
        // of being re-counted by every per-playlist live recheck below.
        const existingById = new Map<string, unknown>();
        try {
          const rawPlaylists = useAppStore.getState().playlists;
          if (Array.isArray(rawPlaylists)) {
            for (const entry of rawPlaylists) {
              const entryId = safeTrimmedPlaylistId(entry);
              if (!entryId) { malformedPlaylistEntries += 1; continue; }
              if (!existingById.has(entryId)) existingById.set(entryId, entry);
            }
          } else if (rawPlaylists != null) {
            malformedPlaylistEntries += 1;
          }
        } catch { malformedPlaylistEntries += 1; }
        for (const p of parsed.playlists) {
          try {
            const importId = safeTrimmedPlaylistId(p);
            if (!importId) { malformedPlaylistEntries += 1; continue; }
            const existing = existingById.get(importId);
            if (existing !== undefined) {
              try { promptPlaylists.set(importId, JSON.stringify(existing)); }
              catch { malformedPlaylistEntries += 1; }
            }
          } catch { malformedPlaylistEntries += 1; }
        }
      } catch (err) { failures.push(err); }
      const overwrites = parsed.playlists.filter((p) => { const pid = safeTrimmedPlaylistId(p); return !!pid && promptPlaylists.has(pid); });
      if (overwrites.length > 0) {
        // Truncate the name list: up to 1000 overwrites would push the
        // dialog actions below the fold behind an unbounded message.
        const shownNames = overwrites.slice(0, 5).map((p) => `“${p.name}”`).join(', ');
        const hiddenCount = overwrites.length - Math.min(overwrites.length, 5);
        const names = hiddenCount > 0 ? `${shownNames} +${hiddenCount} more` : shownNames;
        if (!await confirmAction(
          `Overwrite ${plural(overwrites.length, 'existing playlist')}?`,
          'Overwrite playlists',
          `${names} ${overwrites.length === 1 ? 'is' : 'are'} already in your library and will be replaced by the file’s version.`,
        )) return;
      }
      // Load-gate recheck after the confirm (and the file read): the
      // prompt awaited the user, and a refresh failing meanwhile must
      // stop the import before any playlist write / preset restore /
      // album add judges against the now-stale snapshot. Mirrors the
      // entry gate (playlists slice + albums/presets slices).
      if (!playlistsLoadGateOk() || !exportImportReadyNow()) {
        toast.error(new Error('Your playlists have not loaded yet — try loading the file again in a moment.'));
        return;
      }
      let savedCount = 0;
      let restoredPresets = 0;
      let partialPresets = 0;
      let partialMissingKeys = 0;
      let skippedPresets = 0;
      let skippedMissingKeys = 0;
      let duplicatePresetKeysTotal = 0;
      let rollbackFailedPresets = 0;
      let rollbackFailedMissingKeys = 0;
      let presetThrew = false;
      let skippedPlaylistsImport = 0;
      let threwExceptKeys = 0;
      const savedPlaylistIds = new Set<string>();
      try {
      for (const p of parsed.playlists) {
        try {
          // Live-store recheck before each save: a playlist deleted, created or
          // overwritten since the prompt snapshot must not be clobbered (or
          // resurrected) by this import's stale file copy. The live scan is
          // shape-guarded: a null/partial store entry is skipped (already
          // counted once at the prompt snapshot) instead of throwing a
          // TypeError out of the loop and losing the import summary.
          const importId = safeTrimmedPlaylistId(p);
          if (!importId) { malformedPlaylistEntries += 1; skippedPlaylistsImport += 1; continue; }
          let liveNow: unknown;
          let liveFound = false;
          // Fail closed on an unreadable live list: a non-array list (or a
          // throwing read/scan) cannot prove this playlist is absent or
          // unchanged, so it must read as CHANGED (skip the save) — never
          // as "no live entry", which would overwrite an unseen playlist
          // the prompt snapshot also could not see.
          let liveUnreadable = false;
          try {
            const rawPlaylists = useAppStore.getState().playlists;
            if (Array.isArray(rawPlaylists)) {
              for (const entry of rawPlaylists) {
                if (safeTrimmedPlaylistId(entry) === importId) { liveNow = entry; liveFound = true; break; }
              }
            } else {
              liveUnreadable = true;
            }
          } catch { liveUnreadable = true; }
          const promptJson = promptPlaylists.get(importId);
          let changed: boolean;
          try {
            changed = liveUnreadable ? true : promptJson !== undefined ? (!liveFound || JSON.stringify(liveNow) !== promptJson) : liveFound;
          } catch {
            malformedPlaylistEntries += 1;
            skippedPlaylistsImport += 1;
            continue;
          }
          if (changed) {
            skippedPlaylistsImport += 1;
            continue;
          }
          try { await savePlaylist(p); savedCount += 1; savedPlaylistIds.add(importId); }
          catch (err) { failures.push(err); }
        } catch (err) { failures.push(err); }
      }
      } catch (err) { failures.push(err); }
      for (const preset of parsed.presets) {
        try {
          const result = await restorePreset(preset);
          duplicatePresetKeysTotal += result.duplicateKeys;
          if (result.outcome === 'restored') restoredPresets += 1;
          else if (result.outcome === 'restored-except') { partialPresets += 1; partialMissingKeys += result.missingKeys; }
          else if (result.outcome === 'rollback-failed') { rollbackFailedPresets += 1; rollbackFailedMissingKeys += result.missingKeys; }
          else { skippedPresets += 1; skippedMissingKeys += result.missingKeys; }
        } catch (err) {
          presetThrew = true;
          failures.push(err);
          const missing = readTaggedCount(err, 'missingKeys');
          if (missing > 0) threwExceptKeys += missing;
          const dupKeys = readTaggedCount(err, 'duplicateKeys');
          if (dupKeys > 0) duplicatePresetKeysTotal += dupKeys;
        }
      }
      let savedAlbumsCount = 0;
      let skippedExistingAlbumsCount = 0;
      // Count malformed saved-album entries ONCE up front (the per-slug
      // live checks below skip them shape-guardedly, without recounting
      // them for every slug).
      try {
        const rawAlbums = useAppStore.getState().savedAlbums;
        if (Array.isArray(rawAlbums)) {
          for (const entry of rawAlbums) {
            if (!safeStoredAlbumSlug(entry)) malformedAlbumEntries += 1;
          }
        } else if (rawAlbums != null) {
          malformedAlbumEntries += 1;
        }
      } catch { malformedAlbumEntries += 1; }
      try {
      for (const slug of parsed.albumSlugs) {
        try {
          const normalized = normalizeAlbumSlug(slug);
          // Judge against the live store (addAlbum updates it), not the list
          // captured at click — shape-guarded so a null/partial/throwing
          // store entry is skipped instead of throwing out of the loop.
          // Fail closed on an unreadable live list: a non-array list (or a
          // throwing read/scan) cannot prove this album is absent, so it
          // reads as PRESENT (skip addAlbum) — never as not-saved, which
          // would re-add an album the unseen list may already hold.
          let alreadySaved = false;
          try {
            const rawAlbums = useAppStore.getState().savedAlbums;
            if (Array.isArray(rawAlbums)) {
              alreadySaved = rawAlbums.some((a) => safeStoredAlbumSlug(a) === normalized);
            } else {
              alreadySaved = true;
            }
          } catch {
            alreadySaved = true;
          }
          if (alreadySaved) { skippedExistingAlbumsCount += 1; continue; }
          try { await addAlbum(normalized); savedAlbumsCount += 1; }
          catch (err) { failures.push(err); }
        } catch (err) { failures.push(err); }
      }
      } catch (err) { failures.push(err); }
      // An imported playlist that overwrites the one open as a draft invalidates that
      // draft — but only when that playlist's save actually succeeded; a failed save
      // leaves the store copy untouched, so the draft must stay open. And only when
      // the current draft is still the one open at import start: a newer draft
      // opened during the import must not be discarded by this completion.
      // Live identity (module-level, App-lifted), not this possibly-dead
      // instance's frozen ref — see livePlaylistsDraftRef.
      if (draftIdAtImport && savedPlaylistIds.has(draftIdAtImport) && livePlaylistsDraftRef.current === draftAtImport) {
        closeDraft();
        // Closing silently would discard the draft's unsaved edits without a
        // trace: warn when the closed draft was dirty at import start.
        if (draftDirtyAtImport) {
          toast.error(new Error('The import replaced the playlist you were editing, so this draft was closed and its unsaved edits were discarded.'), 'Playlist replaced by import');
        }
      }
      // A preset whose (pre-save) rollback threw may leave imported values
      // live even though no preset counted as restored/rollback-failed:
      // refresh in that case too so the store re-reads the live wallpaper.
      // A failed refresh must surface, not be swallowed: the disclosed
      // leftovers above may not be what the store now shows.
      let refreshError: unknown = null;
      if (restoredPresets > 0 || partialPresets > 0 || rollbackFailedPresets > 0 || presetThrew || skippedMissingKeys > 0) {
        try { await refreshAll(); } catch (err) { refreshError = err; }
      }
      const problems: string[] = [];
      // Label by cause: duplicates and budget-skipped presets are skipped
      // entries, not invalid ones.
      if (parsed.invalidPlaylists) problems.push(`${plural(parsed.invalidPlaylists, 'invalid playlist')} skipped`);
      if (parsed.duplicatePlaylists) problems.push(`${plural(parsed.duplicatePlaylists, 'duplicate playlist')} skipped`);
      if (!parsed.invalidPlaylists && !parsed.duplicatePlaylists && parsed.droppedPlaylists) problems.push(`${plural(parsed.droppedPlaylists, 'playlist')} skipped`);
      if (parsed.invalidPresets) problems.push(`${plural(parsed.invalidPresets, 'invalid preset')} skipped`);
      // Duplicate-preset disclosure in ALL mixes (round-55): the old
      // generic droppedPresets line only fired when nothing invalid or
      // over-budget had dropped, hiding the duplicate count whenever it
      // co-occurred with either. Duplicates are their own cause (valid
      // entries deduped by trimmed presetId), named unconditionally.
      if (parsed.duplicatePresets) problems.push(`${plural(parsed.duplicatePresets, 'duplicate preset')} skipped`);
      if (parsed.overBudgetPresets) problems.push(`${plural(parsed.overBudgetPresets, 'preset')} skipped over the file's property budget`);
      if (duplicatePresetKeysTotal > 0) problems.push(`${plural(duplicatePresetKeysTotal, 'duplicate preset key')} differing only by padding collapsed to the last value`);
      // Generic remainder only (round-55): whatever droppedPresets still
      // holds beyond the named causes — never a double-count of the
      // invalid/duplicate/over-budget lines above.
      const remainingDroppedPresets = (parsed.droppedPresets ?? 0)
        - (parsed.invalidPresets ?? 0) - (parsed.duplicatePresets ?? 0) - (parsed.overBudgetPresets ?? 0);
      if (remainingDroppedPresets > 0) problems.push(`${plural(remainingDroppedPresets, 'preset')} skipped`);
      if (parsed.invalidAlbumSlugs) problems.push(`${plural(parsed.invalidAlbumSlugs, 'invalid album')} skipped`);
      // Per-entry drops (non-string / empty / duplicate slugs) are counted
      // in droppedAlbumSlugs but NOT in invalidAlbumSlugs (which only counts
      // a present-but-non-array section): disclose the remainder too.
      const droppedAlbumEntries = (parsed.droppedAlbumSlugs ?? 0) - (parsed.invalidAlbumSlugs ?? 0);
      if (droppedAlbumEntries > 0) problems.push(`${plural(droppedAlbumEntries, 'album')} skipped (empty, duplicate or not text)`);
      if (skippedExistingAlbumsCount > 0) problems.push(`${plural(skippedExistingAlbumsCount, 'album')} skipped because already saved`);
      if (partialPresets > 0) problems.push(`${plural(partialPresets, 'preset')} restored except ${plural(partialMissingKeys, 'key')} with no default remain live on the wallpaper`);
      if (skippedPresets > 0) problems.push(`${plural(skippedPresets, 'preset')} skipped (wallpaper not installed, or already saved)`);
      if (rollbackFailedPresets > 0) problems.push(`${plural(rollbackFailedPresets, 'preset')} saved, but the live wallpaper still shows the imported values (it could not be put back)${rollbackFailedMissingKeys > 0 ? `; ${plural(rollbackFailedMissingKeys, 'imported key')} with no prior value or default remain live on the wallpaper` : ''}`);
      if (skippedPlaylistsImport > 0) problems.push(`${plural(skippedPlaylistsImport, 'playlist')} skipped because it changed or was deleted while the import was waiting`);
      if (malformedPlaylistEntries > 0) problems.push(`${plural(malformedPlaylistEntries, 'malformed playlist in your library')} skipped`);
      if (malformedAlbumEntries > 0) problems.push(`${plural(malformedAlbumEntries, 'malformed album in your library')} skipped`);
      if (threwExceptKeys > 0) problems.push(`${plural(threwExceptKeys, 'imported key')} with no prior value or default remain live on the wallpaper (its preset was not saved)`);
      if (skippedMissingKeys > 0) problems.push(`${plural(skippedMissingKeys, 'imported key')} with no prior value or default remain live on the wallpaper (its preset was skipped)`);
      if (refreshError !== null) problems.push(`the library could not be refreshed after the restore (${safeErrorMessageText(refreshError)})`);
      if (problems.length > 0) toast.error(new Error(problems.join('; ')), 'Some entries were skipped');
      if (failures.length > 0) {
        // A preserved CancelledError first in the list is suppressed by
        // toast.error and would hide later REAL failures: surface the
        // first non-cancelled failure instead (an all-cancelled import
        // stays silent, as before).
        const realFailures = failures.filter((f) => !(f instanceof CancelledError));
        const firstRealFailure = realFailures[0];
        if (firstRealFailure !== undefined) {
          // Title counts NON-CANCELLED failures only: cancelled entries
          // suppressed above must not inflate the "Could not load N
          // entries" count.
          toast.error(firstRealFailure, `Could not load ${plural(realFailures.length, 'entry')} from the file`);
        }
      }
      const savedPresets = restoredPresets + partialPresets + rollbackFailedPresets;
      if (savedCount > 0 || savedAlbumsCount > 0 || savedPresets > 0) {
        const presetPart = savedPresets > 0 ? ` and restored ${plural(savedPresets, 'preset')}` : '';
        toast.success(`Loaded ${plural(savedCount, 'playlist')} and ${plural(savedAlbumsCount, 'album')}${presetPart}`);
      } else if (failures.length === 0 && problems.length === 0) {
        toast.info('Nothing to load — the file has no playlists or albums.');
      }
    } finally {
      if (fileRef.current) fileRef.current.value = '';
    }
    } finally {
      setImportingPlaylists(false);
      if (fileRef.current) fileRef.current.value = '';
    }
  };

  const intervalLabel = (seconds: number) =>
    seconds === 0 ? 'manual only' : `every ${ROTATION_INTERVALS.find((r) => r.seconds === seconds)?.label ?? `${seconds}s`}`;

  return (
    <div>
      <ViewHeader
        title="Playlists"
        subtitle="Mix photos and wallpapers. Pick a playlist for each display in Displays."
        actions={
          <>
            <button type="button" ref={exportBtnRef} className="button" disabled={!exportImportReady || savingDraft || importingPlaylists || deletingPlaylist || exportingPlaylists} aria-busy={exportingPlaylists}
              onFocus={() => { exportHadFocusRef.current = true; }}
              onBlur={(event) => {
                if (exportingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) exportHadFocusRef.current = false;
              }}
              onClick={() => void exportPlaylists()}>
              <Download size={14} /> Save playlists to a file
            </button>
            <button type="button" className="button" disabled={!exportImportReady || importingPlaylists || savingDraft || deletingPlaylist} aria-busy={importingPlaylists} onClick={() => fileRef.current?.click()}>
              <Upload size={14} /> {importingPlaylists ? 'Loading…' : 'Load playlists from a file'}
            </button>
            <input
              ref={fileRef}
              type="file"
              accept="application/json,.json"
              aria-label="Import playlist file"
              disabled={!exportImportReady || importingPlaylists || savingDraft || deletingPlaylist}
              style={{ display: 'none' }}
              onChange={(e) => void importPlaylists(e.target.files)}
            />
          </>
        }
      />

      <SectionTitle>Your playlists</SectionTitle>
      <div className="stack">
        {playlistRows.map((p) => {
          const users = usedBy(p.playlistId);
          return (
            <div key={p.playlistId} className="card playlist-row">
              <div className="playlist-row-main">
                <div className="playlist-name">{p.name}</div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {PLAYLIST_MODE_LABEL[p.mode]} · {plural(p.items.length, 'item')} · {intervalLabel(p.intervalSeconds)}
                </div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {users.length ? `Playing on: ${users.join(', ')}` : 'Not used by any display'}
                </div>
              </div>
              <button type="button" className="button" data-playlist-id={p.playlistId} aria-label={`Edit ${p.name}`} disabled={!playlistsLoaded || loadFailed || savingDraft || importingPlaylists || deletingPlaylist} onClick={() => void editPlaylist(p)}>
                <Pencil size={13} /> Edit
              </button>
              <button type="button" className="button button-quiet" aria-label={`Delete ${p.name}`} disabled={!playlistsLoaded || loadFailed || savingDraft || importingPlaylists || deletingPlaylist} onClick={() => void removePlaylist(p)}>
                <Trash2 size={13} /> Delete
              </button>
            </div>
          );
        })}
        {/* Hard load failure is ALWAYS visible: after a post-load hard
            failure `loaded` stays true, so gating this on !loaded made it
            vanish (and the empty state below claimed "No playlists yet"
            over a failed load). */}
        {loadFailed && (
          <div className="view-loading" role="alert">
            Could not load your playlists.
            <button type="button" className="button" style={{ marginLeft: 10 }}
              onClick={() => void refreshAll().catch(() => {})}>Retry</button>
          </div>
        )}
        {playlistRows.length === 0 && !draft && !loaded && !loadFailed && (
          <div className="view-loading" role="status">
            Loading…
          </div>
        )}
        {/* Soft slice failures too, not just !playlistsLoaded: an albums/
            presets soft-fail leaves playlistsLoaded true but disables
            Save/Load to a file (exportImportReady) over empty/stale
            sections — that needs the same visible alert + retry instead
            of silently disabled buttons. `loaded && !loadFailed` keeps
            this disjoint from the loading state and the hard-failure
            alert above (exportImportReady already subsumes both). Shown
            regardless of an open draft (the hard-failure alert above is
            draft-independent too). The text names the failed slices.
            Creating a playlist does NOT need the albums/presets slices, so
            the empty state / New button below gate only on playlistsLoaded
            (not exportImportReady): with zero playlists and an albums/
            presets soft-fail there must still be a create path. */}
        {loaded && !loadFailed && !exportImportReady && (
          <div className="view-loading" role="alert">
            Could not load your {softFailedLabels || 'playlists'}.
            <button type="button" className="button" style={{ marginLeft: 10 }}
              onClick={() => void refreshAll().catch(() => {})}>Retry</button>
          </div>
        )}
        {playlistRows.length === 0 && !draft && loaded && !loadFailed && playlistsLoaded && (
          <div className="empty-state" role="status">
            No playlists yet.
            <div className="empty-actions">
              <button type="button" className="button button-primary" disabled={savingDraft || importingPlaylists || deletingPlaylist} onClick={startNewPlaylist}>Create your first playlist</button>
            </div>
          </div>
        )}
        {/* Hidden while the empty state's Create affordance shows (same
            action twice) and while a hard load failure is up (neither
            create path may run over a failed load). */}
        {!draft && playlistsLoaded && !loadFailed && !(playlistRows.length === 0 && loaded) && (
          <button type="button" className="button" style={{ alignSelf: 'flex-start' }} disabled={savingDraft || importingPlaylists || deletingPlaylist} onClick={startNewPlaylist}>
            <Plus size={14} /> New playlist
          </button>
        )}
      </div>

      {draft && (
        <div ref={draftCardRef} className="card" style={{ padding: 16, marginTop: 12 }}
          onFocusCapture={() => { draftPanelHadFocusRef.current = true; }}
          onBlurCapture={(event) => {
            if (draftBusyRenderRef.current) return;
            const next = event.relatedTarget as Node | null;
            if (!(next instanceof Node && draftCardRef.current?.contains(next))) draftPanelHadFocusRef.current = false;
          }}>
          <PlaylistEditor value={draft} onChange={setDraft} disabled={savingDraft || importingPlaylists || deletingPlaylist} stash={draftStash} onStashChange={setDraftStash} />
          <div style={{ display: 'flex', gap: 8, marginTop: 14 }}>
            <button
              type="button"
              data-action="save"
              ref={draftSaveBtnRef}
              className="button button-primary"
              disabled={!playlistsLoaded || loadFailed || !playlistIsValid(draft) || savingDraft || importingPlaylists || deletingPlaylist}
              onFocus={() => { draftSaveHadFocusRef.current = true; }}
              onBlur={(event) => {
                if (draftBusyRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) draftSaveHadFocusRef.current = false;
              }}
              onClick={() => void saveDraft()}
            >
              <Save size={14} /> {savingDraft ? 'Saving…' : 'Save playlist'}
            </button>
            <button type="button" data-action="cancel" className="button" disabled={savingDraft} onClick={() => void cancelDraft()}>
              Cancel
            </button>
          </div>
        </div>
      )}

    </div>
  );
};
