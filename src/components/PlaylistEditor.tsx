// The playlist form, shared by the Playlists page and the details drawer.
import React, { useEffect, useMemo, useRef, useState } from 'react';

type PlaylistItem = Playlist['items'][number];
import { Check } from 'lucide-react';
import { ROTATION_INTERVALS, TRANSITION_LABEL, WALLPAPER_TYPE_LABEL, capTrimmedLength, plural, rustTrim, wallpaperPreviewSrc } from '../lib/format';
import { useAppStore } from '../store/useAppStore';
import type { Playlist, TransitionType, WallpaperItem } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { SegmentedControl, Thumb } from './ui';

/** The backend rejects playlist names past 128 characters. */
export const MAX_PLAYLIST_NAME_LENGTH = 128;

/** The backend caps a playlist at 1000 items. */
export const MAX_PLAYLIST_ITEMS = 1000;

/** "Same as photos" uses the Photography transition. */
type TransitionChoice = 'photos' | TransitionType;
export const TRANSITION_LENGTHS: ReadonlyArray<readonly [number, string]> = [
  [0.5, '0.5 s'], [1, '1 s'], [1.5, '1.5 s'], [2, '2 s'], [3, '3 s'],
];

/** Canonical wallpaper-type key (Rust-trim + case-fold): eligibility
 *  checks must use this, not the raw stored spelling — a padded/cased
 *  ' Photo ' type is still a photo and must not pose as a workshop pick. */
const canonicalWallpaperType = (type: unknown): string =>
  typeof type === 'string' ? rustTrim(type).toLowerCase() : '';

/** Canonical display label for a (possibly padded/cased/unknown) stored
 *  wallpaper type: Rust-trim + case-fold, then the known label for its
 *  canonical key (own-property only, so 'constructor' cannot resolve
 *  through Object.prototype), else the raw type string itself. */
const canonicalWallpaperTypeLabel = (type: unknown): string => {
  const key = typeof type === 'string' ? rustTrim(type).toLowerCase() : '';
  if (key && Object.hasOwn(WALLPAPER_TYPE_LABEL, key)) return WALLPAPER_TYPE_LABEL[key as keyof typeof WALLPAPER_TYPE_LABEL];
  return typeof type === 'string' && type ? type : key;
};

/** Draft/stash item-list sanitize (round-48, plain-snapshot round-49):
 *  a non-array list reads as empty and null/non-object entries are
 *  dropped — a foreign-seeded draft (`items: null`, `[null, …]`) must
 *  seed/render as its valid picks instead of throwing on
 *  `.filter`/`.kind` reads. Each surviving entry is snapshotted to a
 *  PLAIN copy (kind/wallpaperId read ONCE here): an entry whose
 *  `kind`/`wallpaperId` getter throws, or a workshop pick whose
 *  wallpaperId is not a string, is dropped instead of throwing (or
 *  poisoning JSON signatures with a circular/hostile extra field)
 *  every later derivation. Seq-form entries (`['workshop', id]` /
 *  `['photo_api_draw']`) snapshot to their map-form plain copy. */
const sanitizePlaylistItemsList = (raw: unknown): PlaylistItem[] => {
  const out: PlaylistItem[] = [];
  try {
    if (!Array.isArray(raw)) return [];
    // Per-index loop (round-53): an entry read that throws (a throwing
    // index getter — for-of would escape the per-entry try and discard
    // every accumulated pick to []) drops only that index, keeping
    // the accumulated prefix (and the remaining entries).
    let rawLength = 0;
    try { rawLength = raw.length; } catch { return out; }
    if (typeof rawLength !== 'number' || !Number.isFinite(rawLength) || rawLength <= 0) return out;
    for (let rawIndex = 0; rawIndex < Math.floor(rawLength); rawIndex += 1) {
      let item: unknown;
      try { item = raw[rawIndex]; } catch { continue; }
      try {
        if (!item || typeof item !== 'object') continue;
        if (Array.isArray(item)) {
          // Seq-form snapshot: read the two slots once, guarded.
          let seqKind: unknown;
          let seqId: unknown;
          try { seqKind = item[0]; } catch { continue; }
          if (seqKind === 'photo_api_draw' && item.length === 1) { out.push({ kind: 'photo_api_draw' }); continue; }
          if (seqKind === 'workshop' && item.length === 2) {
            try { seqId = item[1]; } catch { continue; }
            // Blank/whitespace-only workshop ids are unusable picks
            // (round-50): dropped, never seeded into the draft/stash.
            if (typeof seqId === 'string' && rustTrim(seqId) !== '') out.push({ kind: 'workshop', wallpaperId: seqId });
          }
          continue;
        }
        // Probe BOTH reads the derivations perform, ONCE each: a
        // throwing kind/wallpaperId getter drops the entry here.
        let kind: unknown;
        try { kind = (item as { kind?: unknown }).kind; } catch { continue; }
        if (kind === 'photo_api_draw') { out.push({ kind: 'photo_api_draw' }); continue; }
        let wallpaperId: unknown;
        try { wallpaperId = (item as { wallpaperId?: unknown }).wallpaperId; } catch { continue; }
        if (kind === 'workshop') {
          // Serializable plain copy only for a usable string-id workshop
          // pick (round-50): a blank/whitespace-only id drops the pick
          // instead of seeding an unusable tile/draft item.
          if (typeof wallpaperId === 'string' && rustTrim(wallpaperId) !== '') out.push({ kind: 'workshop', wallpaperId });
          continue;
        }
        // Unknown kind: keep a plain serializable copy (string kind,
        // string wallpaperId only) so length/signature derivations
        // stay total without a hostile/circular field surviving.
        if (typeof kind === 'string') {
          out.push((typeof wallpaperId === 'string'
            ? { kind, wallpaperId }
            : { kind }) as unknown as PlaylistItem);
        }
      } catch { /* drop the unreadable entry */ }
    }
    return out;
  } catch { return out; }
};

/** Normalizes a (possibly foreign) mode stash for render/use: non-array
 *  workshop/photos lists read as empty, null entries drop, and a
 *  non-boolean photosExplicit reads as undefined. */
const normalizePlaylistStashFor = (raw: unknown, playlistId: string): PlaylistModeStash => {
  try {
    if (!raw || typeof raw !== 'object') return { playlistId, workshop: [], photos: [] };
    const rec = raw as { workshop?: unknown; photos?: unknown; photosExplicit?: unknown };
    let workshopRaw: unknown; let photosRaw: unknown; let explicitRaw: unknown;
    try { workshopRaw = rec.workshop; } catch { workshopRaw = undefined; }
    try { photosRaw = rec.photos; } catch { photosRaw = undefined; }
    try { explicitRaw = rec.photosExplicit; } catch { explicitRaw = undefined; }
    return {
      playlistId,
      workshop: sanitizePlaylistItemsList(workshopRaw),
      photos: sanitizePlaylistItemsList(photosRaw),
      photosExplicit: typeof explicitRaw === 'boolean' ? explicitRaw : undefined,
    };
  } catch { return { playlistId, workshop: [], photos: [] }; }
};

/** Guarded wallpaper id read: a non-object entry or a non-string/
 *  throwing `wallpaperId` reads as '' (unusable as a pick key). */
const wallpaperIdOf = (w: unknown): string => {
  try {
    const id: unknown = (w as { wallpaperId?: unknown } | null)?.wallpaperId;
    return typeof id === 'string' ? id : '';
  } catch { return ''; }
};

/** Rust-trimmed wallpaper id (round-49): library ids, chosen picks and
 *  tile keys all compare/store TRIMMED, so a padded library id matches
 *  its trimmed pick (and a whitespace-only id is unusable, not a tile). */
const trimmedWallpaperIdOf = (w: unknown): string => {
  try { return rustTrim(wallpaperIdOf(w)); } catch { return ''; }
};

