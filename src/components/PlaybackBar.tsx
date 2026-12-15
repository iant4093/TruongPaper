import React, { useEffect, useRef, useState } from 'react';
import { MonitorOff, Pause, Play, SkipForward } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { listen } from '@tauri-apps/api/event';
import { currentWallpaperForMonitor, isApplicationWallpaperType, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { photoAlbumTitle, photoPreviewSrc, rustTrim, wallpaperPreviewSrc } from '../lib/format';
import type { WallpaperChangedPayload } from '../types/ipc';
import { LoadErrorCard } from './LoadErrorCard';
import { Thumb } from './ui';
import { endPlaybackNext, isPlaybackNextPending, tryBeginPlaybackNext, usePlaybackNextPending } from './SourceDetails';
import { isBackupImporting, useSettingsBusy } from './settingsBusy';
import { geometryOriginMonitor, isSpanEligibleMonitor, routedSpanPhoto, spanSourceMonitor } from './views/MonitorsView';

type PlaybackState = ReturnType<typeof useAppStore.getState>;

/** JSON.stringify that never throws: a circular/throwing-getter monitor
 *  entry yields null, and callers fall back to identity comparison. */
const safeJsonStringify = (value: unknown): string | null => {
  try { return JSON.stringify(value) ?? null; } catch { return null; }
};

type MonitorEntry = PlaybackState['monitors'][number];

/** Guarded field read: a throwing getter / hostile entry yields the
 *  fallback instead of escaping the caller. */
const safeRead = <T,>(read: () => T, fallback: T): T => {
  try { return read(); } catch { return fallback; }
};

/** `Array.isArray` that never throws: a revoked/hostile proxy list reads
 *  as a non-array (callers degrade to an empty/inconclusive list) instead
 *  of escaping the render/subscription that probed it. */
const safeIsArray = (value: unknown): value is unknown[] => {
  try { return Array.isArray(value); } catch { return false; }
};

/** A monitor entry's id, per-entry guarded: null/foreign entries and
 *  throwing `monitorId` getters read as undefined (a non-match), so one
 *  bad entry never aborts a find/some/filter over the rest of the list. */
const monitorIdOf = (entry: unknown): string | undefined =>
  safeRead(() => (entry as { monitorId?: string } | null | undefined)?.monitorId, undefined);

/** Per-entry guarded `monitors.find(by id)`: a non-array list reads as
 *  no match; bad entries are skipped, never thrown through. */
const findMonitorById = (monitors: unknown, monitorId: string | null | undefined): MonitorEntry | undefined => {
  if (!monitorId) return undefined;
  try {
    return Array.isArray(monitors)
      ? monitors.find((m) => monitorIdOf(m) === monitorId) as MonitorEntry | undefined
      : undefined;
  } catch { return undefined; }
};

/** Per-entry guarded `monitors.some(...)`: a non-array list or a throwing
 *  predicate entry reads as false for that entry, never a throw. */
const safeSomeMonitor = (monitors: unknown, pred: (m: MonitorEntry) => boolean): boolean => {
  try {
    return Array.isArray(monitors) && monitors.some((m) => safeRead(() => pred(m as MonitorEntry), false));
  } catch { return false; }
};

/** Per-entry guarded `monitors.filter(...)`: a non-array list reads as
 *  empty; bad entries are excluded, never thrown through. */
const safeFilterMonitors = (monitors: unknown, pred: (m: MonitorEntry) => boolean): MonitorEntry[] => {
  try {
    return Array.isArray(monitors)
      ? monitors.filter((m) => safeRead(() => pred(m as MonitorEntry), false)) as MonitorEntry[]
      : [];
  } catch { return []; }
};

/** A display string field (title/message/monitor name): only a non-blank
 *  string survives — a non-string (number/object/array), empty, or
 *  Rust-trim-blank (whitespace-only) value reads as undefined so callers
 *  substitute their fallback label instead of rendering a non-string
 *  React child (which throws) or "[object Object]". */
const stringFieldOf = (value: unknown): string | undefined =>
  typeof value === 'string' && rustTrim(value) ? value : undefined;

/** Per-entry guarded `wallpapers.find(by id)`: a non-array list, a
 *  non-string target id, or a throwing `find` reads as no match; bad
 *  entries are skipped via per-entry guarded reads, never thrown through. */
const safeFindWallpaperById = (list: unknown, wallpaperId: unknown): PlaybackState['wallpapers'][number] | undefined => {
  try {
    if (typeof wallpaperId !== 'string' || !wallpaperId || !Array.isArray(list)) return undefined;
    return list.find((w) => safeRead(() => (w as { wallpaperId?: string } | null)?.wallpaperId, undefined) === wallpaperId) as PlaybackState['wallpapers'][number] | undefined;
  } catch { return undefined; }
};

/** Item-identity normalization shared by the claim snapshot and every
 *  clearance read: only a non-blank string is an identity — ''/whitespace-
 *  only/non-string (or a throwing read, via safeRead) reads as null so the
 *  claim and the clearance can never disagree about an empty/active id. */
const normalizeItemId = (value: unknown): string | null =>
  typeof value === 'string' && rustTrim(value) ? value : null;

/** Non-empty-string gate key: only a non-empty string keys a shared
 *  Next claim/read — ''/non-string ids fall back to the carrier key
 *  instead of riding through a `??` verbatim and missing the claim. */
const nonEmptyStringKey = (value: unknown): string | null =>
  typeof value === 'string' && value ? value : null;

/** Guarded source key for the routed-group recount: known kinds only
 *  (workshop/playlist need a non-empty string id; photo_api/none key by
 *  kind) — an unknown kind, a missing/non-string id, or a foreign source
 *  reads as NO key (null), never a bogus `w:undefined`/`p:undefined`. */
const playbackSourceKeyOf = (entry: unknown): string | null => {
  try {
    const source: unknown = (entry as { activeSource?: unknown } | null | undefined)?.activeSource;
    if (!source || typeof source !== 'object' || Array.isArray(source)) return null;
    const kind: unknown = (source as { kind?: unknown }).kind;
    if (kind === 'photo_api' || kind === 'none') return kind;
    if (kind === 'workshop') {
      const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
      return typeof id === 'string' && id ? `w:${id}` : null;
    }
    if (kind === 'playlist') {
      const id: unknown = (source as { playlistId?: unknown }).playlistId;
      return typeof id === 'string' && id ? `p:${id}` : null;
    }
    return null;
  } catch { return null; }
};

/** A monitor entry's `activeSource.kind`, guarded: a null/foreign source
 *  (or a throwing getter) reads as undefined, never a throw. */
const activeSourceKindOf = (entry: unknown): string | undefined =>
  safeRead(() => (entry as { activeSource?: { kind?: string } } | null | undefined)?.activeSource?.kind, undefined);

/** The wallpaper error recorded for a monitor, guarded against a
 *  null/foreign `wallpaperErrors` map or a throwing entry read. */
const wallpaperErrorFor = (state: PlaybackState, monitorId: string): PlaybackState['wallpaperErrors'][string] | undefined => {
  try {
    const map: unknown = state.wallpaperErrors;
    if (!map || typeof map !== 'object') return undefined;
    // hasOwn-guarded: a monitor id colliding with an Object.prototype
    // member ('toString', 'constructor', …) must not resolve to the
    // inherited value as if it were a recorded error.
    return safeRead(() => (Object.hasOwn(map as Record<string, unknown>, monitorId)
      ? (map as Record<string, PlaybackState['wallpaperErrors'][string] | undefined>)[monitorId]
      : undefined), undefined);
  } catch { return undefined; }
};

/** Dismiss wrapped safe: a synchronously throwing dismiss action must not
 *  escape the click (LoadErrorEntry) or turn a landed retry settle into a
 *  false error toast (the retry `.then` below feeds `.catch`). A
 *  promise-returning dismiss's rejection is likewise contained. */
const safeDismissWallpaperError = (dismiss: unknown, monitorId: string): void => {
  try {
    const result: unknown = typeof dismiss === 'function' ? (dismiss as (id: string) => unknown)(monitorId) : undefined;
    if (result && typeof result === 'object' && typeof (result as { catch?: unknown }).catch === 'function') {
      void (result as Promise<unknown>).catch(() => { /* guarded */ });
    }
  } catch { /* guarded */ }
};

/** Safe `Object.entries` for the wallpaper-errors map: a throwing
 *  enumerable getter on one entry must not abort the whole entries read —
 *  keys are taken first (which reads no values), then each value is read
 *  per-entry guarded, so one hostile entry degrades to a dropped entry
 *  instead of a thrown render. */
const safeWallpaperErrorEntries = (map: unknown): Array<[string, PlaybackState['wallpaperErrors'][string]]> => {
  try {
    if (!map || typeof map !== 'object' || Array.isArray(map)) return [];
    let keys: string[];
    try { keys = Object.keys(map as Record<string, unknown>); } catch { return []; }
    const entries: Array<[string, PlaybackState['wallpaperErrors'][string]]> = [];
    for (const key of keys) {
      entries.push([key, safeRead(() => (map as Record<string, PlaybackState['wallpaperErrors'][string]>)[key], undefined) as PlaybackState['wallpaperErrors'][string]]);
    }
    return entries;
  } catch { return []; }
};

/** Canonical pinned-native test (video/web/application, Rust-trimmed and
 *  case-folded; application via the store's trust classifier): a padded/
 *  cased stored type still pins its display to its own runtime. */
const isPinnedNativePlaybackType = (type: unknown): boolean => {
  const canonical = typeof type === 'string' ? rustTrim(type).toLowerCase() : '';
  return canonical === 'video' || canonical === 'web' || isApplicationWallpaperType(type);
};

/** The entry a display actually DRAWS, for the now-playing line: itself,
 *  or — in span mode, when the evidence-derived span source
 *  (`spanSourceMonitor`: geometry-origin, or a non-default source shared
 *  by ≥2 displays — never a bare primary/eligibility-only invention) is
 *  span-eligible and this display is not pinned to its own
 *  video/web/application runtime — the span source's entry. A routed
 *  photo/playlist apply lands its runtime on the span source but keys
 *  its `photoStatus` entry by the apply-target carrier, so the span
 *  source's own lookup misses a photo plainly on screen (the
 *  PhotosApiView/MonitorsView routed resolution): fall back to that
 *  routed carrier entry. With no span evidence each display draws its
 *  own entry. */
export function drawnPlaybackFor(state: PlaybackState, monitorId: string | undefined) {
  const monitor = findMonitorById(state.monitors, monitorId);
  if (!monitor) return { monitor: undefined, wallpaper: undefined, photo: null as ReturnType<typeof currentWallpaperForMonitor>['photo'], drawsSpan: false };
  let drawn = monitor;
  let drawsSpan = false;
  if (safeRead(() => state.settings?.multiMonitorMode, undefined) === 'span') {
    const spanSource = safeRead<MonitorEntry | null | undefined>(
      () => spanSourceMonitor(state.monitors, state.wallpapers, state.photoStatus, true), undefined);
    const spanSourceId = spanSource ? monitorIdOf(spanSource) : undefined;
    // Evidence-tier gate: spanSourceMonitor's primary return is a
    // last-resort fallback (no backend/geometry/group evidence landed
    // yet). Switching the drawn entry on that fallback alone would
    // present the primary's picture on a display that may draw its own
    // runtime — switch only on strong evidence: a backend spanSourceId,
    // the geometry origin, or a routed group (≥2 displays on the span
    // source's exact source, none excluded).
    // Backend stamp counts only when it EQUALS the resolved span source:
    // an any-stamp gate let a stamp pointing at some other (or a gone)
    // monitor strong-evidence a span source resolved from a weaker tier.
    // The routed-group clause likewise counts only NON-PINNED members
    // sharing the source, and never a default `photo_api`-only group
    // (independent photo_api displays share that source by default, so it
    // proves no routing — photo_api spans need backend/geometry evidence).
    let hasStrongSpanEvidence = false;
    if (spanSource) {
      const backendStampMatches = safeSomeMonitor(state.monitors, (m) => {
        const stamp = safeRead(() => m.spanSourceId, undefined);
        return !!stamp && stamp === spanSourceId;
      });
      const spanKind = activeSourceKindOf(spanSource);
      // Unknown-kind spans get NO key (playbackSourceKeyOf): a `p:undefined`
      // style bogus key must never recount a routed group.
      const spanKey = playbackSourceKeyOf(spanSource);
      const routedGroupSize = spanKind && spanKind !== 'none' && spanKind !== 'photo_api' && spanKey !== null
        ? safeFilterMonitors(state.monitors, (m) => {
            // Skip undefined-identity members (no usable string monitorId
            // — two id-less displays must not masquerade as a ≥2 group)
            // and key-less members, then count only ELIGIBLE non-pinned
            // members (MonitorsView threshold parity): a pinned member
            // draws its own runtime, and an ineligible member cannot be
            // the drawn span picture either.
            const memberId = monitorIdOf(m);
            if (typeof memberId !== 'string' || !memberId) return false;
            if (playbackSourceKeyOf(m) !== spanKey) return false;
            const memberItem = safeRead(() => currentWallpaperForMonitor(m, state.wallpapers, state.photoStatus).wallpaper, undefined);
            const memberType: unknown = safeRead(() => memberItem?.type, undefined);
            if (memberItem && isPinnedNativePlaybackType(memberType)) return false;
            return safeRead(() => isSpanEligibleMonitor(m, state.monitors, state.wallpapers, state.photoStatus), false);
          }).length
        : 0;
      // Geometry clause requires a non-null (non-empty string) monitorId
      // EQUALITY: a null/empty spanSourceId trivially "equals" a missing
      // geometry id and must not strong-evidence a fallback span source.
      const geometryMatches = !backendStampMatches
        && typeof spanSourceId === 'string' && spanSourceId !== ''
        && safeRead(() => monitorIdOf(geometryOriginMonitor(state.monitors)), undefined) === spanSourceId;
      hasStrongSpanEvidence = backendStampMatches || geometryMatches || routedGroupSize >= 2;
    }
    if (spanSource && hasStrongSpanEvidence) {
      if (spanSourceId !== undefined && spanSourceId === monitorIdOf(monitor)) {
        drawn = spanSource;
        drawsSpan = true;
      } else {
        const ownItem = safeRead(() => currentWallpaperForMonitor(monitor, state.wallpapers, state.photoStatus).wallpaper, undefined);
        const pinnedNative = !!ownItem && isPinnedNativePlaybackType(safeRead(() => ownItem.type, undefined));
        if (!pinnedNative && safeRead(() => isSpanEligibleMonitor(spanSource, state.monitors, state.wallpapers, state.photoStatus), false)) {
          drawn = spanSource;
          drawsSpan = true;
        }
      }
    }
  }
  const resolved = currentWallpaperForMonitor(drawn, state.wallpapers, state.photoStatus);
  let photo = resolved.photo ?? null;
  if (drawsSpan && !photo && !resolved.wallpaper) {
    photo = safeRead(() => routedSpanPhoto(drawn, state.monitors, state.wallpapers, state.photoStatus), null);
  }
  return { monitor: drawn, wallpaper: resolved.wallpaper, photo, drawsSpan };
}

/** Next-flight clearance snapshot, captured at claim (click) time: the
 *  selected monitor, the DRAWN entry that monitor routed to at click
 *  time (itself, or the evidence-derived span source), whether that draw
 *  was span-routed, a routing epoch (drawn entry id + its source key at
 *  click time), and the item identity drawn then. Clearance compares
 *  against THIS snapshot — it never recomputes current routing
 *  mid-flight, so a routing flip (span toggled, source changed, pin
 *  landed) cannot falsely clear (or strand) the pending Next: only the
 *  captured entry's own item moving counts. */
type NextSnapshot = {
  monitorId?: string;
  drawnMonitorId?: string;
  drawsSpan: boolean;
  routingEpoch: string;
  itemId: string | null;
};

/** Item identity of the entry a Next snapshot captured at click time, in
 *  a (possibly much later) state: the captured drawn entry's own
 *  reported identity (activeWallpaperId, else its resolved/routed photo
 *  id under the CAPTURED drawsSpan flag) — current routing is never
 *  recomputed. */
function capturedDrawnItemId(state: PlaybackState, snap: NextSnapshot): string | null {
  // Parity with the claim snapshot (runNext): identity is the drawn
  // entry's activeWallpaperId normalized (''/non-string read as absent),
  // else the resolved photo id, else (span-routed, no resolved
  // wallpaper) the routed photo id. Each leg is read ONCE under its own
  // guard: a throwing activeWallpaperId read falls back to the PHOTO leg
  // (not the whole-check bail), and a throw from the resolved leg reports
  // the captured identity unchanged (no false clear of a pending Next).
  // A MISSING drawn entry reads null here — indistinguishable from
  // "present, no identity" — so the clearance effects check drawn-entry
  // presence conclusively themselves before comparing identities (a
  // drawn disconnect must release even when snap.itemId is null).
  try {
    const entry = findMonitorById(state.monitors, snap.drawnMonitorId);
    if (!entry) return null;
    const activeId = normalizeItemId(safeRead(() => entry.activeWallpaperId, undefined));
    if (activeId) return activeId;
    let resolved: ReturnType<typeof currentWallpaperForMonitor>;
    try {
      resolved = currentWallpaperForMonitor(entry, state.wallpapers, state.photoStatus);
    } catch {
      return snap.itemId;
    }
    const photoId = normalizeItemId(safeRead(() => resolved.photo?.id, undefined));
    if (photoId) return photoId;
    if (snap.drawsSpan && !safeRead(() => resolved.wallpaper, undefined)) {
      const routed = safeRead(() => routedSpanPhoto(entry, state.monitors, state.wallpapers, state.photoStatus), null);
      const routedId = normalizeItemId(safeRead(() => routed?.id, undefined));
      if (routedId) return routedId;
    }
    return null;
  } catch {
    return snap.itemId;
  }
}

/** Everything the bar shows, derived to primitives so unrelated store updates do not re-render it. */
function usePlaybackInfo() {
  return useAppStore(useShallow((s) => {
    try {
      const monitor = findMonitorById(s.monitors, safeRead(() => s.selectedMonitorId, undefined))
        ?? safeRead(() => (Array.isArray(s.monitors) ? s.monitors[0] : undefined), undefined);
      // Now-playing follows the DRAWN entry (span-routed when spanning), not
      // only this display's own assignment: a spanned secondary draws the
      // span source, and a routed photo may be keyed by its carrier.
      const drawn = drawnPlaybackFor(s, monitor?.monitorId);
      const drawnMonitor = drawn.monitor;
      const { wallpaper, photo } = drawn;
      const policy = monitor ? safeRead(() => {
        const map: unknown = s.policyStateByMonitor;
        const id: unknown = monitor.monitorId;
        return map && typeof map === 'object' && typeof id === 'string' && Object.hasOwn(map as Record<string, unknown>, id)
          ? (map as Record<string, string>)[id] : undefined;
      }, undefined) : undefined;
      // Structural guard (fallback-leg parity): a non-array
      // systemPowerReasons (string/null/foreign) reads as no power pause
      // here instead of throwing the whole selector into the fallback leg
      // (or counting a string's `.length` as reasons).
      const systemPowerPaused = safeRead(() => {
        const reasons: unknown = s.systemPowerReasons;
        return Array.isArray(reasons) && reasons.length > 0;
      }, false);
      const autoPaused = systemPowerPaused || (!!monitor && !!policy && policy !== 'playing');
      // Title/monitor-name string guards: a non-string stored title or
      // name must fall back to the label, never render as a React child.
      const wallpaperTitle = stringFieldOf(safeRead(() => wallpaper?.title, undefined));
      const photoTitle = wallpaperTitle ? undefined : stringFieldOf(safeRead(() => (photo ? photoAlbumTitle(photo, safeRead(() => s.photoStatus?.albumTitles, undefined)) : undefined), undefined));
      const infoTitle = safeRead(() => drawnMonitor?.activeSource.kind, undefined) === 'none' ? 'No wallpaper'
        : wallpaperTitle ?? photoTitle ?? 'No wallpaper selected';
      // Normalized identity (claim parity): ''/non-string active id reads
      // as absent so the photo id is the fallback, exactly as at claim.
      const drawnActiveWallpaperId = normalizeItemId(safeRead(() => drawnMonitor?.activeWallpaperId, undefined));
      const drawnPhotoId = normalizeItemId(safeRead(() => photo?.id, undefined));
      return {
        monitorId: monitor?.monitorId,
        drawnMonitorId: drawnMonitor?.monitorId,
        monitorName: stringFieldOf(safeRead(() => monitor?.name, undefined)),
        paused: monitor?.userPaused ?? false,
        autoPaused,
        kind: drawnMonitor?.activeSource.kind,
        activeWallpaperId: drawnActiveWallpaperId,
        // Item identity (not title/preview metadata): what "next" actually
        // changes. The drawn entry's activeWallpaperId is the identity the
        // backend reports — a library lookup miss must not fall through to a
        // photo id (or null) and misdetect the change. When no entry is
        // drawn from the span (independent/pinned), drawnMonitor IS this
        // display, so its own identity is used exactly as before.
        itemId: drawnActiveWallpaperId ?? drawnPhotoId,
        canRotate: drawnMonitor?.activeSource.kind === 'photo_api' || drawnMonitor?.activeSource.kind === 'playlist',
        playlistName: drawnMonitor?.activeSource.kind === 'playlist'
          ? stringFieldOf(safeRead(() => {
            const list: unknown = s.playlists;
            const targetId: unknown = (drawnMonitor.activeSource as { playlistId?: unknown }).playlistId;
            // Require a non-empty string target: an undefined/null/''/
            // non-string target must not match a playlist entry whose own
            // playlistId reads undefined and borrow its name.
            if (typeof targetId !== 'string' || !targetId) return undefined;
            return Array.isArray(list)
              ? list.find((p) => safeRead(() => (p as { playlistId?: unknown } | null)?.playlistId, undefined) === targetId)?.name
              : undefined;
          }, undefined))
          : undefined,
        title: infoTitle,
        preview: wallpaperPreviewSrc(wallpaper) ?? photoPreviewSrc(photo),
      };
    } catch {
      // Whole-selector guard: drawn resolution (span evidence, routed
      // photo), systemPowerReasons, policy, or the playlist lookup can
      // throw on a foreign/throwing store shape — a selector throw would
      // take the whole bar down. Fall back to the CARRIER (selected/first
      // monitor's own entry) info, every read individually guarded so the
      // fallback itself cannot throw.
      let monitor: PlaybackState['monitors'][number] | undefined;
      try {
        monitor = findMonitorById(s.monitors, safeRead(() => s.selectedMonitorId, undefined))
          ?? (Array.isArray(s.monitors) ? s.monitors[0] : undefined);
      } catch { monitor = undefined; }
      let wallpaper: ReturnType<typeof currentWallpaperForMonitor>['wallpaper'];
      let photo: ReturnType<typeof currentWallpaperForMonitor>['photo'] = null;
      try {
        const resolved = monitor ? currentWallpaperForMonitor(monitor, s.wallpapers, s.photoStatus) : null;
        wallpaper = resolved?.wallpaper;
        photo = resolved?.photo ?? null;
      } catch { wallpaper = undefined; photo = null; }
      let policy: string | undefined;
      try {
        policy = safeRead(() => {
          const map: unknown = s.policyStateByMonitor;
          const id: unknown = monitor?.monitorId;
          return map && typeof map === 'object' && typeof id === 'string' && Object.hasOwn(map as Record<string, unknown>, id)
            ? (map as Record<string, string>)[id] : undefined;
        }, undefined);
      } catch { policy = undefined; }
      let powerPaused = false;
      try { powerPaused = Array.isArray(s.systemPowerReasons) && s.systemPowerReasons.length > 0; } catch { powerPaused = false; }
      // Per-FIELD guards: kind / activeWallpaperId / playlistId each read
      // under their OWN safeRead, so one throwing getter degrades only
      // that field (a throwing activeWallpaperId must not lose a valid
      // kind, and vice versa) — never the whole fallback leg.
      const rawKind: unknown = safeRead(() => monitor?.activeSource?.kind, undefined);
      const kind: string | undefined = typeof rawKind === 'string' ? rawKind : undefined;
      const activeWallpaperId: string | null = normalizeItemId(safeRead(() => monitor?.activeWallpaperId, undefined));
      let playlistId: string | undefined;
      if (kind === 'playlist') {
        const rawPlaylistId: unknown = safeRead(() => (monitor?.activeSource as { playlistId?: unknown } | undefined)?.playlistId, undefined);
        playlistId = typeof rawPlaylistId === 'string' && rawPlaylistId ? rawPlaylistId : undefined;
      }
      let playlistName: string | undefined;
      try {
        // Per-entry guarded find + non-empty string target: an undefined
        // target must not match an entry with an undefined playlistId.
        if (kind === 'playlist' && playlistId && Array.isArray(s.playlists)) {
          const found = s.playlists.find((p) => safeRead(() => (p as { playlistId?: unknown } | null)?.playlistId, undefined) === playlistId);
          playlistName = stringFieldOf(safeRead(() => found?.name, undefined));
        }
      } catch { playlistName = undefined; }
      let title = 'No wallpaper selected';
      try {
        // String-type guards (parity with the main leg): a non-string
        // stored title/album name falls back to the generic label.
        title = kind === 'none' ? 'No wallpaper'
          : stringFieldOf(safeRead(() => wallpaper?.title, undefined))
            ?? (photo ? stringFieldOf(safeRead(() => photoAlbumTitle(photo, safeRead(() => s.photoStatus?.albumTitles, undefined)), undefined)) : undefined)
            ?? 'No wallpaper selected';
      } catch { title = 'No wallpaper selected'; }
      let preview: string | undefined;
      try { preview = wallpaperPreviewSrc(wallpaper) ?? photoPreviewSrc(photo); } catch { preview = undefined; }
      // Remaining field reads guarded INDIVIDUALLY: a throwing `name` /
      // `userPaused` / `photo.id` getter must degrade only that field,
      // never escape the fallback selector (its whole purpose).
      const fallbackMonitorId = safeRead(() => monitor?.monitorId, undefined);
      const fallbackMonitorName = stringFieldOf(safeRead(() => monitor?.name, undefined));
      const fallbackPaused = safeRead(() => monitor?.userPaused ?? false, false);
      const fallbackPhotoId = normalizeItemId(safeRead(() => photo?.id, undefined));
      return {
        monitorId: fallbackMonitorId,
        drawnMonitorId: fallbackMonitorId,
        monitorName: fallbackMonitorName,
        paused: fallbackPaused,
        autoPaused: powerPaused || (!!monitor && !!policy && policy !== 'playing'),
        kind,
        activeWallpaperId,
        itemId: activeWallpaperId ?? fallbackPhotoId,
        canRotate: kind === 'photo_api' || kind === 'playlist',
        playlistName,
        title,
        preview,
      };
    }
  }));
}

/** One refreshLive attempt that reports whether its snapshot actually
 *  LANDED for the TARGET monitor: refreshLive resolves even when its
 *  snapshot was dropped as superseded (seq moved), in which case the store
 *  is untouched. The check compares the target monitor's own tuple
 *  before/after (not any monitors/photoStatus ref change — a snapshot
 *  landing for OTHER displays proves nothing about this one). A target
 *  monitor that is GONE after the refresh is conclusive (a disconnect):
 *  callers treat landed+missing as suppress-the-toast. A rejection is
 *  inconclusive (false), never landed. */
const refreshLiveLanded = async (monitorId: string): Promise<boolean> => {
  // Whole-body guarded: any throw (foreign monitors shape, throwing
  // getter, missing refreshLive) is INCONCLUSIVE (false), never an
  // escape into the caller's verdict loops.
  try {
    const before = useAppStore.getState();
    const beforeMonitor = findMonitorById(before.monitors, monitorId);
    const beforeTuple = beforeMonitor ? safeJsonStringify(beforeMonitor) : null;
    try { await before.refreshLive(); } catch { return false; }
    const after = useAppStore.getState();
    // Post-await recheck guarded: a non-array monitors shape here is
    // inconclusive (false), NOT a conclusive disconnect (true).
    if (!Array.isArray(after.monitors)) return false;
    let afterMonitor: MonitorEntry | undefined;
    try { afterMonitor = findMonitorById(after.monitors, monitorId); } catch { return false; }
    if (!afterMonitor) return true; // disconnect: conclusive gone
    const afterTuple = safeJsonStringify(afterMonitor);
    // Unguardable entries (stringify threw): fall back to identity — a
    // replaced entry object counts as landed, the same object does not.
    if (beforeTuple === null || afterTuple === null) {
      return beforeMonitor !== afterMonitor;
    }
    return afterTuple !== beforeTuple;
  } catch { return false; }
};

const LoadErrorEntry: React.FC<{
  monitorId: string;
  failure: ReturnType<typeof useAppStore.getState>['wallpaperErrors'][string];
  title: string;
  monitorName?: string;
  retrying: boolean;
  actionsDisabled: boolean;
  onRetry: (monitorId: string, claimKey?: string) => void;
}> = ({ monitorId, failure, title, monitorName, retrying, actionsDisabled, onRetry }) => {
  const dismiss = useAppStore((s) => s.dismissWallpaperError);
  // Per-card gating by DRAWN monitor: a Next in flight for the entry this
  // card's display actually draws (itself, or the backend-evidence span
  // source) disables it; a carrier-keyed claim misses the drawn claim (and
  // vice versa an unrelated carrier claim must not block this retry).
  const drawnMonitorId = useAppStore((s) => {
    try { return drawnPlaybackFor(s, monitorId).monitor?.monitorId; } catch { return monitorId; }
  });
  const targetNextKey = nonEmptyStringKey(drawnMonitorId) ?? nonEmptyStringKey(monitorId);
  const targetNextPending = usePlaybackNextPending(targetNextKey);
  return <LoadErrorCard
    title={title}
    message={stringFieldOf(safeRead(() => failure.message, undefined)) ?? 'Wallpaper failed to load'}
    monitorName={monitorName}
    retrying={retrying}
    actionsDisabled={actionsDisabled || targetNextPending}
    onRetry={() => onRetry(monitorId, targetNextKey ?? undefined)} onDismiss={() => safeDismissWallpaperError(dismiss, monitorId)} />;
};

const LoadErrors: React.FC<{
  retryingIds: ReadonlySet<string>;
  actionsDisabled: boolean;
  onRetry: (monitorId: string, claimKey?: string) => void;
}> = ({ retryingIds, actionsDisabled, onRetry }) => {
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  // Shape guards: a foreign monitors list / wallpaperErrors map /
  // wallpapers list (or a null failure entry) must degrade to "no cards
  // for that slice", never throw the render.
  const monitorList = safeIsArray(monitors) ? (monitors as PlaybackState['monitors']) : [];
  const liveIds = new Set(safeRead(() => monitorList.map((m) => monitorIdOf(m)), []).filter((id): id is string => typeof id === 'string' && !!id));
  const errorEntries = safeWallpaperErrorEntries(wallpaperErrors);
  const wallpaperList = safeIsArray(wallpapers) ? (wallpapers as PlaybackState['wallpapers']) : [];
  const monitorCount = safeRead(() => monitorList.length, 0);
  return <>
    {errorEntries
      .filter(([monitorId, failure]) => liveIds.has(monitorId) && !!failure && typeof failure === 'object')
      .map(([monitorId, failure]) => {
        const failureWallpaperId = safeRead(() => (failure as { wallpaperId?: string }).wallpaperId, undefined);
        const matched = safeFindWallpaperById(wallpaperList, failureWallpaperId);
        return (
          <LoadErrorEntry key={monitorId} monitorId={monitorId} failure={failure}
            title={stringFieldOf(safeRead(() => matched?.title, undefined)) ?? 'Wallpaper'}
            monitorName={monitorCount > 1 ? stringFieldOf(safeRead(() => findMonitorById(monitorList, monitorId)?.name, undefined)) : undefined}
            retrying={retryingIds.has(monitorId)}
            actionsDisabled={actionsDisabled}
            onRetry={onRetry} />
        );
      })}
  </>;
};

export const PlaybackBar: React.FC = () => {
  const info = usePlaybackInfo();
  // Reactive settingsBusy subscription: an import starting/ending on
  // another surface re-renders the bar (disabled props below), instead of
  // the backup gate only ever re-reading at click time.
  const settingsBusyState = useSettingsBusy();
  const setPlaybackPaused = useAppStore((s) => s.setPlaybackPaused);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const [pending, setPending] = useState(false);
  // Unified busy across the footer and the load-error retries: a retry in flight
  // disables the footer (so a late retry cannot override a No-wallpaper removal
  // started meanwhile — removal bumps removalSeqRef, and retries check it), and
  // a footer action in flight disables the retries. Retries are per-monitor.
  const [retryingIds, setRetryingIds] = useState<ReadonlySet<string>>(new Set());
  const removalSeqRef = useRef(0);
  // wallpaper://changed receipts carrying a 'none' source, per monitor:
  // for a spanned secondary the monitors_list entry stays masked to the
  // span source (its own tuple reads identical after a landed removal),
  // but the changed EVENT payload carries the TARGET entry's source —
  // a 'none' receipt for that monitor during the removal attempt window
  // is the conclusive landing evidence instead of the masked tuple.
  const changedNoneSeqRef = useRef(0);
  const changedNoneSeqByMonitorRef = useRef(new Map<string, number>());
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    try {
      void listen<WallpaperChangedPayload>('wallpaper://changed', (event) => {
        // Per-field safe reads: payload/source/kind/monitorId are each
        // read once under its own guard, so a hostile payload (throwing
        // getter on any one field) degrades that field to "not a 'none'
        // receipt for a known monitor" instead of throwing out of the
        // event handler into the bridge.
        const payload = safeRead(() => event?.payload, undefined);
        const source = safeRead(() => payload?.source, undefined);
        const kind = safeRead(() => source?.kind, undefined);
        const monitorId = safeRead(() => payload?.monitorId, undefined);
        if (kind !== 'none' || typeof monitorId !== 'string') return;
        safeRead(() => { changedNoneSeqByMonitorRef.current.set(monitorId, ++changedNoneSeqRef.current); return true; }, false);
      }).then((fn) => {
        if (cancelled) {
          try { if (typeof fn === 'function') fn(); } catch { /* guarded unlisten */ }
        } else unlisten = fn;
      }).catch(() => { /* event bridge unavailable: tuple evidence still applies */ });
    } catch { /* event bridge unavailable: tuple evidence still applies */ }
    return () => {
      cancelled = true;
      // Guarded cleanup: a throwing/non-function unlisten must not
      // escape unmount cleanup.
      try { if (typeof unlisten === 'function') unlisten(); } catch { /* guarded unlisten */ }
    };
  }, []);
  const nextPendingRef = useRef(false);
  // Synchronous in-flight mirrors: React state (pending/retryingIds) lags a
  // same-tick second activation behind the render commit, so a duplicate
  // runOnce/retry started in that window must be refused by these refs —
  // claimed synchronously at entry, released in the flight's finally.
  const pendingSyncRef = useRef(false);
  const retryingSyncRef = useRef(new Set<string>());
  const applyMonitorSourceForRetry = useAppStore((s) => s.applyMonitorSource);
  const dismissWallpaperError = useAppStore((s) => s.dismissWallpaperError);
  // Shared per-monitor Next claim (SourceDetails registry): a Next fired
  // from the drawer/context menu disables this bar too, and vice versa.
  // Keyed by the DRAWN monitor (backend-evidence span source when
  // spanning), not the selected carrier: claims are taken on the drawn
  // source, so keying the carrier let a spanned secondary's pause/remove
  // fire past the drawn source's in-flight Next (and blocked on an
  // unrelated carrier claim). Declared before the guards below so every
  // one of them can gate on it.
  const sharedNextPending = usePlaybackNextPending(nonEmptyStringKey(info.drawnMonitorId) ?? nonEmptyStringKey(info.monitorId));
  // Click-time drawn resolution for the same gate: a routing/claim change
  // between the last render and the click must still gate pause/remove on
  // the DRAWN source's pending Next, resolved live via drawnPlaybackFor.
  // Resolution failure is fail-CLOSED (blocked): a throwing drawn lookup
  // must not wave pause/remove/next past a possibly-pending Next.
  const drawnNextPendingAtClick = (): boolean => {
    if (sharedNextPending) return true;
    if (!info.monitorId) return false;
    try {
      const drawnId = drawnPlaybackFor(useAppStore.getState(), info.monitorId).monitor?.monitorId;
      return isPlaybackNextPending(nonEmptyStringKey(drawnId) ?? nonEmptyStringKey(info.monitorId));
    } catch { return true; }
  };
  // Backup-restore gate: while a backup import replaces settings/monitors
  // wholesale, retry/pause/Next/remove must not fire (their writes would
  // race the restore and be overwritten, or verify against a snapshot the
  // restore is about to replace). Reactive subscription snapshot for the
  // disabled props (useSettingsBusy above re-renders on registry flips),
  // plus a live guarded read for the click-time gates (the registry can
  // flip between the last render and the click; a throwing read fails
  // OPEN here only in the sense of "not provably importing" — the
  // registry read itself is a plain module-state check).
  const backupImportingNow = ((): boolean => {
    try { return settingsBusyState.backupAction === 'import'; } catch { return false; }
  })();
  const backupImportingAtClick = (): boolean => {
    try { return isBackupImporting() === true; } catch { return false; }
  };
  const retryLoadError = (monitorId: string, capturedClaimKey?: string) => {
    // Local nextPending gate (mirrored in nextPendingRef): this bar's own
    // Next in flight disables retries just like `pending` does — the
    // shared-claim check below only covers a claim keyed by the drawn
    // entry, and a routing flip could re-key it mid-flight.
    if (backupImportingAtClick() || retryingSyncRef.current.has(monitorId) || retryingIds.has(monitorId) || pendingSyncRef.current || pending || nextPendingRef.current) return;
    const stateNow = useAppStore.getState();
    // Retry pending is keyed by the DRAWN monitor for this error's
    // display — not the carrier monitor id. Prefer the claim key the
    // error card captured for its rendered drawn entry (passed at click):
    // re-resolving the drawn entry NOW could resolve to a different
    // monitor after a routing flip and miss (or falsely hit) the pending
    // claim this card's disabled state was based on. Only a call without
    // a captured key resolves drawn here, at click time, guarded with a
    // carrier fallback when that resolution throws.
    let drawnMonitorIdForRetry = capturedClaimKey;
    if (!drawnMonitorIdForRetry) {
      try {
        drawnMonitorIdForRetry = nonEmptyStringKey(drawnPlaybackFor(stateNow, monitorId).monitor?.monitorId) ?? nonEmptyStringKey(monitorId) ?? undefined;
      } catch { drawnMonitorIdForRetry = nonEmptyStringKey(monitorId) ?? undefined; }
    }
    if (isPlaybackNextPending(drawnMonitorIdForRetry)) return;
    const failure = wallpaperErrorFor(stateNow, monitorId);
    const monitor = findMonitorById(stateNow.monitors, monitorId);
    if (!failure || !monitor) return; // missing monitor: no-op (its card is hidden)
    // Guarded activeSource read: a throwing getter / foreign source reads
    // as no source (no-op) instead of escaping the retry click.
    const source = safeRead(() => monitor.activeSource, undefined);
    if (!source) return;
    const removalSeq = removalSeqRef.current;
    // Synchronous claim BEFORE the async chain: a second activation in
    // the same tick (before the retryingIds state commit renders) sees
    // the ref and refuses instead of firing a duplicate apply.
    retryingSyncRef.current.add(monitorId);
    setRetryingIds((set) => new Set(set).add(monitorId));
    // Deferred invocation: a synchronous throw from the apply call must
    // route into the catch below (and the finally) instead of escaping
    // before either attaches and stranding the retrying mark.
    void Promise.resolve().then(() => applyMonitorSourceForRetry(monitorId, source))
      .then(() => {
        // Dismiss only the error instance captured at retry start, and only if no
        // removal superseded this retry meanwhile.
        if (removalSeqRef.current !== removalSeq) return;
        if (wallpaperErrorFor(useAppStore.getState(), monitorId) === failure) safeDismissWallpaperError(dismissWallpaperError, monitorId);
      })
      .catch(async (err) => {
        // The apply may have landed with only its follow-up refresh failing:
        // re-read live state in a conclusive loop (a dropped refresh resolves
        // without landing, so keep trying until a snapshot actually lands or
        // attempts run out), and if the captured error is gone (landed/
        // cleared) the retry worked — no false error over it (mirrors Tray).
        // A LANDED snapshot with the monitor gone is a disconnect: suppress.
        let landed = false;
        for (let attempt = 0; attempt < 3; attempt += 1) {
          landed = await refreshLiveLanded(monitorId);
          if (removalSeqRef.current !== removalSeq) return;
          const now = useAppStore.getState();
          if (wallpaperErrorFor(now, monitorId) === undefined) return;
          if (landed && !safeSomeMonitor(now.monitors, (m) => monitorIdOf(m) === monitorId)) return;
          if (landed) break;
        }
        void landed;
        toast.error(err, 'Could not set wallpaper');
      })
      .finally(() => {
        retryingSyncRef.current.delete(monitorId);
        setRetryingIds((set) => { const next = new Set(set); next.delete(monitorId); return next; });
      });
  };
  const runOnce = (action: () => Promise<unknown>): Promise<unknown> | undefined => {
    // Backup-import gate (pause/remove route through here): refuse before
    // the synchronous claim so no pending state is stranded by the refusal.
    if (backupImportingAtClick() || pendingSyncRef.current || pending || nextPendingRef.current || drawnNextPendingAtClick() || retryingSyncRef.current.size > 0 || retryingIds.size > 0) return undefined;
    // Synchronous claim: `pending` state lags a same-tick duplicate
    // activation; the ref refuses it before any render lands.
    pendingSyncRef.current = true;
    setPending(true);
    // Deferred invocation: a synchronous throw from action() must still
    // reach the finally (Promise.resolve(action()) evaluated action()
    // first, escaping before any finally could clear pending).
    // RETURN the chain (instead of voiding it): callers route the action's
    // promise through this chain into their toast handlers, so a
    // synchronous throw from the action body (invoked inside `.then`)
    // surfaces as a rejection those handlers toast on — voiding it left
    // the throw an unhandled rejection with no toast at all.
    return Promise.resolve().then(action).finally(() => { pendingSyncRef.current = false; setPending(false); });
  };
  // "Next" stays pending until the display's item actually changes (the store's
  // wallpaper://changed handling updates the item identity), not merely until
  // the enqueue call resolves — a fast ack would re-enable it before the next
  // item is on screen and invites double-advances. Title/preview are metadata:
  // a refresh that only touches them must not clear the pending state.
  const [nextPending, setNextPending] = useState(false);
  nextPendingRef.current = nextPending;
  const nextClaimRef = useRef<{ monitorId: string; token: number } | null>(null);
  const releaseNextClaim = () => {
    const claim = nextClaimRef.current;
    if (!claim) return;
    nextClaimRef.current = null;
    endPlaybackNext(claim.monitorId, claim.token);
  };
  const nextSnapshotRef = useRef<NextSnapshot | null>(null);
  const nextAttemptRef = useRef(0);
  useEffect(() => {
    const snap = nextSnapshotRef.current;
    if (!nextPending || !snap) return;
    // Clear only when the CAPTURED (click-time) drawn entry's item identity
    // changed: current routing/info is never recomputed for clearance, so a
    // routing flip or a display switch cannot clear (or strand) this flight.
    // Drawn disconnect counts too: a conclusively missing drawn entry in an
    // array monitors snapshot releases even when the captured itemId is
    // null (capturedDrawnItemId's null-for-missing would equal it and
    // strand the claim — the subscription clearance below is the primary
    // path, this is the render-side twin).
    const stateNow = safeRead(() => useAppStore.getState(), null);
    if (!stateNow) return;
    const monitorsNow = safeRead(() => (stateNow as { monitors?: unknown }).monitors, undefined);
    // Conclusive-array parity with the subscription clearance below:
    // a non-array monitors snapshot is INCONCLUSIVE (keep the pending
    // Next) — capturedDrawnItemId reads null there, which would
    // falsely clear a captured non-null itemId.
    const conclusiveMonitors = safeIsArray(monitorsNow);
    const drawnGone = !!snap.drawnMonitorId && conclusiveMonitors && !findMonitorById(monitorsNow, snap.drawnMonitorId);
    if (drawnGone || (conclusiveMonitors && capturedDrawnItemId(stateNow, snap) !== snap.itemId)) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
      // Invalidate the still-in-flight attempt's catch (failsafe parity):
      // a late rejection must not toast over this clearance.
      nextAttemptRef.current += 1;
    }
  }, [info, nextPending]);
  // Clearance for the SNAPSHOT monitor regardless of which display is
  // currently shown: switching displays after Next must not strand the
  // original claim/local pending until the failsafe (which also left the
  // newly displayed monitor's controls disabled via the shared claim).
  useEffect(() => useAppStore.subscribe((state) => {
    const snap = nextSnapshotRef.current;
    if (!nextPendingRef.current || !snap?.monitorId) return;
    // Guarded find: a non-array monitors shape is INCONCLUSIVE here (keep
    // the pending Next for the item-change effect / failsafe), never a
    // conclusive disconnect clear.
    const monitorsNow = safeRead(() => state.monitors, undefined);
    if (!safeIsArray(monitorsNow)) return;
    const m = findMonitorById(monitorsNow, snap.monitorId);
    // Missing monitor in a landed subscription snapshot is CONCLUSIVE
    // (a disconnect — mirroring the catch path's landed+missing handling):
    // clear the pending Next now instead of stranding the footer disabled
    // until the 8s failsafe.
    if (!m) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
      nextAttemptRef.current += 1;
      return;
    }
    // Drawn-entry disconnect: the DRAWN monitor (span source when routed)
    // is gone from a conclusive array snapshot while its carrier remains.
    // capturedDrawnItemId reads null for a missing drawn entry, which
    // EQUALS a null captured itemId — the identity comparison below would
    // strand the claim until the failsafe. A conclusively missing drawn
    // entry releases regardless of the captured itemId.
    if (snap.drawnMonitorId && !findMonitorById(monitorsNow, snap.drawnMonitorId)) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
      // Drawn-disconnect release invalidates the attempt token (failsafe
      // parity): the still-in-flight playbackNext catch must go stale
      // instead of toasting/looping over this disconnect clearance.
      nextAttemptRef.current += 1;
      return;
    }
    // Captured-routing identity: resolve the item of the entry captured at
    // click time (span-routed then, keyed by its carrier) — do NOT recompute
    // drawn routing from current state, which could switch entries mid-flight
    // and falsely clear (or strand) this clearance.
    if (capturedDrawnItemId(state, snap) !== snap.itemId) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
      nextAttemptRef.current += 1;
    }
  }), []);
  const runNext = () => {
    if (backupImportingAtClick() || !info.monitorId || pendingSyncRef.current || pending || nextPending || drawnNextPendingAtClick() || retryingSyncRef.current.size > 0 || retryingIds.size > 0) return;
    const clickedMonitorId = info.monitorId;
    let snap: NextSnapshot | null = null;
    let claimed = false;
    try {
      // Snapshot identity + routing at CLAIM time (not the render-time info,
      // and never recomputed mid-flight): the drawn entry this display routes
      // to right now, its span-routing flag, and a routing epoch for it.
      // The shared Next claim is keyed by the DRAWN source monitor (the
      // span source when spanning), not the clicked carrier: a Next from
      // another surface for the drawn source must disable this bar too
      // (and vice versa), and keying the clicked carrier let both fire.
      const stateAtClaim = useAppStore.getState();
      const drawnAtClaim = drawnPlaybackFor(stateAtClaim, clickedMonitorId);
      // Per-field guarded claim-time snapshot: each drawn-entry field is
      // read ONCE (a throwing/changing getter on monitorId/activeSource/
      // activeWallpaperId/photo.id degrades that field alone instead of
      // throwing the claim into the catch with a wrong toast).
      const drawnMonitorAtClaim = safeRead(() => drawnAtClaim.monitor, undefined);
      const drawnMonitorIdRaw: unknown = safeRead(() => drawnMonitorAtClaim?.monitorId, undefined);
      // Snapshot drawn id falls back to the CLAIM monitor id (the clicked
      // monitor, when the drawn read failed/reads unusable): the claim below
      // keys off that same fallback, so the snapshot's drawn entry must too —
      // an undefined snapshot id would never resolve at clearance time.
      const drawnMonitorIdAtClaim = typeof drawnMonitorIdRaw === 'string' && drawnMonitorIdRaw ? drawnMonitorIdRaw : clickedMonitorId;
      const drawnActiveSourceAtClaim: unknown = safeRead(() => drawnMonitorAtClaim?.activeSource, null);
      const drawnActiveWallpaperIdRaw: unknown = safeRead(() => drawnMonitorAtClaim?.activeWallpaperId, undefined);
      const drawnPhotoIdRaw: unknown = safeRead(() => safeRead(() => drawnAtClaim.photo, null)?.id, undefined);
      const claimMonitorId = drawnMonitorIdAtClaim ?? clickedMonitorId;
      const claimToken = tryBeginPlaybackNext(claimMonitorId);
      if (claimToken === null) return;
      claimed = true;
      nextClaimRef.current = { monitorId: claimMonitorId, token: claimToken };
      const attempt = ++nextAttemptRef.current;
      // Failsafe scheduled BEFORE snapshot construction and invoke: if the
      // next item is identical (same title/preview/id), change detection
      // can never fire — don't strand the button disabled forever. A
      // synchronous throw below is caught and releases the claim instead.
      window.setTimeout(() => {
        if (snap && nextSnapshotRef.current === snap) {
          nextSnapshotRef.current = null; setNextPending(false); releaseNextClaim();
          // Invalidate the still-in-flight attempt's catch (token check below).
          nextAttemptRef.current += 1;
        }
      }, 8000);
      snap = {
        monitorId: clickedMonitorId,
        drawnMonitorId: drawnMonitorIdAtClaim,
        drawsSpan: safeRead(() => drawnAtClaim.drawsSpan === true, false),
        routingEpoch: `${drawnMonitorIdAtClaim ?? ''}:${safeJsonStringify(drawnActiveSourceAtClaim) ?? ''}`,
        // Normalized exactly like capturedDrawnItemId's reads: ''/non-string
        // active id is absent (photo fallback), never an '' identity the
        // clearance could never reproduce.
        itemId: normalizeItemId(drawnActiveWallpaperIdRaw) ?? normalizeItemId(drawnPhotoIdRaw),
      };
      const flightSnap = snap;
      nextSnapshotRef.current = snap;
      setNextPending(true);
      playbackNext(clickedMonitorId)
      .catch(async (err) => {
        // Attempt-token check: the failsafe (below) or a newer Next attempt
        // superseding this one during the awaits makes this catch stale —
        // it must neither toast over the newer attempt nor clear its state.
        if (attempt !== nextAttemptRef.current) return;
        const clearIfSnap = () => {
          if (nextSnapshotRef.current === flightSnap) { nextSnapshotRef.current = null; setNextPending(false); releaseNextClaim(); }
        };
        // Photo rotation awaits a status refresh after the rotate itself,
        // and non-photo advances can land before the enqueue reports
        // failure: either way a failed follow-up does not mean the advance
        // didn't land. Loop refreshLive until CONCLUSIVE: a dropped
        // refresh resolves without landing (stale identity would false-
        // toast), so retry while no snapshot has landed; a landed snapshot
        // whose identity moved means the next worked (warn only), a landed
        // snapshot with the same identity is a real failure, and a landed
        // snapshot missing the monitor is a disconnect (suppress the toast).
        // Attempts exhausted without landing falls through to the error.
        for (let refreshAttempt = 0; refreshAttempt < 3; refreshAttempt += 1) {
          const landed = await refreshLiveLanded(flightSnap.monitorId!);
          if (attempt !== nextAttemptRef.current) return;
          const fresh = useAppStore.getState();
          const freshMonitor = findMonitorById(fresh.monitors, flightSnap.monitorId);
          if (!freshMonitor) {
            if (landed) { clearIfSnap(); return; }
            continue;
          }
          // Captured-routing identity only (see the subscription clearance):
          // recomputing drawn routing here could switch entries mid-flight.
          if (capturedDrawnItemId(fresh, flightSnap) !== flightSnap.itemId) {
            console.warn('Advanced but the next-item report failed', err);
            clearIfSnap();
            return;
          }
          if (landed) break;
        }
        toast.error(err, 'Could not go to the next one');
        clearIfSnap();
      });
    } catch (err) {
      // Synchronous throw from snapshot construction or the invoke itself
      // (before any promise exists to attach to): release this attempt's
      // claim/pending instead of stranding the button until… forever —
      // the failsafe above only fires for a snapshot that was assigned.
      if (snap && nextSnapshotRef.current === snap) nextSnapshotRef.current = null;
      setNextPending(false);
      if (claimed) releaseNextClaim();
      toast.error(err, 'Could not go to the next one');
    }
  };
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const none = info.kind === 'none';
  const state = !info.monitorId ? 'No display' : none ? 'System wallpaper' : info.paused ? 'Paused' : info.autoPaused ? 'Auto-paused' : 'Playing';
  const removeWallpaper = () => {
    if (backupImportingAtClick() || !info.monitorId || pendingSyncRef.current || pending || nextPending || drawnNextPendingAtClick() || retryingSyncRef.current.size > 0 || retryingIds.size > 0) return;
    removalSeqRef.current += 1;
    const monitorId = info.monitorId;
    // Removal verification baseline, captured at click time: the TARGET
    // entry's own tuple (its raw monitors_list entry in the store, NOT the
    // drawn/span entry), and whether this display was a spanned secondary
    // (drawing the evidence-derived span source) at click time. For a
    // spanned secondary the backend records 'none' on the TARGET entry
    // while the REPORTED (drawn/masked) activeSource keeps showing the
    // span source — verifying on the reported kind alone would falsely
    // claim "did not change". Their own-entry tuple landing (via
    // refreshLiveLanded, which compares the target entry's tuple) is the
    // verification evidence for that case instead.
    const stateAtRemoval = useAppStore.getState();
    // Guarded preamble: a foreign/throwing monitors list or a throwing
    // drawn resolution must not escape the click before runOnce attaches
    // (stranding removal with no toast) — fall back to no own-entry tuple
    // and "not a spanned secondary", and let the removal proceed under
    // the kind/refresh verification in the handlers below.
    let ownEntryAtRemoval: PlaybackState['monitors'][number] | undefined;
    try {
      ownEntryAtRemoval = findMonitorById(stateAtRemoval.monitors, monitorId);
    } catch { ownEntryAtRemoval = undefined; }
    const ownTupleAtRemoval = ownEntryAtRemoval ? safeJsonStringify(ownEntryAtRemoval) : null;
    let spannedSecondaryAtRemoval = false;
    try {
      const drawnAtRemoval = drawnPlaybackFor(stateAtRemoval, monitorId);
      spannedSecondaryAtRemoval = !!drawnAtRemoval.monitor && drawnAtRemoval.monitor.monitorId !== monitorId;
    } catch { spannedSecondaryAtRemoval = false; }
    // Fresh span-evidence recheck at settle: routing can flip between the
    // click-time capture above and the verdict (span toggled, source
    // changed, pin landed), so the verdicts below re-evaluate
    // drawnPlaybackFor against CURRENT state and count tuple/changed
    // evidence when EITHER window was spanned-secondary — a removal that
    // landed while spanned (either window) is proven by that evidence,
    // and a flip after landing cannot manufacture a false failure.
    const spannedSecondaryForVerdict = (): boolean => {
      if (spannedSecondaryAtRemoval) return true;
      try {
        const drawnNow = drawnPlaybackFor(useAppStore.getState(), monitorId);
        const drawnId: unknown = safeRead(() => drawnNow.monitor?.monitorId, undefined);
        return typeof drawnId === 'string' && !!drawnId && drawnId !== monitorId;
      } catch { return false; }
    };
    const ownTupleChangedFromRemoval = (entry: typeof ownEntryAtRemoval): boolean => {
      if (!entry) return false;
      const tuple = safeJsonStringify(entry);
      // Unguardable entries: identity fallback (a replaced entry object
      // counts as changed; the same object does not).
      if (ownTupleAtRemoval === null || tuple === null) return entry !== ownEntryAtRemoval;
      return tuple !== ownTupleAtRemoval;
    };
    // Changed-event receipt baseline for this attempt window (see the
    // listener above): a 'none' receipt for this monitor arriving after
    // this seq proves the spanned-secondary removal landed even though
    // the masked own-entry tuple reads identical.
    const changedNoneSeqAtRemoval = changedNoneSeqByMonitorRef.current.get(monitorId) ?? 0;
    const changedNoneDuringRemoval = (): boolean =>
      (changedNoneSeqByMonitorRef.current.get(monitorId) ?? 0) > changedNoneSeqAtRemoval;
    // Guarded settle reads: a null/foreign activeSource on the fresh entry
    // reads as a non-'none' kind (never a throw out of the verdict loops).
    const kindOfEntry = (entry: typeof ownEntryAtRemoval): string | undefined => activeSourceKindOf(entry);
    // Route through runOnce's chain INSIDE its action promise: a
    // synchronous throw from applyMonitorSource (invoked inside `.then`)
    // rejects that inner chain and lands in the error handler below
    // (toast) instead of escaping as an unhandled rejection with the
    // marks already bumped. Chaining the verdict handlers INSIDE the
    // action (not `.then` after runOnce) also keeps `pending` set — it
    // is cleared by runOnce's finally — until the verification loops
    // below have settled, instead of re-enabling the footer mid-verdict.
    void runOnce(() => Promise.resolve().then(() => applyMonitorSource(monitorId, { kind: 'none' })).then(
      async () => {
        // Only claim the system wallpaper once this display has actually
        // landed on 'none': re-read live state (like the catch below) and
        // verify the tuple before the success toast. The check must use a
        // FRESH fetch result, not stale local state: refreshLive may reject
        // or drop its snapshot (superseded seq), leaving the store showing
        // the pre-removal source — retry once for a fresh read, and if the
        // refresh stays inconclusive suppress the "did not change" toast
        // (the apply itself resolved) instead of falsely claiming failure.
        // refreshOk means a snapshot actually LANDED (refs changed): a
        // resolved-but-dropped refresh proves nothing about the source, so
        // it must not license the "did not change" toast. Loop until the
        // source lands on 'none', a landed snapshot is conclusive, the
        // monitor disconnects (suppress — there is no display to contradict),
        // or attempts run out inconclusively (suppress: the apply resolved).
        let refreshOk = false;
        let freshMonitor = findMonitorById(useAppStore.getState().monitors, monitorId);
        for (let attempt = 0; attempt < 3 && kindOfEntry(freshMonitor) !== 'none'; attempt += 1) {
          if (!freshMonitor) break;
          refreshOk = await refreshLiveLanded(monitorId);
          freshMonitor = findMonitorById(useAppStore.getState().monitors, monitorId);
          if (refreshOk) break;
        }
        // Verify via the TARGET entry's own activeSource (the raw
        // monitors_list entry for the selected monitor, looked up by id
        // above — not the drawn/span entry). For a spanned secondary the
        // reported (drawn) kind stays the span source's even though the
        // backend recorded 'none' on the target entry, so a landed
        // own-entry tuple change (refreshOk from refreshLiveLanded against
        // the own-entry tuple, or a tuple change since click time) is the
        // conclusive landing evidence there instead of the kind check.
        if (kindOfEntry(freshMonitor) === 'none'
          || (spannedSecondaryForVerdict() && freshMonitor && (refreshOk || ownTupleChangedFromRemoval(freshMonitor) || changedNoneDuringRemoval()))) {
          toast.success(`${info.monitorName ?? 'This display'} now shows the system wallpaper`);
        } else if (freshMonitor && refreshOk) {
          toast.error(new Error(`${info.monitorName ?? 'This display'} did not change`), 'Could not remove the wallpaper');
        }
      },
      async (err) => {
        // The removal may have landed with only its follow-up refresh
        // failing: re-read live state in the same conclusive loop as the
        // success path — until a snapshot lands (then 'none' = worked, a
        // missing monitor = disconnect suppress, still-present source =
        // real failure) or attempts run out on dropped refreshes.
        for (let attempt = 0; attempt < 3; attempt += 1) {
          const landed = await refreshLiveLanded(monitorId);
          const freshMonitor = findMonitorById(useAppStore.getState().monitors, monitorId);
          if (kindOfEntry(freshMonitor) === 'none') return;
          // Spanned secondary: the drawn/reported kind stays the span
          // source's while the backend records 'none' on the target entry —
          // a landed own-entry tuple change proves the removal landed.
          if (spannedSecondaryForVerdict() && (ownTupleChangedFromRemoval(freshMonitor) || changedNoneDuringRemoval())) return;
          if (landed && !freshMonitor) return;
          if (landed) break;
        }
        toast.error(err, 'Could not remove the wallpaper');
      },
    ));
  };
  const nextLabel = info.kind === 'playlist' ? 'Next in playlist' : 'Next photo';
  // Disabling the footer while pending drops the focused action's focus to
  // <body>: remember which action held it (focus or click) and restore it
  // on re-enable, but only when focus was actually lost to <body>.
  const footerRef = useRef<HTMLElement>(null);
  const hadFocusActionRef = useRef<string | null>(null);
  const programmaticRefocusRef = useRef(false);
  const prevBusyRef = useRef(false);
  // Focus leaving the footer for a real outside control ends the remembered
  // action immediately, instead of leaving it stale until the next busy
  // settle could steal focus back. A WKWebView outside click on a
  // non-focusable element fires no focusin elsewhere — focus just drops
  // to <body> (focusout with no relatedTarget) — so clear on that too,
  // except for our own programmatic disable-blur, which the busy state
  // (and the away-press record below) distinguish from a user click-away.
  const pointerAwayRef = useRef(false);
  const busyRef = useRef(false);
  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (target instanceof Node && footerRef.current && footerRef.current.contains(target)) {
        pointerAwayRef.current = false;
        return;
      }
      if (target instanceof Node && footerRef.current && !footerRef.current.contains(target)) {
        hadFocusActionRef.current = null;
      }
    };
    const onPointerDown = (event: Event) => {
      const target = event.target;
      pointerAwayRef.current = !!(target instanceof Node && footerRef.current && !footerRef.current.contains(target));
    };
    // No pointerup clear: an away-press is consumed at the busy settle below
    // (if the user clicked away during the flight, the settle must not steal
    // focus back). Clearing on pointerup would lose exactly that record when
    // focus was already on <body> (no focusout to consume it against).
    const onFocusOut = (event: FocusEvent) => {
      const target = event.target;
      if (!(target instanceof Node) || !footerRef.current?.contains(target)) return;
      const next = event.relatedTarget as Node | null;
      if (next) {
        if (!footerRef.current.contains(next)) hadFocusActionRef.current = null;
      } else if (pointerAwayRef.current || !busyRef.current) {
        // Lost to <body>: a user click-away (away press, or idle — our own
        // disable-blur only happens while busy) ends the remembered action.
        hadFocusActionRef.current = null;
      }
    };
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('focusout', onFocusOut);
    document.addEventListener('pointerdown', onPointerDown, true);
    return () => {
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('focusout', onFocusOut);
      document.removeEventListener('pointerdown', onPointerDown, true);
    };
  }, []);
  // Busy covers EVERY cause that disables the footer (pending/next/
  // retry flights, a backup import, the 'none' source, no display):
  // the settle-focus effect below keys its recovery cycle off this
  // flag, so a disable-drop from backup/none/no-monitor must read as
  // busy or its settle never hands focus back.
  const busy = pending || nextPending || sharedNextPending || retryingIds.size > 0 || backupImportingNow || none || !info.monitorId;
  busyRef.current = busy;
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = busy;
    // A new busy cycle starts here: an away-press recorded before it (or
    // never consumed by a previous cycle) must not block this cycle's
    // recovery. Away-presses during the flight register after this point.
    if (!wasBusy && busy) pointerAwayRef.current = false;
    const action = hadFocusActionRef.current;
    if (!action) {
      // Consume a stale away-press on settle so it cannot poison a later
      // cycle whose action never had focus recorded.
      if (wasBusy && !busy) pointerAwayRef.current = false;
      return;
    }
    const activeEl = document.activeElement;
    if (activeEl !== document.body) {
      // Focus is on a real control (the action itself, or wherever the user
      // deliberately put it): never steal it back.
      hadFocusActionRef.current = null;
      pointerAwayRef.current = false;
      return;
    }
    if (!wasBusy || busy) return;
    hadFocusActionRef.current = null;
    // Consume an away-press registered during the flight: the user clicked
    // away (possibly on a non-focusable element, which only drops focus to
    // <body>), so the settle must not steal focus back to the footer.
    if (pointerAwayRef.current) { pointerAwayRef.current = false; return; }
    const target = footerRef.current?.querySelector<HTMLElement>(`[data-playback-action="${action}"]:not(:disabled)`);
    if (!target) {
      // All actions disabled (e.g. no monitors): land on the now-playing
      // heading (tabIndex -1) rather than stranding focus on <body>.
      footerRef.current?.querySelector<HTMLElement>('.now-playing-title')?.focus();
    }
    if (target) {
      // Tag this restore so its own focus event does not re-set the stale action.
      programmaticRefocusRef.current = true;
      target.focus();
      programmaticRefocusRef.current = false;
    }
  }, [busy, info.monitorId]);
  const captureAction = (event: React.SyntheticEvent) => {
    if (programmaticRefocusRef.current) return;
    const action = (event.target as HTMLElement).closest?.<HTMLElement>('[data-playback-action]')?.dataset.playbackAction;
    if (action) hadFocusActionRef.current = action;
  };
  return (
    <>
      <LoadErrors retryingIds={retryingIds} actionsDisabled={pending || nextPending || backupImportingNow} onRetry={retryLoadError} />
      <footer ref={footerRef} className="playback-bar" onFocusCapture={captureAction} onClickCapture={captureAction}>
        <div className="now-playing-image"><Thumb src={info.preview} alt={info.title} height={36} /></div>
        <div className="now-playing-copy">
          <div className="now-playing-title" tabIndex={-1}>{info.title}</div>
          <div className="now-playing-meta">
            {state}{info.monitorName ? ` on ${info.monitorName}` : ''}{info.playlistName ? ` · Playlist: ${info.playlistName}` : ''}
          </div>
        </div>
        {!info.canRotate && <span className="playback-hint" id="next-photo-hint">Next is for photos and playlists.</span>}
        <button type="button" className="button playback-control" data-playback-action="remove" disabled={backupImportingNow || !info.monitorId || none || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-busy={busy}
          title="Stop TruongPaper on this display and show the system wallpaper"
          onClick={removeWallpaper}>
          <MonitorOff size={14} />No wallpaper
        </button>
        <button type="button" className="button playback-control" data-playback-action="pause" disabled={backupImportingNow || !info.monitorId || none || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-busy={busy}
          title={info.paused ? 'Resume playback on this display' : 'Pause playback on this display'}
          onClick={() => { if (info.monitorId) void runOnce(() => setPlaybackPaused(!info.paused, info.monitorId))?.catch((err) => toast.error(err, 'Could not change playback')); }}>
          {info.paused ? <Play size={14} /> : <Pause size={14} />}{info.paused ? 'Resume' : 'Pause'}
        </button>
        <button type="button" className="button playback-control" data-playback-action="next" disabled={backupImportingNow || !info.canRotate || !info.monitorId || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-describedby={info.canRotate ? undefined : 'next-photo-hint'}
          aria-busy={pending || nextPending || sharedNextPending || retryingIds.size > 0}
          onClick={runNext}>
          {nextLabel}<SkipForward size={14} />
        </button>
      </footer>
    </>
  );
};
