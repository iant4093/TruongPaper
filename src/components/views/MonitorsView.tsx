// src/components/views/MonitorsView.tsx
// View 4: "Monitors & Fit" View
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Copy, Lock } from 'lucide-react';
import { currentWallpaperForMonitor, isApplicationWallpaperType, type PendingUntrustedApplication, useAppStore } from '../../store/useAppStore';
import { rustTrim, sourceFromKey, sourceKey } from '../../lib/format';
import { CancelledError, toast } from '../../store/feedback';
import { Dropdown } from '../Dropdown';
import type { AppSettings, MonitorInfo, PhotoItem, PhotoStatus, WallpaperItem, WallpaperSource } from '../../types/ipc';
import { monitorVolumeWriteKey, wallpaperWrites } from '../../lib/writeQueue';
import { Badge, SectionTitle, ToggleRow, ViewHeader } from '../ui';
import { ensureApplicationTrusted, isApplicationTrusted } from '../applicationTrust';
import { bumpSavingCount, isBackupImporting, useSettingsBusy } from '../settingsBusy';

/** Canonical wallpaper-type key: Rust-trimmed and case-folded (mirrors
 *  AllWallpapersView's `canonicalWallpaperType`). Stored types can arrive
 *  padded/cased (' Scene ', 'VIDEO', ' Application '), so every exact type
 *  check in this view goes through this key (and
 *  `isApplicationWallpaperType` for the trust-gated application checks). */
export const canonicalMonitorWallpaperType = (type: unknown): string =>
  typeof type === 'string' ? rustTrim(type).toLowerCase() : '';

/** Pinned-native types (video/web/application, canonical spellings): these
 *  draw their own per-display runtime and never the span picture. */
const isPinnedNativeWallpaperType = (type: unknown): boolean => {
  const canonical = canonicalMonitorWallpaperType(type);
  return canonical === 'video' || canonical === 'web' || isApplicationWallpaperType(type);
};

/** Live backup-import read for the picker/clone/lock-screen gates: a
 *  throwing registry read fails OPEN only as "not provably importing"
 *  (the module-state check itself cannot throw in practice). */
const liveBackupImporting = (): boolean => {
  try { return isBackupImporting() === true; } catch { return false; }
};

/** One guarded `type` read off a resolved wallpaper item: a throwing
 *  getter (or a null/foreign item) reads as undefined — not pinned —
 *  instead of throwing through the span-source pinned checks. */
const guardedWallpaperTypeOf = (item: unknown): unknown => {
  try { return (item as { type?: unknown } | null | undefined)?.type; } catch { return undefined; }
};

/** Display name with a stable fallback when the backend sends an empty one.
 *  Non-string guards: a numeric/object `name` has no `.trim` (calling it
 *  throws) and a throwing getter must not escape — each field is read
 *  safely, a non-string/blank name falls through to a string monitor id,
 *  then 'Display'. */
export const monitorLabel = (m: MonitorInfo) => {
  try {
    const name: unknown = (m as { name?: unknown } | null | undefined)?.name;
    if (typeof name === 'string' && name.trim()) return name.trim();
  } catch { /* fall through to the id */ }
  try {
    const id: unknown = (m as { monitorId?: unknown } | null | undefined)?.monitorId;
    if (typeof id === 'string' && id) return id;
  } catch { /* fall through */ }
  return 'Display';
};

/** Wallpaper title with a stable fallback: a non-string/blank title (or a
 *  throwing getter) reads as 'Wallpaper', never a throwing/non-string
 *  React child or a "[object Object]" option label. */
export const wallpaperTitleOf = (w: unknown): string => {
  try {
    const title: unknown = (w as { title?: unknown } | null | undefined)?.title;
    return typeof title === 'string' && rustTrim(title) ? title : 'Wallpaper';
  } catch { return 'Wallpaper'; }
};

/** Caption dimensions ("1920 × 1080"): only finite numeric width/height
 *  render — a NaN/Infinity/string/object dimension (or a throwing getter)
 *  reads as no dims, never "NaN × Infinity" or a throwing React child. */
export const monitorDimsLabel = (m: MonitorInfo, separator = ' × '): string => {
  try {
    const w: unknown = (m as { width?: unknown } | null | undefined)?.width;
    const h: unknown = (m as { height?: unknown } | null | undefined)?.height;
    return typeof w === 'number' && typeof h === 'number' && Number.isFinite(w) && Number.isFinite(h)
      ? `${w}${separator}${h}` : '';
  } catch { return ''; }
};
/** The primary display's reported refresh rate (“165 Hz”), or null when none is reported.
 *  The payload cannot distinguish a measured rate from a 60 Hz fallback, so the label
 *  makes no “measured” claim. The backend sends the primary's rate on every monitor,
 *  so only the primary row may show it. */
export const refreshRateLabel = (m: MonitorInfo): string | null => {
  // Single guarded snapshot reads: each field is read ONCE (a
  // per-read-varying getter must not pair one read's verdict with
  // another's), and a null/foreign/throwing entry reads as no rate.
  try {
    const isPrimary: unknown = (m as { isPrimary?: unknown } | null | undefined)?.isPrimary;
    const hz: unknown = (m as { refreshRateHz?: unknown } | null | undefined)?.refreshRateHz;
    return isPrimary && typeof hz === 'number' && Number.isFinite(hz) && hz > 0 ? `${Math.round(hz)} Hz` : null;
  } catch { return null; }
};

/** Guarded wallpapers walk snapshot: each entry's `wallpaperId` and `type`
 *  are read ONCE into a plain snapshot (the original entry kept for callers
 *  that need it). Null/foreign entries and throwing getters are skipped
 *  per entry; a throwing iterator keeps the collected prefix; a non-array
 *  list snapshots as empty. Every later derivation reads the snapshot, so
 *  a changing getter can neither throw a later read nor pair one read's
 *  id with another's type. */
const snapshotWallpapers = (list: unknown): Array<{ wallpaperId: unknown; type: unknown; previewPath: unknown; item: unknown }> => {
  const out: Array<{ wallpaperId: unknown; type: unknown; previewPath: unknown; item: unknown }> = [];
  try {
    if (!Array.isArray(list)) return out;
    for (const w of list) {
      try {
        if (!w || typeof w !== 'object') continue;
        const wallpaperId: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
        const type: unknown = (w as { type?: unknown }).type;
        // previewPath read ONCE into the snapshot (its own guard: a
        // throwing previewPath must not drop an otherwise usable entry
        // for the id/type-only callers). The trust effect key below keys
        // on this captured value so an executable swap that moves the
        // preview/version path re-runs the trust check for the same id.
        let previewPath: unknown;
        try { previewPath = (w as { previewPath?: unknown }).previewPath; } catch { previewPath = undefined; }
        out.push({ wallpaperId, type, previewPath, item: w });
      } catch { /* skip this entry */ }
    }
  } catch { /* throwing iteration: keep the collected prefix */ }
  return out;
};

/** Guarded monitors snapshot: each entry's fields are read ONCE into a
 *  plain MonitorInfo copy (the `activeSource` object reference is kept —
 *  its readers are already guarded, e.g. `guardedActiveSource`). Null/
 *  foreign entries, entries whose field reads throw, and entries without
 *  a usable string monitorId (they cannot key, select, or be found) are
 *  skipped per entry; a throwing iterator keeps the collected prefix; a
 *  non-array list snapshots as empty. Every render derivation (find,
 *  lengths, maps, isPrimary badges) reads these snapshots, so a hostile
 *  entry can neither throw render nor change between the count and the
 *  row that count describes. */
export const snapshotMonitors = (list: unknown): MonitorInfo[] => {
  const out: MonitorInfo[] = [];
  // Deduped by monitorId (first usable entry wins): duplicate rows for one
  // display would mint duplicate React keys and double-count displays.
  const seenIds = new Set<string>();
  try {
    if (!Array.isArray(list)) return out;
    for (const m of list) {
      try {
        if (!m || typeof m !== 'object' || Array.isArray(m)) continue;
        const entry = m as Record<string, unknown>;
        const readField = (field: string): unknown => entry[field];
        const monitorId: unknown = readField('monitorId');
        if (typeof monitorId !== 'string' || !monitorId || seenIds.has(monitorId)) continue;
        out.push({
          monitorId,
          name: readField('name'),
          width: readField('width'),
          height: readField('height'),
          // Geometry evidence preserved as raw guarded copies (the typed
          // MonitorInfo carries no coordinate fields today): dropping them
          // here would lose the geometry-origin span evidence downstream
          // (`geometryOriginMonitor` reads x/y, originX/originY,
          // origin_x/origin_y, positionX/positionY, position_x/position_y,
          // origin.{x,y} and position.{x,y}).
          x: readField('x'),
          y: readField('y'),
          originX: readField('originX'),
          originY: readField('originY'),
          origin_x: readField('origin_x'),
          origin_y: readField('origin_y'),
          positionX: readField('positionX'),
          positionY: readField('positionY'),
          position_x: readField('position_x'),
          position_y: readField('position_y'),
          origin: readField('origin'),
          position: readField('position'),
          scaleFactor: readField('scaleFactor'),
          refreshRateHz: readField('refreshRateHz'),
          isPrimary: readField('isPrimary'),
          isPortrait: readField('isPortrait'),
          userPaused: readField('userPaused'),
          policyState: readField('policyState'),
          activeSource: readField('activeSource'),
          activeWallpaperId: readField('activeWallpaperId'),
          volume: readField('volume'),
          spanSourceId: readField('spanSourceId'),
        } as MonitorInfo);
        seenIds.add(monitorId);
      } catch { /* skip this entry */ }
    }
  } catch { /* throwing iteration: keep the collected prefix */ }
  return out;
};

/** One guarded string-id read off a monitor/slot-shaped entry. */
const safeStringIdOf = (entry: unknown, field: string): string | undefined => {
  try {
    const value: unknown = (entry as Record<string, unknown> | null | undefined)?.[field];
    return typeof value === 'string' && value ? value : undefined;
  } catch { return undefined; }
};

/** One guarded wallpaperId read off a pending-untrusted-application park:
 *  a null/foreign park, a throwing getter, or a non-string/empty id reads
 *  as null (no usable park id) instead of throwing through the trust
 *  effect's settle derivations. */
const pendingWallpaperIdOf = (park: unknown): string | null => {
  try {
    if (!park || typeof park !== 'object') return null;
    const id: unknown = (park as { wallpaperId?: unknown }).wallpaperId;
    return typeof id === 'string' && id ? id : null;
  } catch { return null; }
};

/** One guarded span-mode read off a FRESH store state (event/settle-time
 *  reads, as opposed to the render snapshot above): settings and its
 *  multiMonitorMode are each read ONCE, whole-body guarded, so a throwing
 *  or changing getter reads as not-span instead of throwing or pairing
 *  one read's verdict with another's. */
const spanModeOfState = (state: unknown): boolean => {
  try {
    const settingsRaw: unknown = (state as { settings?: unknown } | null | undefined)?.settings;
    if (!settingsRaw || typeof settingsRaw !== 'object') return false;
    const mm: unknown = (settingsRaw as { multiMonitorMode?: unknown }).multiMonitorMode;
    return mm === 'span';
  } catch { return false; }
};

/** Guarded active-source snapshot for a monitor entry: reads `activeSource`
 *  and its `kind` (plus the workshop/playlist identity) ONCE, whole-body
 *  guarded. A null/foreign monitor, a non-object/array source, a
 *  non-string kind, or a missing/non-string identity reads as no usable
 *  source (`null` snapshot / `null` key) instead of throwing through
 *  `sourceKey` or grouping unrelated malformed displays under a bogus
 *  `p:undefined` key. Unknown kinds keep their kind but get no key, so
 *  they can never form a routed group. */
const guardedActiveSource = (m: unknown): { kind: string; key: string | null } | null => {
  try {
    if (!m || typeof m !== 'object') return null;
    const source: unknown = (m as { activeSource?: unknown }).activeSource;
    if (!source || typeof source !== 'object' || Array.isArray(source)) return null;
    const kind: unknown = (source as { kind?: unknown }).kind;
    if (typeof kind !== 'string' || !kind) return null;
    if (kind === 'photo_api' || kind === 'none') return { kind, key: kind };
    if (kind === 'workshop') {
      const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
      return { kind, key: typeof id === 'string' && id ? `w:${id}` : null };
    }
    if (kind === 'playlist') {
      const id: unknown = (source as { playlistId?: unknown }).playlistId;
      return { kind, key: typeof id === 'string' && id ? `p:${id}` : null };
    }
    return { kind, key: null };
  } catch { return null; }
};
const guardedSourceKeyOf = (m: unknown): string | null => guardedActiveSource(m)?.key ?? null;

export function describeSource(
  source: WallpaperSource,
  lookup: { wallpaperTitle: (id: string) => string | undefined; playlistName: (id: string) => string | undefined }
): string {
  // Guarded single-read snapshot: a null/foreign source, a throwing
  // kind/id getter, a missing/throwing lookup, or a non-string/blank
  // lookup result all degrade to the id/label fallback instead of
  // throwing through the success toast (or rendering "[object Object]").
  try {
    const kind: unknown = (source as { kind?: unknown } | null | undefined)?.kind;
    switch (kind) {
      case 'photo_api':
        return 'Photos';
      case 'workshop': {
        const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
        const idText = typeof id === 'string' && id ? id : 'Wallpaper';
        let title: unknown;
        try { title = typeof id === 'string' ? lookup?.wallpaperTitle?.(id) : undefined; } catch { title = undefined; }
        return typeof title === 'string' && rustTrim(title) ? title : idText;
      }
      case 'playlist': {
        const id: unknown = (source as { playlistId?: unknown }).playlistId;
        const idText = typeof id === 'string' && id ? id : 'Playlist';
        let name: unknown;
        try { name = typeof id === 'string' ? lookup?.playlistName?.(id) : undefined; } catch { name = undefined; }
        return `Playlist: ${typeof name === 'string' && rustTrim(name) ? name : idText}`;
      }
      case 'none':
        return 'No wallpaper';
      default:
        return 'No wallpaper';
    }
  } catch { return 'No wallpaper'; }
}

/**
 * The photo a spanned source actually shows when it reached the span source
 * (primary/origin) via routing: a playlist/photo apply to a secondary lands
 * its runtime on the span source, but its `photoStatus` entry stays keyed by
 * the secondary apply target — so the primary-keyed lookup misses a photo
 * that is plainly on screen. Only the EXACT routed target counts: the other
 * display whose active source is exactly this source (same source key).
 * Any-display first-match fallbacks (any playlist, any resolved photo, any
 * photoStatus entry) could attribute another display's photo to this span.
 * When the exact target's resolved photo is suppressed (e.g. an active
 * wallpaper id), its direct photoStatus entry is the fallback — for both
 * playlist and photo_api sources.
 */