/** Sparse-title fallback for a pick tile (round-48): a trimmed
 *  non-empty string title wins; a blank/non-string/throwing title
 *  falls back to the wallpaper id, then a generic label — never an
 *  empty tile or a throwing render. */
const wallpaperTitleOf = (w: unknown): string => {
  try {
    const title: unknown = (w as { title?: unknown } | null)?.title;
    if (typeof title === 'string' && rustTrim(title)) return title;
  } catch { /* fall through to the id fallback */ }
  try {
    const id = wallpaperIdOf(w);
    if (rustTrim(id)) return rustTrim(id);
  } catch { /* fall through to the generic label */ }
  return 'Wallpaper';
};

/** Picks of each kind, kept across mode switches so toggling mode is not destructive. */
export interface PlaylistModeStash {
  playlistId: string;
  workshop: PlaylistItem[];
  photos: PlaylistItem[];
  /** True when an (even empty) photos pick was ever chosen: an explicit 0
   *  photos-per-round must not be overridden by the non-empty fallback. */
  photosExplicit?: boolean;
}

export const PlaylistEditor: React.FC<{
  value: Playlist;
  onChange: (next: Playlist) => void;
  /** Narrow layout for the details drawer. */
  compact?: boolean;
  /** A save is in flight in the host: the whole form is inert. */
  disabled?: boolean;
  /** Lifted mode stash (survives the host view unmounting, e.g. leaving the Playlists tab). */
  stash?: PlaylistModeStash | null;
  onStashChange?: (stash: PlaylistModeStash) => void;
}> = ({ value: draft, onChange, compact, disabled = false, stash: stashProp, onStashChange }) => {
  const wallpapers = useAppStore((s) => s.wallpapers);
  // Guarded numeric selector (round-50): a throwing/non-numeric
  // transitionDurationSeconds (foreign seeded settings) falls back to
  // the 1.2 default instead of throwing out of render or posing a
  // non-numeric duration downstream.
  const photoSeconds = useAppStore((s) => {
    try {
      const v: unknown = (s as { settings?: { transitionDurationSeconds?: unknown } | null } | null)?.settings?.transitionDurationSeconds;
      return typeof v === 'number' && Number.isFinite(v) ? v : 1.2;
    } catch { return 1.2; }
  });
  // Guarded library list (round-48): a non-array/falsey wallpapers slice
  // or a null/non-object entry must not throw the editor render — such
  // entries are skipped, and a throwing `type` read skips only that
  // entry's workshop classification.
  const safeWallpapers = useMemo<WallpaperItem[]>(() => {
    const out: WallpaperItem[] = [];
    try {
      const raw: unknown = wallpapers;
      if (!Array.isArray(raw)) return [];
      // Per-index loop (round-53): a throwing index read (for-of would
      // escape the per-entry try) drops only that index and keeps the
      // accumulated prefix — never discards to [].
      let rawLength = 0;
      try { rawLength = raw.length; } catch { return out; }
      if (typeof rawLength !== 'number' || !Number.isFinite(rawLength) || rawLength <= 0) return out;
      for (let rawIndex = 0; rawIndex < Math.floor(rawLength); rawIndex += 1) {
        let entry: unknown;
        try { entry = raw[rawIndex]; } catch { continue; }
        try {
          if (!entry || typeof entry !== 'object') continue;
          // Plain-copy snapshot (round-54): id/type/title/preview (and
          // bytes, which wallpaperPreviewSrc reads once per call) are
          // each read ONCE here into a plain object — downstream
          // derivations (tile keys, workshop classification, titles,
          // previews) never re-read the possibly per-read-varying /
          // throwing getters on the raw store entry. A throwing field
          // read falls back per-field (undefined for that field only),
          // preserving the downstream per-field fallbacks.
          const rec = entry as { wallpaperId?: unknown; type?: unknown; title?: unknown; previewPath?: unknown; bytes?: unknown };
          let snapId: unknown;
          try { snapId = rec.wallpaperId; } catch { snapId = undefined; }
          let snapType: unknown;
          try { snapType = rec.type; } catch { snapType = undefined; }
          let snapTitle: unknown;
          try { snapTitle = rec.title; } catch { snapTitle = undefined; }
          let snapPreview: unknown;
          try { snapPreview = rec.previewPath; } catch { snapPreview = undefined; }
          let snapBytes: unknown;
          try { snapBytes = rec.bytes; } catch { snapBytes = undefined; }
          out.push({
            wallpaperId: typeof snapId === 'string' ? snapId : '',
            type: snapType,
            title: snapTitle,
            previewPath: snapPreview,
            bytes: snapBytes,
          } as unknown as WallpaperItem);
        } catch { /* skip the unreadable entry */ }
      }
      return out;
    } catch { return out; }
  }, [wallpapers]);
  const isWorkshopWallpaper = (w: WallpaperItem): boolean => {
    try { return canonicalWallpaperType(w.type) !== 'photo'; } catch { return false; }
  };
  // Trimmed-id matching (round-49): a whitespace-only library id is
  // NOT tileable as a pick, and padded library ids key by their
  // trimmed spelling (the same key `chosen` uses below).
  // Deduped by trimmed id (round-51, first wins): duplicate library
  // entries for one wallpaper (raw + padded spellings) rendered two
  // tiles with the SAME trimmed key — dedupe here so each id tiles once.
  const workshopItems = ((): WallpaperItem[] => {
    const seenIds = new Set<string>();
    const out: WallpaperItem[] = [];
    for (const w of safeWallpapers) {
      if (!isWorkshopWallpaper(w)) continue;
      const trimmedId = trimmedWallpaperIdOf(w);
      if (trimmedId === '' || seenIds.has(trimmedId)) continue;
      seenIds.add(trimmedId);
      out.push(w);
    }
    return out;
  })();
  // Library id set for the missing-filter below: precomputed once per
  // library change instead of an O(chosen × library) `.some` scan per
  // render/keystroke.
  const workshopIds = useMemo(
    () => new Set(safeWallpapers.filter((w) => isWorkshopWallpaper(w)).map((w) => trimmedWallpaperIdOf(w)).filter((id) => id !== '')),
    [safeWallpapers],
  );
  // Full-library lookup by id (any type): a chosen pick whose library
  // entry is now a PHOTO still tiles with its real title/kind below
  // instead of posing as a missing id (round-48).
  const wallpaperById = useMemo(() => {
    const byId = new Map<string, WallpaperItem>();
    for (const w of safeWallpapers) {
      try {
        const id = wallpaperIdOf(w);
        if (id === '') continue;
        if (!byId.has(id)) byId.set(id, w);
        try {
          const trimmedId = rustTrim(id);
          if (trimmedId !== '' && !byId.has(trimmedId)) byId.set(trimmedId, w);
        } catch { /* raw key already recorded */ }
      } catch { /* skip the unreadable entry */ }
    }
    return byId;
  }, [safeWallpapers]);
  // Single guarded scalar snapshot at seed (round-49): every scalar
  // read (playlistId/mode/name/intervalSeconds/transition) goes
  // through these locals, read ONCE per render with each leg guarded
  // — a throwing getter or a non-object transition on a
  // foreign-seeded draft seeds/renders with defaults (mixed mode,
  // empty name/id, 0 interval, no transition) instead of throwing
  // out of render or re-reading a mutating getter per derivation.
  const draftScalars = ((): {
    playlistId: string;
    mode: Playlist['mode'];
    name: string;
    intervalSeconds: number;
    transition: NonNullable<Playlist['transition']> | undefined;
  } => {
    const read = (key: string): unknown => {
      try { return (draft as unknown as Record<string, unknown> | null)?.[key]; } catch { return undefined; }
    };
    const rawId = read('playlistId');
    const rawMode = read('mode');
    const rawName = read('name');
    const rawInterval = read('intervalSeconds');
    const rawTransition = read('transition');
    let transition: NonNullable<Playlist['transition']> | undefined;
    if (rawTransition && typeof rawTransition === 'object' && !Array.isArray(rawTransition)) {
      let typeRaw: unknown;
      let durationRaw: unknown;
      try { typeRaw = (rawTransition as { type?: unknown }).type; } catch { typeRaw = undefined; }
      try { durationRaw = (rawTransition as { durationSeconds?: unknown }).durationSeconds; } catch { durationRaw = undefined; }
      // A 'photos' type is the absent-transition sentinel on open
      // (round-53): normalize it to NO transition — the dropdown reads
      // it as 'Same as Photography' (the `?? 'photos'` choice below)
      // and no Effect-length field or invalid `{type:'photos'}` payload
      // (not a backend TransitionType) ever surfaces.
      if (typeof typeRaw === 'string' && typeRaw !== '' && typeRaw !== 'photos') {
        transition = {
          type: typeRaw as TransitionType,
          durationSeconds: typeof durationRaw === 'number' && Number.isFinite(durationRaw) ? durationRaw : photoSeconds,
        };
      }
    }
    return {
      playlistId: typeof rawId === 'string' ? rawId : '',
      mode: rawMode === 'photos_only' || rawMode === 'workshop_only' || rawMode === 'mixed' ? rawMode : 'mixed',
      name: typeof rawName === 'string' ? rawName : '',
      intervalSeconds: typeof rawInterval === 'number' && Number.isFinite(rawInterval) ? rawInterval : 0,
      transition,
    };
  })();
  const draftPlaylistId = draftScalars.playlistId;
  const draftMode = draftScalars.mode;
  const draftName = draftScalars.name;
  const draftIntervalSeconds = draftScalars.intervalSeconds;
  const draftTransition = draftScalars.transition;
  // Sanitized scalar base for onChange payloads (round-49): handlers
  // spread THIS (plus the sanitized `draftItems`) instead of the raw
  // draft, so a hostile scalar getter on the prop object can neither
  // throw nor change value mid-edit.
  const draftBase: Omit<Playlist, 'items'> = {
    playlistId: draftPlaylistId,
    name: draftName,
    mode: draftMode,
    intervalSeconds: draftIntervalSeconds,
    ...(draftTransition ? { transition: draftTransition } : {}),
  };
  // Sanitized draft items (round-48): non-array reads as [], null
  // entries drop — every seed/render/toggle read below uses this list.
  const draftItems: PlaylistItem[] = ((): PlaylistItem[] => {
    try {
      const raw: unknown = (draft as unknown as { items?: unknown } | null)?.items;
      return sanitizePlaylistItemsList(raw);
    } catch { return []; }
  })();
  // `chosen` is derived stash-aware below (union of the draft view and the
  // full stash list), so picks past the 1000 cap still read as chosen.
  const photoDraws = draftItems.filter((i) => i.kind === 'photo_api_draw').length;
  const transition: TransitionChoice = draftTransition?.type ?? 'photos';
  // Picks of the other kind survive mode toggles: stash them (per playlist) instead of
  // destructively rewriting items when the mode changes. The stash is kept current on
  // every pick edit (toggle / photos-per-round), not only on mode switches, and is
  // lifted by the Playlists host so it survives leaving the tab; the drawer host keeps
  // the local ref below.
  const stashRef = useRef<PlaylistModeStash | null>(null);
  // Photos-per-round text is held LOCALLY while typing and committed only
  // on blur/Enter: committing per keystroke turned clearing the field
  // into `Number('') || 0` = 0, silently dropping every photo pick
  // mid-edit. `null` = not editing (shows the committed count); an
  // invalid/empty intermediate is held uncommitted (blur reverts the
  // display, Enter keeps editing) instead of committing a destructive 0.
  const [photoDrawsText, setPhotoDrawsText] = useState<string | null>(null);
  useEffect(() => { setPhotoDrawsText(null); }, [draftPlaylistId, draftMode]);
  // Enter-commit blur reentrancy guard (round-51): a successful Enter commit
  // blurs the input, and the nested onBlur (still closing over the pre-commit
  // held text) must be CONSUMED by this guard instead of committing the same
  // text a second time.
  const photosCommittingRef = useRef(false);
  // Host Save/Cancel commit (round-52): WKWebView button clicks never
  // blur the input, so a held photos text would otherwise still be
  // uncommitted when the host's Save reads the draft (or its Cancel
  // discards it). The document capture listener below mirrors the
  // latest held text + commit fn through refs (registered once), and
  // the editor root ref scopes it to presses OUTSIDE this editor.
  const editorRootRef = useRef<HTMLDivElement | null>(null);
  const heldPhotosTextRef = useRef<string | null>(null);
  heldPhotosTextRef.current = photoDrawsText;
  const commitPhotosDraftRef = useRef<() => boolean>(() => false);
  const itemsSignature = (items: PlaylistItem[]) => JSON.stringify(items.map((i) => (i.kind === 'workshop' ? i.wallpaperId : null)));
  // Signature of the items internal edits (toggle / mode switch / photos-per-round)
  // are about to push through onChange: those already commit the stash, so a
  // matching change on the next render is not an external replacement.
  const pendingInternalItemsSigRef = useRef<string | null>(null);
  const prevItemsSigRef = useRef<string | null>(null);
  // The signature internal edits are about to push through onChange. It
  // includes the mode (and the photosExplicit the mode implies for seeding):
  // an external same-items mode-only change must still count as a replacement.
  const draftSignature = (items: PlaylistItem[], mode: Playlist['mode']) =>
    `${mode}|${items.some((i) => i.kind === 'photo_api_draw') || mode === 'mixed'}|${itemsSignature(items)}`;
  const noteInternalItems = (items: PlaylistItem[], mode: Playlist['mode'] = draftMode) => { pendingInternalItemsSigRef.current = draftSignature(items, mode); };
  // A host clearing its stash to null (e.g. opening a fresh draft of the same
  // playlist) must also clear the local ref, or the stale ref resurrects old picks.
  // Guarded stashProp.playlistId snapshot (round-51): read ONCE per render
  // — every render derivation below compares against this snapshot instead
  // of re-reading the (possibly throwing / per-read-varying) getter.
  const stashPropPlaylistId: unknown = ((): unknown => {
    try { return stashProp?.playlistId; } catch { return undefined; }
  })();
  const prevStashPropRef = useRef(stashProp);
  if (prevStashPropRef.current !== stashProp) {
    if (stashProp === null && prevStashPropRef.current !== null && prevStashPropRef.current !== undefined) {
      stashRef.current = null;
    }
    prevStashPropRef.current = stashProp;
  }
  if (stashRef.current === null || stashRef.current.playlistId !== draftPlaylistId) {
    stashRef.current = {
      playlistId: draftPlaylistId,
      workshop: draftItems.filter((i) => i.kind === 'workshop'),
      photos: draftItems.filter((i) => i.kind === 'photo_api_draw'),
      photosExplicit: draftItems.some((i) => i.kind === 'photo_api_draw') || draftMode === 'mixed',
    };
    pendingInternalItemsSigRef.current = null;
    prevItemsSigRef.current = draftSignature(draftItems, draftMode);
  } else {
    // Items replaced externally (same playlist + mode, e.g. the drawer host
    // re-seeding the draft from the store after a resize/refresh): the stash
    // was seeded from the OLD items, so a later mode switch would resurrect
    // picks that are no longer in the draft. The drawer passes no stash prop,
    // so the host-null reset above never fires there — detect the base-items
    // signature change here and reseed from the new items. Internal edits are
    // exempt (they committed the stash themselves via noteInternalItems).
    const sig = draftSignature(draftItems, draftMode);
    if (prevItemsSigRef.current !== null && sig !== prevItemsSigRef.current) {
      if (pendingInternalItemsSigRef.current === sig) {
        pendingInternalItemsSigRef.current = null;
      } else {
        // Any external reseed consumes the pending-internal marker: leaving
        // it set would exempt a later, genuinely external change that happens
        // to reproduce the stale signature.
        pendingInternalItemsSigRef.current = null;
        if (!(stashProp && stashPropPlaylistId === draftPlaylistId)) {
          stashRef.current = {
            playlistId: draftPlaylistId,
            workshop: draftItems.filter((i) => i.kind === 'workshop'),
            photos: draftItems.filter((i) => i.kind === 'photo_api_draw'),
            photosExplicit: draftItems.some((i) => i.kind === 'photo_api_draw') || draftMode === 'mixed',
          };
        }
      }
      prevItemsSigRef.current = sig;
    }
  }
  // Sanitized stash (round-48): a foreign stashProp/ref with a
  // non-array workshop/photos list or null entries reads as its valid
  // picks instead of throwing the chosen/render derivations below.
  const stash: PlaylistModeStash = ((): PlaylistModeStash => {
    try {
      const rawStash = stashProp && stashPropPlaylistId === draftPlaylistId ? stashProp : stashRef.current;
      return normalizePlaylistStashFor(rawStash, draftPlaylistId);
    } catch {
      try { return normalizePlaylistStashFor(stashRef.current, draftPlaylistId); } catch { return { playlistId: draftPlaylistId, workshop: [], photos: [] }; }
    }
  })();
  // Trimmed chosen ids (round-49): a padded pick id matches its
  // trimmed library id (workshopIds above); blank-after-trim picks
  // are not chosen keys at all.
  const chosen = new Set<string>([
    ...draftItems.flatMap((i) => {
      if (i.kind !== 'workshop') return [];
      try { const trimmed = rustTrim(i.wallpaperId); return trimmed !== '' ? [trimmed] : []; } catch { return []; }
    }),
    ...stash.workshop.flatMap((i) => {
      if (i.kind !== 'workshop') return [];
      try { const trimmed = rustTrim(i.wallpaperId); return trimmed !== '' ? [trimmed] : []; } catch { return []; }
    }),
  ]);
  // The draft's single photos_only draw is the synthetic one switchMode
  // forced in when no real photo pick is stashed: it must never be captured
  // as a real pick on the way out. Derived purely from stash+mode — whenever
  // the stash holds no photo pick, the lone draw on screen was forced in by
  // entering photos_only (including over an explicit-zero stash, whose
  // photosExplicit flag must not reclassify the forced draw as a pick and
  // thereby clobber the explicit zero on the way back to mixed). Derived
  // from the stash rather than an editor-local ref, so it survives the host
  // view unmounting (tab switch) and remounting with only draft+stash lifted.
  const isSyntheticForcedDraw = draftMode === 'photos_only'
    && draftItems.length === 1 && draftItems[0].kind === 'photo_api_draw'
    && stash.photos.length === 0;
  // The 1000 cap applies to the draft VIEW only: the stash keeps the full
  // lists. When the draft on screen is a capped prefix of a stash list, the
  // stash's full list wins — committing from the capped draft prefix would
  // destroy the items past the cap. Shared by switchMode/toggle/photos-per-round.
  // The view-is-prefix check is a SUBSEQUENCE match, not index alignment:
  // after appends/removals shift positions (toggle off a middle item, then
  // append a new one at the end), the capped draft is no longer an index
  // prefix of the stash even though every draft item is still in the stash
  // in order — index alignment would then discard the past-cap tail.
  const fullList = (draftList: PlaylistItem[], stashList: PlaylistItem[]): PlaylistItem[] => {
    if (draftList.length === 0) return stashList;
    if (stashList.length <= draftList.length) return draftList;
    const draftJson = draftList.map((item) => JSON.stringify(item));
    let matched = 0;
    for (const item of stashList) {
      if (JSON.stringify(item) === draftJson[matched]) {
        matched += 1;
        if (matched === draftJson.length) break;
      }
    }
    return matched === draftJson.length ? stashList : draftList;
  };
  const commitStash = (workshop: PlaylistItem[], photos: PlaylistItem[], photosExplicit?: boolean) => {
    const next: PlaylistModeStash = { playlistId: draftPlaylistId, workshop, photos, photosExplicit: photosExplicit ?? photos.length > 0 };
    stashRef.current = next;
    onStashChange?.(next);
  };
  // Items past the backend's 1000 cap can never be saved: adding paths cap at
  // the limit and surface a hint instead of silently growing an unsavable draft.
  // The hint is derived from the current draft each render (an externally
  // replaced over-cap draft shows it; one shrinking back under clears it),
  // OR from a refused add attempt at exactly the cap.
  // Scoped to the playlist the refusal happened on: switching drafts must
  // not show playlist A's cap-refusal hint on playlist B.
  const [limitHitState, setLimitHitState] = useState<{ playlistId: string; hit: boolean }>({ playlistId: draftPlaylistId, hit: false });
  const setLimitHit = (hit: boolean) => setLimitHitState({ playlistId: draftPlaylistId, hit });
  const limitHitAttempt = limitHitState.playlistId === draftPlaylistId && limitHitState.hit;
  // A photos-per-round commit REFUSED at the cap (below) arms a pending
  // refusal for this playlist: toggle/switchMode blur-commit that held
  // text first, and their own hint writes must not clear the refusal
  // hint it just set — it persists through them until a photos commit
  // actually succeeds (round-48).
  const photosCapRefusalRef = useRef<{ playlistId: string; hit: boolean }>({ playlistId: draftPlaylistId, hit: false });
  const photosCapRefusalPending = (): boolean => {
    try { return photosCapRefusalRef.current.playlistId === draftPlaylistId && photosCapRefusalRef.current.hit; } catch { return false; }
  };
  // Full stash total, computed exactly as toggle's guard computes it
  // (full workshop list + effective photos list): the toggle-on guard
  // refuses at this total even when the draft VIEW sits under the cap
  // (past-cap items live only in the stash), so the hint condition must
  // align with the guard — draft length alone never reaches the cap in
  // that case and the refusal stayed silent.
  const renderDraftWorkshop = draftItems.filter((i) => i.kind === 'workshop');
  const renderDraftPhotos = draftItems.filter((i) => i.kind === 'photo_api_draw');
  const effectiveWorkshopPicks = fullList(renderDraftWorkshop, stash.workshop);
  // Synthetic fallback draws are NOT picks: the photos_only forced draw
  // (isSyntheticForcedDraw above) and the mixed-mode fallback draw
  // switchMode inserts when no photo pick exists and none was explicitly
  // zeroed (a lone on-screen draw with an empty, non-explicit photos
  // stash can only be that fallback — a real pick always commits to the
  // stash). Counting either inflated the cap total by one and asked the
  // hint to explain a phantom pick. Effective photos are the stash's real
  // picks whenever the on-screen draw is synthetic (stash.photos is empty
  // by definition then, so the count is honestly 0).
  const isMixedFallbackDraw = draftMode === 'mixed'
    && renderDraftPhotos.length === 1 && stash.photos.length === 0 && stash.photosExplicit !== true;
  const isHintSyntheticDraw = isSyntheticForcedDraw || isMixedFallbackDraw;
  const effectivePhotoPicks = isHintSyntheticDraw
    ? stash.photos
    : (renderDraftPhotos.length > 0 ? fullList(renderDraftPhotos, stash.photos) : stash.photos);
  const stashTotalItems = effectiveWorkshopPicks.length + effectivePhotoPicks.length;
  // Cap-hint breakdown: picks past the cap IN THIS MODE (the effective
  // picks of the kinds this mode shows that the capped draft view does
  // not include) vs picks HIDDEN IN THE OTHER MODE (effective picks of
  // the kind this mode does not show). Mixed shows both kinds, so its
  // past-cap excess is same-mode, never other-mode hidden. The synthetic
  // draw is excluded from every count (visible or effective).
  const visibleWorkshopPicks = renderDraftWorkshop.length;
  const visiblePhotoPicks = isHintSyntheticDraw ? 0 : renderDraftPhotos.length;
  const sameModePastCapPicks = draftMode === 'photos_only'
    ? Math.max(0, effectivePhotoPicks.length - visiblePhotoPicks)
    : draftMode === 'workshop_only'
      ? Math.max(0, effectiveWorkshopPicks.length - visibleWorkshopPicks)
      : Math.max(0, effectiveWorkshopPicks.length - visibleWorkshopPicks)
        + Math.max(0, effectivePhotoPicks.length - visiblePhotoPicks);
  const otherModeHiddenPicks = draftMode === 'photos_only'
    ? Math.max(0, effectiveWorkshopPicks.length - visibleWorkshopPicks)
    : draftMode === 'workshop_only'
      ? Math.max(0, effectivePhotoPicks.length - visiblePhotoPicks)
      : 0;
  const capHintBreakdown = [
    ...(sameModePastCapPicks > 0 ? [`${plural(sameModePastCapPicks, 'pick')} past the limit in this mode`] : []),
    ...(otherModeHiddenPicks > 0 ? [`${plural(otherModeHiddenPicks, 'pick')} hidden in the other mode`] : []),
  ].join(', ');
  const limitHit = draftItems.length > MAX_PLAYLIST_ITEMS
    || (limitHitAttempt && (draftItems.length >= MAX_PLAYLIST_ITEMS || stashTotalItems >= MAX_PLAYLIST_ITEMS));
  // Pure cap (no hint write): callers apply the hint only AFTER their
  // onChange commit lands (round-48) — writing it before the commit
  // cleared a persisting refusal hint when the commit then threw.
  const cappedItemsOf = (items: PlaylistItem[]): PlaylistItem[] =>
    items.length > MAX_PLAYLIST_ITEMS ? items.slice(0, MAX_PLAYLIST_ITEMS) : items;
  const applyLimitHintAfterCommit = (capped: boolean): void => {
    setLimitHit(photosCapRefusalPending() ? true : capped);
  };
  const toggle = (rawWallpaperId: string) => {
    // Trimmed toggle id (round-49): tiles/`chosen` key by the trimmed
    // spelling, and a blank-after-trim id is never a pick.
    let wallpaperId = '';
    try { wallpaperId = typeof rawWallpaperId === 'string' ? rustTrim(rawWallpaperId) : ''; } catch { wallpaperId = ''; }
    if (wallpaperId === '') return;
    // WKWebView button clicks do not blur the photos-per-round input
    // first, so a held uncommitted count must blur-commit HERE, before
    // any capture below — otherwise the toggle rebuilds the stash/view
    // from the stale pre-edit photo count and the typed count is lost.
    // A successful commit lands the new picks in stashRef synchronously
    // (commitStash), so capture from that fresh stash when it fired.
    const photosCommitted = commitPhotosDraft();
    const captureStash = photosCommitted && stashRef.current && stashRef.current.playlistId === draftPlaylistId
      ? stashRef.current
      : stash;
    const draftWorkshop = draftItems.filter((i) => i.kind === 'workshop');
    const draftPhotos = draftItems.filter((i) => i.kind === 'photo_api_draw');
    const fullWorkshop = fullList(draftWorkshop, captureStash.workshop);
    // A synthetic fallback draw on screen (mixed fallback / photos_only
    // forced draw, see isHintSyntheticDraw) is NOT a pick: capture the
    // stash's real (empty) photos instead of committing the fallback as
    // an explicit pick. A just-committed held count supersedes both:
    // its picks (even an explicit 0) are the effective photos.
    const effectivePhotos = photosCommitted
      ? captureStash.photos
      : isHintSyntheticDraw ? stash.photos : draftPhotos.length > 0 ? fullList(draftPhotos, stash.photos) : stash.photos;
    // Toggle-on guard considers the FULL stash lists (not the capped view):
    // the view can sit under the cap while the full lists are already at it
    // (past-cap items the view would admit on the next rebuild), and adding
    // past that must still refuse with the hint.
    if (!chosen.has(wallpaperId) && fullWorkshop.length + effectivePhotos.length >= MAX_PLAYLIST_ITEMS) { setLimitHit(true); return; }
    // No hint clear here (round-48): the previous refusal hint persists
    // through this toggle until its onChange commit below succeeds —
    // clearing it pre-commit (or over a photos-commit refusal fired by
    // commitPhotosDraft above) lost the hint on a throwing commit.
    // Commit from STASH-AWARE full lists (never the capped draft prefix):
    // toggle on the full workshop list so items past the cap survive.
    const nextWorkshop = chosen.has(wallpaperId)
      ? fullWorkshop.filter((i) => {
          if (i.kind !== 'workshop') return true;
          try { return rustTrim(i.wallpaperId) !== wallpaperId; } catch { return true; }
        })
      : [...fullWorkshop, { kind: 'workshop' as const, wallpaperId }];
    commitStash(
      nextWorkshop,
      effectivePhotos,
      effectivePhotos.length > 0 || captureStash.photosExplicit === true,
    );
    // Rebuild the VIEW from the full lists (capped): freeing a slot by
    // toggling off re-admits the next past-cap stash item dynamically
    // instead of leaving the hole in the on-screen draft — for photos too
    // (the full effective list, not just the draft's on-screen draws), so
    // freed space admits past-cap photos when there is room for them.
    // Mixed rebuild RETAINS the synthetic fallback draw while the
    // stash holds no real photo pick and none was explicitly zeroed
    // (switchMode parity): effectivePhotos is [] then (the fallback
    // is never committed as a pick), and rebuilding from it alone
    // silently dropped the on-screen draw on any workshop toggle.
    const mixedViewPhotos: PlaylistItem[] = effectivePhotos.length > 0
      ? effectivePhotos
      : !photosCommitted && isMixedFallbackDraw
        ? [{ kind: 'photo_api_draw' as const }]
        : effectivePhotos;
    const viewItems: PlaylistItem[] = draftMode === 'photos_only'
      ? draftItems
      : draftMode === 'workshop_only'
        ? nextWorkshop
        : [...mixedViewPhotos, ...nextWorkshop];
    const items = cappedItemsOf(viewItems);
    noteInternalItems(items);
    onChange({ ...draftBase, items });
    // Commit landed: only now may the hint move (and a pending
    // photos-commit refusal still holds it — see applyLimitHintAfterCommit).
    applyLimitHintAfterCommit(viewItems.length > MAX_PLAYLIST_ITEMS);
  };
  const switchMode = (mode: Playlist['mode']) => {
    // Blur-commit a held photos-per-round count BEFORE capturing the
    // stash below (WKWebView segment clicks do not blur the input
    // first): the typed count must land in the stash this switch
    // captures, not be discarded by the mode-change text reset. A
    // successful commit updates stashRef synchronously, so capture
    // from that fresh stash when it fired.
    const photosCommitted = commitPhotosDraft();
    if (mode === draftMode) return;
    const captureStash = photosCommitted && stashRef.current && stashRef.current.playlistId === draftPlaylistId
      ? stashRef.current
      : stash;
    const currentWorkshop = draftItems.filter((i) => i.kind === 'workshop');
    // A synthetic draw is not a real pick (see isSyntheticForcedDraw /
    // isMixedFallbackDraw above): the photos_only forced draw AND the
    // mixed-mode fallback draw. On the way out neither becomes an
    // explicit stash pick — the stash's photos/explicit flag stay
    // authoritative instead (an explicit zero survives, a fallback never
    // poses as a pick). A just-committed held count supersedes this:
    // its picks (even an explicit 0) are real picks now.
    const leavingSyntheticDraw = !photosCommitted && isHintSyntheticDraw;
    const currentPhotos = leavingSyntheticDraw
      ? []
      : draftItems.filter((i) => i.kind === 'photo_api_draw');
    const workshop = fullList(currentWorkshop, captureStash.workshop);
    const photos = photosCommitted ? captureStash.photos : fullList(currentPhotos, captureStash.photos);
    // An explicit stash (incl. an explicit 0 photos-per-round) wins over the
    // "insert one draw" fallback in mixed mode; photos_only still needs a draw
    // to be a valid non-empty playlist.
    const photosExplicit = photosCommitted || currentPhotos.length > 0 || captureStash.photosExplicit === true;
    commitStash(workshop, photos, photosExplicit);
    const items: PlaylistItem[] = mode === 'photos_only'
      ? (photos.length > 0 ? photos : [{ kind: 'photo_api_draw' }])
      : mode === 'workshop_only'
        ? workshop
        : photosExplicit && photos.length === 0
          ? workshop
          : [...(photos.length > 0 ? photos : [{ kind: 'photo_api_draw' as const }]), ...workshop];
    // Whether the draw now on screen was forced in by this switch is derived
    // from the stash committed above (photos_only + empty stash + no explicit
    // zero pick), so it need not be remembered here — deriving it survives a
    // remount. The mixed-mode fallback draw above is likewise only inserted
    // when photos were neither picked nor explicitly zero, so it never
    // outlives the switch.
    const cappedItems = cappedItemsOf(items);
    noteInternalItems(cappedItems, mode);
    onChange({ ...draftBase, mode, items: cappedItems });
    // Hint moves only after the switch commit lands (round-48), and a
    // photos-commit refusal fired above still holds it.
    applyLimitHintAfterCommit(items.length > MAX_PLAYLIST_ITEMS);
  };

  // Commit the held photos-per-round text (blur/Enter only — see the
  // local-text state above). Returns true when a value was committed.
  // An empty/invalid intermediate is NEVER committed: blur reverts the
  // display to the committed count, Enter keeps the text held for fixing.
  const commitPhotosPerRoundInner = (rawText: string, fromEnter: boolean): boolean => {
    const trimmed = rawText.trim();
    const parsed = trimmed === '' ? NaN : Number(trimmed);
    // Fractional counts (2.5) are invalid intermediates like non-numbers:
    // committing them silently truncated via Array.from's length coercion.
    // Out-of-range counts (< 0 or > the 10 max) are invalid intermediates
    // too (round-51): NEVER clamp-and-commit them — a typed negative used
    // to clamp to a destructive 0 that deleted every photo pick, and a
    // typed over-max silently committed 10. Blur reverts the text, Enter
    // keeps it held for fixing (the non-number parity above). An explicit
    // typed 0, by contrast, is a VALID commit (round-52): in mixed mode
    // it is the explicit-zero pick (no photo draws this round), marked
    // explicit below so a later mode switch keeps 0 — only negative and
    // over-max values are invalid intermediates that revert.
    if (!Number.isFinite(parsed) || !Number.isInteger(parsed) || parsed < 0 || parsed > 10) {
      if (!fromEnter) setPhotoDrawsText(null);
      return false;
    }
    if (disabled) { setPhotoDrawsText(null); return false; }
    const wanted = parsed;
    // Rebuild from the FULL stash workshop list (not the capped
    // view prefix): committing from the view alone would destroy
    // past-cap items, and the combined cap must be measured
    // against the full list the rebuild starts from.
    const workshop = fullList(draftItems.filter((i) => i.kind === 'workshop'), stash.workshop);
    // At/past the cap on the full workshop list there is no
    // room for any positive photo count: rebuilding to
    // n=0 would silently destroy the existing photo picks
    // on any commit. Refuse the commit while past-cap instead
    // (revert + hint), preserving the picks — for every wanted
    // count, explicit 0 included (round-52: the old wanted===0
    // synthetic-fallback exception was dead while 0 could never
    // reach this point, and is removed rather than kept as a
    // second, mismatched past-cap rule).
    if (workshop.length >= MAX_PLAYLIST_ITEMS) { photosCapRefusalRef.current = { playlistId: draftPlaylistId, hit: true }; setLimitHit(true); setPhotoDrawsText(null); return false; }
    // Cap the combined total at the backend limit, with the hint.
    const n = Math.min(wanted, Math.max(0, MAX_PLAYLIST_ITEMS - workshop.length));
    const photos = Array.from({ length: n }, () => ({ kind: 'photo_api_draw' as const }));
    // Keep the stash current: a later mode switch must restore these picks.
    // Even 0 is explicit: mark it so a later mixed switch keeps 0 draws.
    commitStash(workshop, photos, true);
    const combinedItems = [...photos, ...workshop];
    const items = cappedItemsOf(combinedItems);
    noteInternalItems(items);
    setPhotoDrawsText(null);
    onChange({ ...draftBase, items });
    // The photos commit landed: a pending cap refusal is spent, and the
    // hint now reflects only this commit's truncation/overage
    // (round-48 — a throwing onChange above leaves both untouched).
    photosCapRefusalRef.current = { playlistId: draftPlaylistId, hit: false };
    setLimitHit(n < wanted || combinedItems.length > MAX_PLAYLIST_ITEMS);
    return true;
  };

  // Reentrancy-guarded commit entry (round-51): while a commit runs (or the
  // Enter handler holds the guard across its blur), a nested commit attempt
  // — the blur-commit blur() fires synchronously after a successful Enter
  // commit — returns false instead of committing the held text twice.
  const commitPhotosPerRound = (rawText: string, fromEnter: boolean): boolean => {
    if (photosCommittingRef.current) return false;
    photosCommittingRef.current = true;
    try { return commitPhotosPerRoundInner(rawText, fromEnter); } finally { photosCommittingRef.current = false; }
  };

  /** Blur-commit a held photos-per-round text, if any (switchMode/toggle
   *  call this first — WKWebView button clicks never blur the input).
   *  Returns true only when a valid count actually committed; an
   *  invalid/empty intermediate discards the held text (blur-row
   *  parity) and reports false so callers capture the prior stash. */
  const commitPhotosDraft = (): boolean => (
    photoDrawsText !== null ? commitPhotosPerRound(photoDrawsText, false) : false
  );
  commitPhotosDraftRef.current = commitPhotosDraft;

  // Commit held photos text on a host Save/Cancel (Undo) pointerdown,
  // in CAPTURE phase — before the host button's own handlers run
  // (round-52). The host buttons live OUTSIDE this editor's root, and
  // a WKWebView mouse click on them never blurs the photos input, so
  // without this the blur-commit below never fires and Save persists
  // the pre-commit draft. Scoped (round-53) to PRIMARY-button
  // activations (event.button === 0 — a right/middle press opens a
  // menu and never activates the button, so it must not commit) of
  // the editor's own host buttons, identified by their `data-action`
  // attribute (save/cancel/undo) outside the editor root; presses
  // inside the editor keep their existing blur/Enter/switch commits.
  useEffect(() => {
    const onHostPointerDown = (event: PointerEvent) => {
      try {
        if (heldPhotosTextRef.current === null) return;
        let button = -1;
        try { button = event.button; } catch { return; }
        if (button !== 0) return;
        const target: unknown = event.target;
        if (!(target instanceof Node)) return;
        try { if (editorRootRef.current?.contains(target)) return; } catch { return; }
        let btn: Element | null = null;
        try { btn = target instanceof Element ? target.closest('button') : null; } catch { btn = null; }
        if (!btn) return;
        let action = '';
        try { action = (btn.getAttribute?.('data-action') ?? '').trim().toLowerCase(); } catch { return; }
        if (action !== 'save' && action !== 'cancel' && action !== 'undo') return;
        commitPhotosDraftRef.current();
      } catch { /* held-text commit is best-effort */ }
    };
    try { document.addEventListener('pointerdown', onHostPointerDown, true); } catch { return; }
    return () => { try { document.removeEventListener('pointerdown', onHostPointerDown, true); } catch { /* teardown guarded */ } };
  }, []);

  // Legacy transition spellings the draft may still carry
  // (smooth_crossfade / liquid_glass_morph): include the draft's own
  // value as an option (labelled by its canonical transition) so the
  // dropdown shows the current choice instead of losing the selection
  // to a placeholder — choosing it again round-trips the same value.
  const legacyTransitionLabel = transition === 'smooth_crossfade' ? TRANSITION_LABEL.crossfade
    : transition === 'liquid_glass_morph' ? TRANSITION_LABEL.liquid_glass : null;
  // Unknown transition types get a custom option too (round-51): a draft
  // carrying a spelling none of the known/legacy labels cover must show its
  // current choice (labelled `${type} (custom)`) instead of losing the
  // selection to the placeholder — choosing it again round-trips the value.
  const customTransitionLabel = legacyTransitionLabel === null
    && transition !== 'photos'
    && !Object.hasOwn(TRANSITION_LABEL, transition)
    ? `${transition} (custom)`
    : null;
  const transitionOptions: ReadonlyArray<readonly [TransitionChoice, string]> = [
    ['photos', 'Same as Photography'],
    ...(Object.keys(TRANSITION_LABEL) as Array<keyof typeof TRANSITION_LABEL>).map((k) => [k, TRANSITION_LABEL[k]] as const),
    ...(legacyTransitionLabel !== null ? [[transition, legacyTransitionLabel] as const] : []),
    ...(customTransitionLabel !== null ? [[transition, customTransitionLabel] as const] : []),
  ];

  return (
    <div ref={editorRootRef} className={`playlist-editor${compact ? ' is-compact' : ''}`}>
      <label className="settings-field">
        <span>Name</span>
        {/* No maxLength attribute: it counts UTF-16 units, while the limit (and the
            backend) counts code points — slicing in onChange enforces the real cap. */}
        <input type="text" className="text-input" aria-label="Playlist name" value={draftName}
          disabled={disabled}
          // Keep the RAW typed text (internal/trailing spaces included);
          // the 128 cap applies to the trimmed length only, and trimming
          // itself happens at validation/save — trimming the controlled
          // value per keystroke mangled "Calm Waters" into "CalmWaters".
          onChange={(e) => onChange({ ...draftBase, items: draftItems, name: capTrimmedLength(e.target.value, MAX_PLAYLIST_NAME_LENGTH) })} />
      </label>

      <div className="settings-field">
        <span>Shows</span>
        <SegmentedControl
          label="Playlist shows"
          value={draftMode}
          options={[
            ['photos_only', 'Photos'],
            ['workshop_only', 'Wallpapers'],
            ['mixed', 'Both'],
          ]}
          disabled={disabled}
          onChange={switchMode}
        />
      </div>

      <div className="playlist-editor-row">
        <div className="settings-field">
          <span>Change every</span>
          <Dropdown<number> label="Change every" value={draftIntervalSeconds} disabled={disabled}
            options={ROTATION_INTERVALS.some((r) => r.seconds === draftIntervalSeconds)
              ? ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const)
              : [...ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const), [draftIntervalSeconds, `${draftIntervalSeconds}s (custom)`] as const]}
            onChange={(intervalSeconds) => onChange({ ...draftBase, items: draftItems, intervalSeconds })} />
        </div>
        {draftMode === 'mixed' && (
          <label className="settings-field">
            <span>Photos per round</span>
            <input type="number" className="text-input" min={0} max={10} value={photoDrawsText ?? photoDraws} aria-label="Photos per round" disabled={disabled}
              onChange={(e) => setPhotoDrawsText(e.target.value)}
              onKeyDown={(e) => {
                if (e.key !== 'Enter') return;
                e.preventDefault();
                // Hold the committing guard across the blur (round-51): the
                // nested onBlur below CONSUMES it (returns without
                // re-committing the just-committed text).
                if (photosCommittingRef.current) return;
                photosCommittingRef.current = true;
                try {
                  if (commitPhotosPerRoundInner(e.currentTarget.value, true)) e.currentTarget.blur();
                } finally { photosCommittingRef.current = false; }
              }}
              onBlur={(e) => {
                if (photosCommittingRef.current) return;
                if (photoDrawsText !== null) commitPhotosPerRound(e.currentTarget.value, false);
              }} />
          </label>
        )}
      </div>
      {limitHit && (
        <div role="status" className="view-subtitle">Playlist limit of {MAX_PLAYLIST_ITEMS} items reached{capHintBreakdown ? ` (${plural(stashTotalItems, 'pick')} including ${capHintBreakdown})` : stashTotalItems > draftItems.length ? ` (${plural(stashTotalItems, 'pick')} including picks hidden in the other mode)` : ''} — remove an item before adding more.</div>
      )}

      <div className="playlist-editor-row">
        <div className="settings-field">
          <span>Transition</span>
          <Dropdown<TransitionChoice> label="Playlist transition" value={transition} disabled={disabled}
            options={transitionOptions}
            onChange={(choice) => onChange({
              ...draftBase,
              items: draftItems,
              transition: choice === 'photos' ? undefined : { type: choice, durationSeconds: draftTransition?.durationSeconds ?? photoSeconds },
            })} />
        </div>
        {draftTransition && (
          <div className="settings-field">
            <span>Effect length</span>
            <Dropdown<number> label="Playlist effect length" value={draftTransition.durationSeconds} disabled={disabled}
              options={TRANSITION_LENGTHS.some(([s]) => s === draftTransition!.durationSeconds)
                ? TRANSITION_LENGTHS
                : [...TRANSITION_LENGTHS, [draftTransition.durationSeconds, `${draftTransition.durationSeconds} s (custom)`] as const]}
              onChange={(durationSeconds) => onChange({ ...draftBase, items: draftItems, transition: { ...draftTransition!, durationSeconds } })} />
          </div>
        )}
      </div>

      {draftMode !== 'photos_only' && (
        <div className="settings-field">
          <span>Wallpapers · {chosen.size} chosen</span>
          {workshopItems.length === 0 && chosen.size === 0 ? (
            <div className="view-subtitle">No wallpapers in the library yet.</div>
          ) : (
            <div className="playlist-picks" role="group" aria-label="Wallpapers in this playlist">
              {[...chosen].filter((id) => !workshopIds.has(id)).map((missingId) => {
                // Full-library lookup by id (round-48): a pick whose
                // library entry is now a photo (excluded from
                // workshopIds) tiles with its real title and Photo
                // kind instead of posing as a missing id; only a pick
                // with no library entry at all reads "Not in library".
                const found = ((): WallpaperItem | undefined => {
                  try { return wallpaperById.get(missingId) ?? wallpaperById.get(rustTrim(missingId)); } catch { return undefined; }
                })();
                const foundTitle = found ? wallpaperTitleOf(found) : missingId;
                const foundKind = !found ? 'Not in library' : ((): string => {
                  try { return canonicalWallpaperTypeLabel(found.type); } catch { return 'Photo'; }
                })();
                // Found-entry preview (round-50): a pick whose library
                // entry exists (e.g. now typed photo) tiles with that
                // entry's previewPath instead of a blank thumb; only a
                // truly missing pick renders the empty placeholder.
                const foundPreview = found ? ((): string | undefined => { try { return wallpaperPreviewSrc(found); } catch { return undefined; } })() : undefined;
                return (
                  <button key={`missing:${missingId}`} type="button" className="playlist-pick is-on"
                    aria-pressed={true} aria-label={`Remove ${foundTitle}${found ? '' : ' (not in library)'}`} title={foundTitle}
                    disabled={disabled} onClick={() => toggle(missingId)}>
                    <span className="playlist-pick-thumb">
                      <Thumb src={foundPreview} alt="" height="auto" lazy />
                      <span className="playlist-pick-check" aria-hidden="true"><Check size={12} strokeWidth={3} /></span>
                    </span>
                    <span className="playlist-pick-title">{foundTitle}</span>
                    <span className="playlist-pick-kind">{foundKind}</span>
                  </button>
                );
              })}
              {workshopItems.map((w) => {
                // Trimmed tile key (round-49): matches `chosen`/
                // `workshopIds` and stores the trimmed pick id.
                const wallpaperId = trimmedWallpaperIdOf(w);
                const on = chosen.has(wallpaperId);
                // Sparse-title fallback (round-48): a blank/non-string
                // title tiles by wallpaper id instead of an empty label.
                const tileTitle = wallpaperTitleOf(w);
                const tilePreview = ((): string | undefined => { try { return wallpaperPreviewSrc(w); } catch { return undefined; } })();
                const tileKind = ((): string => { try { return canonicalWallpaperTypeLabel(w.type); } catch { return ''; } })();
                return (
                  <button key={wallpaperId} type="button" className={`playlist-pick${on ? ' is-on' : ''}`}
                    aria-pressed={on} aria-label={`${on ? 'Remove' : 'Add'} ${tileTitle}`} title={tileTitle}
                    disabled={disabled} onClick={() => toggle(wallpaperId)}>
                    <span className="playlist-pick-thumb">
                      <Thumb src={tilePreview} alt="" height="auto" lazy />
                      <span className="playlist-pick-check" aria-hidden="true">{on && <Check size={12} strokeWidth={3} />}</span>
                    </span>
                    <span className="playlist-pick-title">{tileTitle}</span>
                    <span className="playlist-pick-kind">{tileKind}</span>
                  </button>
                );
              })}
            </div>
          )}
        </div>
      )}
    </div>
  );
};