export function routedSpanPhoto(
  source: MonitorInfo | null,
  monitors: MonitorInfo[],
  wallpapers: WallpaperItem[],
  photoStatus: PhotoStatus | null,
): PhotoItem | null {
  const sourceInfo = source ? guardedActiveSource(source) : null;
  if (!source || !sourceInfo || (sourceInfo.kind !== 'playlist' && sourceInfo.kind !== 'photo_api') || !sourceInfo.key) return null;
  const sourceMonitorId = (() => { try { return source.monitorId; } catch { return undefined; } })();
  const candidates = (Array.isArray(monitors) ? monitors : []).filter((m) => {
    try { return !!m && typeof m === 'object' && (m as MonitorInfo).monitorId !== sourceMonitorId; } catch { return false; }
  });
  // hasOwn-guarded own entry: a monitor id colliding with an
  // Object.prototype member must not resolve to an inherited photo.
  const ownPhotoFor = (m: MonitorInfo): PhotoItem | null => {
    // Guarded map + reads: a throwing photoStatus/map/monitorId getter, a
    // non-object map, or a non-string id reads as no direct entry.
    try {
      const byMonitor: unknown = photoStatus?.currentPhotoByMonitor;
      if (!byMonitor || typeof byMonitor !== 'object') return null;
      const mid: unknown = (m as { monitorId?: unknown } | null | undefined)?.monitorId;
      if (typeof mid !== 'string' || !mid) return null;
      if (!Object.hasOwn(byMonitor as Record<string, unknown>, mid)) return null;
      const entry: unknown = (byMonitor as Record<string, unknown>)[mid];
      return (entry ?? null) as PhotoItem | null;
    } catch { return null; }
  };
  const resolvedPhoto = (m: MonitorInfo): PhotoItem | null => {
    try {
      const resolved = currentWallpaperForMonitor(m, wallpapers, photoStatus).photo ?? null;
      return resolved && ownPhotoFor(m) ? resolved : null;
    } catch { return null; }
  };
  // Check EVERY exact-source candidate: the first match's resolved/direct
  // photo being null (suppressed resolved photo, no direct entry keyed by
  // it) must not stop the search — a later display carrying the same
  // exact source may hold the on-screen photo. Resolved photos are checked
  // across ALL candidates before any direct photoStatus entry: a later
  // candidate's resolved (actually-on-screen) photo takes precedence over
  // an earlier candidate's direct entry. Among candidates, the photo
  // actually on the span source is the LATEST routed one: the most
  // recently shown entry (greatest lastShownAt; on a tie the later
  // candidate in the list), not the first exact candidate — an earlier
  // secondary's entry is the stale leftover of a superseded routed apply.
  const exacts = candidates.filter((m) => guardedSourceKeyOf(m) === sourceInfo.key);
  const latestPhoto = (photos: Array<PhotoItem | null>): PhotoItem | null => {
    let best: PhotoItem | null = null;
    let bestTime = -Infinity;
    // Per-photo guarded single read: a throwing/non-finite lastShownAt
    // reads as -Infinity for THAT photo (still a candidate at the floor,
    // never a throw aborting the whole latest-wins scan).
    for (const photo of photos) {
      if (!photo) continue;
      let time = -Infinity;
      try {
        const raw: unknown = (photo as { lastShownAt?: unknown }).lastShownAt;
        time = typeof raw === 'number' && Number.isFinite(raw) ? raw : -Infinity;
      } catch { time = -Infinity; }
      if (time >= bestTime) { best = photo; bestTime = time; }
    }
    return best;
  };
  // Newest across BOTH kinds unified: a fresher direct entry outranks an
  // older resolved photo (and vice versa) — resolved-first would keep a
  // stale resolved picture over the latest routed one.
  return latestPhoto(exacts.flatMap((exact) => [
    resolvedPhoto(exact),
    ownPhotoFor(exact),
  ]));
}

/** Span eligibility of a source monitor, from routed state: a scene on the
 *  source, its own photo, or a routed playlist/photo entry under the apply
 *  target all prove the source can be drawn spanned. */
export function isSpanEligibleMonitor(
  source: MonitorInfo | null,
  monitors: MonitorInfo[],
  wallpapers: WallpaperItem[],
  photoStatus: PhotoStatus | null,
): boolean {
  if (!source) return false;
  if (guardedActiveSource(source)?.kind === 'photo_api') return true;
  const { wallpaper: item, photo: itemPhoto } = currentWallpaperForMonitor(source, wallpapers, photoStatus);
  // Single guarded type read: one read judged against both spellings (a
  // changing getter must not read 'scene' for the first check and a
  // different type for the second; a throwing read is its own verdict).
  if (item) {
    let itemType: unknown;
    try { itemType = (item as { type?: unknown }).type; } catch { return false; }
    const canonical = canonicalMonitorWallpaperType(itemType);
    return canonical === 'scene' || canonical === 'photo';
  }
  if (itemPhoto) return true;
  // A scene stretches and a photo stretches (backend Photo|Scene); a playlist photo-draw (no workshop item) is a photo —
  // including one whose photoStatus entry is keyed by the routed target.
  return routedSpanPhoto(source, monitors, wallpapers, photoStatus) !== null;
}

/**
 * Geometry-origin evidence, when a payload actually carries coordinates.
 * The typed `MonitorInfo` (ipc.ts) and the Rust struct carry NO x/y/origin
 * fields today, so this normally finds none — but if a backend/test payload
 * ever supplies them (`x`/`y`, `originX`/`originY`, `origin.{x,y}`, and
 * snake_case spellings), the geometry-origin monitor IS the span source
 * regardless of eligibility (callers still gate drawing on span
 * eligibility). Mirrors the backend rule (`span_source_monitor` in
 * desktop_host.rs) exactly: the monitor at logical (0, 0) (±0.5) if one
 * is present, else the FIRST geometry-bearing monitor in list order —
 * coord-less monitors never block. Reading them defensively from the
 * runtime object keeps the typed surface unchanged while trusting real
 * geometry when it exists. Exported for PlaybackBar's evidence-tier check.
 */
export function geometryOriginMonitor(monitors: MonitorInfo[]): MonitorInfo | null {
  const finite = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null);
  const pair = (x: unknown, y: unknown): readonly [number, number] | null => {
    const nx = finite(x);
    const ny = finite(y);
    return nx !== null && ny !== null ? [nx, ny] as const : null;
  };
  const coordsOf = (m: MonitorInfo): readonly [number, number] | null => {
    // Per-entry guarded: a throwing getter on one coordinate field (or on
    // `origin`/`position`) reads as coord-less for THIS entry instead of
    // aborting the whole origin scan.
    try {
      const raw = m as unknown as Record<string, unknown>;
      const origin = raw.origin && typeof raw.origin === 'object' ? raw.origin as Record<string, unknown> : null;
      const position = raw.position && typeof raw.position === 'object' ? raw.position as Record<string, unknown> : null;
      return pair(raw.x, raw.y)
        ?? pair(raw.originX, raw.originY)
        ?? pair(raw.origin_x, raw.origin_y)
        ?? pair(raw.positionX, raw.positionY)
        ?? pair(raw.position_x, raw.position_y)
        ?? (origin ? pair(origin.x, origin.y) : null)
        ?? (position ? pair(position.x, position.y) : null);
    } catch { return null; }
  };
  const withCoords: Array<{ monitor: MonitorInfo; coords: readonly [number, number] }> = [];
  for (const m of (Array.isArray(monitors) ? monitors : [])) {
    const coords = coordsOf(m);
    if (coords) withCoords.push({ monitor: m, coords });
  }
  // Backend rule: logical (0,0)±0.5 wins; otherwise first with coords.
  return withCoords.find(({ coords }) => Math.abs(coords[0]) < 0.5 && Math.abs(coords[1]) < 0.5)?.monitor
    ?? withCoords[0]?.monitor
    ?? null;
}

/**
 * The monitor whose source feeds every display in span mode, derived ONLY
 * from real evidence — never invented from `isPrimary` or a coincidental
 * shared source. Two evidence kinds count:
 *
 * 1. Geometry origin (above), when the payload carries coordinates: the
 *    backend-rule origin monitor ((0,0)±0.5, else first with coords) is
 *    the span source regardless of eligibility.
 * 2. A routed group for a NON-DEFAULT source: while the span source is
 *    span-eligible, `monitors_list` reports the DRAWN entry's source on
 *    every spanned display (the backend masks secondaries to the routed
 *    entry), so ≥2 displays reporting the SAME source is routed evidence
 *    — but only for a source that is not ubiquitous by default. The
 *    default `photo_api` source (and `none`) is reported identically by
 *    independent displays that span nothing, so a shared `photo_api`
 *    group proves nothing and must not count. Pinned-native members
 *    (video/web/application resolved item, when wallpapers are supplied)
 *    are excluded — they draw their own runtime, never the span. The
 *    primary counts as the span source only when it is actually in that
 *    routed group; otherwise the first eligible group member (list
 *    order) is the source.
 *
 * With NO evidence this returns `null`: there is no known span source, so
 * each display draws its own source (clone/volume/lock key callers key
 * per-display on their own source instead of a fabricated primary span).
 */
export function spanSourceMonitor(
  monitors: MonitorInfo[],
  wallpapers?: WallpaperItem[],
  photoStatus?: PhotoStatus | null,
  spanMode?: boolean,
): MonitorInfo | null {
  // Entry guard: null/foreign rows are dropped up front (per-entry
  // guarded walk — a hostile list/entry reads as no rows) so no evidence
  // path below (backend stamp, geometry, primary, grouping) dereferences
  // them.
  const list = ((): MonitorInfo[] => {
    try {
      if (!Array.isArray(monitors)) return [];
      const out: MonitorInfo[] = [];
      for (const m of monitors) {
        try { if (!!m && typeof m === 'object' && !Array.isArray(m)) out.push(m); } catch { /* skip this entry */ }
      }
      return out;
    } catch { return []; }
  })();
  if (list.length === 0) return null;
  // Backend evidence first: monitors_list stamps the routed span source id
  // on every spanned display while spanning.
  // Single-read capture INSIDE the find callback: the found entry's
  // spanSourceId is captured from the very read that matched, never
  // re-read afterward (a changing/throwing getter could otherwise pair
  // the match with a different — or throwing — second read).
  let backendSpanId: unknown;
  list.find((m) => {
    try {
      const stamp: unknown = m.spanSourceId;
      if (stamp) { backendSpanId = stamp; return true; }
    } catch { /* skip this entry */ }
    return false;
  });
  if (backendSpanId) {
    const byId = list.find((m) => { try { return m.monitorId === backendSpanId; } catch { return false; } });
    if (byId) return byId;
  }
  const geometryOrigin = geometryOriginMonitor(list);
  if (geometryOrigin) return geometryOrigin;
  const primary = list.find((m) => { try { return !!m.isPrimary; } catch { return false; } });
  const bySource = new Map<string, MonitorInfo[]>();
  // One guarded snapshot per monitor, shared by the grouping loop and the
  // candidate filter below: a malformed `activeSource` (missing source,
  // non-string kind, workshop/playlist identity missing) never reaches
  // `sourceKey` and never groups (see guardedActiveSource).
  const sourceKeyByMonitor = new Map<MonitorInfo, string>();
  for (const m of list) {
    const info = guardedActiveSource(m);
    // Default/empty sources are ubiquitous: identical independent
    // photo_api (or none) displays are indistinguishable from a spanned
    // group, so they can never be routed evidence.
    if (!info || info.kind === 'none' || !info.key) continue;
    if (info.kind === 'photo_api' && !spanMode) continue;
    sourceKeyByMonitor.set(m, info.key);
    const group = bySource.get(info.key);
    if (group) group.push(m);
    else bySource.set(info.key, [m]);
  }
  // The ≥2 group threshold counts ONLY non-pinned eligible members: a
  // pinned member (video/web/application canonical type) draws its own
  // runtime and proves nothing about the span, and a member that is not
  // span-eligible cannot be drawn spanned either — counting either lets a
  // single eligible display plus pinned/coincidental partners masquerade
  // as a routed group. Without wallpapers neither pinning nor eligibility
  // can be judged, so every grouped member counts (prior behavior).
  const countsTowardGroupThreshold = (m: MonitorInfo): boolean => {
    if (!wallpapers) return true;
    const item = currentWallpaperForMonitor(m, wallpapers, photoStatus ?? null).wallpaper;
    if (item && isPinnedNativeWallpaperType(guardedWallpaperTypeOf(item))) return false;
    return isSpanEligibleMonitor(m, monitors, wallpapers, photoStatus ?? null);
  };
  const candidates = list.filter((m) => {
    const key = sourceKeyByMonitor.get(m);
    if (!key) return false;
    if (key === 'photo_api' && !spanMode) return false;
    const group = bySource.get(key);
    if (!group || group.filter(countsTowardGroupThreshold).length < 2) return false;
    if (wallpapers) {
      const item = currentWallpaperForMonitor(m, wallpapers, photoStatus ?? null).wallpaper;
      if (item && isPinnedNativeWallpaperType(guardedWallpaperTypeOf(item))) return false;
    }
    return true;
  });
  // Routed-group candidates BEFORE the span-mode primary fallback: a
  // group sharing a non-default source is real routed evidence, so its
  // first eligible member is the span source even when the primary is
  // elsewhere (the primary counts only when it is IN that group — the
  // pool check below). Backend spanSourceId/geometry above still win.
  if (candidates.length > 0) {
    const eligible = wallpapers
      ? candidates.filter((m) => isSpanEligibleMonitor(m, monitors, wallpapers, photoStatus ?? null))
      : candidates;
    const pool = eligible.length > 0 ? eligible : candidates;
    if (primary && pool.includes(primary)) return primary;
    return pool[0];
  }
  // Last resort while spanning, only with NO group evidence: the backend
  // origin is geometry-min, which MonitorInfo does not carry; when no
  // evidence has landed yet (stale pre-toggle monitors), the primary is
  // the only available candidate.
  // Residual: a non-primary geometry origin that is ineligible while the
  // primary independently shows an eligible source is indistinguishable
  // frontend-side until monitors reload with backend spanSourceId evidence.
  if (spanMode && primary) {
    if (!wallpapers) return primary;
    const item = currentWallpaperForMonitor(primary, wallpapers, photoStatus ?? null).wallpaper;
    if (!(item && isPinnedNativeWallpaperType(guardedWallpaperTypeOf(item)))) return primary;
  }
  return null;
}

const DIAGRAM_HEIGHT = 170;

/** Per-display volume: updates the store on every tick, debounces the backend write. */
const VolumeSlider: React.FC<{ monitor: MonitorInfo; onError: (message: string) => void; onSuccess?: () => void }> = ({ monitor, onError, onSuccess }) => {
  const monitorId = ((): string => {
    try {
      const raw: unknown = (monitor as { monitorId?: unknown } | null | undefined)?.monitorId;
      return typeof raw === 'string' ? raw : '';
    } catch { return ''; }
  })();
  const key = monitorVolumeWriteKey(monitorId);
  // Settlements are tagged to this monitor + tick: a stale tick (or a settlement
  // landing after the user switched displays) must not speak for the current one.
  const changeSeq = useRef(0);
  const aliveRef = useRef(true);
  // The last change's write ids (the origin plus every spanned partner it
  // scheduled): flush/unmount must send all of them, not only the origin.
  const spanWriteIdsRef = useRef<string[]>([monitorId]);
  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
      for (const id of spanWriteIdsRef.current) wallpaperWrites.flush(monitorVolumeWriteKey(id));
    };
  }, [key]);
  // Sanitized volume: one guarded read, finite numbers clamp to 0..1,
  // anything else (NaN/Infinity/string/object/throwing getter) reads as
  // the omitted-volume default 1 — the slider value and the percent label
  // can never render NaN%/an out-of-range value.
  const value = ((): number => {
    try {
      const raw: unknown = (monitor as { volume?: unknown } | null | undefined)?.volume;
      return typeof raw === 'number' && Number.isFinite(raw) ? Math.max(0, Math.min(1, raw)) : 1;
    } catch { return 1; }
  })();
  const sanitizeVolume = (v: unknown): number =>
    typeof v === 'number' && Number.isFinite(v) ? Math.max(0, Math.min(1, v)) : value;
  const change = (volume: number) => {
    const safeVolume = sanitizeVolume(volume);
    const seq = ++changeSeq.current;
    // Spanned displays share one routed runtime (and its volume): update
    // EVERY spanned partner in the optimistic cache too, or switching to a
    // partner display shows its stale pre-span volume until a reload lands.
    // A display is spanned when it draws via the span source: the span
    // source itself, plus every non-pinned display (pinned video/web/
    // application displays run their own runtime) while the span source is
    // span-eligible. Adjusting the span source must move all spanned
    // secondaries, and adjusting one spanned secondary must move the
    // span source AND every other spanned secondary — not only the origin.
    // Pinning/eligibility are judged per display so a pinned display's own
    // volume (and a non-eligible span) never rewrites unrelated displays.
    const stateAtChange = useAppStore.getState();
    const partnerIds = new Set<string>();
    // Guarded monitors snapshot for the span walk: a non-array list or
    // null/throwing entries read as no partners instead of throwing the
    // change (the write below still schedules the origin's own volume).
    const monitorsAtChange = snapshotMonitors((stateAtChange as { monitors?: unknown }).monitors);
    const spanModeAtChange = spanModeOfState(stateAtChange);
    if (spanModeAtChange) {
      // Routed span source, not bare primary: the geometry-origin monitor
      // need not be the primary (see spanSourceMonitor).
      const spanSource = spanSourceMonitor(stateAtChange.monitors, stateAtChange.wallpapers, stateAtChange.photoStatus, true);
      const spanSourceId = spanSource ? safeStringIdOf(spanSource, 'monitorId') : undefined;
      const target = monitorsAtChange.find((m) => m.monitorId === monitorId) ?? monitor;
      const isSpanned = (m: MonitorInfo): boolean => {
        try {
          if (spanSourceId && safeStringIdOf(m, 'monitorId') === spanSourceId) return true;
          const item = currentWallpaperForMonitor(m, stateAtChange.wallpapers, stateAtChange.photoStatus).wallpaper;
          let itemType: unknown;
          try { itemType = item ? (item as { type?: unknown }).type : undefined; } catch { itemType = undefined; }
          return !(!!item && isPinnedNativeWallpaperType(itemType));
        } catch { return false; }
      };
      if (spanSource && isSpanEligibleMonitor(spanSource, stateAtChange.monitors, stateAtChange.wallpapers, stateAtChange.photoStatus)
        && isSpanned(target)) {
        for (const m of monitorsAtChange) {
          if (isSpanned(m)) partnerIds.add(m.monitorId);
        }
      }
    }
    useAppStore.setState((state) => {
      try {
        const list: unknown = (state as { monitors?: unknown }).monitors;
        if (!Array.isArray(list)) return state;
        return {
          monitors: list.map((m) => {
            try {
              const mid = safeStringIdOf(m, 'monitorId');
              return mid !== undefined && (mid === monitorId || partnerIds.has(mid)) ? { ...(m as MonitorInfo), volume: safeVolume } : m;
            } catch { return m; }
          }),
        };
      } catch { return state; }
    });
    // Schedule a write for EVERY spanned partner, not only the origin: the
    // reload merge preserves only monitors whose `monitor-volume:<id>` write
    // is pending, so partners without a scheduled write reverted to their
    // stale pre-span volume when a reload landed during the debounce.
    const writeIds = [monitorId, ...[...partnerIds].filter((id) => id !== monitorId)];
    spanWriteIdsRef.current = writeIds;
    // Terminated keys (monitorVolumeWriteKey, trailing separator): the
    // queue's flush/prefix matching is prefix-based, so a bare
    // `monitor-volume:display-1` key would prefix-match — and prematurely
    // flush — `monitor-volume:display-12`'s pending write. The terminated
    // key makes every flush exact to one monitor.
    void Promise.allSettled(writeIds.map((id) =>
      wallpaperWrites.schedule(monitorVolumeWriteKey(id), () => invoke('monitor_set_volume', { monitorId: id, volume: safeVolume }))))
      .then((results) => {
        if (seq !== changeSeq.current) return;
        const failed = results.find((r) => r.status === 'rejected');
        if (!failed) {
          if (aliveRef.current) onSuccess?.();
          return;
        }
        const error = (failed as PromiseRejectedResult).reason;
        // Targeted recovery only: refreshLive re-reads displays/photo status and keeps any
        // still-pending optimistic volume, instead of a full reload clobbering newer ticks.
        // It is a mount-independent store call, so it runs even when this slider has
        // unmounted (display switch mid-write): only the parent-owned message is
        // suppressed then, not the recovery refresh for this monitor's volume.
        // Promise-normalized (synchronous call preserved): a sync throw
        // from getState/refreshLive — or a non-promise return — must land
        // in the swallowed catch below instead of escaping this settle as
        // an unhandled rejection before onError can run.
        let refreshPromise: Promise<void>;
        try { refreshPromise = Promise.resolve(useAppStore.getState().refreshLive()); }
        catch (err) { refreshPromise = Promise.reject(err); }
        void refreshPromise.catch(() => {});
        if (!aliveRef.current) return;
        onError(error instanceof Error ? error.message : String(error));
      });
  };
  const flush = () => {
    for (const id of spanWriteIdsRef.current) wallpaperWrites.flush(monitorVolumeWriteKey(id));
  };
  return (
    <label style={{ display: 'block', fontSize: 13, marginTop: 14 }}>
      <div style={{ display: 'flex', justifyContent: 'space-between' }}>
        <span>Volume</span><span aria-hidden="true">{Math.round(value * 100)}%</span>
      </div>
      <input type="range" className="slider" aria-label={`Volume for ${monitorLabel(monitor)}`} min={0} max={1} step={0.01}
        value={value} onChange={(e) => change(Number(e.target.value))} onPointerUp={flush} onBlur={flush} onKeyUp={flush} />
    </label>
  );
};

/** Picker/clone flight state and the trust-recheck derivation live at
 *  module level, shared across mounts (like the other shared registries):
 *  this view unmounts on a tab switch, but its picker/clone applies, a
 *  grant flight and the pending-slot clear that follows it do not — a
 *  per-mount ref would lose the clone epoch (a remount clone would not
 *  supersede the still-running old one, interleaving applies across
 *  displays) and the observed-park derivation (a remount during the grant
 *  flight would derive no cleared id, arm no recheck, and the stale
 *  "(Application — not trusted)" label would stick). Sequences stay
 *  monotonic across mounts so a stale flight from a previous mount is
 *  still recognised as superseded. */
let sharedTrustCheckSeq = 0;
const sharedJustTrustedApps = new Set<string>();
const sharedTrustRecheckIds = new Set<string>();
let sharedPrevPending: PendingUntrustedApplication | null = null;
let sharedObservedPending: PendingUntrustedApplication | null = null;
let sharedCommittedPendingSeq = 0;
let sharedObservedPendingSeq = 0;
let sharedTrustRecheckSeq = 0;
let sharedCloneEpoch = 0;
const sharedShowsSeqByMonitor = new Map<string, number>();
let sharedPickerInFlight: Promise<void> | null = null;
const sharedPickerFlightsByMonitor = new Map<string, Set<Promise<void>>>();
const sharedPickerFlights = (): Promise<void>[] =>
  [...sharedPickerFlightsByMonitor.values()].flatMap((flights) => [...flights]);
/** Confirm flights still running for a wallpaper id, tracked in this view:
 *  (a) `ensureApplicationTrusted` flights this view itself starts (picker /
 *  clone-to-all trust prompts — counted, overlapping starts included), and
 *  (b) global store confirms, inferred from the park slot clearing (the
 *  store clears the slot at confirm START, before trust is recorded, so a
 *  cleared park with no restored park is a confirm possibly still running;
 *  a dismiss clears the same way, so this leg is bounded by a failsafe and
 *  closed early on a restored park / proven trust). The timed trust
 *  recheck below must not retire its landing watch while either is in
 *  flight: the grant may land after the bounded loop times out, and the
 *  monitors-landing recheck is the remaining path that clears the stale
 *  "(Application — not trusted)" label. */
const sharedTrustConfirmInFlightCounts = new Map<string, number>();
const beginTrustConfirmFlight = (wallpaperId: string): void => {
  if (!wallpaperId) return;
  sharedTrustConfirmInFlightCounts.set(wallpaperId, (sharedTrustConfirmInFlightCounts.get(wallpaperId) ?? 0) + 1);
};
const endTrustConfirmFlight = (wallpaperId: string): void => {
  if (!wallpaperId) return;
  const next = (sharedTrustConfirmInFlightCounts.get(wallpaperId) ?? 0) - 1;
  if (next <= 0) sharedTrustConfirmInFlightCounts.delete(wallpaperId);
  else sharedTrustConfirmInFlightCounts.set(wallpaperId, next);
  // The last counted flight for this id just ended: if it ended untrusted
  // (a grant clears the label via forgetUntrusted, and the watch with it
  // on the next authoritative commit), retire the landing watch now
  // instead of leaving it to recheck on every later landing. No-op while
  // another flight or a park remains (the helper rechecks both).
  if (next <= 0) retireTrustRecheckIfFlightEnded(wallpaperId);
};
const sharedTrustConfirmSlotClearIds = new Set<string>();
const sharedTrustConfirmSlotClearTimers = new Map<string, ReturnType<typeof setTimeout>>();
const openSlotClearConfirmFlight = (wallpaperId: string): void => {
  if (!wallpaperId) return;
  sharedTrustConfirmSlotClearIds.add(wallpaperId);
  try {
    const prev = sharedTrustConfirmSlotClearTimers.get(wallpaperId);
    if (prev) clearTimeout(prev);
    const timer = setTimeout(() => {
      sharedTrustConfirmSlotClearTimers.delete(wallpaperId);
      sharedTrustConfirmSlotClearIds.delete(wallpaperId);
      // The inferred flight's failsafe just ended: retire the recheck
      // watch with it (unless a counted flight or a park remains), or it
      // would recheck on every later landing forever after a dismiss.
      retireTrustRecheckIfFlightEnded(wallpaperId);
    }, 30000);
    sharedTrustConfirmSlotClearTimers.set(wallpaperId, timer);
  } catch { /* the flag still stands; a later close/park/trust clears it */ }
};
const closeSlotClearConfirmFlight = (wallpaperId: string): void => {
  if (!wallpaperId) return;
  try {
    const timer = sharedTrustConfirmSlotClearTimers.get(wallpaperId);
    if (timer) clearTimeout(timer);
  } catch { /* guarded */ }
  sharedTrustConfirmSlotClearTimers.delete(wallpaperId);
  sharedTrustConfirmSlotClearIds.delete(wallpaperId);
};
const isTrustConfirmInFlight = (wallpaperId: string): boolean =>
  (sharedTrustConfirmInFlightCounts.get(wallpaperId) ?? 0) > 0 || sharedTrustConfirmSlotClearIds.has(wallpaperId);
/** Whether the trust park still sits in the slot for this id (guarded). */
function isTrustParkPendingFor(wallpaperId: string): boolean {
  try { return useAppStore.getState().pendingUntrustedApplication?.wallpaperId === wallpaperId; } catch { return false; }
}
/** Retire a recheck watch id once its confirm flight has ENDED untrusted:
 *  no counted flight and no slot-clear inferred flight remain, and no park
 *  is pending for the id. Called when a flight ends (counted-flight settle,
 *  slot-clear timer expiry) and on a monitors landing that still reads
 *  untrusted — without it the watch (armed for the grant landing) rechecks
 *  on every later landing forever after a dismiss. While any flight or
 *  park remains the watch stands, so a grant landing still clears the
 *  stale label. Function declaration (hoisted): the counted-flight end
 *  above calls it without a forward-reference hazard. */
function retireTrustRecheckIfFlightEnded(wallpaperId: string): void {
  try {
    if (!wallpaperId) return;
    if (isTrustConfirmInFlight(wallpaperId)) return;
    if (isTrustParkPendingFor(wallpaperId)) return;
    sharedTrustRecheckIds.delete(wallpaperId);
  } catch { /* guarded */ }
}