/** Rust `str::trim` set (Pattern_White_Space), as the backend trims ids. */
const trimRustWs = rustTrim;

/** True when the playlist can be saved. Mirrors the backend (`save_playlist`):
 *  at least one item the mode actually allows — photos_only needs a photo
 *  draw, workshop_only needs a workshop item (mixed allows either) — plus
 *  its id rejections: a blank (after Rust trim) or >512-char workshop item
 *  id, or a >512-char playlist id, is refused. */
export const playlistIsValid = (p: Playlist) => {
  // Exception-safe: render sites call this on a possibly foreign-seeded
  // draft (non-string name/id, non-array items, throwing getters) — any
  // unreadable shape reads as invalid instead of throwing out of render.
  try {
    if (!p || typeof p !== 'object') return false;
    // Single snapshot of EVERY field this call judges (round-50): name,
    // playlistId, mode, interval, items (per-item kind/wallpaperId) and
    // transition (type/durationSeconds) are each read ONCE here — a
    // getter returning different values per read must not smuggle a
    // second spelling past the checks below (the round-49 snapshot
    // covered only mode/interval; name/id/items re-reads could still
    // judge a different playlist than the one validated).
    const nameRaw: unknown = p.name;
    const playlistIdRaw: unknown = p.playlistId;
    const modeSnapshot: unknown = p.mode;
    const intervalSnapshot: unknown = p.intervalSeconds;
    const itemsRaw: unknown = p.items;
    const rawTransition: unknown = p.transition;
    if (typeof nameRaw !== 'string' || typeof playlistIdRaw !== 'string') return false;
    if (!Array.isArray(itemsRaw)) return false;
    const name = trimRustWs(nameRaw);
    const playlistId = trimRustWs(playlistIdRaw);
    // Per-item plain snapshot: kind read once; wallpaperId read once
    // for workshop picks only (a photo draw never reads it, so a
    // throwing wallpaperId getter there stays valid as before). An
    // unreadable kind snapshots as an invalid sentinel item.
    // Length-bounded index loop BEFORE the cap check (round-55): the
    // snapshot length is read ONCE and an over-cap list refuses up front,
    // so a hostile/huge items array (a sparse length-1e9 array, a proxy
    // length) cannot spin the traversal before the cap verdict. Per-index
    // reads are guarded like the per-item kind reads below.
    let itemsLength: unknown;
    try { itemsLength = itemsRaw.length; } catch { return false; }
    if (typeof itemsLength !== 'number' || !Number.isFinite(itemsLength) || itemsLength < 0) return false;
    if (itemsLength > MAX_PLAYLIST_ITEMS) return false;
    const itemsCount = Math.floor(itemsLength);
    const items: Array<{ kind: unknown; wallpaperId: unknown }> = [];
    for (let itemIndex = 0; itemIndex < itemsCount; itemIndex += 1) {
      let rawItem: unknown;
      try { rawItem = itemsRaw[itemIndex]; } catch { rawItem = undefined; }
      let kind: unknown;
      try { kind = (rawItem as PlaylistItem | null)?.kind; } catch { kind = undefined; }
      let wallpaperId: unknown;
      if (kind === 'workshop') {
        try { wallpaperId = (rawItem as { wallpaperId?: unknown } | null)?.wallpaperId; } catch { wallpaperId = undefined; }
      }
      items.push({ kind, wallpaperId });
    }
    // Mode enum + interval shape are part of validity (the backend
    // rejects both): an unknown mode must not fall through to the
    // mixed branch, and a fractional/negative/non-finite interval
    // (a foreign-seeded draft) is unsavable even with items present.
    const modeValid = modeSnapshot === 'photos_only' || modeSnapshot === 'workshop_only' || modeSnapshot === 'mixed';
    const intervalOk = typeof intervalSnapshot === 'number'
      && Number.isFinite(intervalSnapshot)
      && Number.isInteger(intervalSnapshot)
      && intervalSnapshot >= 0;
    const modeOk = modeValid && (modeSnapshot === 'photos_only'
      ? items.some((i) => i.kind === 'photo_api_draw')
      : modeSnapshot === 'workshop_only'
        ? items.some((i) => i.kind === 'workshop')
        : items.length > 0);
    const idsOk = [...playlistId].length <= 512
      && items.every((item) => {
        // Only the two backend item kinds are savable: a photo draw, or
        // a workshop pick with a usable id. Any other kind (bogus,
        // missing, non-string) is invalid even in mixed mode — the
        // backend deserialize would reject the whole playlist.
        if (item.kind === 'photo_api_draw') return true;
        if (item.kind !== 'workshop') return false;
        if (typeof item.wallpaperId !== 'string') return false;
        const wallpaperId = trimRustWs(item.wallpaperId);
        return wallpaperId !== '' && [...wallpaperId].length <= 512;
      });
    // Transition shape (backend save parity): when present it must be
    // an object with a string type (unknown type strings fall back to
    // the liquid_glass default on save) and a finite numeric duration —
    // a string/array/null-ish transition or a non-numeric duration is
    // unsavable, not silently dropped here.
    let transitionOk = true;
    if (rawTransition !== undefined && rawTransition !== null) {
      if (!rawTransition || typeof rawTransition !== 'object' || Array.isArray(rawTransition)) {
        transitionOk = false;
      } else {
        const tr = rawTransition as { type?: unknown; durationSeconds?: unknown };
        const typeSnapshot: unknown = tr.type;
        const durationSnapshot: unknown = tr.durationSeconds;
        // Backend fallback parity (round-55): unknown transition TYPE
        // strings canonicalize to the liquid_glass default on save (only
        // a non-string type fails the backend's typed deserialize), so
        // any string type is savable here — legacy spellings included.
        const typeOk = typeof typeSnapshot === 'string';
        transitionOk = typeOk && typeof durationSnapshot === 'number' && Number.isFinite(durationSnapshot);
      }
    }
    return modeOk && intervalOk && idsOk && transitionOk && items.length <= MAX_PLAYLIST_ITEMS && name !== '' && [...name].length <= MAX_PLAYLIST_NAME_LENGTH;
  } catch { return false; }
};