export const MonitorsView: React.FC = () => {
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const settings = useAppStore((s) => s.settings);
  // Single guarded settings snapshot per render: multiMonitorMode and
  // syncLockScreen are each read ONCE (a throwing/changing getter can
  // neither throw render nor make two lines of it disagree about one
  // field), and every render derivation below reads only this plain
  // snapshot. syncLockScreen is coerced to a strict boolean (an absent
  // field stays undefined so the toggle gate keeps its meaning).
  const settingsSnapshot = ((): { multiMonitorMode: string | undefined; syncLockScreen: boolean | undefined } => {
    try {
      const raw: unknown = settings;
      if (!raw || typeof raw !== 'object') return { multiMonitorMode: undefined, syncLockScreen: undefined };
      let mm: unknown;
      try { mm = (raw as { multiMonitorMode?: unknown }).multiMonitorMode; } catch { mm = undefined; }
      let sls: unknown;
      try { sls = (raw as { syncLockScreen?: unknown }).syncLockScreen; } catch { sls = undefined; }
      return {
        multiMonitorMode: typeof mm === 'string' ? mm : undefined,
        syncLockScreen: sls === undefined ? undefined : sls === true,
      };
    } catch { return { multiMonitorMode: undefined, syncLockScreen: undefined }; }
  })();
  const multiMonitorModeSnap = settingsSnapshot.multiMonitorMode;
  const inSpanModeSnap = multiMonitorModeSnap === 'span';
  const syncLockScreenSnap = settingsSnapshot.syncLockScreen;
  // Reactive backup-import snapshot for the picker/clone disabled props:
  // subscribing to the settingsBusy registry re-renders this view when an
  // import starts/ends on another surface, instead of only ever reading
  // the registry live at click time.
  const settingsBusyState = useSettingsBusy();
  const backupImportingNow = ((): boolean => {
    try { return settingsBusyState.backupAction === 'import'; } catch { return false; }
  })();
  const wallpapers = useAppStore((s) => s.wallpapers);
  const photoStatus = useAppStore((s) => s.photoStatus);
  const playlists = useAppStore((s) => s.playlists);
  // Trust-relevant changes beyond the wallpaper list: confirming the global
  // untrusted-application prompt (elsewhere) clears this slot, and that must
  // refresh the "(Application — not trusted)" labels/badges below instead of
  // leaving them stale until the wallpaper list next changes.
  const pendingUntrustedApplication = useAppStore((s) => s.pendingUntrustedApplication);
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const updateSettings = useAppStore((s) => s.updateSettings);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const refreshAll = useAppStore((s) => s.refreshAll);
  const [msg, setMsg] = useState<string | null>(null);
  // Application wallpapers the backend has not trusted yet (current executable fingerprint).
  const [untrustedApps, setUntrustedApps] = useState<ReadonlySet<string>>(new Set());
  // Landing-recheck epoch: bumped when a timed trust recheck loop exhausts
  // with its watch still standing (flight/park pending), so the monitors-
  // landing recheck below fires once more even though the watched source
  // identity (its effect key) is unchanged.
  const [trustLandingEpoch, setTrustLandingEpoch] = useState(0);
  // Bumped per whole-list check; a locally granted trust invalidates only its own entry
  // (tracked in `sharedJustTrustedApps` and filtered out of any still-pending pre-grant check),
  // instead of discarding every other app's pending result with it.
  // Post-clear recheck target: a clear at confirm start may have published
  // a pre-trust verdict whose bounded recheck gets ABORTED by a superseding
  // check (seq bump) while the confirm's hash/set_trusted flight is still
  // running. The replay landing afterwards changes only `monitors`, which
  // retriggered nothing — the stale untrusted label stuck until the
  // wallpaper list changed or a remount. The monitors effect below watches
  // landings while this set is non-empty and rechecks every id it holds.
  // A SET, not a single id: two parks can be awaiting recheck at once (a
  // second confirm flights while the first park's timed recheck was
  // seq-aborted by the superseding check) — overwriting one id would drop
  // the earlier park's landing watch and its "(Application — not trusted)"
  // label would stick when its grant lands.
  // The pending slot as of the last trust check: a clear (non-null → null)
  // at confirm START is pre-trust (the store clears the slot before it
  // records trust), so that pass's false verdict must not stick — see the
  // bounded recheck after the initial publish below.
  // Any park ever OBSERVED by a check run, seeded at run start: sharedPrevPending
  // only advances when a run commits, so a first-seen park whose run is
  // superseded before committing would otherwise be lost entirely — the
  // later clear then derives no cleared id and the pre-trust false verdict
  // sticks as "(Application — not trusted)" forever. This state is the seed
  // fallback for that derivation and syncs to the slot on every commit.
  // Observation sequences for the two slots above (trust-check run numbers,
  // monotonic): the committed park's seq is the run that committed it, the
  // observed park's seq is the latest run that seeded it. A committed P1
  // must not shadow a NEWER observed P2 from a superseded run — preferring
  // P1 armed no recheck for P2 and its label stuck after trust landed.
  const forgetUntrusted = (wallpaperId: string) => {
    sharedJustTrustedApps.add(wallpaperId);
    // Proven trust ends any inferred slot-clear confirm flight for this id.
    closeSlotClearConfirmFlight(wallpaperId);
    setUntrustedApps((set) => { const next = new Set(set); next.delete(wallpaperId); return next; });
  };
  // Application-id SET key for the trust effect below: the effect re-runs
  // when the SET of application wallpaper ids changes — and when a
  // fingerprint-relevant field changes for the same id. Trust binds to
  // the executable fingerprint, so the key carries id + the snapshot
  // `previewPath` (the version/path-bearing field captured once by
  // snapshotWallpapers): an executable swap that moves the preview path
  // under the same id must re-run the check instead of leaving the old
  // verdict (and its "(Application — not trusted)" label state) standing.
  // Title/photo churn still does not bump the key, so unrelated landings
  // do not abort in-flight bounded rechecks.
  const applicationIdsKey = ((): string => {
    try {
      const keys = snapshotWallpapers(wallpapers)
        .filter((w) => typeof w.wallpaperId === 'string' && !!w.wallpaperId && isApplicationWallpaperType(w.type))
        .map((w) => `${w.wallpaperId as string}\n${typeof w.previewPath === 'string' ? w.previewPath : ''}`);
      return JSON.stringify([...new Set(keys)].sort());
    } catch { return '[]'; }
  })();
  useEffect(() => {
    let alive = true;
    const seq = ++sharedTrustCheckSeq;
    // A fresh check is authoritative again (the program may have changed since a grant).
    sharedJustTrustedApps.clear();
    // Do NOT consume sharedPrevPending at run start: a superseding run that
    // starts before this run's checks settle would see the slot already
    // advanced, compute clearedPendingId=null for the same clear, and
    // publish the pre-trust false with no recheck loop — the label sticks
    // "not trusted" forever. The slot only advances when a run COMMITS
    // (below), so a superseded run leaves the clear for its successor to
    // re-derive and recheck when its verdict lands.
    const pendingAtStart = pendingUntrustedApplication;
    // Seed the derivation from any park observed before, preferring the
    // NEWEST observed park: if the observed seed differs from the committed
    // park and was seen after it (higher observation seq — e.g. a P2 a
    // superseded run recorded while the committed slot still holds P1), the
    // observed one wins; otherwise the committed park (falling back to the
    // observed seed when nothing was ever committed).
    // Guarded park-id snapshots (each read once): a throwing/non-string
    // wallpaperId on the committed/observed/start parks reads as null
    // instead of throwing the effect or pairing a changed id with the
    // object it was read from.
    const pendingAtStartId = pendingWallpaperIdOf(pendingAtStart);
    const committedPendingId = pendingWallpaperIdOf(sharedPrevPending);
    const observedPendingId = pendingWallpaperIdOf(sharedObservedPending);
    const prevPendingId = (sharedObservedPending
      && sharedObservedPendingSeq > sharedCommittedPendingSeq
      && observedPendingId !== committedPendingId
      ? observedPendingId
      : committedPendingId) ?? observedPendingId;
    const clearedPendingId = prevPendingId && pendingAtStartId !== prevPendingId
      ? prevPendingId : null;
    // A cleared park at confirm start: mark the inferred confirm flight
    // (also opened by the slot subscription below for live mounts; this
    // covers a clear observed across a remount).
    if (clearedPendingId) openSlotClearConfirmFlight(clearedPendingId);
    if (pendingAtStart) { sharedObservedPending = pendingAtStart; sharedObservedPendingSeq = seq; }
    // Guarded walk with id/type snapshot (see snapshotWallpapers): a
    // non-array list, null/throwing entries, or changing getters can
    // neither throw this effect nor pair a later re-read id with the
    // type that classified it.
    const apps = snapshotWallpapers(wallpapers)
      .filter((w) => typeof w.wallpaperId === 'string' && !!w.wallpaperId && isApplicationWallpaperType(w.type))
      .map((w) => ({ wallpaperId: w.wallpaperId as string }));
    if (apps.length === 0) {
      sharedPrevPending = pendingAtStart;
      sharedObservedPending = pendingAtStart;
      sharedCommittedPendingSeq = seq;
      sharedObservedPendingSeq = seq;
      sharedTrustRecheckIds.clear();
      setUntrustedApps(new Set());
      return;
    }
    void Promise.allSettled(apps.map((w) => {
      try { return Promise.resolve(isApplicationTrusted(w.wallpaperId)); }
      catch (err) { return Promise.reject(err); }
    })).then((results) => {
      if (!alive || seq !== sharedTrustCheckSeq) return;
      sharedPrevPending = pendingAtStart;
      sharedObservedPending = pendingAtStart;
      sharedCommittedPendingSeq = seq;
      sharedObservedPendingSeq = seq;
      const next = new Set(apps.filter((_, i) => {
        if (sharedJustTrustedApps.has(apps[i].wallpaperId)) return false;
        // Boolean-exact trust: only an explicit `true` verdict is trusted —
        // a truthy non-boolean (1, "true", an object) reads untrusted.
        const r = results[i]; return !r || r.status !== 'fulfilled' || r.value !== true;
      }).map((w) => w.wallpaperId));
      setUntrustedApps(next);
      // Re-derive the recheck watch set from CURRENT pending state, not
      // only this run's clearedPendingId delta: a superseding run starts
      // after the previous commit already advanced the slots to null, so
      // its clearedPendingId is null even though the item is still
      // untrusted and awaiting its grant. Candidates: the cleared id,
      // the pending park at run start / as of last commit, the pending
      // slot read fresh at commit time, and any id a prior loop is still
      // watching — each only while this commit lists it untrusted.
      const watchCandidates = new Set<string>();
      const considerWatch = (id: string | null | undefined) => {
        if (id && next.has(id)) watchCandidates.add(id);
      };
      considerWatch(clearedPendingId);
      considerWatch(pendingAtStartId);
      considerWatch(prevPendingId);
      // Fresh slot read at commit, guarded: a throwing getState/slot/id
      // read contributes no candidate instead of throwing the settle.
      considerWatch(((): string | null => {
        try { return pendingWallpaperIdOf(useAppStore.getState().pendingUntrustedApplication); } catch { return null; }
      })());
      for (const pendingId of sharedTrustRecheckIds) considerWatch(pendingId);
      // An authoritative commit that no longer lists a recheck target as
      // untrusted retires the landing watch for it (per id: other parks
      // still awaiting recheck keep their watches).
      for (const pendingId of [...sharedTrustRecheckIds]) {
        if (!next.has(pendingId)) { sharedTrustRecheckIds.delete(pendingId); closeSlotClearConfirmFlight(pendingId); }
      }
      // The slot cleared at confirm START, before trust was recorded, so
      // this pass may have read the pre-trust false for the cleared item.
      // Recheck THAT item (bounded, backing off) until trust is recorded —
      // its label must clear once the grant lands, not stick as
      // "(Application — not trusted)" forever. A dismiss also clears the
      // slot; the retries then simply keep answering false and stop.
      for (const watchId of watchCandidates) {
        // Add to the watch set rather than overwriting a single target: an
        // earlier park whose timed recheck was seq-aborted keeps its
        // landing watch below until its own grant lands.
        sharedTrustRecheckIds.add(watchId);
        void (async () => {
          // Retire this id's landing watch only when THIS loop still owns
          // the run (trusted / bound exhausted while current): an aborted
          // exit (superseded seq or unmount) must NOT delete it here —
          // the superseding commit re-derives the candidate set above
          // (recheckIds ∩ next, plus current pending state) and restarts
          // its own loop. The previous unconditional finally-delete
          // removed the watch the superseding commit then had no way to
          // re-derive (its clearedPendingId was null), stranding the
          // stale untrusted label. A current loop's exit still retires
          // the watch, so the landing IPC cannot run indefinitely.
          let timedOut = false;
          try {
            for (const delay of [0, 100, 250, 500, 1000, 2000]) {
              await new Promise((resolve) => { setTimeout(resolve, delay); });
              if (!alive || seq !== sharedTrustCheckSeq) return;
              try {
                if ((await isApplicationTrusted(watchId)) === true) {
                  if (!alive || seq !== sharedTrustCheckSeq) return;
                  forgetUntrusted(watchId);
                  return;
                }
              } catch { /* keep rechecking within the bound */ }
            }
            timedOut = true;
          } finally {
            if (alive && seq === sharedTrustCheckSeq) {
              // Timeout deletion only when no park AND no confirm flight is
              // pending for this id: while the shared trust park still
              // exists for it — or a confirm flight (this view's own trust
              // prompt, or the global slot-clear confirm) is still running,
              // its grant not yet recorded — keep the landing watch; the
              // monitors-landing effect below rechecks regardless of this
              // loop having ended, and clears the label when trust lands.
              if (timedOut) {
                // Retire only once the flight has actually ended (no park,
                // no confirm flight — counted or slot-clear inferred): a
                // slot-clear failsafe still standing keeps the watch for
                // its grant landing, and that timer/landing retires it if
                // the flight ends untrusted instead.
                retireTrustRecheckIfFlightEnded(watchId);
                // Timed loop exhausted with the watch STILL standing
                // (flight/park pending): bump the landing epoch so the
                // monitors-landing recheck below fires once more even
                // though the watched source identity is unchanged — a
                // grant landing after this loop would otherwise never
                // retrigger it and the stale label would stick.
                if (sharedTrustRecheckIds.has(watchId)) setTrustLandingEpoch((n) => n + 1);
              } else {
                sharedTrustRecheckIds.delete(watchId);
              }
            }
          }
        })();
      }
    });
    return () => { alive = false; };
  }, [applicationIdsKey, pendingUntrustedApplication]);
  // Watch MONITOR landings too (bounded to the recheck targets): the
  // confirm's replay landing is the event that proves trust was recorded,
  // and it changes only `monitors` — with the timed recheck above aborted
  // by a superseding run, this landing is the remaining retrigger that
  // clears the stale "(Application — not trusted)" label. Every pending
  // park id is checked: an earlier park dropped here would stick forever
  // when its grant lands after a later park overwrote a single target.
  // Watched-source identity key for the landing recheck below: the watched
  // id set (recheck watches + the live park) plus, per monitor drawing a
  // watched id, its source identity (monitorId + active id + source key).
  // The effect re-runs only when that identity changes — an unrelated
  // monitors landing (volume/pause churn) must not bump the recheck token
  // and abort/re-fire checks for watches whose drawn source never moved.
  const watchedLandingKey = ((): string => {
    try {
      const ids = new Set<string>(sharedTrustRecheckIds);
      const parkId = pendingWallpaperIdOf(pendingUntrustedApplication);
      if (parkId) ids.add(parkId);
      if (ids.size === 0) return '';
      const parts: string[] = [];
      for (const m of snapshotMonitors(monitors)) {
        const activeId: unknown = m.activeWallpaperId;
        const src = guardedActiveSource(m);
        const srcKey = src?.key ?? '';
        const relevant = (typeof activeId === 'string' && ids.has(activeId))
          || (srcKey.startsWith('w:') && ids.has(srcKey.slice(2)));
        if (!relevant) continue;
        parts.push(`${m.monitorId}|${typeof activeId === 'string' ? activeId : ''}|${srcKey}|${src?.kind ?? ''}`);
      }
      // The landing epoch joins the key: a timed-loop exhaustion bump
      // (above) changes the key — and so fires the recheck effect — even
      // when every watched source identity above is unchanged.
      return `${[...ids].sort().join(',')}#${parts.sort().join(';')}@${trustLandingEpoch}`;
    } catch { return ''; }
  })();
  useEffect(() => {
    // Recheck the shared trust park id regardless of the timed-loop watch
    // set: a timed-out loop keeps its id while the park exists (above),
    // and a park recorded after any loop ended is still rechecked here on
    // the next landing.
    let parkId: string | null = null;
    try { parkId = useAppStore.getState().pendingUntrustedApplication?.wallpaperId ?? null; } catch { parkId = null; }
    const watchedIds = new Set(sharedTrustRecheckIds);
    if (parkId) watchedIds.add(parkId);
    if (watchedIds.size === 0) return;
    // Guarded snapshot walk: a non-array/throwing wallpapers list or
    // null/throwing entries read as "not present" per entry instead of
    // throwing the effect (see snapshotWallpapers).
    const presentNow = ((): Set<string> => {
      try {
        const list: unknown = useAppStore.getState().wallpapers;
        return new Set(snapshotWallpapers(list).flatMap((w) => typeof w.wallpaperId === 'string' && w.wallpaperId ? [w.wallpaperId] : []));
      } catch { return new Set<string>(); }
    })();
    const ids = [...watchedIds].filter((id) => {
      if (presentNow.has(id)) return true;
      sharedTrustRecheckIds.delete(id);
      return false;
    });
    if (ids.length === 0) return;
    // Seq/token guard: capture BOTH the main-check sequence and this
    // recheck's token. A wallpaper-list swap bumps the main sequence (and
    // its fresh commit judges the NEW list); a newer landing bumps the
    // recheck token. A pre-swap `true` resolving after either must not
    // commit — forgetUntrusted would suppress the fresh untrusted label
    // for the swapped-in executable.
    const token = ++sharedTrustRecheckSeq;
    const mainSeq = sharedTrustCheckSeq;
    let alive = true;
    for (const id of ids) {
      void isApplicationTrusted(id).then((ok) => {
        if (!alive) return;
        if (token !== sharedTrustRecheckSeq || mainSeq !== sharedTrustCheckSeq) return;
        const stillPresent = ((): boolean => {
          try {
            const listNow: unknown = useAppStore.getState().wallpapers;
            return snapshotWallpapers(listNow).some((w) => w.wallpaperId === id);
          } catch { return false; }
        })();
        if (!stillPresent) return;
        if (ok === true) {
          sharedTrustRecheckIds.delete(id);
          forgetUntrusted(id);
          return;
        }
        // Still untrusted at this landing: retire the watch once the
        // confirm flight has ended (dismissed/declined, or the slot-clear
        // failsafe expired) instead of rechecking on every later landing
        // forever. While a flight or park remains, the watch stands for
        // the grant landing that clears the label.
        retireTrustRecheckIfFlightEnded(id);
      }).catch(() => { /* keep watching until a landing reads trusted */ });
    }
    return () => { alive = false; };
  }, [watchedLandingKey]);
  // Track global confirm flights inferred from park-slot transitions (see
  // the shared flag above): a slot clearing for an id opens the flight, a
  // park (re)appearing for an id closes it (parkPending covers that id at
  // deletion time regardless). Proven trust closes it in forgetUntrusted.
  useEffect(() => {
    let prevId: string | null = null;
    try { prevId = useAppStore.getState().pendingUntrustedApplication?.wallpaperId ?? null; } catch { prevId = null; }
    let unsubscribe: (() => void) | null = null;
    try {
      unsubscribe = useAppStore.subscribe((state) => {
        let nextId: string | null = null;
        try { nextId = state.pendingUntrustedApplication?.wallpaperId ?? null; } catch { nextId = null; }
        if (prevId && nextId !== prevId) openSlotClearConfirmFlight(prevId);
        if (nextId && nextId !== prevId) closeSlotClearConfirmFlight(nextId);
        prevId = nextId;
      });
    } catch { unsubscribe = null; }
    return () => { try { unsubscribe?.(); } catch { /* guarded */ } };
  }, []);
  const showsOptions = useMemo(() => {
    // Entries without a usable string id are SKIPPED (never a bogus
    // `w:`/`p:` key), and keys are unique: each id snapshot is read once
    // per entry and deduped, so duplicate rows cannot mint duplicate
    // option keys for the picker.
    const seenWallpaper = new Set<string>();
    const seenPlaylist = new Set<string>();
    const wallpaperOptions: Array<readonly [string, string]> = (() => {
      let list: unknown[] = [];
      try { list = Array.isArray(wallpapers) ? wallpapers : []; } catch { list = []; }
      const out: Array<readonly [string, string]> = [];
      // Outer iterator guard: a hostile list iterator throwing mid-walk
      // keeps the collected prefix instead of losing every option (and
      // throwing out of the useMemo).
      try {
      for (const w of list) {
        try {
          if (!w || typeof w !== 'object') continue;
          let type: unknown;
          try { type = (w as { type?: unknown }).type; } catch { continue; }
          if (canonicalMonitorWallpaperType(type) === 'photo') continue;
          let wid: unknown;
          try { wid = (w as { wallpaperId?: unknown }).wallpaperId; } catch { continue; }
          if (typeof wid !== 'string' || !wid || seenWallpaper.has(wid)) continue;
          seenWallpaper.add(wid);
          // Title guard fallback: a non-string/throwing title reads as
          // 'Wallpaper', never a non-string option label.
          const title = wallpaperTitleOf(w);
          let untrusted = false;
          try { untrusted = untrustedApps.has(wid); } catch { untrusted = false; }
          const isApp = isApplicationWallpaperType(type);
          out.push([`w:${wid}`, isApp && untrusted ? `${title} (Application — not trusted)` : title] as const);
        } catch { /* skip this entry */ }
      }
      } catch { /* hostile iterator: keep the collected prefix */ }
      return out;
    })();
    const playlistOptions: Array<readonly [string, string]> = (() => {
      let list: unknown[] = [];
      try { list = Array.isArray(playlists) ? playlists : []; } catch { list = []; }
      const out: Array<readonly [string, string]> = [];
      // Outer iterator guard: keep the collected prefix on a hostile walk.
      try {
      for (const p of list) {
        try {
          let pid: unknown; let pname: unknown;
          try { pid = (p as { playlistId?: unknown } | null)?.playlistId; } catch { pid = undefined; }
          if (typeof pid !== 'string' || !pid || seenPlaylist.has(pid)) continue;
          seenPlaylist.add(pid);
          try { pname = (p as { name?: unknown } | null)?.name; } catch { pname = undefined; }
          out.push([`p:${pid}`, `Playlist: ${typeof pname === 'string' && rustTrim(pname) ? pname : 'Playlist'}`] as const);
        } catch { /* skip this entry */ }
      }
      } catch { /* hostile iterator: keep the collected prefix */ }
      return out;
    })();
    return [
      ['photo_api', 'Photos'] as const,
      ...wallpaperOptions,
      ...playlistOptions,
      ['none', 'No wallpaper (system wallpaper)'] as const,
    ];
  }, [wallpapers, playlists, untrustedApps]);
  // A newer picker change supersedes an older one's toasts: only the latest
  // may speak. The picker sequence is keyed by monitor (a re-pick supersedes
  // that same display's earlier pick), and the shared clone epoch below is
  // bumped by every pick so it also supersedes a still-running clone.
  // Clone-to-all epoch (the former shared picker sequence): a clone bumps
  // it to supersede every picker's still-deciding apply, and checks it to
  // bail when superseded itself. A picker pick bumps it too, at start (see
  // setShows), so a pick begun after a remount supersedes a background
  // clone still running from before the unmount instead of capturing its
  // epoch and racing it. The in-flight picker applies
  // (keyed by monitor, module-level above) let clone-to-all wait ALL of
  // them out: a single latest flight is not enough, since an earlier flight
  // overwritten by a later picker change can still land after the clone.
  const setShows = (monitor: MonitorInfo, key: string): Promise<void> => {
    // Captured once, guarded: the seq/flight maps, the apply and the
    // picker registry all key off THIS read — re-reading `monitor.monitorId`
    // at each site could pair one read's id with another's (or throw).
    const capturedMonitorId = ((): string => {
      try {
        const v: unknown = (monitor as { monitorId?: unknown } | null | undefined)?.monitorId;
        return v as string;
      } catch { return undefined as unknown as string; }
    })();
    const run = (async (): Promise<void> => {
    // Backup-import gate BEFORE claiming seq/epoch: a refused pick must
    // not supersede a running clone or mint a stale picker flight.
    if (liveBackupImporting()) {
      toast.error(new Error('A backup is being restored — wait for it to finish before changing wallpapers'));
      return;
    }
    const monitorId = capturedMonitorId;
    const seq = (sharedShowsSeqByMonitor.get(monitorId) ?? 0) + 1;
    sharedShowsSeqByMonitor.set(monitorId, seq);
    // Bump (never merely capture) the shared epoch at start: a clone still
    // running in the background — e.g. begun before an unmount/remount —
    // is superseded by this pick and bails at its next epoch check instead
    // of overwriting the picker's choice and claiming its success tally.
    // A clone starting after this pick bumps the epoch again and thereby
    // supersedes this pick in turn.
    const cloneEpoch = ++sharedCloneEpoch;
    const isCurrent = () =>
      sharedShowsSeqByMonitor.get(monitorId) === seq && sharedCloneEpoch === cloneEpoch;
    const source = sourceFromKey(key);
    const optionLabel: unknown = showsOptions.find(([k]) => k === key)?.[1];
    let label = typeof optionLabel === 'string' && optionLabel ? optionLabel : 'Photos';
    const name = monitorLabel(monitor);
    if (source.kind === 'workshop') {
      // Guarded find/type from the id+type snapshot (see
      // snapshotWallpapers): a non-array list, null/throwing entries, or a
      // changing getter read as "no application wallpaper" instead of
      // throwing the pick (skipping the trust gate by throw). The first
      // id-matching snapshot decides, exactly as the old find did.
      const appWallpaper = ((): { item: unknown; wallpaperId: string; type: unknown } | null => {
        try {
          for (const snap of snapshotWallpapers(wallpapers)) {
            if (snap.wallpaperId !== source.wallpaperId) continue;
            if (!isApplicationWallpaperType(snap.type)) return null;
            return { item: snap.item, wallpaperId: typeof snap.wallpaperId === 'string' ? snap.wallpaperId : source.wallpaperId, type: snap.type };
          }
          return null;
        } catch { return null; }
      })();
      if (appWallpaper) {
        // Plain trust snapshot {type, wallpaperId, title} captured ONCE
        // before the await (title via the guarded fallback): the trust
        // gate re-reads those three fields, so passing the raw item let
        // a throwing/changing getter pair a different identity with this
        // prompt — and re-read the title after the await for the toasts.
        const trustTitle = wallpaperTitleOf(appWallpaper.item);
        const trustWallpaper: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'> = {
          type: appWallpaper.type as WallpaperItem['type'],
          wallpaperId: appWallpaper.wallpaperId,
          title: trustTitle,
        };
        beginTrustConfirmFlight(appWallpaper.wallpaperId);
        try {
          if (!await ensureApplicationTrusted(trustWallpaper)) {
            if (isCurrent()) toast.info(`“${trustTitle}” was not run — it needs your trust first.`);
            return;
          }
          forgetUntrusted(appWallpaper.wallpaperId);
          // Recompute the label after the grant: the pre-trust label says "not trusted".
          label = label.replace(/\s*\(Application — not trusted\)$/, '');
        } catch (err) {
          if (isCurrent()) toast.error(err, `Could not check trust for ${trustTitle}`);
          return;
        } finally {
          endTrustConfirmFlight(appWallpaper.wallpaperId);
        }
      }
    }
    // Gate the apply itself, not just its toast: a newer picker change made
    // while the trust prompt was up supersedes this one (per-display seq, or
    // a clone's epoch bump) and must not be overwritten.
    if (!isCurrent()) return;
    // Live backup-import gate at apply time: an import that started while
    // the trust prompt was up must still refuse the apply (its write would
    // be overwritten by the restore).
    if (liveBackupImporting()) {
      if (isCurrent()) toast.error(new Error('A backup is being restored — wait for it to finish before changing wallpapers'));
      return;
    }
    try {
      await applyMonitorSource(monitorId, source);
      if (isCurrent()) toast.success(`${name} now shows ${label}`);
    } catch (err) {
      if (isCurrent()) toast.error(err, `Could not change ${name}`);
    }
    })();
    sharedPickerInFlight = run;
    const pickerMonitorId = capturedMonitorId;
    let flightsForMonitor = sharedPickerFlightsByMonitor.get(pickerMonitorId);
    if (!flightsForMonitor) {
      flightsForMonitor = new Set();
      sharedPickerFlightsByMonitor.set(pickerMonitorId, flightsForMonitor);
    }
    flightsForMonitor.add(run);
    void run.finally(() => {
      const flights = sharedPickerFlightsByMonitor.get(pickerMonitorId);
      flights?.delete(run);
      if (flights?.size === 0) sharedPickerFlightsByMonitor.delete(pickerMonitorId);
      if (sharedPickerInFlight === run) sharedPickerInFlight = null;
    });
    return run;
  };
  const [lockScreenPending, setLockScreenPending] = useState(false);
  const [lockScreenStatus, setLockScreenStatus] = useState<string | null>(null);

  // Monitors snapshot (memoized by the store list identity): every
  // find/length/map/isPrimary derivation below reads these plain copies —
  // null/throwing entries never reach render (see snapshotMonitors).
  const safeMonitors = useMemo(() => snapshotMonitors(monitors), [monitors]);
  const active = safeMonitors.find((m) => m.monitorId === selectedMonitorId) ?? safeMonitors[0] ?? null;
  const { wallpaper, photo } = currentWallpaperForMonitor(active ?? undefined, wallpapers, photoStatus);
  // Resolved-item field snapshots (id/type read ONCE, guarded): later
  // derivations and the lock-screen effect deps read these plain values,
  // never the raw resolved item's fields again.
  const readResolvedField = (item: unknown, field: string): unknown => {
    try { return (item as Record<string, unknown> | null | undefined)?.[field]; } catch { return undefined; }
  };
  const resolvedStringField = (item: unknown, field: string): string | undefined => {
    const v: unknown = readResolvedField(item, field);
    return typeof v === 'string' && v ? v : undefined;
  };
  const activeWallpaperIdSnap = resolvedStringField(wallpaper, 'wallpaperId');
  const activePhotoIdSnap = resolvedStringField(photo, 'id');
  // Lock-screen enablement must derive from the picture the backend will
  // actually capture for the selected display (its `capture_route`): in span
  // mode that is the span source (routed-group derived, not bare primary)
  // only when the selected display is not pinned to its own per-display
  // runtime AND the span source's runtime is span-eligible (photo/scene).
  // Otherwise each display runs/pins its own runtime, and the selected
  // display's own item is what the still would come from — deriving from
  // the primary unconditionally would enable/disable against the wrong
  // picture when the primary is not the span source.
  // No evidence → no span source (null): the lock picture is keyed to this
  // display's OWN source below, never to an invented primary span source.
  const routedSpanSource = spanSourceMonitor(safeMonitors, wallpapers, photoStatus, inSpanModeSnap);
  const isPinnedNative = (m: MonitorInfo | null) => {
    try {
      const item = currentWallpaperForMonitor(m ?? undefined, wallpapers, photoStatus).wallpaper;
      return !!item && isPinnedNativeWallpaperType(readResolvedField(item, 'type'));
    } catch { return false; }
  };
  const isSpanEligibleSource = (m: MonitorInfo | null) =>
    isSpanEligibleMonitor(m, safeMonitors, wallpapers, photoStatus);
  const lockSourceMonitor = inSpanModeSnap && active && routedSpanSource
    && routedSpanSource.monitorId !== active.monitorId
    && !isPinnedNative(active) && isSpanEligibleSource(routedSpanSource)
    ? routedSpanSource : active;
  const { wallpaper: displayWallpaper, photo: primaryDisplayPhoto } = currentWallpaperForMonitor(lockSourceMonitor ?? undefined, wallpapers, photoStatus);
  // When the lock picture is the spanned source's, a routed playlist photo
  // may be keyed by the secondary apply target rather than the span source:
  // fall back to that routed entry so the still can be prepared.
  // The routed fallback must not fire when the span source itself is
  // showing a video/scene (or web/application) item: another display's
  // routed photo is not the picture on the span source. It applies only
  // when the source's own item is a photo type (or it has no workshop
  // item at all — the playlist/photo_api draw case).
  const displayWallpaperTypeSnap: unknown = readResolvedField(displayWallpaper, 'type');
  const displayWallpaperIdSnap = resolvedStringField(displayWallpaper, 'wallpaperId');
  const displayWallpaperPreviewPathSnap = resolvedStringField(displayWallpaper, 'previewPath');
  const lockSourceItemIsPhoto = !displayWallpaper || canonicalMonitorWallpaperType(displayWallpaperTypeSnap) === 'photo';
  const displayPhoto = primaryDisplayPhoto
    ?? (inSpanModeSnap && lockSourceMonitor && lockSourceMonitor.monitorId === routedSpanSource?.monitorId && lockSourceItemIsPhoto
      ? routedSpanPhoto(lockSourceMonitor, safeMonitors, wallpapers, photoStatus) ?? undefined
      : undefined);
  const displayPhotoIdSnap = resolvedStringField(displayPhoto, 'id');
  // A volume/other message belongs to the display it was produced for.
  useEffect(() => { setMsg(null); }, [active?.monitorId]);
  // Span only stretches photos and scenes; the backend runs video/web/application per display
  // and reports it once per load. Derive the warning from every display's source (not just
  // the selected one's) and name the first display that cannot span.
  const spanOffender = inSpanModeSnap && safeMonitors.length > 1
    ? safeMonitors.map((m) => ({ monitor: m, item: currentWallpaperForMonitor(m, wallpapers, photoStatus).wallpaper }))
      .find(({ item }) => !!item && isPinnedNativeWallpaperType(readResolvedField(item, 'type')))
    : undefined;
  const spanUnsupported = !!spanOffender;
  // Single platform read per render: two reads could disagree (a changing
  // getter) and pose the display as both/neither platform in one render.
  // Unguarded like before: a throwing platform getter still propagates to
  // the per-view boundary (round-44 #96), it just reads only once now.
  const platform = navigator.platform;
  const mac = /Mac/.test(platform);
  const windows = /Win/.test(platform);
  const lookup = {
    // Guarded finds: a non-array list, null/foreign entries, or throwing
    // id/title/name getters read as no match (undefined) per entry — and
    // only a string title/name is returned, never a foreign value.
    wallpaperTitle: (id: string): string | undefined => {
      try {
        for (const w of snapshotWallpapers(wallpapers)) {
          if (w.wallpaperId !== id) continue;
          try {
            const title: unknown = (w.item as { title?: unknown } | null)?.title;
            return typeof title === 'string' ? title : undefined;
          } catch { return undefined; }
        }
        return undefined;
      } catch { return undefined; }
    },
    playlistName: (id: string): string | undefined => {
      try {
        if (!Array.isArray(playlists)) return undefined;
        for (const p of playlists) {
          try {
            if (!p || typeof p !== 'object') continue;
            const pid: unknown = (p as { playlistId?: unknown }).playlistId;
            if (pid !== id) continue;
            const name: unknown = (p as { name?: unknown }).name;
            return typeof name === 'string' ? name : undefined;
          } catch { continue; }
        }
        return undefined;
      } catch { return undefined; }
    },
  };

  // Scale every display by its logical (DPI-independent) size so the diagram is proportional.
  // Finite-dims guard: a non-finite/non-positive width or height (or a
  // non-finite scale factor) reads as a 0 logical size instead of poisoning
  // the diagram scale with NaN — and the max below skips non-finite heights
  // outright, so one corrupt display cannot collapse every other display.
  const logical = (m: MonitorInfo) => {
    // Single guarded read per field: each dimension/scale is captured
    // ONCE (a throwing getter reads as missing for that field alone, and
    // a changing getter cannot pair one read's verdict with another's
    // division).
    const readDim = (field: 'scaleFactor' | 'width' | 'height'): number | undefined => {
      try {
        const v: unknown = (m as { [k in typeof field]?: unknown } | null | undefined)?.[field];
        return typeof v === 'number' && Number.isFinite(v) ? v : undefined;
      } catch { return undefined; }
    };
    const sf = readDim('scaleFactor');
    const scaleFactor = sf !== undefined && sf > 0 ? sf : 1;
    const rawW = readDim('width');
    const rawH = readDim('height');
    const w = (rawW !== undefined && rawW > 0 ? rawW : 0) / scaleFactor;
    const h = (rawH !== undefined && rawH > 0 ? rawH : 0) / scaleFactor;
    return { w: Number.isFinite(w) ? w : 0, h: Number.isFinite(h) ? h : 0 };
  };
  const maxLogicalH = Math.max(1, ...safeMonitors.map((m) => logical(m).h).filter((h) => Number.isFinite(h)));

  const [cloning, setCloning] = useState(false);
  const cloneToAll = async () => {
    if (!active || cloning) return;
    // Backup-import gate up front: a refused clone claims nothing (no
    // cloning state, no epoch bump superseding picker flights).
    if (liveBackupImporting()) {
      toast.error(new Error('A backup is being restored — wait for it to finish before changing wallpapers'));
      return;
    }
    // Claim the clone synchronously, before any await: a second click during the trust
    // prompt must not start a duplicate clone.
    setCloning(true);
    // Supersede any picker apply still deciding (its late apply/toast is then
    // seq-guarded off), and wait out one already in flight so the clone does
    // not race it on the same displays from a stale snapshot.
    const seq = ++sharedCloneEpoch;
    let stopSlotTracker: (() => void) | null = null;
    // Confirm-replay window timers (hoisted for the finally cleanup below).
    const confirmReplayTimers = new Map<string, ReturnType<typeof setTimeout>>();
    try {
      // Wait ALL picker flights (not only the latest ref): loop until the
      // flight set quiesces, so flights started while waiting are waited too.
      for (;;) {
        const flights = sharedPickerFlights();
        if (flights.length === 0) break;
        await Promise.allSettled(flights);
        if (seq !== sharedCloneEpoch) return;
      }
      if (seq !== sharedCloneEpoch) return;
      // Read the source at apply time, not from the click-time render
      // snapshot: the picker/trust awaits above can outlive a source change
      // on the active display, and cloning the stale source would overwrite
      // what it now shows. Re-read after every trust await too, and trust
      // whatever source is current when the applies actually start.
      const activeId = active.monitorId;
      const originVanishedToast = () => toast.error(new Error(`${monitorLabel(active)} is no longer connected`), 'Could not show it on every display');
      // Plain source snapshot: kind/id read ONCE into a fresh object, so
      // every later clone derivation (trust find, sourceKey compare,
      // applies, slot matching, verify) reads plain fields — a foreign
      // activeSource (throwing/changing getters, missing/non-string id,
      // unknown kind) reads as NO usable source instead of throwing or
      // applying a bogus `w:undefined` source to every display.
      const snapshotSource = (source: unknown): WallpaperSource | undefined => {
        try {
          if (!source || typeof source !== 'object' || Array.isArray(source)) return undefined;
          const kind: unknown = (source as { kind?: unknown }).kind;
          if (kind === 'photo_api') return { kind: 'photo_api' };
          if (kind === 'none') return { kind: 'none' };
          if (kind === 'workshop') {
            const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
            return typeof id === 'string' && id ? { kind: 'workshop', wallpaperId: id } : undefined;
          }
          if (kind === 'playlist') {
            const id: unknown = (source as { playlistId?: unknown }).playlistId;
            return typeof id === 'string' && id ? { kind: 'playlist', playlistId: id } : undefined;
          }
          return undefined;
        } catch { return undefined; }
      };
      // Clone source via the routed span source when the origin is a spanned
      // secondary (mirror the lock-screen routing above): its own activeSource
      // may be a stale/pinned entry while the picture on screen is the span
      // source's. Only when the origin is not pinned to its own native
      // runtime and the span source is span-eligible. The span source is
      // routed-group derived (spanSourceMonitor), NOT bare `isPrimary`:
      // the backend's span source is the geometry-origin monitor, which
      // need not be the primary, and its drawn source is what secondaries
      // report while it is eligible.
      const readActiveSource = (): WallpaperSource | undefined => {
        try {
          const state = useAppStore.getState();
          // Guarded snapshot find: a non-array list or null/throwing
          // entries are skipped (snapshotMonitors) instead of throwing
          // the clone's source read.
          const monitorsSnap = snapshotMonitors((state as { monitors?: unknown }).monitors);
          const origin = monitorsSnap.find((m) => m.monitorId === activeId);
          if (!origin) return undefined;
          const spanMode = spanModeOfState(state);
          if (spanMode) {
            const spanSource = spanSourceMonitor(monitorsSnap, state.wallpapers, state.photoStatus, true);
            const spanSourceId = spanSource ? safeStringIdOf(spanSource, 'monitorId') : undefined;
            if (spanSource && spanSourceId && spanSourceId !== activeId) {
              const originItem = currentWallpaperForMonitor(origin, state.wallpapers, state.photoStatus).wallpaper;
              let originType: unknown;
              try { originType = originItem ? (originItem as { type?: unknown }).type : undefined; } catch { originType = undefined; }
              const pinnedNative = !!originItem && isPinnedNativeWallpaperType(originType);
              if (!pinnedNative && isSpanEligibleMonitor(spanSource, monitorsSnap, state.wallpapers, state.photoStatus)) {
                return snapshotSource((spanSource as { activeSource?: unknown }).activeSource);
              }
            }
          }
          return snapshotSource((origin as { activeSource?: unknown }).activeSource);
        } catch { return undefined; }
      };
      let activeSource = readActiveSource();
      if (!activeSource) { originVanishedToast(); return; }
      for (;;) {
        const sourceNow = activeSource;
        if (sourceNow.kind === 'workshop') {
          // Guarded snapshot find: id/type read ONCE per entry from a
          // guarded walk (a non-array list, null/throwing entries, or a
          // changing getter read as "no application wallpaper" instead of
          // throwing the clone — which would skip the trust gate by throw
          // and toast a generic failure). The plain snapshot source's id
          // is the single comparison value.
          const appWallpaper = ((): { item: unknown; wallpaperId: string; type: unknown } | null => {
            try {
              const list: unknown = useAppStore.getState().wallpapers;
              if (!Array.isArray(list)) return null;
              for (const w of list) {
                try {
                  if (!w || typeof w !== 'object') continue;
                  const wid: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
                  if (wid !== sourceNow.wallpaperId) continue;
                  let wtype: unknown;
                  try { wtype = (w as { type?: unknown }).type; } catch { wtype = undefined; }
                  return { item: w, wallpaperId: typeof wid === 'string' && wid ? wid : sourceNow.wallpaperId, type: wtype };
                } catch { /* skip this entry */ }
              }
              return null;
            } catch { return null; }
          })();
          if (appWallpaper && isApplicationWallpaperType(appWallpaper.type)) {
            let trusted = false;
            // Title snapshot via wallpaperTitleOf BEFORE the trust await:
            // a throwing/non-string/whitespace title reads as 'Wallpaper'
            // in both toasts, never a late throwing read after the await.
            const wallpaperTitle = wallpaperTitleOf(appWallpaper.item);
            // Plain trust snapshot {type, wallpaperId, title} (title
            // already captured above): the gate re-reads those fields,
            // so the raw hostile item is never handed over.
            const trustWallpaper: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'> = {
              type: appWallpaper.type as WallpaperItem['type'],
              wallpaperId: appWallpaper.wallpaperId,
              title: wallpaperTitle,
            };
            beginTrustConfirmFlight(appWallpaper.wallpaperId);
            try { trusted = await ensureApplicationTrusted(trustWallpaper); }
            catch (err) {
              // Epoch-guard: a clone superseded while the trust check was in
              // flight (a newer clone, or a picker pick) must not toast.
              if (seq === sharedCloneEpoch) toast.error(err, `Could not check trust for ${wallpaperTitle}`);
              return;
            } finally {
              endTrustConfirmFlight(appWallpaper.wallpaperId);
            }
            if (!trusted) {
              if (seq === sharedCloneEpoch) toast.info(`“${wallpaperTitle}” was not run — it needs your trust first.`);
              return;
            }
            forgetUntrusted(appWallpaper.wallpaperId);
          }
        }
        if (seq !== sharedCloneEpoch) return;
        const reread = readActiveSource();
        if (!reread) { originVanishedToast(); return; }
        if (sourceKey(reread) === sourceKey(activeSource)) break;
        activeSource = reread;
      }
      // Guarded monitors snapshot at start: null/throwing entries and
      // entries without a usable string id never become targets (or
      // duplicate targets); labels read the plain snapshots.
      const monitorsAtStart = snapshotMonitors((useAppStore.getState() as { monitors?: unknown }).monitors);
      const targets = [...new Set(monitorsAtStart.map((m) => m.monitorId))];
      if (!targets.includes(activeId)) { originVanishedToast(); return; }
      // Labels captured now, so a display that vanishes mid-clone is still
      // named by its own label (never by the clone origin's).
      const labelByMonitor = new Map(monitorsAtStart.map((m) => [m.monitorId, monitorLabel(m)]));
      const labelFor = (monitorId: string): string => {
        const landed = snapshotMonitors((useAppStore.getState() as { monitors?: unknown }).monitors).find((m) => m.monitorId === monitorId);
        if (landed) {
          // Cache every label seen (hot-plugged displays included), so a
          // display that later vanishes mid-clone is still named by its own
          // label at error time instead of its raw id.
          const label = monitorLabel(landed);
          labelByMonitor.set(monitorId, label);
          return label;
        }
        return labelByMonitor.get(monitorId) ?? monitorId;
      };
      // Landed verification: a secondary in span mode renders the routed
      // span source, so compare that entry — not the secondary's own
      // activeSource, which the backend leaves as its pinned/own state.
      // The routed comparison must come FIRST: a stale own source that
      // coincidentally equals the expected source must not short-circuit
      // past it (the secondary is showing the span source's, not its own).
      const matchesExpected = (monitorId: string, expected: WallpaperSource): boolean => {
        // Guarded snapshot keys (never raw `sourceKey`): a sparse/foreign
        // activeSource (`{kind:'workshop'}` with no id, a throwing getter,
        // a null source) reads as UNKNOWN (null key) and simply does not
        // match — it must not throw through the verify pass (call sites in
        // the apply loop / slot tracker / final verify) nor match a bogus
        // `w:undefined`/`p:undefined` key. Whole-body guarded: any throw
        // reads as not-matched.
        try {
          const expectedKey = guardedActiveSource({ activeSource: expected })?.key ?? null;
          if (!expectedKey) return false;
          const state = useAppStore.getState();
          const landedList: unknown = state.monitors;
          const landed = Array.isArray(landedList) ? landedList.find((m) => { try { return (m as MonitorInfo).monitorId === monitorId; } catch { return false; } }) : undefined;
          if (!landed) return false;
          const spanModeNow = spanModeOfState(state);
          if (spanModeNow) {
            const spanSource = spanSourceMonitor(state.monitors, state.wallpapers, state.photoStatus, spanModeNow);
            const spanSourceId = spanSource ? safeStringIdOf(spanSource, 'monitorId') : undefined;
            if (spanSource && spanSourceId && spanSourceId !== monitorId) {
              const landedItem = currentWallpaperForMonitor(landed as MonitorInfo, state.wallpapers, state.photoStatus).wallpaper;
              let landedType: unknown;
              try { landedType = landedItem ? (landedItem as { type?: unknown }).type : undefined; } catch { landedType = undefined; }
              const pinnedNative = !!landedItem && isPinnedNativeWallpaperType(landedType);
              // Eligibility from routed state: a playlist photo that reached
              // the span source via routing is keyed by the secondary target
              // in photoStatus, not by the span source.
              const spanEligible = isSpanEligibleMonitor(spanSource, state.monitors, state.wallpapers, state.photoStatus);
              if (!pinnedNative && spanEligible) return guardedSourceKeyOf(spanSource) === expectedKey;
            }
          }
          return guardedSourceKeyOf(landed) === expectedKey;
        } catch { return false; }
      };
      // Continue past a single display's failure and report the partial result,
      // instead of aborting the remaining displays on the first error.
      // CancelledError is a parked trust prompt ONLY when the store's
      // pendingUntrustedApplication slot actually exists for that monitor/
      // wallpaper: a CancelledError from a superseded/tombstoned apply (thrown
      // before any park) is a failure, not a park — classifying it parked
      // would report success criteria over displays that never parked. It
      // must never become firstError either (that would swallow a later real
      // error behind the CancelledError toast no-op).
      let cloned = 0;
      let failed = 0;
      let parked = 0;
      const parkedIds = new Set<string>();
      let firstError: unknown = null;
      const exactParkedIds = new Set<string>();
      // The parked prompt must be for THIS clone's source, with a wallpaper
      // match: a non-workshop clone can never be the parked source (only
      // workshop Application applies park), so it requires the workshop
      // wallpaper match and never counts an unrelated prompt as its park.
      const sourceMatchesSlot = (slot: unknown): boolean => {
        try {
          if (!slot || typeof slot !== 'object') return false;
          if (activeSource.kind !== 'workshop') return false;
          const expectedId = activeSource.wallpaperId;
          let slotSource: unknown;
          try { slotSource = (slot as { source?: unknown }).source; } catch { slotSource = undefined; }
          if (slotSource && typeof slotSource === 'object') {
            // Snapshot-compared: a foreign slot source (throwing getters,
            // missing id, unknown kind) reads as no source match and
            // falls through to the id match below, never a
            // `w:undefined` key match.
            const slotSourceSnap = snapshotSource(slotSource);
            if (slotSourceSnap && slotSourceSnap.kind === 'workshop' && slotSourceSnap.wallpaperId === expectedId) return true;
          }
          // The id fallback is INSIDE the guard too: a throwing
          // wallpaperId getter on the slot reads as no match.
          let slotWallpaperId: unknown;
          try { slotWallpaperId = (slot as { wallpaperId?: unknown }).wallpaperId; } catch { return false; }
          return typeof slotWallpaperId === 'string' && slotWallpaperId === expectedId;
        } catch { return false; }
      };
      // The store's queued-park list, when exposed in state (typed cast; the
      // queue is currently module-local to the store, so this is normally
      // absent and the inference below applies). Null = not exposed.
      const queuedParkList = (): unknown[] | null => {
        try {
          const raw = (useAppStore.getState() as unknown as { queuedUntrustedApplications?: unknown }).queuedUntrustedApplications;
          return Array.isArray(raw) ? raw : null;
        } catch { return null; }
      };
      const hasQueuedEntry = (monitorId: string): boolean => {
        const raw = queuedParkList();
        if (!raw) return false;
        return raw.some((entry) => {
          try {
            const pending = (entry as { pending?: unknown } | null)?.pending ?? entry;
            return !!pending && typeof pending === 'object' && (pending as { monitorId?: unknown }).monitorId === monitorId && sourceMatchesSlot(pending);
          } catch { return false; }
        });
      };
      // Parked displays in clone-apply order — the store's trust queue is
      // FIFO in exactly this order, so position vs the CURRENT occupant
      // re-derives still-pending per verify (see isParkedFor).
      const parkedOrder: string[] = [];
      // Park/promotion epochs from one monotonic sequence: each display's
      // park epoch is stamped when it enters parkedOrder, and each
      // queued-successor promotion stamps its own. A window whose park
      // epoch predates a promotion was already parked when that promotion
      // settled the queue past it (see the slot tracker below).
      let parkPromotionSeq = 0;
      const parkEpochByMonitor = new Map<string, number>();
      const isParkedFor = (monitorId: string): boolean => {
        let slot: unknown;
        try { slot = useAppStore.getState().pendingUntrustedApplication; } catch { return false; }
        if (!slot || typeof slot !== 'object') return false;
        if (!sourceMatchesSlot(slot)) return false;
        const slotMonitorId = safeStringIdOf(slot, 'monitorId');
        if (slotMonitorId === monitorId) return true;
        // Queued behind the occupant: read the store's queued list when it
        // is exposed. When it is not, infer only when the occupant matches
        // this source AND this clone sequence is still the latest — a
        // superseded clone must not claim another attempt's queued park.
        // A clone applies the SAME source to every display, so a prompt
        // parked for this source on an earlier clone target (itself parked
        // in this loop) means this monitor's apply queued behind it rather
        // than failing. An occupant from outside this clone does not qualify.
        if (queuedParkList() !== null) return hasQueuedEntry(monitorId);
        if (seq !== sharedCloneEpoch || !slotMonitorId || !parkedIds.has(slotMonitorId)) return false;
        // Re-derive the basis per verify from queue ORDER for THIS display,
        // not from a captured occupant identity: the occupant settles
        // mid-loop (dismissed/promoted past), and a captured basis then
        // miscounts both ways — a display queued behind the dismissed
        // occupant is still waiting behind the NEXT occupant (captured
        // basis said failed), while a display already promoted-and-
        // dismissed has no basis recorded / adopts the new occupant
        // (captured basis said waiting). FIFO order decides: a display
        // parked AFTER the current occupant is still queued behind it; a
        // display parked BEFORE it was promoted and settled already.
        const occupantPos = parkedOrder.indexOf(slotMonitorId);
        if (occupantPos === -1) return false;
        const myPos = parkedOrder.indexOf(monitorId);
        // Not yet recorded (apply-time inference — the caller adds this
        // display to the parked set only after this returns true): it is
        // queueing now, behind every existing parked entry incl. occupant.
        if (myPos === -1) return true;
        return myPos > occupantPos;
      };
      const queuedStillPending = (monitorId: string): boolean => hasQueuedEntry(monitorId);
      // Classification from the STORE QUEUE STATE for THIS monitor at
      // verify time — pending-occupant identity plus actual queue
      // membership — never slot-adjacency heuristics. The old
      // position-between / occPos>myPos+1 rules misclassified both ways:
      // a confirmed replay whose successor sits adjacent in park order
      // counted failed though it landed after the toast, and a
      // dismissed/failed exact park with an empty or unrelated slot
      // counted parked though no prompt remained for it.
      // In-flight confirm-replay tracking (subscription below), keyed BY
      // MONITOR: an exact occupant whose slot cleared while its confirm
      // replay is still running (during the store's hash/set_trusted
      // flight the slot is already cleared and trust may not be recorded
      // yet) stays pending until the replay LANDS on that monitor or a
      // bounded timeout settles it — never judged by trust recorded, and
      // never closed by a bare slot transition. The window ALSO closes
      // (settled: parked ids purged, counted failed at verify) when an
      // ALREADY-QUEUED successor is promoted into the slot: dismiss
      // promotes immediately after clearing to null, and a confirm
      // promotes queued displays only from its replay FINALly (after the
      // landing, which closes the window first) — a jump-ahead park that
      // merely takes the empty slot during the replay is not queued yet
      // and must not close it. Proof is occupant/queue identity for THAT
      // display, never trust recorded (a dismissed park whose wallpaper
      // got trusted later would otherwise masquerade as still-parked).
      const confirmReplayWindows = new Set<string>();
      const dismissedExactIds = new Set<string>();
      const closeConfirmReplayWindow = (id: string, settled: boolean): void => {
        const timer = confirmReplayTimers.get(id);
        if (timer !== undefined) { clearTimeout(timer); confirmReplayTimers.delete(id); }
        confirmReplayWindows.delete(id);
        if (settled) {
          dismissedExactIds.add(id);
          parkedIds.delete(id);
          exactParkedIds.delete(id);
        }
      };
      const openConfirmReplayWindow = (id: string): void => {
        if (confirmReplayWindows.has(id)) return;
        confirmReplayWindows.add(id);
        const timer = setTimeout(() => {
          confirmReplayTimers.delete(id);
          // Belt-and-braces for any restore path the tracker missed: if
          // this monitor is once again the slot occupant for the same
          // source, it is a live park, not a settled replay — close
          // unsettled instead of dismissing it.
          let slotNow: unknown;
          try { slotNow = useAppStore.getState().pendingUntrustedApplication; } catch { slotNow = null; }
          if (slotNow && safeStringIdOf(slotNow, 'monitorId') === id && sourceMatchesSlot(slotNow)) {
            closeConfirmReplayWindow(id, false);
            return;
          }
          closeConfirmReplayWindow(id, true);
        }, 3000);
        confirmReplayTimers.set(id, timer);
      };
      let prevSlotForTracker: unknown = null;
      try { prevSlotForTracker = useAppStore.getState().pendingUntrustedApplication; } catch { prevSlotForTracker = null; }
      stopSlotTracker = useAppStore.subscribe((state) => {
        // Guarded slot snapshots: the slot object and its monitorId are
        // read ONCE here (a throwing getter reads as no occupant) — every
        // tracker branch below keys off these plain values, never a raw
        // `slot.monitorId`/`prevSlot.monitorId` re-read.
        let slot: unknown = null;
        try { slot = (state as { pendingUntrustedApplication?: unknown }).pendingUntrustedApplication; } catch { slot = null; }
        const prevSlot: unknown = prevSlotForTracker;
        prevSlotForTracker = slot;
        const slotMonitorId = slot ? safeStringIdOf(slot, 'monitorId') : undefined;
        const prevSlotMonitorId = prevSlot ? safeStringIdOf(prevSlot, 'monitorId') : undefined;
        // Landing closes a window: the replay landed on that monitor.
        for (const id of [...confirmReplayWindows]) {
          if (matchesExpected(id, activeSource)) closeConfirmReplayWindow(id, false);
        }
        if (!prevSlot) {
          // Promotion FROM null (dismiss clears to null, then promotes the
          // queue head): closes windows for monitors queued ahead of the
          // successor. A jump-ahead park (successor not in park order yet)
          // is a new park taking the empty slot during a replay — it does
          // not close the replaying monitor's window.
          if (slot && sourceMatchesSlot(slot)) {
            // Restored occupant: the store re-queued THIS monitor's park
            // into the empty slot after a failed confirm (null → same
            // monitor + source). Its confirm-replay window/timer must be
            // cleared unsettled — never left to fire and settle the
            // restored occupant as dismissed. The occupant is still
            // pending via the slot identity itself (exactReplayStillPending
            // checks the slot), and a later clear opens a fresh window.
            if (slotMonitorId && confirmReplayWindows.has(slotMonitorId)) {
              closeConfirmReplayWindow(slotMonitorId, false);
            }
            const succPos = slotMonitorId ? parkedOrder.indexOf(slotMonitorId) : -1;
            if (succPos >= 0) {
              const promotionEpoch = ++parkPromotionSeq;
              for (const id of [...confirmReplayWindows]) {
                if (id === slotMonitorId) continue;
                // Queued ahead of the successor (pos < succPos): promoted
                // past, settled. Jump-ahead occupant parked AFTER the
                // successor in park order (pos > succPos) whose clear to
                // null opened this window, then dismissed to promote the
                // successor: its park epoch predates this promotion, so
                // it settled too — leaving it in the window counted it
                // parked at verify though its prompt was dismissed.
                // A park stamped after this promotion cannot be in the
                // window yet, so the epoch check only ever closes parks
                // that predated the promotion.
                const epoch = parkEpochByMonitor.get(id);
                if (epoch === undefined || epoch < promotionEpoch) closeConfirmReplayWindow(id, true);
              }
            }
          }
          return;
        }
        if (!sourceMatchesSlot(prevSlot)) return;
        if (!prevSlotMonitorId) return;
        const clearedId = prevSlotMonitorId;
        if (slot && slotMonitorId === clearedId && sourceMatchesSlot(slot)) {
          closeConfirmReplayWindow(clearedId, false);
          return;
        }
        const clearedPos = parkedOrder.indexOf(clearedId);
        if (clearedPos === -1 && !exactParkedIds.has(clearedId)) return;
        // Direct occupant→already-queued successor: the previous occupant
        // settled (promotion never happens over a live replay). Order
        // between cleared occupant and successor does not matter: a
        // jump-ahead occupant (parked after the successor in park order)
        // dismissed straight to that successor settled exactly like a
        // FIFO occupant dismissed to the next in line — the successor
        // being already in park order is the proof, not pos > clearedPos.
        if (slot && slotMonitorId && slotMonitorId !== clearedId && parkedOrder.indexOf(slotMonitorId) >= 0) {
          ++parkPromotionSeq;
          closeConfirmReplayWindow(clearedId, true);
          return;
        }
        // Any other clear — to null (a confirm flight just starting, or a
        // dismiss with nothing queued behind it), to a jump-ahead occupant
        // not yet in park order, or to a non-matching prompt: open the
        // by-monitor window and let landing / queued-successor promotion /
        // timeout close it.
        openConfirmReplayWindow(clearedId);
      });
      // A replay target that is GONE — its monitor disconnected, the
      // cloned wallpaper left the library, or the pending slot's wallpaper
      // was scrubbed with it — can never land: it counts FAILED at verify,
      // not still-parked/waiting on a trust confirmation that will never
      // replay onto a display/wallpaper that no longer exists.
      const replayTargetGone = (monitorId: string): boolean => {
        try {
          const stateNow = useAppStore.getState();
          // Guarded snapshot walks: monitors/wallpapers read through the
          // snapshot helpers (non-array/null/throwing entries skipped per
          // entry) instead of raw `.some` reads that throw on a hostile
          // list/entry.
          const monitorsNow = snapshotMonitors((stateNow as { monitors?: unknown }).monitors);
          if (!monitorsNow.some((m) => m.monitorId === monitorId)) return true;
          const wallpaperIdsNow = new Set<string>();
          try {
            const list: unknown = (stateNow as { wallpapers?: unknown }).wallpapers;
            if (Array.isArray(list)) {
              for (const w of list) {
                try {
                  const wid: unknown = (w as { wallpaperId?: unknown } | null)?.wallpaperId;
                  if (typeof wid === 'string' && wid) wallpaperIdsNow.add(wid);
                } catch { /* skip this entry */ }
              }
            }
          } catch { /* keep the collected prefix */ }
          const sourceWallpaperId = activeSource.kind === 'workshop' ? activeSource.wallpaperId : null;
          if (sourceWallpaperId && !wallpaperIdsNow.has(sourceWallpaperId)) return true;
          let slotNow: unknown;
          try { slotNow = (stateNow as { pendingUntrustedApplication?: unknown }).pendingUntrustedApplication; } catch { slotNow = null; }
          if (slotNow && typeof slotNow === 'object' && safeStringIdOf(slotNow, 'monitorId') === monitorId && sourceMatchesSlot(slotNow)) {
            const slotWallpaperId = safeStringIdOf(slotNow, 'wallpaperId');
            if (slotWallpaperId && !wallpaperIdsNow.has(slotWallpaperId)) return true;
          }
          return false;
        } catch { return false; }
      };
      const exactReplayStillPending = (monitorId: string): boolean => {
        if (dismissedExactIds.has(monitorId)) return false;
        if (replayTargetGone(monitorId)) return false;
        if (confirmReplayWindows.has(monitorId)) return true;
        if (!exactParkedIds.has(monitorId)) return false;
        let slot: unknown;
        try { slot = useAppStore.getState().pendingUntrustedApplication; } catch { slot = null; }
        if (slot && sourceMatchesSlot(slot) && safeStringIdOf(slot, 'monitorId') === monitorId) return true;
        return hasQueuedEntry(monitorId);
      };
      const stillPendingFor = (monitorId: string): boolean => {
        if (replayTargetGone(monitorId)) return false;
        if (isParkedFor(monitorId) || queuedStillPending(monitorId) || exactReplayStillPending(monitorId)) return true;
        // Park-time fallbacks when the occupant assumption fails: a display
        // parked AFTER a still-unresolved exact park is queued behind that
        // replay (occupant-less slot), or behind a jump-ahead occupant
        // that took the empty slot during it (parked before the occupant
        // but after the replaying exact park — which the verify pass, in
        // apply/park order, has already classified still-pending and kept
        // in parkedIds).
        const myPos = parkedOrder.indexOf(monitorId);
        if (myPos <= 0) return false;
        const behindUnresolvedExact = parkedOrder.slice(0, myPos)
          .some((id) => exactParkedIds.has(id) && parkedIds.has(id));
        if (!behindUnresolvedExact) return false;
        let slot: unknown;
        try { slot = useAppStore.getState().pendingUntrustedApplication; } catch { slot = null; }
        if (!slot) return true;
        if (!sourceMatchesSlot(slot)) return false;
        const slotMonitorId = safeStringIdOf(slot, 'monitorId');
        return !!slotMonitorId && parkedOrder.indexOf(slotMonitorId) > myPos;
      };
      // The real per-display backend errors, kept for the final tally: a
      // display still failing at re-verification must report its original
      // cause, not a synthesized "did not change".
      const errorByMonitor = new Map<string, unknown>();
      // Set when a backup import starts mid-clone (checked live before
      // every apply below): the clone then aborts with the refusal toast
      // instead of tallying unattempted displays as failures.
      let backupImportBlocked = false;
      const applyTo = async (ids: string[]): Promise<void> => {
        for (const monitorId of ids) {
          if (monitorId === activeId) continue;
          if (seq !== sharedCloneEpoch) return;
          if (liveBackupImporting()) { backupImportBlocked = true; return; }
          try {
            await applyMonitorSource(monitorId, activeSource);
            // Checked per apply: a newer clone (possibly from a remount,
            // via the module epoch) supersedes this one mid-flight — bail
            // before counting/verifying or applying anything further.
            if (seq !== sharedCloneEpoch) return;
            // A resolved apply whose result never landed (superseded in the
            // store, or a backend no-op) must not count as cloned: verify the
            // display actually ended up showing the cloned source.
            if (!matchesExpected(monitorId, activeSource)) {
              failed += 1;
              const err = new Error(`${labelFor(monitorId)} did not change`);
              errorByMonitor.set(monitorId, err);
              firstError ??= err;
            } else cloned += 1;
          }
          catch (err) {
            if (seq !== sharedCloneEpoch) return;
            if (err instanceof CancelledError && stillPendingFor(monitorId)) {
              parkedIds.add(monitorId);
              if (!parkedOrder.includes(monitorId)) {
                parkedOrder.push(monitorId);
                parkEpochByMonitor.set(monitorId, ++parkPromotionSeq);
              }
              try {
                if (safeStringIdOf(useAppStore.getState().pendingUntrustedApplication, 'monitorId') === monitorId) exactParkedIds.add(monitorId);
              } catch { /* guarded slot read */ }
            }
            else {
              failed += 1;
              if (!(err instanceof CancelledError)) { errorByMonitor.set(monitorId, err); firstError ??= err; }
            }
          }
        }
      };
      await applyTo(targets);
      if (seq !== sharedCloneEpoch) return;
      if (backupImportBlocked) {
        toast.error(new Error('A backup is being restored — wait for it to finish before changing wallpapers'));
        return;
      }
      // Hot-plugged displays during the apply loop: keep making passes
      // (bounded) until a pass sees no new arrivals, so displays plugged in
      // DURING a late pass are applied too and the all-success toast only
      // fires once the attempted set is stable (honest denominator instead
      // of counting an unattempted display as failed).
      // Loop until a pass sees no new arrivals (bounded higher, so a burst
      // of hot-plugs during late passes still gets its final stability pass
      // instead of stopping mid-arrival at an arbitrary small cap).
      for (let pass = 0; pass < 25; pass += 1) {
        // Guarded late filter: snapshot monitors (null/throwing/no-id
        // entries skipped, ids deduped against targets) instead of a raw
        // `.filter` over the live list.
        const lateMonitors = snapshotMonitors((useAppStore.getState() as { monitors?: unknown }).monitors)
          .filter((m) => !targets.includes(m.monitorId));
        if (lateMonitors.length === 0) break;
        const lateIds = [...new Set(lateMonitors.map((m) => m.monitorId))];
        // Capture hot-plugged displays' labels NOW (labelByMonitor only had
        // the at-start set): one that vanishes before its error is reported
        // must still be named, not shown as a raw id.
        for (const m of lateMonitors) labelByMonitor.set(m.monitorId, monitorLabel(m));
        targets.push(...lateIds);
        await applyTo(lateIds);
        if (seq !== sharedCloneEpoch) return;
        if (backupImportBlocked) {
          toast.error(new Error('A backup is being restored — wait for it to finish before changing wallpapers'));
          return;
        }
      }
      // Re-verify EVERY display after the loop (not only at apply time and
      // not only the origin): a display cloned early can be rotated or
      // superseded while later displays are still being applied, and the
      // final tally must reflect where every display ended up. Parked
      // (trust-awaiting) displays stay parked unless they have since landed.
      // Success criteria run over the ATTEMPTED set only (original targets
      // plus any late hot-plugged displays the bounded passes applied to): a
      // display that arrives after the final pass is honestly excluded
      // rather than counted failed, while one that vanished mid-clone is
      // still in the attempted set and counts as failed.
      const verifyTargets = targets;
      {
        let finalCloned = 0;
        let finalFailed = 0;
        // Recompute the reported error from the FINAL states: an early apply
        // failure that has since landed (or a display cloned early and later
        // superseded) must not keep blaming the wrong display/error — but a
        // display still failing keeps its ORIGINAL per-display backend error.
        firstError = null;
        for (const monitorId of verifyTargets) {
          if (monitorId === activeId) continue;
          if (matchesExpected(monitorId, activeSource)) {
            finalCloned += 1;
            parkedIds.delete(monitorId);
            exactParkedIds.delete(monitorId);
            confirmReplayWindows.delete(monitorId);
            dismissedExactIds.delete(monitorId);
          } else if (!replayTargetGone(monitorId) && parkedIds.has(monitorId) && stillPendingFor(monitorId)) {
            // Still pending by actual queue order / park-time position:
            // the occupant itself, an actually-queued entry (behind a live
            // or jump-ahead occupant, or behind a replaying occupant-less
            // prompt), or an exact park mid-replay ahead of the queue.
            // Just-confirmed replay in flight: confirming clears the slot
            // while the replay is still unsettled, so that display stays
            // parked until the replay lands (or a successor prompt takes
            // the slot past it in the actual queue).
            // Still parked: its trust prompt is showing (or replaying) for it.
          } else {
            // Prompt settled/dismissed during the loop (or never parked):
            // clear the park so it counts (and reports) as failed now.
            // Parked proof is queue membership / occupant identity for
            // THIS display (stillPendingFor + the confirm-replay window
            // above) — never trust recorded: a dismissed exact park whose
            // wallpaper was trusted later (same-wallpaper grant) is a
            // failure for this display, not a parked replay, and leaving
            // it in parkedIds would poison stillPendingFor for displays
            // queued behind it.
            parkedIds.delete(monitorId);
            exactParkedIds.delete(monitorId);
            confirmReplayWindows.delete(monitorId);
            finalFailed += 1;
            firstError ??= errorByMonitor.get(monitorId) ?? new Error(`${labelFor(monitorId)} did not change`);
          }
        }
        parked = parkedIds.size;
        cloned = finalCloned;
        failed = finalFailed;
      }
      // Include the active display itself in verification: if its source
      // changed under the clone (rotation, another window), the targets got
      // a source the origin no longer shows and "all displays" must not
      // report success.
      const activeMatches = matchesExpected(activeId, activeSource);
      if (!activeMatches) {
        failed += 1;
        firstError ??= errorByMonitor.get(activeId) ?? new Error(`${labelFor(activeId)} did not change`);
      }
      const shownCount = cloned + (activeMatches ? 1 : 0);
      const parkedNote = parked > 0 ? ` ${parked} display${parked === 1 ? '' : 's'} ${parked === 1 ? 'is' : 'are'} waiting on the trust confirmation shown — confirm it, then show on all displays again for the rest.` : '';
      if (failed === 0 && parked === 0) toast.success(`Showing ${describeSource(activeSource, lookup)} on all displays`);
      else if (cloned > 0) toast.error(firstError ?? new Error('some displays could not be changed'), `Showed it on ${shownCount} of ${verifyTargets.length} displays — the rest could not be changed.${parkedNote}`);
      else if (firstError !== null) toast.error(firstError, `Could not show it on every display.${parkedNote}`);
      else if (parked > 0) toast.info(`Could not show it on every display yet.${parkedNote}`);
    } catch (err) {
      if (!(err instanceof CancelledError)) toast.error(err, 'Could not show it on every display');
    } finally {
      for (const timer of confirmReplayTimers.values()) clearTimeout(timer);
      confirmReplayTimers.clear();
      try { stopSlotTracker?.(); } catch { /* already gone */ }
      setCloning(false);
    }
  };
  // A lock-screen result belongs to the monitor/wallpaper it was produced for: bumping
  // the sequence on a context switch makes any in-flight call's result stale on arrival.
  const lockScreenSeq = useRef(0);
  useEffect(() => {
    lockScreenSeq.current += 1;
    setLockScreenStatus(null);
    setLockScreenPending(false);
  }, [active?.monitorId, activeWallpaperIdSnap, activePhotoIdSnap, displayWallpaperIdSnap, displayWallpaperPreviewPathSnap, displayWallpaperTypeSnap, displayPhotoIdSnap]);

  // Settings writes through the backup-import gate + shared saving counter,
  // like SettingsView/SourceDetails: a backup restore replaces settings
  // wholesale, so a Displays-tab write landing mid-restore must reject
  // (callers surface the reason) instead of reporting success and then
  // being overwritten. Bumps savingCount around the write so a tab switch
  // mid-save keeps other surfaces' controls gated on return.
  const saveSettings = async (patch: Partial<AppSettings>): Promise<void> => {
    if (isBackupImporting()) {
      throw new Error('A backup is being restored — wait for it to finish before changing settings');
    }
    bumpSavingCount(1);
    try {
      await updateSettings(patch);
    } finally {
      bumpSavingCount(-1);
    }
  };

  // Seq-tagged like the other settlements here: a stale save finishing after
  // a newer one must not toast over it.
  const reportSeq = useRef(0);
  const report = (action: Promise<unknown>) => {
    const seq = ++reportSeq.current;
    setMsg(null);
    action.then(
      () => { if (seq === reportSeq.current) toast.success('Saved'); },
      (err) => { if (seq === reportSeq.current) toast.error(err); },
    );
  };
  const setLockScreen = async () => {
    if (!active) return;
    const seq = ++lockScreenSeq.current;
    setLockScreenPending(true);
    setLockScreenStatus(null);
    try {
      // Live backup-import gate: preparing the still mid-restore would
      // capture a picture the restore is about to replace — refuse into
      // the status line (catch below) instead of invoking.
      if (liveBackupImporting()) throw new Error('A backup is being restored — wait for it to finish before preparing the lock screen still');
      await invoke('wallpaper_set_lock_screen', { monitorId: active.monitorId });
      if (seq !== lockScreenSeq.current) return;
      setLockScreenStatus(mac
        ? 'The still is selected in Finder. Add it in System Settings → Wallpaper and enable Show on all Spaces, then lock your Mac to check.'
        : 'Lock screen image set.');
    } catch (err) {
      if (seq === lockScreenSeq.current) setLockScreenStatus(String(err));
    } finally {
      if (seq === lockScreenSeq.current) setLockScreenPending(false);
    }
  };

  return (
    <div>
      <ViewHeader
        title="Displays"
        subtitle={msg ?? `${safeMonitors.length} display${safeMonitors.length === 1 ? '' : 's'} connected`}
      />

      {/* Interactive visual diagram */}
      <div
        className="card"
        style={{ padding: 20, display: 'flex', alignItems: 'flex-end', justifyContent: 'center', gap: 18, minHeight: DIAGRAM_HEIGHT + 40, flexWrap: 'wrap' }}
      >
        {safeMonitors.map((m) => {
          const { w, h } = logical(m);
          const scale = DIAGRAM_HEIGHT / maxLogicalH;
          const selected = m.monitorId === active?.monitorId;
          return (
            <button
              key={m.monitorId}
              type="button"
              aria-pressed={selected}
              onClick={() => selectMonitor(m.monitorId)}
              className="button"
              style={{
                width: Math.max(90, w * scale),
                height: Math.max(60, h * scale),
                borderRadius: 12,
                flexDirection: 'column',
                gap: 4,
                padding: 8,
                outline: selected ? '2px solid var(--accent-cyan)' : undefined,
              }}
            >
              <strong style={{ fontSize: 12 }}>{monitorLabel(m)}</strong>
              <span style={{ fontSize: 11, color: 'var(--text-secondary)' }}>
                {[monitorDimsLabel(m, '×'), refreshRateLabel(m)].filter(Boolean).join(' · ')}
              </span>
              {m.isPrimary && <Badge>Primary</Badge>}
            </button>
          );
        })}
        {safeMonitors.length === 0 && (
          <div role="status" style={{ color: 'var(--text-muted)', fontSize: 13 }}>
            {loaded ? 'No displays detected.' : loadFailed ? 'Could not load your displays.' : 'Loading…'}
            {loadFailed && (
              <button type="button" className="button" style={{ marginLeft: 10 }}
                onClick={() => void refreshAll().catch(() => {})}>Retry</button>
            )}
          </div>
        )}
      </div>

      {safeMonitors.length > 0 && (
        <>
          <SectionTitle>What each display shows</SectionTitle>
          <div className="card shows-list">
            {safeMonitors.map((m) => {
              // Key the badge off the DISPLAYED wallpaper (activeWallpaperId
              // via currentWallpaperForMonitor), not the source kind: a
              // playlist-drawn Application is displayed with a playlist
              // source and must still badge when untrusted.
              const displayedWallpaper = currentWallpaperForMonitor(m, wallpapers, photoStatus).wallpaper;
              // Guarded snapshot reads for the badge fields: type/id read
              // ONCE, so a throwing/changing getter on the resolved item
              // reads as no badge instead of throwing the row render.
              const displayedType: unknown = readResolvedField(displayedWallpaper, 'type');
              const displayedId: unknown = readResolvedField(displayedWallpaper, 'wallpaperId');
              return (
              <div key={m.monitorId} className="shows-row">
                <div className="shows-name">
                  <strong>{monitorLabel(m)}</strong>
                  <span className="view-subtitle">{[monitorDimsLabel(m), refreshRateLabel(m)].filter(Boolean).join(' · ')}</span>
                  {displayedWallpaper && isApplicationWallpaperType(displayedType) && typeof displayedId === 'string' && untrustedApps.has(displayedId) && (
                    <span><Badge tone="warn">Untrusted application</Badge></span>
                  )}
                </div>
                <Dropdown label={`Shows on ${monitorLabel(m)}`} className="shows-picker" value={guardedSourceKeyOf(m) ?? ''}
                  options={showsOptions} placeholder="Choose what to show" disabled={cloning || backupImportingNow} onChange={(key) => void setShows(m, key)} />
              </div>
              );
            })}
          </div>
        </>
      )}

      {active && active.volume !== undefined && (
        <>
          <SectionTitle>{monitorLabel(active)}</SectionTitle>
          <div className="card" style={{ padding: 16 }}>
            <VolumeSlider key={active.monitorId} monitor={active} onError={setMsg} onSuccess={() => setMsg(null)} />
          </div>
        </>
      )}

      <SectionTitle>Lock screen</SectionTitle>
      <div className="card lock-screen-card">
        {windows && syncLockScreenSnap !== undefined && (
          <ToggleRow
            label="Follow the primary display"
            description="Update the lock screen still when the primary wallpaper changes."
            checked={syncLockScreenSnap ?? false}
            onChange={(syncLockScreen) => {
              // Bump at capture: this save supersedes any in-flight lock-screen
              // settlement, whose late result must not overwrite this toggle's.
              // The bump also supersedes an in-flight capture: reset its
              // pending flag here, since that capture's finally (seq-guarded)
              // will no longer clear it and the button would stick disabled.
              const seq = ++lockScreenSeq.current;
              setLockScreenPending(false);
              setLockScreenStatus(null);
              void saveSettings({ syncLockScreen }).catch((error) => {
                if (seq === lockScreenSeq.current) setLockScreenStatus(String(error));
              });
            }}
          />
        )}
        <div className="view-subtitle">
          Use a still of the selected display’s wallpaper. Workshop items use their preview image.
          {mac && ' Choose the image in System Settings → Wallpaper. The lock screen keeps that still when TruongPaper rotates.'}
        </div>
        <button type="button" className="button" disabled={lockScreenPending || !(displayPhoto || displayWallpaperPreviewPathSnap)}
          onClick={() => void setLockScreen()}>
          <Lock size={14} /> {lockScreenPending ? 'Preparing image…' : mac ? 'Prepare Lock Screen Still' : 'Set Lock Screen Still'}
        </button>
        {lockScreenStatus && <div role="status">{lockScreenStatus}</div>}
      </div>

      <SectionTitle>Several displays</SectionTitle>
      <div className="card" style={{ padding: 16, fontSize: 13 }}>
        <div style={{ color: 'var(--text-secondary)', marginBottom: 12 }}>
          Each display keeps its own wallpaper unless you choose otherwise. Photo settings (fit, orientation) are in Photography.
        </div>
        {multiMonitorModeSnap !== undefined && (
          <div style={{ marginBottom: 14 }}>
            <ToggleRow
              label="Span one wallpaper across all displays"
              description="Stretch the selected wallpaper over the combined desktop instead of repeating it on each display."
              checked={inSpanModeSnap}
              onChange={(span) => report(saveSettings({ multiMonitorMode: span ? 'span' : 'independent' }))}
            />
            <div className="view-subtitle" style={{ marginTop: -6 }}>Works for photos and scenes. Videos and web wallpapers show on each display.</div>
          </div>
        )}
        {spanUnsupported && spanOffender && (
          <div role="alert" className="offline-notice" style={{ marginTop: 4 }}>
            <span>
              Span is on, but “{wallpaperTitleOf(spanOffender.item)}” can’t span displays — {monitorLabel(spanOffender.monitor)} keeps showing it on its own.
              Choose a photo or scene for {monitorLabel(spanOffender.monitor)} to stretch one picture across every display, or turn Span off above to run each display independently.
            </span>
          </div>
        )}
        <button
          type="button"
          className="button button-primary"
          disabled={!active || safeMonitors.length < 2 || cloning || backupImportingNow}
          aria-busy={cloning}
          onClick={() => void cloneToAll()}
        >
          <Copy size={14} /> {cloning ? 'Showing on all displays…' : 'Show the same on all displays'}
        </button>
      </div>
    </div>
  );
};
