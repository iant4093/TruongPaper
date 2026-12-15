// src/store/useAppStore.ts
import { create } from 'zustand';
import { invoke } from '@tauri-apps/api/core';
import { emit, listen, type UnlistenFn } from '@tauri-apps/api/event';
import type {
  AppSettings,
  FilterMode,
  MonitorInfo,
  PhotoItem,
  GuestAvailability,
  PhotoStatus,
  PlaybackPauseChanged,
  Playlist,
  PublicCatalogAlbum,
  SavedAlbum,
  UniversalAdjustments,
  BackupImportSummary,
  WallpaperItem,
  WallpaperChangedPayload,
  WallpaperLoadedPayload,
  WallpaperDiagnosticsPayload,
  WallpaperErrorPayload,
  WallpaperPreset,
  WallpaperSource,
  WorkshopPreview,
  WorkshopDownloadSource,
  SteamDownloadProgress as IpcSteamDownloadProgress,
  QrMatrixPayload,
  Need2FaPayload,
  PolicyStatePayload,
} from '../types/ipc';
import { CancelledError, toast } from './feedback';
import { rustTrim } from '../lib/format';
import { adjustmentWriteKey, monitorVolumeWriteKey, propertyWriteKey, wallpaperWrites } from '../lib/writeQueue';

/**
 * The wire progress payload is the ipc.ts type (single source of truth,
 * including the `cancelled` state the Rust side emits); the store only
 * adds its UI-only preview image, kept from the preview dialog that
 * started the download.
 */
export interface SteamDownloadProgress extends IpcSteamDownloadProgress {
  /** Workshop preview image, kept from the preview dialog that started the download (UI only). */
  previewUrl?: string | null;
}

/** Workshop id -> preview image for downloads started from the preview dialog. */
const downloadPreviews = new Map<string, string>();
/** Workshop id -> source chosen for its last download, so Retry uses the same one (not Steam). */
const downloadSources = new Map<string, WorkshopDownloadSource>();

export interface Steam2FaPrompt {
  kind: 'totp' | 'email';
  prompt: string;
}

/** A wallpaper that failed to load on a display, shown until the next change there. */
export interface WallpaperLoadError {
  wallpaperId: string | null;
  message: string;
}

export function currentWallpaperForMonitor(
  monitor: MonitorInfo | undefined,
  wallpapers: WallpaperItem[],
  photoStatus: PhotoStatus | null,
) {
  // Per-half INDEPENDENT guards: `activeWallpaperId` and `monitorId` are
  // each read ONCE into captured locals under their OWN guard, and the
  // wallpaper half and the photo half compute in separate tries — a
  // throwing `monitorId` (photo-half) getter must not discard a valid
  // wallpaper, and a throwing `activeWallpaperId` must not discard a
  // valid photo.
  let capturedActiveWallpaperId: unknown;
  let activeWallpaperIdReadOk = true;
  try { capturedActiveWallpaperId = monitor?.activeWallpaperId; } catch {
    activeWallpaperIdReadOk = false;
    capturedActiveWallpaperId = undefined;
  }
  let wallpaper: WallpaperItem | undefined;
  // Whitespace-only ids read as ABSENT (rustTrim parity with the claim
  // snapshot/clearance normalization): they name no wallpaper, so the
  // wallpaper half stays empty and the photo half below is not suppressed.
  if (activeWallpaperIdReadOk && typeof capturedActiveWallpaperId === 'string' && rustTrim(capturedActiveWallpaperId) !== '') {
    try {
      wallpaper = wallpapers.find((item) => { try { return item.wallpaperId === capturedActiveWallpaperId; } catch { return false; } });
    } catch { wallpaper = undefined; }
  }
  let photo: PhotoStatus['currentPhotoByMonitor'][string] | undefined;
  try {
    let sourceKind: unknown;
    let sourceReadOk = true;
    try { sourceKind = monitor?.activeSource?.kind; } catch { sourceReadOk = false; sourceKind = undefined; }
    const byMonitor: unknown = ((): unknown => { try { return photoStatus?.currentPhotoByMonitor; } catch { return undefined; } })();
    let capturedMonitorId: unknown;
    let monitorIdReadOk = true;
    try { capturedMonitorId = monitor?.monitorId; } catch { monitorIdReadOk = false; capturedMonitorId = undefined; }
    photo = monitor && sourceReadOk && monitorIdReadOk
      && typeof capturedMonitorId === 'string' && capturedMonitorId.length > 0
      // Only a non-blank STRING active id suppresses the photo half: a
      // non-string (number/object/…), whitespace-only, or unreadable id
      // names no wallpaper, so it must not discard a valid photo either.
      && !(typeof capturedActiveWallpaperId === 'string' && rustTrim(capturedActiveWallpaperId) !== '')
      && sourceKind !== 'workshop' && sourceKind !== 'none'
      && byMonitor && typeof byMonitor === 'object'
      && Object.hasOwn(byMonitor, capturedMonitorId as string)
      ? (byMonitor as Record<string, PhotoStatus['currentPhotoByMonitor'][string]>)[capturedMonitorId as string]
      : undefined;
  } catch { photo = undefined; }
  return { wallpaper, photo };
}

export interface LoadOptions { light?: boolean }

/**
 * An Application wallpaper the user has not trusted yet, captured when a direct apply was
 * refused (see `applyMonitorSource`). The UI shows its confirmation prompt from this state:
 * "Run" calls `confirmApplicationTrust(wallpaperId)`, cancel calls `dismissUntrustedApplication()`.
 */
export interface PendingUntrustedApplication {
  wallpaperId: string;
  /** Display the apply targeted, so confirming replays the exact apply. */
  monitorId: string;
  source: WallpaperSource;
  /** Executable fingerprint captured when the apply was parked (`application_fingerprint`).
   *  Confirming passes it as `expectedFingerprint`, binding consent to those exact bytes. */
  fingerprint?: string | null;
  /** Same value under the backend argument name, for callers that read it from here. */
  expectedFingerprint?: string | null;
  /** Per-monitor apply seq that parked this prompt (internal): a newer apply for the
   *  same monitor supersedes it, so confirm/restore/promotion recheck it. */
  applySeq?: number;
  /** Parked via the backend probe for a locally-unknown wallpaper (internal). */
  probeParked?: boolean;
}

export interface AppState {
  photoStatus: PhotoStatus | null;
  publicCatalog: PublicCatalogAlbum[];
  savedAlbums: SavedAlbum[];
  wallpapers: WallpaperItem[];
  /** False until the first `refreshAll` finishes. */
  loaded: boolean;
  /** The last `refreshAll` failed (cleared by the next success). */
  loadFailed: boolean;
  monitors: MonitorInfo[];
  selectedMonitorId: string | null;
  selectedWallpaperId: string | null;
  selectedPhotoSource: boolean;
  /** Playlist whose details are open (exclusive with the two above). */
  selectedPlaylistId: string | null;
  playlists: Playlist[];
  /** True only after a full load's `playlist_list` succeeded (false when it failed). */
  playlistsLoaded: boolean;
  /** True once a full load's soft `photo_list_albums` read has settled (success or caught soft-failure). */
  savedAlbumsLoaded: boolean;
  /** True when the last settled full load's `photo_list_albums` soft-failed (caught null). */
  albumsLoadFailed: boolean;
  /** True once a full load's soft `wallpaper_list_presets` read has settled (success or caught soft-failure). */
  presetsLoaded: boolean;
  /** True when the last settled full load's `wallpaper_list_presets` soft-failed (caught null). */
  presetsLoadFailed: boolean;
  settings: AppSettings | null;
  systemPowerReasons: string[];
  policyStateByMonitor: Record<string, string>;
  presetsByWallpaper: Record<string, WallpaperPreset[]>;
  /** Load failures keyed by monitorId (`wallpaper://error`). */
  wallpaperErrors: Record<string, WallpaperLoadError>;
  /** Scene report messages keyed by wallpaperId (`wallpaper://diagnostics`). */
  diagnosticsByWallpaper: Record<string, string[]>;
  /** Last failed property/adjustment write, shown by Studio. */
  writeError: string | null;
  dismissWallpaperError: (monitorId: string) => void;
  dismissWriteError: () => void;
  /** Truthy while an untrusted Application apply waits for the user's confirmation. */
  pendingUntrustedApplication: PendingUntrustedApplication | null;
  /** Trust the pending Application wallpaper (`application_set_trusted`), then apply it. No-op when nothing matches. */
  confirmApplicationTrust: (wallpaperId: string) => Promise<void>;
  /** Drop the pending Application confirmation without trusting or applying anything. */
  dismissUntrustedApplication: () => void;
  /**
   * Report a failed debounced write and re-sync the library from the backend, preserving
   * unrelated items whose own writes are still pending. `wallpaperId` names the failed item
   * when the caller knows it (informational; pending edits are preserved regardless).
   */
  recoverFromWriteError: (error: unknown, wallpaperId?: string) => Promise<void>;

  inspectedWorkshop: WorkshopPreview | null;
  /** GGNetwork (third-party mirror) availability by Workshop id; absent = not checked yet. */
  guestAvailability: Record<string, GuestAvailability>;
  downloadsById: Record<string, SteamDownloadProgress>;
  authModalOpen: boolean;
  qrMatrix: boolean[][] | null;
  need2Fa: Steam2FaPrompt | null;
  steamAuthError: string | null;
  /** Saved Steam account name; null when signed out. */
  steamAccount: string | null;
  /** True while a sign-in runs. QR and 2FA events from other runs are ignored. */
  steamSigningIn: boolean;
  /** Attempt token of the sign-in that set `steamSigningIn` (0 = none started through
   *  the store actions). QR/2FA listeners require it to match the live attempt, so
   *  events from a cancelled/closed attempt stay dropped even if signing-in state is
   *  later re-seeded without starting a new attempt. */
  steamLoginAttempt: number;
  /** `light` is for the tray popover: no playlists, albums, presets or migration. */
  initAppListeners: (options?: LoadOptions) => Promise<UnlistenFn>;
  refreshAll: (options?: LoadOptions) => Promise<void>;
  /** Cheap refresh for the tray popover: only the display list and photo status. */
  refreshLive: () => Promise<void>;
  rotateNextPhoto: (monitorId?: string) => Promise<void>;
  triggerPhotoRefill: () => Promise<void>;
  /** Offline mode: try the photo service again right now. */
  retryPhotoNow: () => Promise<void>;
  fetchPublicCatalog: () => Promise<PublicCatalogAlbum[]>;
  addAlbum: (urlOrSlug: string, displayName?: string) => Promise<SavedAlbum>;
  toggleAlbum: (albumSlug: string, enabled: boolean) => Promise<void>;
  removeAlbum: (albumSlug: string) => Promise<void>;
  setPhotoFilter: (mode: FilterMode, featuredOnly: boolean) => Promise<void>;
  setPhotoFavorite: (photoId: string, favorite: boolean) => Promise<void>;
  applyFavoritePhoto: (monitorId: string, photoId: string) => Promise<void>;
  blacklistAndSkipPhoto: (photoId: string) => Promise<void>;
  setCacheLimit: (maxBytes: number) => Promise<void>;
  clearPhotoCache: () => Promise<void>;
  resetPhotoHistory: (albumSlug?: string) => Promise<void>;

  inspectWorkshopUrl: (urlOrId: string) => Promise<WorkshopPreview>;
  closeWorkshopPreview: () => void;
  downloadWorkshopItem: (urlOrId: string, source?: WorkshopDownloadSource) => Promise<void>;
  syncLocalSteamFolders: () => Promise<void>;
  loadGuestAvailability: (workshopIds: string[]) => Promise<void>;
  importLocalWallpaper: (path: string) => Promise<WallpaperItem>;
  /** Stop a running Workshop download. */
  /** Resolves to false when no download is registered for the id (not started yet, or already over). */
  cancelWorkshopDownload: (workshopId: string) => Promise<boolean>;
  deleteWallpaper: (wallpaperId: string) => Promise<void>;
  setWallpaperFavorite: (wallpaperId: string, favorite: boolean) => Promise<void>;
  dismissDownload: (workshopId: string) => void;
  deletePlaylist: (playlistId: string) => Promise<void>;
  exportBackup: (path: string) => Promise<void>;
  importBackup: (path: string) => Promise<BackupImportSummary>;
  openSteamAuthModal: () => void;
  closeSteamAuthModal: () => void;
  startSteamQrLogin: () => Promise<void>;
  submitSteamCredentials: (username: string, password: string) => Promise<void>;
  submitSteam2FaCode: (code: string) => Promise<void>;
  steamLogout: () => Promise<void>;

  selectMonitor: (monitorId: string) => void;
  selectWallpaper: (wallpaperId: string | null) => void;
  selectPhotoSource: () => void;
  selectPlaylist: (playlistId: string) => void;
  /** Next photo or next playlist item on a display. */
  playbackNext: (monitorId: string) => Promise<void>;
  applyMonitorSource: (monitorId: string, source: WallpaperSource) => Promise<void>;
  updateWallpaperProperty: (wallpaperId: string, key: string, value: string | number | boolean) => Promise<void>;
  updateWallpaperAdjustments: (wallpaperId: string, adjustments: UniversalAdjustments) => Promise<void>;
  /** Local-only optimistic updates (used by PropertyInspector, which invokes the backend itself). */
  setLocalWallpaperProperty: (wallpaperId: string, key: string, value: string | number | boolean) => void;
  setLocalWallpaperAdjustments: (wallpaperId: string, adjustments: UniversalAdjustments) => void;
  savePreset: (wallpaperId: string, presetName: string) => Promise<WallpaperPreset>;
  applyPreset: (wallpaperId: string, presetId: string) => Promise<void>;
  setPlaybackPaused: (paused: boolean, monitorId?: string) => Promise<void>;
  savePlaylist: (playlist: Playlist) => Promise<Playlist>;
  updateSettings: (partial: Partial<AppSettings>) => Promise<void>;
  exportPlaylists: (path: string, contents: string) => Promise<void>;
}

// Albums and presets live in the backend (`photo_list_albums`, `wallpaper_list_presets`).
// Application trust also lives in the backend (`application_is_trusted` /
// `application_set_trusted`, keyed to the executable fingerprint and enforced at spawn);
// the store only surfaces `pendingUntrustedApplication` for the views to confirm.

// These localStorage keys are older mirrors, read once to move albums the backend lacks.
const LEGACY_ALBUMS_KEY = 'truongpaper.savedAlbums';
const LEGACY_PRESETS_KEY = 'truongpaper.presets';
const MIGRATED_KEY = 'truongpaper.backendListsMigrated';
const SELECTED_MONITOR_KEY = 'truongpaper.selectedMonitor';
/** Cross-window event keeping Studio and the tray popover on the same display. */
export const SELECTED_MONITOR_EVENT = 'ui://selected-monitor';
/** Counts sign-in attempts so a replaced attempt cannot change the sign-in window. */
let steamLoginRun = 0;
/** Per-monitor apply counters, so a slow older apply on one display cannot discard a
 *  newer apply's display list for a different display. */
const applySeqByMonitor = new Map<string, number>();
/** The sign-in attempt currently allowed to publish QR/2FA events (0 = none). Set at
 *  login start, cleared on close/complete; events carry no run id, so this is the
 *  best-effort gate together with `steamSigningIn` + `authModalOpen`. */
let activeSteamLoginAttempt = 0;
/** Counts settings writes so only the newest one may overwrite local settings. */
let settingsSeq = 0;
/** The in-flight backend login cancellation, if any: a new sign-in attempt must await
 *  its settle before publishing its attempt token, or untagged QR/2FA events from the
 *  still-dying previous attempt would pass the new attempt's gate. */
let steamLoginCancelPromise: Promise<void> | null = null;

function cancelSteamLoginBackend(): Promise<void> {
  if (!steamLoginCancelPromise) {
    const run = (async () => {
      try { await invoke('steam_cancel_login'); } catch { /* the attempt is dead either way */ }
    })();
    steamLoginCancelPromise = run;
    void run.finally(() => { if (steamLoginCancelPromise === run) steamLoginCancelPromise = null; });
  }
  return steamLoginCancelPromise;
}

/** Fingerprints match only when the FULL captured fingerprint is identical — the
 *  executable path, every companion-library segment, and the exe `sha256:` segment
 *  together. Comparing bare hex alone would treat a swapped companion DLL (or a
 *  different executable path) at the same exe bytes as the reviewed program. */
function fingerprintMatches(captured: string, other: string): boolean {
  return rustTrim(captured) === rustTrim(other);
}

/** Canonical Application-type classifier, mirroring the backend: Rust-trim
 *  the stored type, then ASCII-case-fold (A–Z only — NEVER JS `toLowerCase()`,
 *  which also folds non-ASCII code points the backend keeps distinct). The
 *  backend accepts `"Application"` / `" Application "` as an Application
 *  wallpaper, so an exact `type === 'application'` gate misses those
 *  spellings locally: the apply would skip the trust park and the backend
 *  would then refuse it at spawn with no prompt. Every exact application
 *  check in this store must go through this classifier. */
export function isApplicationWallpaperType(type: unknown): boolean {
  return typeof type === 'string'
    && rustTrim(type).replace(/[A-Z]/g, (c) => c.toLowerCase()) === 'application';
}
/** Ordering token for cross-window selected-monitor events; older tokens lose. */
let selectedMonitorSeq = 0;
/** Highest selected-monitor token applied in this window. */
let appliedSelectedMonitorSeq = 0;
/** Monitor of the last applied selected-monitor token (equal-seq re-emits carrying a
 *  DIFFERENT monitor still apply; equal-seq same-monitor echoes are dropped). */
let appliedSelectedMonitorId: string | null = null;
/** Writes not yet confirmed; `settings://changed` must not flicker the optimistic value. */
let settingsInFlight = 0;
/** Last span-unsupported message, so one load on several displays shows it once. */
let lastSpanToast = { key: '', at: 0 };

function readJson<T>(key: string, fallback: T): T {
  try {
    if (typeof localStorage === 'undefined') return fallback;
    const raw = localStorage.getItem(key);
    return raw ? (JSON.parse(raw) as T) : fallback;
  } catch {
    return fallback;
  }
}

function writeJson(key: string, value: unknown): void {
  try {
    if (typeof localStorage !== 'undefined') localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Storage full or unavailable: the in-memory store remains authoritative.
  }
}

function readSelectedMonitor(): string | null {
  const stored = readJson<string | null>(SELECTED_MONITOR_KEY, null);
  return typeof stored === 'string' ? stored : null;
}

/** Mint the next cross-window selected-monitor token: never blindly `Date.now()` —
 *  always past both this window's last minted token AND the last token applied from
 *  another window, so a re-emit (init restore, tray rebuild, disconnect repair)
 *  cannot land at or below a peer's already-applied seq and be dropped there.
 *  All emits (explicit selection, landing repairs, init restore) go through this
 *  one mint. RESIDUAL equal-seq risk (unfixable without a protocol change — the
 *  backend compares the numeric seq only): two windows minting in the same
 *  millisecond for DIFFERENT monitors produce equal seqs; both sides then apply
 *  last-arriving, which can leave the two windows showing each other's selection
 *  (a swap) until the next selection. A `[timestamp, windowId]` pair token would
 *  close this but needs a backend protocol change. */
function mintSelectedMonitorSeq(): number {
  selectedMonitorSeq = Math.max(Date.now(), selectedMonitorSeq + 1, appliedSelectedMonitorSeq + 1);
  appliedSelectedMonitorSeq = selectedMonitorSeq;
  return selectedMonitorSeq;
}

/** Emit a selected-monitor change (the `selectMonitor` broadcast path, without its
 *  same-id early return): the token counts as applied here first, so our own echo
 *  is dropped by the listener's equal-seq same-monitor rule. */
function emitSelectedMonitorSelection(monitorId: string): void {
  appliedSelectedMonitorId = monitorId;
  try {
    const seq = mintSelectedMonitorSeq();
    void emit(SELECTED_MONITOR_EVENT, { monitorId, seq }).catch(() => {});
  } catch {
    // No Tauri event bridge (plain browser): single window, nothing to sync.
  }
}

/** SQLite text ordering is on UTF-8 bytes (`memcmp`): BINARY compares those
 *  bytes directly, and NOCASE folds ASCII A–Z first, then compares the folded
 *  UTF-8 bytes. JS `<` compares UTF-16 code units instead, which flips the
 *  order of astral characters (lead surrogates U+D800–U+DBFF) against BMP
 *  characters at/after U+E000 — UTF-8 puts every astral code point (0xF0…)
 *  after every BMP one (≤0xEF…). Encode and compare bytes so local order
 *  never jumps on a backend refresh. */
const utf8Encoder = new TextEncoder();
function compareUtf8Bytes(a: string, b: string): number {
  const aa = utf8Encoder.encode(a);
  const bb = utf8Encoder.encode(b);
  const n = Math.min(aa.length, bb.length);
  for (let i = 0; i < n; i += 1) {
    if (aa[i] !== bb[i]) return aa[i] - bb[i];
  }
  return aa.length - bb.length;
}

/** Compare by Unicode code points (not UTF-16 code units): spreading yields
 *  one string per code point, so an astral character compares by its full
 *  code point against BMP characters instead of by its lead surrogate. This
 *  matches Rust `String`/`BTreeMap` ordering of raw keys. */
function compareCodePoints(a: string, b: string): number {
  const aa = [...a];
  const bb = [...b];
  const n = Math.min(aa.length, bb.length);
  for (let i = 0; i < n; i += 1) {
    const diff = (aa[i].codePointAt(0) ?? 0) - (bb[i].codePointAt(0) ?? 0);
    if (diff !== 0) return diff;
  }
  return aa.length - bb.length;
}

/** SQLite `COLLATE NOCASE` comparison: ASCII-only case folding (A–Z), then
 *  UTF-8 byte order — mirrors the mock's `compareNoCase`. (NOT `localeCompare`
 *  with base sensitivity: that folds accents/case Unicode-wide, so e.g. `Éclair`
 *  would sort next to `e…` locally while the backend's ASCII fold puts it after
 *  `z`, and the order would jump on every refresh.) */
function compareNoCaseAscii(a: string, b: string): number {
  const aa = a.replace(/[A-Z]/g, (c) => c.toLowerCase());
  const bb = b.replace(/[A-Z]/g, (c) => c.toLowerCase());
  return compareUtf8Bytes(aa, bb);
}

/** BINARY (UTF-8 byte order) id tie-break, mirroring the backend id-column order. */
function compareIdsBinary(a: string, b: string): number {
  return compareUtf8Bytes(a, b);
}

/** Guarded single `wallpaperId` read: a throwing getter, a revoked proxy,
 *  or a null/primitive entry degrades to `undefined` (no match) instead of
 *  escaping a publish/merge pass. The value is read ONCE per call, so a
 *  per-read-varying getter can never pair one read's id with another's. */
function safeWallpaperId(entry: unknown): unknown {
  try {
    if (!entry || typeof entry !== 'object') return undefined;
    return (entry as { wallpaperId?: unknown }).wallpaperId;
  } catch { return undefined; }
}

const wallpaperEntryMatchesId = (entry: unknown, id: unknown): boolean => {
  try { return safeWallpaperId(entry) === id; } catch { return false; }
};

/** Per-field safe shallow copy: each own enumerable field is read under its
 *  OWN guard, so a hostile entry (one throwing field getter, a proxy whose
 *  spread would abort) still yields a copy carrying every READABLE field
 *  instead of aborting the caller's landing/optimistic write. Unreadable
 *  fields are dropped from the copy; a non-object entry copies to `{}`.
 *  Each field is read ONCE, so per-read-varying getters cannot pair a
 *  verdict read with a different value read. */
function safeShallowCopy(entry: unknown): Record<string, unknown> {
  const snap: Record<string, unknown> = {};
  try {
    if (!entry || (typeof entry !== 'object' && typeof entry !== 'function')) return snap;
    let keys: string[] = [];
    try { keys = Object.keys(entry as Record<string, unknown>); } catch { keys = []; }
    for (const key of keys) {
      try { snap[key] = (entry as Record<string, unknown>)[key]; } catch { /* drop the unreadable field */ }
    }
  } catch { /* the partial copy stands */ }
  return snap;
}

/** Property name from a write key sliced at its `prop:<id>:` prefix:
 *  `propertyWriteKey` keys are separator-terminated, so the trailing `:`
 *  is stripped (older unterminated keys slice cleanly either way). */
function propKeyFromSlicedWriteKey(sliced: string): string {
  return sliced.endsWith(':') ? sliced.slice(0, -1) : sliced;
}

/** Backend list order for the library (`ORDER BY title COLLATE NOCASE, wallpaper_id`). */
export function compareWallpapers(a: WallpaperItem, b: WallpaperItem): number {
  // Per-field guarded reads: a hostile entry (throwing `title`/`wallpaperId`
  // getter, null/primitive) degrades that field to '' instead of throwing
  // out of a sort/compare inside a publish `set`.
  const safeField = (entry: unknown, key: 'title' | 'wallpaperId'): string => {
    try {
      const value: unknown = (entry as { [k: string]: unknown } | null | undefined)?.[key];
      return typeof value === 'string' ? value : '';
    } catch { return ''; }
  };
  return compareNoCaseAscii(safeField(a, 'title'), safeField(b, 'title'))
    || compareIdsBinary(safeField(a, 'wallpaperId'), safeField(b, 'wallpaperId'));
}

/** Backend list order for playlists (`ORDER BY name COLLATE NOCASE, playlist_id`). */
export function comparePlaylists(a: Playlist, b: Playlist): number {
  return compareNoCaseAscii(a.name ?? '', b.name ?? '')
    || compareIdsBinary(a.playlistId ?? '', b.playlistId ?? '');
}

/** Backend list order for albums (`ORDER BY added_at, album_slug`, oldest first). */
export function compareSavedAlbums(a: SavedAlbum, b: SavedAlbum): number {
  // The slug column sorts BINARY in SQLite (byte order on UTF-8), so the
  // tie-break is a UTF-8 byte compare (`compareIdsBinary`), NOT
  // `localeCompare`, whose locale collation would reorder equal-`addedAt`
  // mixed-case/non-ASCII slugs on the next refresh.
  return (a.addedAt ?? 0) - (b.addedAt ?? 0)
    || compareIdsBinary(a.albumSlug ?? '', b.albumSlug ?? '');
}

/**
 * The value the backend `sanitize_settings` (state.rs + core `sanitize`)
 * stores for one settings field, for the fields sanitize canonicalizes.
 * The rollback intended-check in `updateSettings` must compare the re-read
 * against THIS, not the verbatim patch value: e.g. the ColorPicker emits an
 * uppercase `photoSchemeColor` while the backend stores lowercase
 * `#rrggbb`, and legacy transition/battery spellings canonicalize to their
 * modern names — a verbatim compare falsely rejects a landed write when the
 * first verification read transiently fails. Mirrors the mock's
 * `sanitizeMockSettings` field rules. Callers must filter the patch to
 * [`KNOWN_APP_SETTINGS_KEYS`] first: the backend merge ignores non-`AppSettings`
 * keys, so canonicalizing one verbatim would false-fail the rollback
 * intended-check forever and poison the synthesized `confirmedSettings`.
 */
const KNOWN_APP_SETTINGS_KEYS: ReadonlySet<string> = new Set([
  'rotationIntervalSeconds', 'transitionType', 'transitionDurationSeconds',
  'skipMismatchedOrientation', 'defaultFitMode', 'exhaustionAutoReset',
  'maxPhotoCacheBytes', 'fpsCap', 'qualityPreset', 'pauseOnFullscreen',
  'pauseOnMaximized', 'batteryPolicy', 'launchAtLogin', 'syncLockScreen',
  'multiMonitorMode', 'nextHotkey', 'pauseHotkey', 'renderGpu',
  'adjustWindowsColor', 'photoDownloadsPerDay', 'photoShowTime',
  'photoShowAlbum', 'photoShowExif', 'photoCaptionByMonitor', 'photoSchemeColor',
]);

/**
 * Sentinel for a patch field that JSON serialization OMITS entirely
 * (`undefined`/function/symbol value, or a `toJSON` returning `undefined`):
 * the backend never receives the key, so it keeps the old stored value.
 * Callers must OMIT the field from the canonical patch (never assign this
 * sentinel, and never assign `undefined` in its place).
 */
const SETTINGS_WIRE_OMITTED: unique symbol = Symbol('settingsPatchWireOmitted');

/**
 * The WIRE form of one patch field: Tauri serializes the patch as JSON
 * before the backend sees it, so a boxed primitive (`new String(...)`,
 * `new Number(...)`, `new Boolean(...)`) or a value carrying `toJSON`
 * reaches the backend as its JSON form, not as the object read here.
 * Round-tripping `{ [key]: value }` through JSON passes the proper field
 * key to any `toJSON` (exactly as serializing the whole patch would for
 * this field) and unwraps boxed primitives, so the switch below decides
 * canonicalization by the wire values for EVERY field, not only the
 * caption map. A field JSON drops returns `SETTINGS_WIRE_OMITTED`; a value
 * JSON cannot serialize at all (circular/BigInt/a throwing `toJSON`) falls
 * back to the pre-round-trip value, preserving the previous behavior.
 */
function wireSettingsPatchValue(key: string, value: unknown): unknown {
  try {
    const text = JSON.stringify({ [key]: value });
    if (text === undefined) return value;
    const parsed = JSON.parse(text) as Record<string, unknown>;
    return Object.hasOwn(parsed, key) ? parsed[key] : SETTINGS_WIRE_OMITTED;
  } catch { return value; }
}

/**
 * The single snapshot of a caller's patch for one `updateSettings` run:
 * the top-level fields are read ONCE into a plain object (the caller's
 * getters are guarded by the caller's try — a throwing getter still
 * rejects the write through the normal rollback path), then the whole
 * patch is JSON round-tripped first — as `{ settings: patch }`, exactly
 * the shape Tauri serializes — so boxed/`toJSON` field values (and a
 * patch-level `toJSON`) become their wire forms and JSON-dropped fields
 * (undefined/function/symbol, `toJSON` → undefined) are omitted before
 * any canonicalization. Downstream code reads ONLY this snapshot, never
 * the caller's object again, so a per-read-varying getter can never pair
 * one read's value with another read's decision. A patch JSON cannot
 * serialize at all (circular/BigInt/throwing `toJSON`) falls back to the
 * plain snapshot, preserving the previous field-read behavior there.
 */
function snapshotSettingsPatch(partial: Partial<AppSettings>): Partial<AppSettings> {
  const raw = { ...partial } as Record<string, unknown>;
  try {
    const text = JSON.stringify({ settings: raw });
    if (text === undefined) return raw as Partial<AppSettings>;
    const parsed = JSON.parse(text) as Record<string, unknown>;
    const wire = parsed.settings;
    return wire && typeof wire === 'object' && !Array.isArray(wire)
      ? wire as Partial<AppSettings>
      : raw as Partial<AppSettings>;
  } catch { return raw as Partial<AppSettings>; }
}

/** Guarded spread of a settings value: a base whose getter throws (or a
 *  hostile proxy) must never escape a rollback/synthesis spread into the
 *  caller's catch. The plain spread is tried first; on throw, each own
 *  key is copied under its own guard (unreadable fields drop from the
 *  copy) so the result is always a plain, safely-readable object. */
function guardedSettingsSpread(base: AppSettings): AppSettings {
  try { return { ...base }; } catch { /* per-key guarded copy below */ }
  const out: Record<string, unknown> = {};
  try {
    for (const key of Object.keys(base)) {
      try { out[key] = (base as unknown as Record<string, unknown>)[key]; } catch { /* unreadable field drops */ }
    }
  } catch { return out as unknown as AppSettings; }
  return out as unknown as AppSettings;
}

/**
 * The value the backend `sanitize_settings` stores for one field, decided
 * by its WIRE form (see `wireSettingsPatchValue`): returns
 * `SETTINGS_WIRE_OMITTED` when the field never reaches the backend, which
 * callers turn into "omit the key from the canonical patch".
 */
function canonicalizeSettingsPatchValue(key: string, value: unknown): unknown {
  const wireValue = wireSettingsPatchValue(key, value);
  if (wireValue === SETTINGS_WIRE_OMITTED) return SETTINGS_WIRE_OMITTED;
  value = wireValue;
  switch (key) {
    case 'photoSchemeColor': {
      if (typeof value !== 'string') return value;
      // `PhotoSchemeColor::parse().to_setting()`: Rust-trim, case-fold "auto",
      // bare/#-prefixed 6-digit hex → lowercase `#rrggbb`, else ''.
      const raw = rustTrim(value);
      if (/^auto$/i.test(raw)) return 'auto';
      const hex = raw.startsWith('#') ? raw.slice(1) : raw;
      return /^[0-9a-fA-F]{6}$/.test(hex) ? `#${hex.toLowerCase()}` : '';
    }
    case 'transitionType':
      if (value === 'smooth_crossfade') return 'crossfade';
      if (value === 'liquid_glass_morph') return 'liquid_glass';
      return value === 'crossfade' || value === 'blur_dissolve' || value === 'liquid_glass'
        ? value : 'liquid_glass';
    case 'batteryPolicy':
      if (value === 'continue') return 'continue_playing';
      return value === 'continue_playing' || value === 'pause_animations' || value === 'switch_to_photo'
        ? value : 'pause_animations';
    case 'defaultFitMode':
      return value === 'fill' || value === 'fit_blur' || value === 'fit_black' || value === 'stretch'
        ? value : 'fill';
    case 'qualityPreset':
      return value === 'low' || value === 'medium' || value === 'high' || value === 'ultra'
        ? value : 'high';
    case 'multiMonitorMode':
      return value === 'independent' || value === 'span' || value === 'clone' ? value : 'independent';
    case 'fpsCap':
      return value === 'display_native' || value === 30 || value === 60 || value === 120 ? value : 60;
    case 'rotationIntervalSeconds':
      return typeof value === 'number' && value !== 0
        ? Math.min(24 * 3600, Math.max(5 * 60, value)) : value;
    case 'maxPhotoCacheBytes':
      return typeof value === 'number'
        ? Math.min(10 * 1024 * 1024 * 1024, Math.max(100 * 1024 * 1024, value)) : value;
    case 'photoDownloadsPerDay':
      return typeof value === 'number' && value > 0 ? Math.min(50, value) : value;
    case 'transitionDurationSeconds': {
      // Stored as Rust f32 clamped to 0.3..=3.0 (default 1.2 when non-finite).
      // Backend conversion is a Rust f64->f32 cast (round-to-nearest-even):
      // only magnitudes at/past the RTN boundary (f32::MAX + 2^103, where
      // `Math.fround` itself yields ±Infinity) become a non-finite f32 and
      // take the 1.2 default. Every finite fround result — including
      // f32::MAX itself, and |value| slightly past f32::MAX that still
      // rounds to it — clamps to 0.3..3.0; the boundary test is on the
      // rounded value, so negative magnitudes past the boundary default
      // exactly like positive ones (sign preserved in the fround check).
      if (typeof value !== 'number') return Math.fround(1.2);
      const rounded = Math.fround(value);
      return Number.isFinite(rounded)
        ? Math.min(3, Math.max(Math.fround(0.3), rounded)) : Math.fround(1.2);
    }
    case 'nextHotkey':
    case 'pauseHotkey':
      // `settings_update` rejects a raw accelerator over 64 code points
      // outright ("Shortcut is too long") BEFORE sanitize's trim/truncate
      // ever runs, so an overlong intended value can never be what the
      // backend stores: return it verbatim (a >64-char string matches no
      // stored value) instead of truncate-comparing, which would falsely
      // resolve a rejected write whose truncated form equals the old one.
      // Within the cap, sanitize stores the Rust-trimmed accelerator.
      return typeof value === 'string'
        ? ([...value].length > 64 ? value : rustTrim(value))
        : value;
    case 'renderGpu': {
      if (typeof value !== 'string') return value;
      const adapterName = value.startsWith('adapter:') ? value.slice('adapter:'.length) : null;
      const valid = value === 'auto' || value === 'integrated' || value === 'dedicated'
        || (adapterName !== null && rustTrim(adapterName).length > 0 && [...adapterName].length <= 200);
      return valid ? value : 'auto';
    }
    case 'photoCaptionByMonitor': {
      // A null map is what the backend stores as `{}` (its JSON null reads
      // as an absent/empty map): canonicalize it to `{}` instead of passing
      // it verbatim, or the rollback intended-check falsely rejects a
      // landed write and the synthesis poisons `confirmedSettings` with null.
      if (value === null) return {};
      // Non-object forms (scalar/array) read as `{}` backend-side (the
      // `deserialize_any` visitor's seq/scalar arms drain to an empty map),
      // never verbatim — returning them would falsely reject a landed write.
      if (!value || typeof value !== 'object' || Array.isArray(value)) return {};
      // Tauri `invoke` serializes the patch as JSON before the backend sees
      // it: a part (or a part FIELD) carrying `toJSON` — or a boxed wrapper
      // like `new Boolean(true)` — reaches the backend as its JSON form,
      // not as the object read here. Round-trip the whole map through JSON
      // first (honoring `toJSON` on the map, each part, array elements and
      // field values, with the proper property key, and unwrapping boxed
      // primitives) so the canonical form below is decided by the WIRE
      // values. A value JSON cannot serialize at all (circular/BigInt/a
      // throwing `toJSON`) falls back to the pre-round-trip entries,
      // preserving the previous field-read behavior there.
      const jsonWireValue = (input: unknown): unknown => {
        try {
          const text = JSON.stringify(input);
          return text === undefined ? undefined : JSON.parse(text) as unknown;
        } catch { return input; }
      };
      const wireValue = jsonWireValue(value);
      if (wireValue === null) return {};
      // A `toJSON`-produced scalar/array/null reaches the backend in that
      // wire form, whose caption arms likewise read as `{}`.
      if (!wireValue || typeof wireValue !== 'object' || Array.isArray(wireValue)) return {};
      const wireEntries = Object.entries(wireValue as Record<string, unknown>);
      // Backend `settings_update` merges the patch through a
      // `serde_json::Value` map (a `BTreeMap` without `preserve_order`), so
      // the deserializer sees the caption entries in SORTED RAW-key order,
      // not JS wire order. Sort the raw keys by code point first, making
      // this canonical form match the backend's capped/deduped result.
      const sortedWireEntries = [...wireEntries].sort(([a], [b]) => compareCodePoints(a, b));
      // Core sanitize/deserialize order: iterate in that sorted-raw-key
      // order, Rust-trim each key, and drop keys that are blank after trimming,
      // overlong (>256 code points after trimming), or carry a control
      // character after trimming. Trimmed duplicates dedupe to one entry:
      // the FIRST valid occurrence wins (core deserializer `contains_key`
      // guard) — and the 64 cap counts DISTINCT
      // valid trimmed keys in that order. Entries whose value JSON-drops
      // on the wire (`undefined`/function/symbol) never reach the backend
      // map at all, so they must not count toward the 64 cap — counting
      // them falsely rejects a landed write (a surviving 65th entry the
      // backend kept looks truncated) and poisons the synthesized
      // `confirmedSettings` with the truncated map. Missing caption parts
      // default to false.
      const byTrimmedKey = new Map<string, unknown>();
      for (const [k, parts] of sortedWireEntries) {
        if (parts === undefined || typeof parts === 'function' || typeof parts === 'symbol') continue;
        const trimmedKey = rustTrim(k);
        if (!trimmedKey || [...trimmedKey].length > 256 || /[\u0000-\u001f\u007f-\u009f]/.test(trimmedKey)) continue;
        // Seq-form parts (`[time, album, exif]`, the backend tuple
        // spelling) map by index; object-form parts by field name.
        // Mapping an array through the object fields alone read every
        // part as all-false, falsely rejecting the landed write.
        const mapped = Array.isArray(parts)
          ? { time: parts[0] === true, album: parts[1] === true, exif: parts[2] === true }
          : (() => {
            const p = parts && typeof parts === 'object' ? parts as Record<string, unknown> : {};
            return { time: p.time === true, album: p.album === true, exif: p.exif === true };
          })();
        if (!byTrimmedKey.has(trimmedKey)) byTrimmedKey.set(trimmedKey, mapped);
      }
      return Object.fromEntries([...byTrimmedKey.entries()].slice(0, 64));
    }
    default:
      return value;
  }
}

/** Settings fields the backend stores as Rust `f32`. Their JSON wire form is
 *  the SHORTEST repr that round-trips the f32 (`1.2`), while
 *  `canonicalizeSettingsPatchValue` yields the f32 widened to a JS double
 *  (`Math.fround(1.2) === 1.2000000476837158`): compared verbatim those never
 *  match for non-dyadic values, so the rollback intended-check falsely
 *  rejects a landed write. Compare these fields by `fround` on BOTH sides
 *  (never by canonicalizing the re-read, which would collapse distinct
 *  invalid values onto one default). */
const F32_SETTINGS_KEYS: ReadonlySet<string> = new Set(['transitionDurationSeconds']);

/** Structural equality for JSON-shaped settings values (key order ignored). */
function jsonValueEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (Array.isArray(a) || Array.isArray(b)) {
    return Array.isArray(a) && Array.isArray(b)
      && a.length === b.length
      && a.every((item, i) => jsonValueEqual(item, b[i]));
  }
  if (a && b && typeof a === 'object' && typeof b === 'object') {
    const aKeys = Object.keys(a);
    const bKeys = Object.keys(b);
    return aKeys.length === bKeys.length
      && aKeys.every((key) => Object.hasOwn(b, key)
        && jsonValueEqual((a as Record<string, unknown>)[key], (b as Record<string, unknown>)[key]));
  }
  return false;
}

/**
 * Insert `item` at its sorted position in an already-sorted list. Existing items keep
 * their identity and relative order, so a backend-ordered list stays backend-ordered
 * (code that reads the store list directly can rely on that order).
 */
function insertSorted<T>(list: T[], item: T, compare: (a: T, b: T) => number): T[] {
  const at = list.findIndex((existing) => compare(item, existing) < 0);
  return at === -1 ? [...list, item] : [...list.slice(0, at), item, ...list.slice(at)];
}

/** Drop any item with `item`'s id, then insert it at its sorted position. */
export function upsertWallpaper(list: WallpaperItem[], item: WallpaperItem): WallpaperItem[] {
  // Guarded per-entry id reads: an existing entry whose `wallpaperId`
  // getter throws reads as a non-match (kept) instead of aborting the
  // upsert inside a publish `set`.
  let itemId: unknown;
  try { itemId = (item as { wallpaperId?: unknown } | null | undefined)?.wallpaperId; } catch { itemId = undefined; }
  const kept = (Array.isArray(list) ? list : []).filter((w) => {
    try { return safeWallpaperId(w) !== itemId; } catch { return true; }
  });
  return insertSorted(kept, item, compareWallpapers);
}

export function upsertPlaylist(list: Playlist[], item: Playlist): Playlist[] {
  return insertSorted(list.filter((p) => p.playlistId !== item.playlistId), item, comparePlaylists);
}

/** Mirror of backend `parse_album_slug` (truongpaper-core models.rs), in
 *  Rust order: Rust-trim, cut query/fragment FIRST (a `/album/<other>`
 *  inside `?…`/`#…` must not win), trim trailing slashes, take the segment
 *  after the FIRST `/album/` (else the last `/`) — any further path segment
 *  after that first slug segment rejects — Rust-trim + lowercase, and
 *  reject empty, the literal `album`, over-256-char, leading/trailing/
 *  consecutive-hyphen, and any non-ASCII-alphanumeric/`-` character. Rust
 *  trim uses the Unicode White_Space set (U+0085 trims, U+FEFF does not),
 *  the reverse of JS `trim()` on those two code points. */
const ALBUM_SLUG_RUST_WHITESPACE = '[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]';
function rustTrimAlbumSlugInput(value: string): string {
  return value
    .replace(new RegExp(`^${ALBUM_SLUG_RUST_WHITESPACE}+`), '')
    .replace(new RegExp(`${ALBUM_SLUG_RUST_WHITESPACE}+$`), '');
}
export function parseCanonicalAlbumSlug(input: string): string | null {
  const path = rustTrimAlbumSlugInput(input).split(/[?#]/)[0].replace(/\/+$/, '');
  if (!path) return null;
  // Backend marker search is ASCII-case-insensitive (`eq_ignore_ascii_case`
  // on `/album/`): an `/ALBUM/` marker also names the slug (and an extra
  // segment after it still rejects), while the slug slice is taken from the
  // path AS SPELLED — ASCII-fold a copy only for the search.
  const afterAlbum = path.replace(/[A-Z]/g, (c) => c.toLowerCase()).indexOf('/album/');
  let rawSlug: string;
  if (afterAlbum >= 0) {
    const after = path.slice(afterAlbum + '/album/'.length);
    if (after.includes('/')) return null;
    rawSlug = after;
  } else if (path.includes('/')) {
    rawSlug = path.slice(path.lastIndexOf('/') + 1);
  } else {
    rawSlug = path;
  }
  const slug = rustTrimAlbumSlugInput(rawSlug).toLowerCase();
  if (!slug || slug === 'album') return null;
  if ([...slug].length > 256 || slug.startsWith('-') || slug.endsWith('-') || slug.includes('--')) return null;
  return /^[a-z0-9-]+$/.test(slug) ? slug : null;
}

export function upsertSavedAlbum(list: SavedAlbum[], item: SavedAlbum): SavedAlbum[] {
  // Backend `upsert_saved_album` merges legacy non-canonical rows onto the
  // canonical slug on (re-)add: it renames/deletes every stored row whose
  // slug parses to the canonical slug, leaving exactly one row. Mirror that
  // locally or the stale legacy row survives as a duplicate "ghost" card
  // whose toggle resolves to the backend canonical row while the store
  // updates only the legacy one. Canonicalize the added album itself too
  // (the backend returns it canonical; a non-canonical spelling must not
  // be kept as a second local identity).
  const canonical = typeof item.albumSlug === 'string' ? parseCanonicalAlbumSlug(item.albumSlug) : null;
  const canonicalItem = canonical && canonical !== item.albumSlug
    ? { ...item, albumSlug: canonical }
    : item;
  const kept = list.filter((a) => {
    if (!a || a.albumSlug === item.albumSlug || a.albumSlug === canonicalItem.albumSlug) return false;
    if (canonical && typeof a.albumSlug === 'string'
      && parseCanonicalAlbumSlug(a.albumSlug) === canonical) return false;
    return true;
  });
  return insertSorted(kept, canonicalItem, compareSavedAlbums);
}

/** `listed` items that `current` lacks are inserted in sorted order; shown items keep local edits. */
export function mergeNewWallpapers(current: WallpaperItem[], listed: WallpaperItem[]): WallpaperItem[] {
  // Per-entry guarded id reads: a hostile entry (throwing `wallpaperId`
  // getter, null/primitive) reads as its captured `undefined` id — kept
  // once, never aborting the merge that inserts it.
  const known = new Set<unknown>();
  try {
    if (Array.isArray(current)) {
      for (const w of current) known.add(safeWallpaperId(w));
    }
  } catch { /* keep the ids captured so far */ }
  let merged = current;
  try {
    if (Array.isArray(listed)) {
      for (const item of listed) {
        const id: unknown = safeWallpaperId(item);
        if (known.has(id)) continue;
        known.add(id);
        merged = insertSorted(merged, item, compareWallpapers);
      }
    }
  } catch { /* hostile iteration: keep the merged prefix */ }
  return merged;
}

export const errorMessage = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** Guarded error text (mirrors `safeErrorText` in `src/App.tsx`): each read
 *  (`instanceof`, the `message` getter, `String(...)`) is isolated, so a
 *  revoked proxy, a throwing `message`/`toString` getter, or a
 *  null-prototype throw degrades to the fallback instead of throwing while
 *  a caller is classifying the error. */
export function safeErrorText(error: unknown): string {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
}

/** `listed` replaces only the item `id` (re-inserted at its sorted position); others keep local state. */
export function replaceWallpaper(current: WallpaperItem[], listed: WallpaperItem[], id: string): WallpaperItem[] {
  // Guarded find: a hostile entry ahead of the target (throwing `wallpaperId`
  // getter, null/primitive) or a non-array `listed` degrades to "no fresh
  // entry" instead of throwing out of the caller's landing.
  let fresh: WallpaperItem | undefined;
  try {
    fresh = Array.isArray(listed) ? listed.find((w) => wallpaperEntryMatchesId(w, id)) : undefined;
  } catch { fresh = undefined; }
  return fresh ? upsertWallpaper(current, fresh) : current;
}

/** A cancelled download is dropped, not shown as a failure. */
export const isCancelMessage = (err: unknown) => /^download cancelled/i.test(errorMessage(err));

export function isCancelledDownload(d: { state: string; error?: string | null }): boolean {
  return d.state === 'cancelled' || (d.state === 'error' && /^download cancelled/i.test(d.error ?? ''));
}

/** Starting a download clears finished cards only; unread failures stay. */
export function pruneDownloads<T extends { state: string }>(downloads: Record<string, T>): Record<string, T> {
  return Object.fromEntries(Object.entries(downloads).filter(([, d]) => d.state === 'downloading' || d.state === 'error'));
}


/** Presets by wallpaper from the backend; one failed list must not break a refresh. */
export function presetsFrom(raw: unknown): Record<string, WallpaperPreset[]> {
  return raw && typeof raw === 'object' ? (raw as Record<string, WallpaperPreset[]>) : {};
}

/**
 * Albums saved by older builds (localStorage only) that the backend does not have.
 * Run once; the keys are then removed.
 *
 * Retry set: a backend-existing album whose legacy record is DISABLED
 * (`isEnabled: false`) while the backend copy is still enabled is INCLUDED
 * again. The first migration pass re-adds the album (enabled) and then
 * toggles it off; if that toggle fails the completion flag is not written
 * and the next launch retries — but with a backend-only exclusion this
 * album would be skipped forever (the backend already has it), the flag
 * would then be written, and the disabled legacy album would silently end
 * up enabled. Including it re-runs the add + disable toggle until it lands.
 */
/** One album entry snapshotted field-by-field, ONCE, into a plain copy:
 *  `albumSlug`, `displayName`, and `isEnabled` are each read exactly once
 *  here (each in its own guard — a throwing getter drops the entry as
 *  malformed instead of escaping), and every later decision/landing
 *  reads ONLY this snapshot, never the source object again, so a
 *  per-read-varying getter can never pair one read's slug with another
 *  read's flag/name. The plain copy first tries a spread (preserving
 *  sibling fields like `albumUrl`/`addedAt`, with the three captured
 *  fields overriding whatever the spread re-read), degrading to the
 *  three-field snapshot when the spread throws on a hostile getter. */
const snapshotSavedAlbumFields = (a: unknown): { entry: SavedAlbum; slug: string; displayName: unknown; isEnabled: unknown } | null => {
  if (!a || typeof a !== 'object' || Array.isArray(a)) return null;
  let slug: unknown;
  try { slug = (a as { albumSlug?: unknown }).albumSlug; } catch { return null; }
  if (typeof slug !== 'string') return null;
  let displayName: unknown;
  try { displayName = (a as { displayName?: unknown }).displayName; } catch { return null; }
  let isEnabled: unknown;
  try { isEnabled = (a as { isEnabled?: unknown }).isEnabled; } catch { return null; }
  let entry: SavedAlbum;
  try {
    const base = { ...(a as Record<string, unknown>) };
    // Sparse rows stay sparse: a captured field overrides the spread
    // only when it was actually present (an absent displayName/isEnabled
    // must not materialize as an explicit `undefined` key).
    base.albumSlug = slug;
    if (displayName !== undefined || Object.hasOwn(base, 'displayName')) base.displayName = displayName;
    if (isEnabled !== undefined || Object.hasOwn(base, 'isEnabled')) base.isEnabled = isEnabled;
    entry = base as unknown as SavedAlbum;
  } catch {
    entry = {
      albumSlug: slug,
      ...(displayName !== undefined ? { displayName } : {}),
      ...(isEnabled !== undefined ? { isEnabled } : {}),
    } as unknown as SavedAlbum;
  }
  return { entry, slug, displayName, isEnabled };
};

export function legacyAlbumsToMigrate(local: SavedAlbum[], backend: SavedAlbum[]): SavedAlbum[] {
  // A malformed legacy payload (a non-array JSON value in localStorage) must
  // migrate as empty, never throw on `.filter` — the caller runs void from
  // `loadAll`, so a throw there is an unhandled rejection on every launch.
  const localList = Array.isArray(local) ? local : [];
  const backendList = Array.isArray(backend) ? backend : [];
  const backendBySlug = new Map<string, { slug: string; isEnabled: unknown }>();
  for (const a of backendList) {
    const snap = snapshotSavedAlbumFields(a);
    if (snap && rustTrim(snap.slug)) {
      backendBySlug.set(snap.slug, snap);
      // The backend canonicalizes slugs (lowercase etc.): a backend row
      // stored under a non-canonical spelling must still be found by the
      // legacy row's canonical slug (and vice versa below), or a
      // `Cape-Horn` legacy record would re-migrate over the `cape-horn`
      // backend row it already matches.
      const canonical = parseCanonicalAlbumSlug(snap.slug);
      if (canonical && !backendBySlug.has(canonical)) backendBySlug.set(canonical, snap);
    }
  }
  const toMigrate: SavedAlbum[] = [];
  for (const a of localList) {
    const snap = snapshotSavedAlbumFields(a);
    if (!snap || !rustTrim(snap.slug)) continue;
    // A present non-string `displayName` (other than null, which the backend
    // `Option<String>` reads as absent) can never succeed: `photo_add_album`
    // rejects it on every launch, `failed` stays set, and the migrated flag
    // is never written — an endless retry loop. Drop the malformed entry
    // like a non-string slug instead (the migration then completes).
    if (snap.displayName !== undefined && snap.displayName !== null && typeof snap.displayName !== 'string') continue;
    const canonicalLocal = parseCanonicalAlbumSlug(snap.slug);
    const backendSnap = backendBySlug.get(snap.slug)
      ?? (canonicalLocal ? backendBySlug.get(canonicalLocal) : undefined);
    if (!backendSnap) { toMigrate.push(snap.entry); continue; }
    if (snap.isEnabled === false && backendSnap.isEnabled !== false) toMigrate.push(snap.entry);
  }
  return toMigrate;
}

/** Only one migration runs at a time, however many refreshes start it. */
let migrating: Promise<void> | null = null;

export const useAppStore = create<AppState>((set, get) => {
  let previewRequest = 0;
  /** Bumped whenever photoStatus is published (fetch or event), so stale fetches drop out. */
  let photoStatusSeq = 0;
  /** Latest `fetchPublicCatalog` start seq: a stale resolve must not overwrite a newer catalog. */
  let catalogSeq = 0;
  /** Newest successful catalog fetch: a newer fetch failing must fall back to it
   *  instead of discarding an older success that resolves after the failure. */
  let lastSuccessfulCatalogSeq = 0;
  let lastSuccessfulCatalog: PublicCatalogAlbum[] | null = null;
  /** Bumped by every fresh live snapshot/event that makes an in-flight `refreshLive` stale. */
  let refreshLiveSeq = 0;
  /** Bumped by every `loadAll`; an older full load landing after a newer one is dropped. */
  let loadAllSeq = 0;
  /** The `loadAllSeq` whose `settings_get` resolution was malformed (soft-fail):
   *  that load publishes `loadFailed: true` for its settings slice (there is no
   *  per-slice settings flag), and `refreshAll` must not immediately clear it
   *  as an ordinary successful load would. */
  let settingsSoftFailLoadSeq = 0;
  /**
   * Landed-data epochs, bumped only when live data actually *lands* (a refresh
   * landing, an event applying) — unlike the start tokens above, which bump when a
   * fetch merely starts. `loadAll` compares these against its fetch-start values to
   * decide whether its snapshot is stale for a slice: a `refreshLive` that only
   * *started* during the load flight has not landed anything fresher, so it must not
   * suppress the snapshot (the initial load would otherwise land `loaded: true` over
   * the still-empty pre-load state and invalidate that refresh).
   */
  let liveMonitorsLandedSeq = 0;
  /** Per-monitor landed seqs: `applyMonitorSource`'s list fetch is stale only when
   *  THIS display landed during its flight — a landing on another display must not
   *  discard this display's own apply result. Bumped at every monitors landing. */
  const monitorsLandedSeqByMonitor = new Map<string, number>();
  const bumpMonitorsLanded = (monitorIds: Iterable<string>) => {
    // Guarded iteration/bump: a hostile iterable (throwing step) or a
    // throwing map leg keeps the ids bumped so far instead of escaping the
    // caller's landing (which would abort its publish `set`).
    try {
      for (const id of monitorIds) {
        try {
          if (typeof id !== 'string') continue;
          monitorsLandedSeqByMonitor.set(id, (monitorsLandedSeqByMonitor.get(id) ?? 0) + 1);
        } catch { /* this id only */ }
      }
    } catch { /* keep the bumps captured so far */ }
  };
  /** Guarded live monitor ids for `bumpMonitorsLanded` call sites: a
   *  non-array live list reads as no ids, and each entry's `monitorId` is
   *  read once under its own guard (a throwing getter skips that entry)
   *  instead of `get().monitors.map((m) => m.monitorId)` aborting the
   *  caller's landing before its publish. */
  const currentMonitorIds = (): string[] => {
    const ids: string[] = [];
    try {
      const list: unknown = get().monitors;
      if (!Array.isArray(list)) return ids;
      for (const entry of list) {
        try {
          const id: unknown = (entry as { monitorId?: unknown } | null | undefined)?.monitorId;
          if (typeof id === 'string' && id) ids.push(id);
        } catch { /* hostile entry: skip it */ }
      }
    } catch { /* keep the ids captured so far */ }
    return ids;
  };
  let livePhotoLandedSeq = 0;
  let liveWallpapersLandedSeq = 0;
  /** Wallpaper ids deleted through `deleteWallpaper`: a download-completion landing
   *  must not resurrect one that was deleted while its list fetch was in flight. */
  const deletedWallpaperTombstones = new Set<string>();
  /** Per-id delete GENERATION: bumped on every `deleteWallpaper` call (even
   *  a re-delete of an already-tombstoned id, whose set-add is a no-op and
   *  therefore invisible to a tombstone-set snapshot). A fetch captures
   *  these generations at flight start; a changed generation at landing
   *  means a delete landed DURING the flight even when the id was already
   *  tombstoned before it. */
  const wallpaperDeleteGenerationById = new Map<string, number>();
  const deleteGenerationsAtStart = (): Map<string, number> => new Map(wallpaperDeleteGenerationById);
  /** `wallpaper://changed` re-adds deferred while a delete invoke is in
   *  flight (declared here so the tombstone-spend helper below can drop a
   *  deferral a fresher landing has superseded). */
  const pendingWallpaperChangedReAdds = new Map<string, { item: WallpaperItem; favoriteEpochAtCapture: FavoriteEpochSnapshot; writeScheduleSeqAtCapture: number; propKeysPendingAtCapture: string[]; adjustmentsPendingAtCapture: boolean }>();
  /** Counts of `library_delete_wallpaper` invokes not yet settled, per id.
   *  A snapshot landing spends tombstones only for ids whose delete invoke has
   *  already settled: a snapshot read while that delete was still in flight
   *  may predate the row deletion, so its carrying the id proves nothing about
   *  a legit re-add — spending then would unblock a later stale resurrection
   *  of an id the in-flight delete is about to remove. */
  const wallpaperDeleteInvokeInFlight = new Map<string, number>();
  /** An authoritative landing that actually (re-)adds an id spends its delete
   *  tombstone: later stale snapshots must not treat the re-added id as deleted.
   *  Ids with a delete invoke still in flight are skipped (see above). */
  const spendDeletedWallpaperTombstones = (
    ids: Iterable<string>,
    deleteInFlightAtStart?: ReadonlySet<string>,
  ): void => {
    for (const id of ids) {
      if ((wallpaperDeleteInvokeInFlight.get(id) ?? 0) > 0) continue;
      // A snapshot read while this id's delete invoke was still in flight
      // may predate the row deletion even if the delete has since settled:
      // carrying the id proves nothing about a legit re-add, so never spend
      // on the strength of such a snapshot (fetch-start in-flight set).
      if (deleteInFlightAtStart?.has(id)) continue;
      deletedWallpaperTombstones.delete(id);
      // The landmark that just spent the tombstone is fresher than any
      // `wallpaper://changed` re-add deferred during the delete flight:
      // drop the deferral so a later flush cannot resurrect its stale item
      // over the version this landing carries.
      pendingWallpaperChangedReAdds.delete(id);
    }
  };
  /** Ids whose delete invoke was in flight at a fetch's start (captured
   *  alongside the tombstone set at every landing site). */
  const deleteInFlightIdsAtStart = (): Set<string> => new Set(
    [...wallpaperDeleteInvokeInFlight].filter(([, count]) => count > 0).map(([id]) => id),
  );
  /** Whether `id` was deleted during a fetch flight: tombstoned now, and
   *  either its delete generation moved since capture (a delete — including
   *  a RE-delete of an id already tombstoned before the flight, invisible
   *  to a tombstone-set snapshot — landed during the flight) or its delete
   *  was still in flight at capture (settling mid-flight must not resurrect
   *  from a snapshot read before it landed). A delete that FAILED and was
   *  proven pre-row drops its tombstone (`deleteWallpaper` catch), so it
   *  reads as not-deleted here and a fresh post-delete list can legitimately
   *  bring the entry back; a kept tombstone stays deleted. */
  const wasDeletedDuringFlight = (
    id: string,
    deleteGenerationsAtCapture: ReadonlyMap<string, number>,
    deleteInFlightAtStart: ReadonlySet<string>,
  ): boolean => deletedWallpaperTombstones.has(id)
    && ((wallpaperDeleteGenerationById.get(id) ?? 0) !== (deleteGenerationsAtCapture.get(id) ?? 0)
      || deleteInFlightAtStart.has(id));
  /** Latest `setWallpaperFavorite` call per wallpaper, so a slow older success cannot
   *  overwrite a newer toggle's value (and a still-latest success can restore its own). */
  const favoriteSeqByWallpaper = new Map<string, number>();
  /** Serialized backend favorite writes per wallpaper (chain tail, never rejects):
   *  a toggle's invoke waits for the previous toggle's invoke to settle, so backend
   *  hits land in call order. Entries are dropped once the chain drains. */
  const favoriteChainByWallpaper = new Map<string, Promise<void>>();
  /** Last backend-confirmed favorite value per wallpaper (seeded from the local
   *  value when a chain starts): a failed latest toggle rolls back to this, not to
   *  the predecessor's still-unconfirmed optimistic value. */
  const confirmedFavoriteByWallpaper = new Map<string, boolean | undefined>();
  /** Settled favorite-mutation epoch per wallpaper (like the album mutation
   *  seqs): stamped when a toggle's backend invoke settles (the success mark
   *  or the rollback mark), so a list landing whose snapshot predates that
   *  settle (a re-import read during its picked-up flight) can tell the local
   *  favorite landed AFTER its read started and must not be overwritten by
   *  the snapshot's stale `isFavorite`. `favoriteSeqByWallpaper` stamps at
   *  toggle CALL time; this stamps at SETTLE time, covering a toggle that
   *  started before a landing's flight but settled during it. */
  let favoriteSettledSeq = 0;
  const favoriteSettledSeqByWallpaper = new Map<string, number>();
  const noteFavoriteSettled = (wallpaperId: string): void => {
    favoriteSettledSeq += 1;
    favoriteSettledSeqByWallpaper.set(wallpaperId, favoriteSettledSeq);
  };
  /** A wallpaper's favorite epochs (call seq + settled seq) at one instant: a
   *  landing whose snapshot predates a favorite landing/settling after that
   *  instant must keep the local `isFavorite` over its stale value (the same
   *  guard the import landing applies). */
  type FavoriteEpochSnapshot = { seq: number; settled: number };
  const favoriteEpochsFor = (wallpaperId: string): FavoriteEpochSnapshot => ({
    seq: favoriteSeqByWallpaper.get(wallpaperId) ?? 0,
    settled: favoriteSettledSeqByWallpaper.get(wallpaperId) ?? 0,
  });
  const preserveLocalFavoriteIfChangedSince = (
    local: WallpaperItem | undefined,
    candidate: WallpaperItem,
    epochAtSnapshot: FavoriteEpochSnapshot,
  ): WallpaperItem => {
    if (!local) return candidate;
    // Guarded candidate id read (single read): a candidate whose
    // `wallpaperId` getter throws (or reads non-string) degrades to the
    // candidate unchanged instead of escaping the caller's landing `set`.
    let candidateId: unknown;
    try { candidateId = safeWallpaperId(candidate); } catch { candidateId = undefined; }
    if (typeof candidateId !== 'string' || !candidateId) return candidate;
    const now = favoriteEpochsFor(candidateId);
    if (!(now.seq > epochAtSnapshot.seq || now.settled > epochAtSnapshot.settled)) return candidate;
    // Guarded local `isFavorite` read (single read) + per-field safe copy
    // of the candidate: a throwing favorite getter, or a hostile candidate
    // whose spread would abort, must not escape — the readable fields
    // still land with the preserved favorite overlaid.
    let localFavorite: unknown;
    try { localFavorite = (local as { isFavorite?: unknown }).isFavorite; } catch { return candidate; }
    const preserved = safeShallowCopy(candidate);
    preserved.isFavorite = localFavorite;
    // Re-assert the captured id over whatever the copy read for it.
    preserved.wallpaperId = candidateId;
    return preserved as unknown as WallpaperItem;
  };
  /** Per-playlist save counters + delete tombstones: a slow `playlist_save` ack must
   *  not upsert over a newer save (or resurrect a playlist deleted while it flew). */
  const playlistSaveSeqById = new Map<string, number>();
  /** Counter for unique temp keys for empty-id playlist creates (each create gets
   *  its own seq space; the saved id is aliased into it on landing). */
  let playlistCreateSeq = 0;
  /** Latest save seq that actually LANDED locally per playlist: only a newer landed
   *  save suppresses an older ack — a newer save that failed without landing must
   *  not suppress the older success. */
  const playlistLandedSeqById = new Map<string, number>();
  const deletedPlaylistTombstones = new Set<string>();
  /** Same landed-seq discipline for preset saves: latest started / latest landed. */
  const presetSaveSeqByWallpaper = new Map<string, number>();
  const presetLandedSeqByWallpaper = new Map<string, number>();
  /** Trust prompts parked behind an occupied slot for a DIFFERENT monitor, in arrival
   *  order. Only the latest apply for its monitor may be promoted when the slot frees. */
  let queuedUntrustedApplications: Array<{ pending: PendingUntrustedApplication; seq: number }> = [];
  /** In-flight `confirmApplicationTrust` runs keyed by PENDING IDENTITY
   *  (wallpaperId + monitorId + applySeq + slot fingerprint): a concurrent
   *  second call for the same pending shares the first run's outcome, while
   *  a call for a DIFFERENT pending (newer apply, other monitor, refreshed
   *  fingerprint) waits for the running confirm to settle and then runs its
   *  own against the then-current slot instead of sharing a stale outcome. */
  const confirmTrustInFlightByIdentity = new Map<string, { wallpaperId: string; promise: Promise<void> }>();
  /** Arrival tracking for `wallpaper://diagnostics`: a `loadAll` landing prunes only
   *  ids absent from BOTH the landed list and the arrivals during its flight. */
  let diagnosticsArrivalSeq = 0;
  const diagnosticsArrivalSeqById = new Map<string, number>();
  /** Bumped when a `settings://changed` event lands (the write path uses `settingsSeq`). */
  let settingsLandedSeq = 0;
  /** Bumped when the photo cache-limit mirror lands (`setCacheLimit` success, or the
   *  error-path `settings_get` converge after a backend-committed eviction failure).
   *  A settings re-read that STARTED before this bump predates the cache commit, so
   *  the write paths recheck it (like `settingsLandedSeq`) and merge the latest
   *  confirmed cache limit instead of publishing/noting the stale read over the mirror. */
  let settingsCacheLandedSeq = 0;
  /** Newest backend-confirmed `maxPhotoCacheBytes` (updated by confirmed publishes and
   *  by the cache mirror): the value a stale re-read guarded by `settingsCacheLandedSeq`
   *  merges in place of its own predating cache field. */
  let latestConfirmedCacheLimitBytes: number | null = null;
  /** `settingsCacheLandedSeq` at a queued `settings://changed` arrival: at consumption,
   *  a mismatch means a cache mirror landed after the payload arrived, so the fallback
   *  publish merges the latest confirmed cache limit into the payload. */
  let queuedSettingsCacheSeq = 0;
  /** `settingsInvokeEnteredSeq` at the queued event's ARRIVAL (see its
   *  declaration): the consumption fallback's supersede gate compares the
   *  confirmed/synthesized seqs against THIS, so a chain-delayed write at
   *  seq == the arrival's write seq (entered after the payload was
   *  generated) supersedes the payload instead of being covered by it. */
  let queuedSettingsInvokeEnteredSeq = 0;
  /** `settingsInvokeInFlightSeq` at the queued event's ARRIVAL (0 = no
   *  invoke pending): with the entered seq, distinguishes a write that is
   *  chain-delayed behind a still-pending predecessor invoke at arrival
   *  (its ==-consumed confirmation supersedes the payload) from one that
   *  merely had not entered yet with nothing pending (payload fresher). */
  let queuedSettingsInvokePendingSeq = 0;
  /** Settings writes in flight at the queued event's ARRIVAL (>1 means a
   *  predecessor write was still running when the latest write started —
   *  with the entered seq below it, that write was chain-delayed behind
   *  the predecessor even if the predecessor's invoke entry microtask had
   *  not run yet at a synchronous arrival). */
  let queuedSettingsInFlightAtArrival = 0;
  /** Bumped when the Steam account value lands locally (login success / logout), so a
   *  `loadAll` snapshot read before that landing cannot overwrite it with the old value. */
  let steamAccountLandedSeq = 0;
  /** Latest `refreshLive` start seq and the still-in-flight one's seq (0 = none), so a
   *  mid-flight refresh invalidated by an event bump can be recognised at load landing. */
  let refreshLiveInFlightSeq = 0;
  /** Seq of the newest `refreshLive` dropped as invalidated, recorded when it settles
   *  (independent of the in-flight slot its settle clears), and the newest seq that
   *  actually landed. Together they let a load landing relaunch a refresh invalidated
   *  during its flight even when that refresh already settled dropped. */
  let invalidatedRefreshLiveSeq = 0;
  let landedRefreshLiveSeq = 0;
  /** `settings://changed` arrivals while a write is in flight are queued (latest payload
   *  + arrival seq) instead of dropped, so the write can re-read after it settles. */
  let settingsChangedSeq = 0;
  let queuedSettingsChangedSeq = 0;
  /** `settingsSeq` at the queued event's ARRIVAL: the consumption gate's
   *  seq-equality boundary (a chain-delayed write AT this seq is not
   *  covered by the payload — see `queuedSettingsInvokeEnteredSeq`). */
  let queuedSettingsWriteSeq = 0;
  let queuedSettingsPayload: AppSettings | null = null;
  /** Last backend-CONFIRMED settings (seeded from the local value when a write starts
   *  with nothing in flight, updated on every backend read/publish): a double-failure
   *  rollback publishes this, never a predecessor write's unconfirmed optimistic value. */
  let confirmedSettings: AppSettings | null = null;
  /** Settings write seq that produced `confirmedSettings`: reads completing out of
   *  order must not let an older write's read overwrite a newer write's confirmed
   *  value (only `seq >= confirmedSettingsSeq` may advance it). */
  let confirmedSettingsSeq = 0;
  /** Writes whose `settings_update` invoke LANDED but whose verification has
   *  not yet produced a backend-confirmed read (or a synthesis noting one):
   *  their canonical patch is the only evidence of the backend state when
   *  BOTH verification reads fail. A later chained write's synthesis must
   *  merge these earlier landed patches into its base — `confirmedSettings`
   *  can predate an earlier write's landed patch while that earlier write's
   *  own synthesis (seq-gated out by the later write's note) never lands
   *  its patch in the rollback target or the published settings. Entries
   *  are pruned once a verified read / synthesis at or past their seq has
   *  noted the backend state. */
  let landedUnverifiedSettingsPatches: Array<{ seq: number; patch: Partial<AppSettings> }> = [];
  /** Latest settings WRITE seq whose backend re-read (`settings_get` after the
   *  update, or the rollback re-read) actually succeeded. Distinct from
   *  `confirmedSettingsSeq`, which seeding a fresh write advances before any
   *  confirmation: a write that double-failed has NOT confirmed, so it must
   *  not supersede a queued `settings://changed` payload in the consumption
   *  fallback (the payload is then the freshest known backend value). */
  let settingsWriteConfirmedSeq = 0;
  /** Latest settings WRITE seq whose landed value was SYNTHESIZED locally (its
   *  `settings_update` landed but BOTH verification reads failed, so the
   *  synthesis in `updateSettings` noted the intended canonical value without
   *  advancing `settingsWriteConfirmedSeq` — deliberately, since no backend
   *  re-read succeeded). Tracked distinctly (the max synthesized seq, a range
   *  bound over the monotonic write seqs) because such a write DID land
   *  backend-side and published locally: the queued `settings://changed`
   *  settle-time fallback and the deferred-event landing must treat a
   *  post-arrival synthesized write as superseding exactly like a confirmed
   *  re-read, or they would publish the older payload verbatim over it and
   *  poison `confirmedSettings` (the rollback target) with the stale value. */
  let settingsSynthesizedSeq = 0;
  /** Highest settings-write seq whose `settings_update` invoke has actually
   *  been ENTERED (the chained callback ran and called the backend). A
   *  `settings://changed` arrival captures this: a write whose seq is at or
   *  below it had already reached the backend when the payload was
   *  generated, so the payload is fresher than its landing; a write ABOVE
   *  it was still chain-delayed behind a predecessor — its invoke commits
   *  AFTER the payload was generated even though the write STARTED before
   *  the arrival — so its later confirmation/synthesis (seq == the
   *  arrival's write seq included) is NOT covered by the payload and
   *  supersedes it. Coverage is therefore strict: only seqs `<=` the
   *  entered-at-arrival seq are covered, never the ==-consumed
   *  chain-delayed write. */
  let settingsInvokeEnteredSeq = 0;
  /** Seq whose `settings_update` invoke has ENTERED the backend and not yet
   *  settled (0 = none; the global chain serializes invokes, so at most
   *  one is ever in flight). Captured at a `settings://changed` arrival
   *  alongside the entered seq: a write above the entered seq with a
   *  predecessor invoke STILL PENDING at arrival is chain-delayed behind
   *  that predecessor — its commit lands after the payload was generated
   *  even though it started before the arrival. Without a pending
   *  predecessor invoke, an above-entered write at arrival is merely a
   *  write whose chained invoke callback has not run yet (no backend
   *  delay exists yet), and the payload — generated after its entry in
   *  backend order — stays fresher than its landing. */
  let settingsInvokeInFlightSeq = 0;
  /** Global chain serializing `settings_update` invokes (like the per-wallpaper
   *  favorite chain): each write's invoke waits for the previous write's invoke
   *  to settle, so backend hits land in call order even when an older invoke is
   *  slow. The optimistic apply still happens immediately at call time; only
   *  the invoke is chained. Never rejects (tails swallow), drained freely. */
  let settingsUpdateChain: Promise<void> = Promise.resolve();
  /** Dedicated cache-mirror seq domain: mirrors note/patch the confirmed cache
   *  limit under THEIR OWN seq, never under the current settings write seq.
   *  `confirmedSettingsSeq` advances only on a real settings-write confirmation
   *  (or a backend re-read attributed to a settled write), so a mirror landing
   *  while writes are in flight cannot advance it past a predecessor write and
   *  reject that predecessor's later confirmation. */
  let cacheMirrorSeq = 0;
  /** Latest cache-mirror seq already patched into `confirmedSettings`. */
  let confirmedCacheMirrorSeq = 0;
  /** Global chain serializing `photo_set_cache_limit` calls (like
   *  `settingsUpdateChain`): each call's invoke + mirror/converge waits for the
   *  previous call to settle, so backend commits and mirror landings happen in
   *  call order even when an older invoke is slow. Never rejects. */
  let cacheLimitChain: Promise<void> = Promise.resolve();
  /** Latest-started `setCacheLimit` seq: only it may apply its mirror. */
  let cacheLimitSeq = 0;
  /** A cache-limit converge was deferred because a settings write (including
   *  its settle-time queued-consumption re-read) was still running; the retry
   *  loop below re-reads once that write fully settles instead of dropping
   *  the converge permanently. */
  let pendingCacheLimitConverge = false;
  let cacheLimitConvergeRetrying = false;
  /** Full `updateSettings` runs still executing (the optimistic write through
   *  its `finally` settle/consumption), unlike `settingsInFlight`, which drops
   *  to 0 before the settle-time consumption re-read. The converge retry waits
   *  for this to drain so its re-read cannot race that consumption read. */
  let settingsWriteRuns = 0;
  let settingsWriteIdleWaiters: Array<() => void> = [];
  const notifySettingsWritesIdle = (): void => {
    if (settingsWriteRuns !== 0) return;
    const waiters = settingsWriteIdleWaiters;
    settingsWriteIdleWaiters = [];
    for (const resolve of waiters) resolve();
  };
  /** Plain-object shape guard shared by every settings/photo/catalog/album
   *  landing: null, arrays and primitives (and hostile proxies whose shape
   *  probe throws) are NOT landable values. Landing sites soft-fail on a
   *  failed guard — no partial mutation, no seq advance, prior value kept. */
  const isPlainObjectValue = (value: unknown): value is Record<string, unknown> => {
    try { return !!value && typeof value === 'object' && !Array.isArray(value); } catch { return false; }
  };
  const isValidSettingsValue = (value: unknown): value is AppSettings => isPlainObjectValue(value);
  const isValidPhotoStatusValue = (value: unknown): value is PhotoStatus => isPlainObjectValue(value);
  /** One catalog entry: a plain object (sparse seeded/partial rows are
   *  accepted, as before), with a string `slug` when the field is present. */
  const isValidCatalogEntry = (entry: unknown): boolean => {
    try {
      if (!isPlainObjectValue(entry)) return false;
      if (Object.hasOwn(entry, 'slug')) {
        const slug: unknown = entry.slug;
        if (slug !== undefined && typeof slug !== 'string') return false;
      }
      return true;
    } catch { return false; }
  };
  /** One saved-album entry: a plain object keyed by a non-empty string slug. */
  const isValidAlbumEntry = (entry: unknown): boolean => {
    try {
      if (!isPlainObjectValue(entry)) return false;
      const slug: unknown = entry.albumSlug;
      return typeof slug === 'string' && slug.length > 0;
    } catch { return false; }
  };
  const isValidCatalogList = (value: unknown): value is PublicCatalogAlbum[] => {
    try { return Array.isArray(value) && value.every((entry) => isValidCatalogEntry(entry)); } catch { return false; }
  };
  const isValidAlbumList = (value: unknown): value is SavedAlbum[] => {
    try { return Array.isArray(value) && value.every((entry) => isValidAlbumEntry(entry)); } catch { return false; }
  };
  /** Validated monitor-list SNAPSHOT for every monitors landing: sanitized plain copies
   *  of every entry plus the captured ids, or `null` when the value is
   *  malformed (not an array, a non-plain entry, a missing/non-string id,
   *  or a throwing `monitorId` read — the whole-payload fail rule).
   *  `volume`/`userPaused`/`policyState` are read
   *  ONCE here during validation and the copies carry those captured
   *  values: a throwing getter on any of them soft-fails the WHOLE
   *  monitors slice (`null` — prior monitors/policy kept, other slices
   *  still land, the load resolves) instead of escaping the merge inside
   *  the publish `set` and rejecting the load, and a per-read-varying
   *  getter can never pair the validation verdict with a second read's
   *  value in `mergeLiveMonitors`/`mergePolicySeed`. Every other own
   *  field is copied with its own guard (a throwing sibling drops that
   *  field from the copy). Landing sites merge THESE copies — never the
   *  raw resolution. */
  const snapshotValidMonitors = (value: unknown): { items: MonitorInfo[]; ids: string[] } | null => {
    try {
      if (!Array.isArray(value)) return null;
      const items: MonitorInfo[] = [];
      const ids: string[] = [];
      for (const entry of value) {
        if (!isPlainObjectValue(entry)) return null;
        let monitorId: unknown;
        let volume: unknown;
        let userPaused: unknown;
        let policyState: unknown;
        try {
          monitorId = entry.monitorId;
          if (typeof monitorId !== 'string' || monitorId.length === 0) return null;
          volume = entry.volume;
          userPaused = entry.userPaused;
          policyState = entry.policyState;
        } catch { return null; }
        const snap: Record<string, unknown> = {};
        let keys: string[] = [];
        try { keys = Object.keys(entry); } catch { keys = []; }
        for (const key of keys) {
          if (key === 'monitorId') { snap[key] = monitorId; continue; }
          if (key === 'volume') { snap[key] = volume; continue; }
          if (key === 'userPaused') { snap[key] = userPaused; continue; }
          if (key === 'policyState') { snap[key] = policyState; continue; }
          try { snap[key] = entry[key]; } catch { /* sanitized copy: drop the unreadable field */ }
        }
        snap.monitorId = monitorId;
        // Captured critical fields are carried even when non-enumerable on
        // the source (present-but-hidden), exactly as validated.
        try { if (Object.hasOwn(entry, 'volume')) snap.volume = volume; } catch { /* presence probe guarded */ }
        try { if (Object.hasOwn(entry, 'userPaused')) snap.userPaused = userPaused; } catch { /* presence probe guarded */ }
        try { if (Object.hasOwn(entry, 'policyState')) snap.policyState = policyState; } catch { /* presence probe guarded */ }
        items.push(snap as unknown as MonitorInfo);
        ids.push(monitorId);
      }
      return { items, ids };
    } catch { return null; }
  };
  /** One listed-wallpaper entry: a plain object keyed by a non-empty string
   *  `wallpaperId`; a PRESENT `title` must be a string (the sorted upsert
   *  compares titles with string operations — a non-string title would
   *  throw inside the compare). An absent title stays valid (sparse rows). */
  const isValidWallpaperEntry = (entry: unknown): entry is WallpaperItem => {
    try {
      if (!isPlainObjectValue(entry)) return false;
      const wallpaperId: unknown = entry.wallpaperId;
      if (typeof wallpaperId !== 'string' || wallpaperId.length === 0) return false;
      const title: unknown = entry.title;
      return title === undefined || typeof title === 'string';
    } catch { return false; }
  };
  const isValidWallpaperList = (value: unknown): value is WallpaperItem[] => {
    try {
      if (!Array.isArray(value)) return false;
      for (const entry of value) {
        if (!isValidWallpaperEntry(entry)) return false;
      }
      return true;
    } catch { return false; }
  };
  /** Validated wallpaper-list SNAPSHOT: sanitized plain copies of every
   *  entry plus the captured ids, or `null` when the value is malformed
   *  (not an array, a non-plain entry, a missing/non-string id, a
   *  non-string present title, or a throwing `wallpaperId`/`title` read —
   *  the whole-payload fail rule of `isValidWallpaperList`). Each entry's
   *  `wallpaperId`/`title` are read ONCE and reused; every other own
   *  field is copied with its own guard (a throwing sibling getter drops
   *  that field from the copy instead of failing the list or escaping a
   *  later merge). Landing sites merge THESE copies and spend tombstones
   *  from the captured ids — never re-reading the source objects, whose
   *  getters could throw/vary between validation and landing. */
  const snapshotValidWallpaperList = (value: unknown): { items: WallpaperItem[]; ids: string[] } | null => {
    try {
      if (!Array.isArray(value)) return null;
      const items: WallpaperItem[] = [];
      const ids: string[] = [];
      for (const entry of value) {
        if (!isPlainObjectValue(entry)) return null;
        let wallpaperId: unknown;
        let titleValue: unknown;
        try {
          wallpaperId = entry.wallpaperId;
          if (typeof wallpaperId !== 'string' || wallpaperId.length === 0) return null;
          titleValue = entry.title;
          if (titleValue !== undefined && typeof titleValue !== 'string') return null;
        } catch { return null; }
        const snap: Record<string, unknown> = {};
        let keys: string[] = [];
        try { keys = Object.keys(entry); } catch { keys = []; }
        for (const key of keys) {
          if (key === 'wallpaperId') { snap[key] = wallpaperId; continue; }
          if (key === 'title') { snap[key] = titleValue; continue; }
          try { snap[key] = entry[key]; } catch { /* sanitized copy: drop the unreadable field */ }
        }
        snap.wallpaperId = wallpaperId;
        if (titleValue !== undefined) snap.title = titleValue;
        items.push(snap as unknown as WallpaperItem);
        ids.push(wallpaperId);
      }
      return { items, ids };
    } catch { return null; }
  };
  /** Validated playlist SNAPSHOT for the full-load publish: plain copies
   *  captured in ONE pass at validation (captured `playlistId`/`name`
   *  re-asserted over the copy, every other own field read under its own
   *  guard), or `null` when malformed. The publish consumes THESE copies —
   *  it never re-reads (or publishes) the raw resolution: a per-read-varying
   *  `playlistId`/`name` getter could otherwise pair the validation verdict
   *  with different values inside the `set`, and a hostile entry landing
   *  verbatim would throw in views that render it unguarded. */
  const snapshotValidPlaylists = (value: unknown): Playlist[] | null => {
    try {
      if (!Array.isArray(value)) return null;
      const copies: Playlist[] = [];
      for (const entry of value) {
        if (!isPlainObjectValue(entry)) return null;
        let playlistId: unknown;
        let name: unknown;
        try {
          playlistId = entry.playlistId;
          if (typeof playlistId !== 'string' || playlistId.length === 0) return null;
          // `name` is a required string field of every landed playlist
          // (views render it unguarded): a missing/non-string name is a
          // malformed entry, so the whole list soft-fails like a bad id
          // instead of landing a playlist the UI then stringifies blindly.
          name = entry.name;
          if (typeof name !== 'string') return null;
        } catch { return null; }
        const snap = safeShallowCopy(entry);
        snap.playlistId = playlistId;
        snap.name = name;
        copies.push(snap as unknown as Playlist);
      }
      return copies;
    } catch { return null; }
  };
  // `wallpaper_list_presets` returns the GROUPED map
  // (`Record<wallpaperId, WallpaperPreset[]>`): every value must be an
  // array of plain-object entries with a non-empty string presetId.
  /** Validated presets SNAPSHOT for the full-load publish: `[wallpaperId,
   *  preset copies]` entries captured in ONE pass at validation (the
   *  whole-payload rule: grouped map of plain entries with non-empty
   *  string `presetId`s, plus per-entry plain copies with the captured
   *  `presetId`), or `null` when malformed. The
   *  publish consumes THESE entries — it never re-reads the raw grouped
   *  map (a per-read-varying key/group/`presetId` getter could otherwise
   *  pair the validation verdict with different values inside the `set`,
   *  or throw out of the publish and reject the whole load). A capture
   *  failure soft-fails ONLY the presets slice. */
  const snapshotValidPresets = (value: unknown): Array<readonly [string, WallpaperPreset[]]> | null => {
    try {
      if (!isPlainObjectValue(value)) return null;
      const entries: Array<readonly [string, WallpaperPreset[]]> = [];
      for (const [wallpaperId, group] of Object.entries(value)) {
        if (!Array.isArray(group)) return null;
        const copies: WallpaperPreset[] = [];
        for (const entry of group) {
          if (!isPlainObjectValue(entry)) return null;
          let presetId: unknown;
          try {
            presetId = entry.presetId;
            if (typeof presetId !== 'string' || presetId.length === 0) return null;
          } catch { return null; }
          const snap: Record<string, unknown> = {};
          let keys: string[] = [];
          try { keys = Object.keys(entry); } catch { keys = []; }
          for (const key of keys) {
            if (key === 'presetId') { snap[key] = presetId; continue; }
            try { snap[key] = entry[key]; } catch { /* sanitized copy: drop the unreadable field */ }
          }
          snap.presetId = presetId;
          copies.push(snap as unknown as WallpaperPreset);
        }
        entries.push([wallpaperId, copies] as const);
      }
      return entries;
    } catch { return null; }
  };
  const noteConfirmedSettings = (seq: number, settings: AppSettings): void => {
    // Shape guard FIRST (before ANY mutation): a null/array/string (or
    // getter-throwing) payload must not partially mutate — no confirmed
    // replacement, no seq advance, no cache-limit update, no patch prune.
    // Every landing boundary already soft-fails such payloads; this guard
    // is the last line so a malformed re-read can never poison the
    // rollback target. The cache-limit field is read under its own guard
    // BEFORE the assignment, so a throwing getter also leaves confirmed
    // state untouched.
    let cacheLimitBytes: unknown;
    // Snapshot copy FIRST (guarded spread): the confirmed rollback target
    // is this plain copy, never the caller's raw object — a per-read-varying
    // or throwing getter on the source can neither pair this note's
    // cache-limit read with a different object at assignment nor throw
    // on a later rollback read of the confirmed value.
    let snapshot: AppSettings;
    try {
      if (!isValidSettingsValue(settings)) return;
      snapshot = guardedSettingsSpread(settings);
      cacheLimitBytes = snapshot.maxPhotoCacheBytes;
    } catch { return; }
    if (seq >= confirmedSettingsSeq) {
      confirmedSettings = snapshot;
      confirmedSettingsSeq = seq;
      if (typeof cacheLimitBytes === 'number') {
        latestConfirmedCacheLimitBytes = cacheLimitBytes;
      }
      // Prune landed-but-unverified patches this confirmed value supersedes:
      // a patch at or before this seq is already accounted for by the
      // confirmed snapshot (every field it touched is <= the confirmed seq),
      // so retaining it would let a later synthesis merge its stale value
      // over a fresher external one — the double-fail-no-base case, whose
      // synthesis never noted/pruned anything, left exactly such a patch
      // behind for a later external read/event to be overwritten by.
      landedUnverifiedSettingsPatches = landedUnverifiedSettingsPatches.filter((p) => p.seq > seq);
    }
  };
  /** Merge earlier LANDED-but-unverified patches (seq < `currentSeq`, beyond
   *  the latest verified-read seq) into `base`, oldest first, canonicalized
   *  like the synthesis path. Returns `base` itself when nothing applies.
   *  A chained write's synthesis/rollback otherwise builds on a
   *  `confirmedSettings` that predates an earlier write's landed patch —
   *  and that earlier write's own synthesis, seq-gated out by this write's
   *  note, can then never repair the rollback target or the local value. */
  const withEarlierLandedSettingsPatches = (base: AppSettings, currentSeq: number): AppSettings => {
    // Fully guarded: a throwing getter on `base` (its spread), a hostile
    // landed patch, or a throwing patch read must degrade to `base` (or
    // the partial merge) instead of escaping — synthesis/rollback call
    // this inside their catch, and a throw there would mask the original
    // write error and skip the rollback publish.
    let merged: AppSettings | null = null;
    try {
    const verifiedSeq = settingsWriteConfirmedSeq;
    const ordered = [...landedUnverifiedSettingsPatches].sort((a, b) => a.seq - b.seq);
    for (const landedPatch of ordered) {
      if (landedPatch.seq >= currentSeq || landedPatch.seq <= verifiedSeq) continue;
      merged ??= guardedSettingsSpread(base);
      for (const [key, intended] of Object.entries(landedPatch.patch)) {
        if (intended === undefined) continue;
        // Backend merge ignores non-AppSettings keys: never let a stray key
        // poison the synthesized/confirmed settings with it.
        if (!KNOWN_APP_SETTINGS_KEYS.has(key)) continue;
        const canonical = canonicalizeSettingsPatchValue(key, intended);
        // A field JSON omits on the wire (incl. a caption map whose
        // `toJSON` returns undefined) never reaches the backend: omit the
        // key from the merged patch instead of assigning the sentinel (or
        // an undefined that would read as a landed change).
        if (canonical === SETTINGS_WIRE_OMITTED) continue;
        (merged as unknown as Record<string, unknown>)[key] = canonical;
      }
    }
    } catch { /* hostile base/patch: fall through to the partial merge */ }
    return merged ?? base;
  };
  /** Merge the latest confirmed cache limit into a settings value whose read predates
   *  a cache-limit landing: the read's own `maxPhotoCacheBytes` is stale by construction
   *  (its fetch started before the backend cache commit the mirror landed), so noting or
   *  publishing it verbatim would poison the confirmed rollback target / local settings
   *  with the old limit. Other fields keep the read's (backend-confirmed) values. */
  const withLatestCacheLimit = (settings: AppSettings): AppSettings => {
    // Shape guard: a null/array/string (or getter-throwing) value is
    // returned UNCHANGED instead of being spread into a Franken-object or
    // throwing on the field read — callers treat such values as failed
    // reads / soft-failed slices and never publish them (see the landing
    // boundaries, which validate before publishing).
    try {
      if (!isValidSettingsValue(settings)) return settings;
      const currentLimit: unknown = settings.maxPhotoCacheBytes;
      return (latestConfirmedCacheLimitBytes !== null
        && currentLimit !== latestConfirmedCacheLimitBytes
        ? { ...settings, maxPhotoCacheBytes: latestConfirmedCacheLimitBytes }
        : settings);
    } catch { return settings; }
  };
  /** Land a backend-committed cache limit locally: bump both landed epochs (so
   *  load snapshots / consumption re-reads begun before the change see it as
   *  landed during their flight), patch ONLY the cache field of the confirmed
   *  rollback target, and publish the mirrored local settings. The confirmed
   *  patch is noted under the dedicated cache-mirror seq domain above — it
   *  must NOT advance `confirmedSettingsSeq` to the current (possibly
   *  in-flight, unconfirmed) write seq: doing so would reject a predecessor
   *  write's later confirmation (`seq < confirmedSettingsSeq`) and, if the
   *  newest write then double-failed, its rollback would publish this
   *  mirror's pre-predecessor fields. Keeping the confirmed seq untouched lets
   *  the predecessor confirm afterwards (its guarded read merges this clamped
   *  limit), while the cache-field patch alone keeps a double-failure
   *  rollback from republishing the pre-commit limit. The mirrored value is
   *  the backend-clamped one (`canonicalizeSettingsPatchValue`: 100 MB–10 GB),
   *  never the caller's raw `maxBytes`. */
  const landPhotoCacheLimitMirror = (maxBytes: number): void => {
    const clamped = canonicalizeSettingsPatchValue('maxPhotoCacheBytes', maxBytes);
    if (typeof clamped !== 'number' || !Number.isFinite(clamped)) return;
    // Validate the settings SNAPSHOTS and prepare both spreads BEFORE any
    // bump or patch: a throwing settings read/spread (or a truthy
    // non-settings value: array/string) must abort the mirror entirely —
    // no landed-seq bump, no confirmed patch, no publish — instead of
    // claiming a landing that never happened over a Franken-spread.
    let nextConfirmedSettings: AppSettings | null = null;
    let nextCurrentSettings: AppSettings | null = null;
    try {
      const currentSnapshot: unknown = get().settings;
      if (currentSnapshot) {
        if (!isValidSettingsValue(currentSnapshot)) return;
        nextCurrentSettings = { ...currentSnapshot, maxPhotoCacheBytes: clamped };
      }
      if (confirmedSettings) {
        if (!isValidSettingsValue(confirmedSettings)) return;
        if (cacheMirrorSeq + 1 >= confirmedCacheMirrorSeq) {
          nextConfirmedSettings = { ...confirmedSettings, maxPhotoCacheBytes: clamped };
        }
      }
    } catch { return; }
    cacheMirrorSeq += 1;
    const mirrorSeq = cacheMirrorSeq;
    settingsCacheLandedSeq += 1;
    settingsLandedSeq += 1;
    latestConfirmedCacheLimitBytes = clamped;
    if (nextConfirmedSettings) {
      confirmedCacheMirrorSeq = mirrorSeq;
      confirmedSettings = nextConfirmedSettings;
    }
    if (nextCurrentSettings) {
      set({ settings: nextCurrentSettings });
    }
  };
  /** Retry a deferred cache-limit converge once every settings write has fully
   *  settled (including its settle-time consumption re-read, tracked by
   *  `settingsWriteRuns`). Coalesced through `pendingCacheLimitConverge`: the
   *  loop re-reads afresh on each pass, and a pass that again finds a write in
   *  flight re-arms the pending flag (via the converge entry guard) and waits
   *  for the next settle instead of returning permanently. Background-only:
   *  the original `setCacheLimit` caller surfaces its invoke error without
   *  waiting for the in-flight write. */
  function scheduleCacheLimitConvergeRetry(): void {
    pendingCacheLimitConverge = true;
    if (cacheLimitConvergeRetrying) return;
    cacheLimitConvergeRetrying = true;
    void (async () => {
      try {
        let requeuedPasses = 0;
        for (;;) {
          while (settingsWriteRuns > 0 || settingsInFlight > 0) {
            await new Promise<void>((resolve) => { settingsWriteIdleWaiters.push(resolve); });
          }
          if (!pendingCacheLimitConverge) return;
          pendingCacheLimitConverge = false;
          await convergeSettingsAfterCacheLimitError();
          if (!pendingCacheLimitConverge) return;
          // The converge re-queued itself (its read failed transiently, or the
          // landed/cache seqs moved during its read): retry afresh through
          // this same chain until it converges (a fresh read also converges
          // to any newer cache write's committed value, superseding the
          // dropped attempt). Immediate retries cover the common one-shot
          // transient; after a few consecutive requeues, back off between
          // passes so a persistently failing read cannot spin this loop.
          // BOUNDED: after a fixed number of consecutive requeued attempts
          // the loop stops instead of re-reading `settings_get` every
          // second forever on a PERMANENT read failure (the converge never
          // converges, so the unconverged limit simply stays stale until
          // the next trigger). Dropping the pending flag here means only
          // a NEWER trigger (a later `setCacheLimit` error/mirror calling
          // the converge again, which re-arms this chain with a fresh
          // attempt budget) requeues — timer advancement alone never does.
          requeuedPasses += 1;
          if (requeuedPasses >= 5) {
            pendingCacheLimitConverge = false;
            return;
          }
          if (requeuedPasses >= 3) {
            const delay = Math.min(50 * 2 ** (requeuedPasses - 3), 1000);
            await new Promise<void>((resolve) => { setTimeout(resolve, delay); });
          }
        }
      } finally {
        cacheLimitConvergeRetrying = false;
        if (pendingCacheLimitConverge) scheduleCacheLimitConvergeRetry();
      }
    })();
  }
  /** Best-effort settings converge after a `photo_set_cache_limit` invoke error: the
   *  backend commits the DB row + in-memory limit BEFORE the eviction step that can
   *  fail (and before its status emit), so an error return can still mean the limit
   *  landed backend-side while local settings stay stale. Re-read `settings_get` and
   *  land it only when nothing fresher landed during the read (no write owns the
   *  settings, write/cache/landed seqs unchanged). If a settings write is in flight
   *  (at entry, or started during the read), its own re-read may predate the cache
   *  commit — or it may double-fail and roll back to the pre-commit confirmed
   *  settings — so the converge must not drop permanently: it retries after that
   *  write settles (see `scheduleCacheLimitConvergeRetry`). The same retry covers
   *  a transient `settings_get` failure and a landed/cache seq moving during the
   *  read (nothing fresher may be overwritten, but this attempt must not drop
   *  permanently either). Never throws: the caller still surfaces the original
   *  invoke error. */
  const convergeSettingsAfterCacheLimitError = async (): Promise<void> => {
    if (settingsInFlight > 0 || settingsWriteRuns > 0) {
      scheduleCacheLimitConvergeRetry();
      return;
    }
    const writeSeqAtReadStart = settingsSeq;
    const cacheLandedAtReadStart = settingsCacheLandedSeq;
    const landedAtReadStart = settingsLandedSeq;
    try {
      const settings = await invoke<AppSettings>('settings_get');
      // Shape guard: a malformed re-read soft-fails this converge — no
      // landed/cache seq bump, no confirmed note, no publish (the local
      // settings stay as they were; a later trigger reconverges). Throwing
      // here would instead requeue through the retry chain on a value
      // that may be permanently malformed.
      if (!isValidSettingsValue(settings)) return;
      if (settingsInFlight > 0 || settingsWriteRuns > 0 || settingsSeq !== writeSeqAtReadStart) {
        scheduleCacheLimitConvergeRetry();
        return;
      }
      if (settingsCacheLandedSeq !== cacheLandedAtReadStart
        || settingsLandedSeq !== landedAtReadStart) {
        // Something landed during the read (a settings event/load publish, or
        // a newer cache-limit mirror): this snapshot predates it, so landing
        // it would overwrite fresher local settings. Requeue through the
        // retry chain instead of dropping the converge permanently — the
        // retry's fresh read converges (to the newer landing's committed
        // backend value when a newer cache write superseded this attempt).
        scheduleCacheLimitConvergeRetry();
        return;
      }
      settingsCacheLandedSeq += 1;
      settingsLandedSeq += 1;
      const settingsSnapshot = guardedSettingsSpread(settings);
      noteConfirmedSettings(writeSeqAtReadStart, settingsSnapshot);
      set({ settings: settingsSnapshot });
    } catch {
      // Transient read failure: the backend-committed limit is still
      // unconverged locally, so requeue through the retry chain (which
      // backs off between consecutive requeued passes) instead of dropping
      // the converge permanently. The original cache-limit error still
      // surfaces to the `setCacheLimit` caller.
      scheduleCacheLimitConvergeRetry();
    }
  };
  /** After a monitors landing repaired the selection (selected display gone), persist
   *  + broadcast the repair like a user `selectMonitor` — via the emit helper, whose
   *  path has no same-id early return. No-op when the landing kept the selection.
   *  GDI-migration guard: a repair caused by an UNKNOWN previous id (one never in
   *  the pre-landing monitor list — e.g. a stale localStorage GDI name after the
   *  backend migrated display ids and its own persisted selection) must NOT be
   *  emitted or persisted: the `monitors[0]` fallback is not a user selection and
   *  broadcasting it with a fresh seq would overwrite the backend's migrated
   *  selection. Only a repair of a previously KNOWN selection is emitted; the
   *  localStorage copy otherwise moves only on an explicit `selectMonitor` or an
   *  explicit selection event from another window. */
  const emitSelectedMonitorRepairIfChanged = (previousId: string | null, previousWasKnown: boolean): void => {
    try {
      const nextId = get().selectedMonitorId;
      if (nextId && nextId !== previousId && previousWasKnown) {
        writeJson(SELECTED_MONITOR_KEY, nextId);
        emitSelectedMonitorSelection(nextId);
      }
    } catch { /* selection sync is best-effort; the local repair already landed */ }
  };
  /** Arrival seq of the last `settings://changed` already reflected in a published
   *  settings value (a direct event landing, or a queued event consumed after a
   *  write settled). A write's own `settings_get` publish does NOT advance it:
   *  that read can race the queued broadcast, so the settling write's start seq
   *  alone must not gate consumption — the consumption-time comparison against
   *  this seq decides whether the queued arrival is already published. */
  let publishedSettingsSeq = 0;
  /** Bumped when local playlists/albums/presets change through their actions. */
  let playlistsSeq = 0;
  let albumsSeq = 0;
  let presetsSeq = 0;
  /** Per-album mutation epoch for the migration reload fallback: each
   *  add/toggle/remove stamped at its action START (before the invoke —
   *  the backend commits before the invoke resolves, so post-invoke-only
   *  stamps missed backend-committed ops during migration flights) stamps
   *  the album slug (raw + canonical spellings) with a fresh global seq,
   *  so the fallback merge can tell which ids a user op mutated after its
   *  snapshot fetch started and skip resurrecting/overwriting those
   *  entries. The post-invoke stamp is kept as well (returned slug). */
  let albumMutationSeq = 0;
  /** STARTED stamps: set at action start (and again post-invoke). Protect an
   *  in-flight user op from a racing migration, but a failed-before-commit
   *  op CLEARS its started stamp (see `clearAlbumMutationStart`), so a
   *  started stamp alone must never permanently skip a legacy album. */
  const albumMutationSeqBySlug = new Map<string, number>();
  /** COMMITTED stamps: set only after the backend invoke succeeds. The
   *  migration's PERMANENT skip keys on these — a committed user op owns
   *  the slug's backend state; a started-but-failed op owns nothing. */
  const albumCommittedSeqBySlug = new Map<string, number>();
  /** Remove START stamps (same seq domain as started stamps): lets a
   *  migration add tell whether a user REMOVE landed during its flight —
   *  started or committed — so it can re-remove instead of resurrecting. */
  const albumRemoveSeqBySlug = new Map<string, number>();
  /** Toggle-OFF start stamps (same seq domain): set at a `toggleAlbum(false)`
   *  start (and again post-commit), cleared on failure like remove stamps.
   *  Lets a migration add tell whether a user toggle-OFF landed during its
   *  flight — the add upsert forces `is_enabled = 1`, so the migration must
   *  re-disable afterwards instead of leaving the overwritten enabled row. */
  const albumToggleOffSeqBySlug = new Map<string, number>();
  const albumSlugStampKeys = (albumSlug: string): string[] => {
    if (typeof albumSlug !== 'string' || !albumSlug) return [];
    const canonical = parseCanonicalAlbumSlug(albumSlug);
    return canonical && canonical !== albumSlug ? [albumSlug, canonical] : [albumSlug];
  };
  const noteAlbumMutation = (albumSlug: string, isRemove = false, isToggleOff = false): number => {
    if (typeof albumSlug !== 'string' || !albumSlug) return 0;
    albumMutationSeq += 1;
    for (const key of albumSlugStampKeys(albumSlug)) {
      albumMutationSeqBySlug.set(key, albumMutationSeq);
      // Per-slug latest-op wins: a re-add / toggle-ON (neither remove nor
      // toggle-off) supersedes an earlier remove/toggle-off for this slug,
      // and a remove/toggle-off supersedes the opposite stamp. Clearing
      // the opposite stamp here (at both start and post-commit stamps)
      // stops a migration recheck from acting on a stale remove/off after
      // the user re-added / toggled back on during its flight. A failed
      // op restores the cleared stamps via `clearAlbumMutationStart`.
      if (isRemove) {
        albumRemoveSeqBySlug.set(key, albumMutationSeq);
        albumToggleOffSeqBySlug.delete(key);
      } else if (isToggleOff) {
        albumToggleOffSeqBySlug.set(key, albumMutationSeq);
        albumRemoveSeqBySlug.delete(key);
      } else {
        albumRemoveSeqBySlug.delete(key);
        albumToggleOffSeqBySlug.delete(key);
      }
    }
    return albumMutationSeq;
  };
  const noteAlbumCommitted = (albumSlug: string): void => {
    if (typeof albumSlug !== 'string' || !albumSlug) return;
    albumMutationSeq += 1;
    for (const key of albumSlugStampKeys(albumSlug)) albumCommittedSeqBySlug.set(key, albumMutationSeq);
  };
  /** Pre-start stamp snapshot for `clearAlbumMutationStart`: the started/
   *  remove values each stamp key held before this op stamped them. */
  const snapshotAlbumStamps = (albumSlug: string): { started: Map<string, number | undefined>; remove: Map<string, number | undefined>; toggleOff: Map<string, number | undefined> } => {
    const started = new Map<string, number | undefined>();
    const remove = new Map<string, number | undefined>();
    const toggleOff = new Map<string, number | undefined>();
    for (const key of albumSlugStampKeys(albumSlug)) {
      started.set(key, albumMutationSeqBySlug.get(key));
      remove.set(key, albumRemoveSeqBySlug.get(key));
      toggleOff.set(key, albumToggleOffSeqBySlug.get(key));
    }
    return { started, remove, toggleOff };
  };
  /** Undo a failed-before-commit op's START stamp: restore each key this
   *  op stamped to its pre-start value, but only while the map still holds
   *  THIS op's seq (a newer concurrent op's stamp must survive). The
   *  opposite remove/toggle-off stamp this op CLEARED (latest-op-wins in
   *  `noteAlbumMutation`) is restored on the same terms: its map reads
   *  `undefined` (cleared, not re-stamped) while the started stamp still
   *  holds THIS op's seq — a newer op would have advanced the started
   *  stamp (and possibly re-stamped the cleared map), so a cleared map
   *  with a moved started stamp belongs to that newer op, not this one. */
  const clearAlbumMutationStart = (
    albumSlug: string,
    startedSeq: number,
    previous: { started: Map<string, number | undefined>; remove: Map<string, number | undefined>; toggleOff: Map<string, number | undefined> },
  ): void => {
    if (!startedSeq) return;
    for (const key of albumSlugStampKeys(albumSlug)) {
      const startedIsOurs = albumMutationSeqBySlug.get(key) === startedSeq;
      if (startedIsOurs) {
        const prev = previous.started.get(key);
        if (prev === undefined) albumMutationSeqBySlug.delete(key); else albumMutationSeqBySlug.set(key, prev);
      }
      if (albumRemoveSeqBySlug.get(key) === startedSeq
        || (startedIsOurs && albumRemoveSeqBySlug.get(key) === undefined)) {
        const prevRemove = previous.remove.get(key);
        if (prevRemove === undefined) albumRemoveSeqBySlug.delete(key); else albumRemoveSeqBySlug.set(key, prevRemove);
      }
      if (albumToggleOffSeqBySlug.get(key) === startedSeq
        || (startedIsOurs && albumToggleOffSeqBySlug.get(key) === undefined)) {
        const prevToggleOff = previous.toggleOff.get(key);
        if (prevToggleOff === undefined) albumToggleOffSeqBySlug.delete(key); else albumToggleOffSeqBySlug.set(key, prevToggleOff);
      }
    }
  };
  /** Policy-event epoch: bumped per `policy://state-changed`, tracked per monitor so a
   *  snapshot landing can tell events newer than itself (kept) from older ones. */
  let policyEventSeq = 0;
  const policyEventSeqByMonitor = new Map<string, number>();

  const refreshPhotoStatus = async () => {
    const seq = ++photoStatusSeq;
    const photoStatus = await invoke<PhotoStatus>('photo_get_status');
    // Shape guard: a null/non-object status is a NO-OP landing — no
    // publish and no landed-seq bump (bumping would falsely invalidate
    // fresher snapshots/fetches for a value that never landed).
    if (!isValidPhotoStatusValue(photoStatus)) return;
    if (seq === photoStatusSeq) {
      livePhotoLandedSeq += 1;
      set({ photoStatus });
    }
  };

  /** Best-effort status refresh for the photo mutation wrappers: the mutation
   *  already succeeded, so a failing `photo_get_status` must not reject the
   *  wrapper (a retry would re-execute the mutation — e.g. rotate/blacklist
   *  advancing twice). The status catches up through the next live event or
   *  refresh instead. Only true mutation errors surface to the caller. */
  const refreshPhotoStatusBestEffort = async () => {
    try { await refreshPhotoStatus(); } catch { /* mutation already landed */ }
  };

  /** QR/2FA events belong to the live attempt only: modal open, signing in, and the
   *  store attempt token matching the active attempt (or 0 when no attempt was ever
   *  started through the actions but state was externally seeded signing-in). */
  const authEventAllowed = (): boolean => {
    const state = get();
    if (!state.steamSigningIn || !state.authModalOpen) return false;
    if (activeSteamLoginAttempt !== 0) return state.steamLoginAttempt === activeSteamLoginAttempt;
    return state.steamLoginAttempt === 0;
  };

  /**
   * Start a new sign-in attempt only after the previous attempt's backend cancellation
   * has settled: QR/2FA events are untagged, so publishing the new attempt token while
   * the old attempt is still dying would let its stale events pass the new gate. The
   * prior attempt is invalidated (run bumped, active cleared, prompts cleared) BEFORE
   * the await so its continuation cannot publish either; the new token is published
   * only after the cancel settles. Returns null when superseded during the await
   * (close/logout/a newer attempt), in which case the caller must not start anything.
   */
  const beginSteamLoginAttempt = (): number | Promise<number | null> => {
    // A prior attempt counts as live only when the visible state agrees (signing-in, or
    // its token is the live active one — the same gate `authEventAllowed` uses), or a
    // cancellation is still in flight; a stale closure token after an external state
    // reset must not trigger a spurious cancel ahead of this attempt's own invoke.
    const state = get();
    const hadPriorAttempt = state.steamSigningIn
      || (activeSteamLoginAttempt !== 0 && state.steamLoginAttempt === activeSteamLoginAttempt)
      || steamLoginCancelPromise !== null;
    if (!hadPriorAttempt) {
      // Fast path stays synchronous: callers publish signing-in state in the same tick.
      const run = ++steamLoginRun;
      activeSteamLoginAttempt = run;
      return run;
    }
    steamLoginRun += 1;
    activeSteamLoginAttempt = 0;
    set({ qrMatrix: null, need2Fa: null, steamSigningIn: false, steamLoginAttempt: steamLoginRun });
    const invalidatedAt = steamLoginRun;
    return (async () => {
      await cancelSteamLoginBackend();
      if (steamLoginRun !== invalidatedAt) return null;
      const run = ++steamLoginRun;
      activeSteamLoginAttempt = run;
      return run;
    })();
  };

  /** Drain property + adjustment writes concurrently and wait until both are quiet
   *  even when one fails, so a preset never snapshots/applies half-landed values.
   *  Each prefix drain resolves the moment *its* prefix is quiet, so the two can
   *  finish at different times: a write scheduled for the earlier-finished prefix
   *  while the other was still draining would slip past a single combined await.
   *  Loop the pair until both prefixes are quiet in the same pass. */
  const drainWallpaperWrites = async (wallpaperId: string): Promise<void> => {
    // Baseline for the queue's failure log across the WHOLE operation: a write for the
    // earlier-quieted prefix can be scheduled, fail and leave the live maps while the
    // other prefix is still draining — dead by the final liveness check, and a fresh
    // drain() pass would baseline its failureSeq after it. The log check below is the
    // only record that such a failure happened at all.
    const startFailureSeq = wallpaperWrites.failureGeneration();
    const propPrefix = `prop:${wallpaperId}:`;
    const adjKey = adjustmentWriteKey(wallpaperId);
    let hasFailure = false;
    for (;;) {
      const settled = await Promise.allSettled([
        wallpaperWrites.drain(propPrefix),
        wallpaperWrites.drain(adjKey),
      ]);
      if (!hasFailure && settled.some((r) => r.status === 'rejected')) hasFailure = true;
      if (!hasPendingWrites(wallpaperId)) break;
    }
    const recorded = [wallpaperWrites.firstFailureSince(propPrefix, startFailureSeq), wallpaperWrites.firstFailureSince(adjKey, startFailureSeq)]
      .filter((f): f is { error: unknown; seq: number } => !!f)
      .sort((a, b) => a.seq - b.seq);
    if (recorded.length > 0) throw recorded[0].error;
    if (hasFailure) {
      // Recheck at throw time: a superseding write that landed after the captured
      // drain rejection clears the recorded failure, so the sticky rejection must
      // not be rethrown when no failure is recorded any more.
      const stillRecorded = [wallpaperWrites.firstFailureSince(propPrefix, startFailureSeq), wallpaperWrites.firstFailureSince(adjKey, startFailureSeq)]
        .filter((f): f is { error: unknown; seq: number } => !!f)
        .sort((a, b) => a.seq - b.seq);
      if (stillRecorded.length > 0) throw stillRecorded[0].error;
    }
  };

  /** True while a debounced property/adjustment write for this wallpaper is not yet confirmed. */
  const hasPendingWrites = (wallpaperId: string) =>
    wallpaperWrites.hasPending(`prop:${wallpaperId}:`)
    || wallpaperWrites.hasPending(adjustmentWriteKey(wallpaperId));

  /** Flush a deferred `wallpaper://changed` re-add after its delete FAILED
   *  with the row intact (the caller settles the in-flight marker first, so
   *  the spend helper no longer skips the id): spend the tombstone and
   *  upsert the deferred item, mirroring the changed handler's own
   *  pending-writes guard. A still-flying concurrent delete keeps it
   *  deferred. */
  const flushPendingWallpaperChangedReAdd = (wallpaperId: string): void => {
    const pending = pendingWallpaperChangedReAdds.get(wallpaperId);
    if (!pending) return;
    if ((wallpaperDeleteInvokeInFlight.get(wallpaperId) ?? 0) > 0) return;
    // Skip guard FIRST (mirroring the immediate `wallpaper://changed`
    // landing): when the local item exists AND owns fresher values than
    // the deferred payload — either a write is still pending now, or a
    // write SCHEDULED since the deferral was captured has since settled
    // during the delete flight (no longer pending, so
    // `hasPendingWrites` alone misses it — `keysScheduledSince` against
    // the capture-time schedule generation still sees it) — the settled
    // local values win and this flush lands NOTHING: it must consume no
    // deferral, spend no tombstone and bump no landed seq for a landing
    // that never happened.
    const writeScheduledSinceCapture = (() => {
      try {
        if (pending.propKeysPendingAtCapture.length > 0 || pending.adjustmentsPendingAtCapture) return true;
        if (wallpaperWrites.keysScheduledSince(`prop:${wallpaperId}:`, pending.writeScheduleSeqAtCapture).length > 0) return true;
        return wallpaperWrites.scheduledSince(adjustmentWriteKey(wallpaperId), pending.writeScheduleSeqAtCapture);
      } catch { return false; }
    })();
    // Outer-guard snapshot, read ONCE here: the local entry (per-entry
    // guarded id reads — a throwing getter reads as no-match), its
    // existence, and the pending-writes verdict. The inner `set` below
    // reuses THIS snapshot instead of re-reading `wallpapers`/`hasPendingWrites`
    // (a per-read-varying getter or a write settling between the reads
    // could pair the outer verdict with a different inner one).
    let localItemAtGuard: WallpaperItem | undefined;
    let pendingWritesAtGuard = false;
    try {
      const currentWallpapers: unknown = get().wallpapers;
      if (Array.isArray(currentWallpapers)) {
        localItemAtGuard = currentWallpapers.find((w) => wallpaperEntryMatchesId(w, wallpaperId));
      }
    } catch { localItemAtGuard = undefined; }
    try { pendingWritesAtGuard = hasPendingWrites(wallpaperId); } catch { pendingWritesAtGuard = false; }
    const localExistsAtGuard = localItemAtGuard !== undefined;
    const skipFlush = localExistsAtGuard && (pendingWritesAtGuard || writeScheduledSinceCapture);
    if (skipFlush) return;
    pendingWallpaperChangedReAdds.delete(wallpaperId);
    spendDeletedWallpaperTombstones([wallpaperId]);
    liveWallpapersLandedSeq += 1;
    set((state) => {
      // Reuse the outer-guard snapshot above — never re-read the local
      // entry or the pending-writes state inside the updater.
      if (localExistsAtGuard && (pendingWritesAtGuard || writeScheduledSinceCapture)) {
        return state;
      }
      // A favorite that landed/settled during the delete flight (after the
      // deferred payload was captured) is fresher than its stale
      // `isFavorite`: keep the local value over the re-added item's.
      const localItem = localItemAtGuard;
      const item = preserveLocalFavoriteIfChangedSince(localItem, pending.item, pending.favoriteEpochAtCapture);
      return { wallpapers: upsertWallpaper(state.wallpapers, item) };
    });
  };

  /**
   * A freshly listed library with local edits preserved, field by field: only the
   * properties whose debounced writes are still pending (and adjustments while its write
   * is pending) keep their optimistic local values. Everything else takes the listed
   * value, so a failed write is rolled back by the re-list instead of being pinned
   * forever just because an unrelated sibling write is still in flight.
   */
  /** Pending debounced writes per wallpaper, captured at fetch start: the snapshot
   *  being landed was read against exactly this pending set, so a write that settles
   *  (or starts) during the flight must not change which fields the snapshot wins. */
  type PendingWritesSnapshot = Map<string, { propKeys: string[]; adjustments: boolean; scheduledSinceSeq: number }>;
  const capturePendingWrites = (wallpapers: WallpaperItem[]): PendingWritesSnapshot => {
    const snapshot: PendingWritesSnapshot = new Map();
    // Write-start generation at capture: a write scheduled after this (even if it also
    // settles before the snapshot lands) is not in the snapshot's backend read, so its
    // optimistic local value must win — the pending-at-landing union alone misses it.
    const scheduledSinceSeq = wallpaperWrites.scheduleGeneration();
    // Guarded per-entry reads: `wallpaperId` is read ONCE into a captured
    // local under its own guard — a hostile entry (throwing getter,
    // null/non-object entry, non-string id) is SKIPPED instead of escaping
    // the capture and aborting the landing that asked for it, and a
    // per-read-varying getter can never pair one read's id with another
    // read's write keys.
    try {
      for (const w of wallpapers) {
        let wallpaperId: unknown;
        try { wallpaperId = (w as { wallpaperId?: unknown } | null | undefined)?.wallpaperId; } catch { continue; }
        if (typeof wallpaperId !== 'string') continue;
        try {
          const propPrefix = `prop:${wallpaperId}:`;
          snapshot.set(wallpaperId, {
            propKeys: wallpaperWrites.pendingKeys(propPrefix).map((key) => propKeyFromSlicedWriteKey(key.slice(propPrefix.length))),
            adjustments: wallpaperWrites.hasPending(adjustmentWriteKey(wallpaperId)),
            scheduledSinceSeq,
          });
        } catch { /* hostile pending-key read: skip this entry */ }
      }
    } catch { /* hostile iteration: keep the entries captured so far */ }
    return snapshot;
  };

  /** Monitor ids with a volume write pending right now. The write key is exactly
   *  `monitor-volume:<id>` (views) or the terminated `monitor-volume:<id>:` form;
   *  matching whole keys keeps `DISPLAY-1` from prefix-matching `DISPLAY-12`. */
  const pendingVolumeMonitorIds = (): Set<string> => {
    const ids = new Set<string>();
    for (const key of wallpaperWrites.pendingKeys('monitor-volume:')) {
      const rest = key.slice('monitor-volume:'.length);
      ids.add(rest.endsWith(':') ? rest.slice(0, -1) : rest);
    }
    return ids;
  };

  const mergeListedWallpapers = (
    current: WallpaperItem[],
    listed: WallpaperItem[],
    pendingAtFetchStart?: PendingWritesSnapshot,
  ): WallpaperItem[] => {
    if (!Array.isArray(listed)) return current;
    return listed.map((fresh) => {
      // Guarded per-entry id reads, ONCE per entry: the fresh id is
      // captured here and reused for the local lookup, the pending-write
      // keys and the snapshot get below (a throwing/per-read-varying
      // `wallpaperId` getter on either entry degrades to "no merge"
      // instead of escaping the publish `set` that calls this merge).
      let freshId: unknown;
      try { freshId = safeWallpaperId(fresh); } catch { freshId = undefined; }
      if (typeof freshId !== 'string') return fresh;
      const local = ((): WallpaperItem | undefined => {
        try {
          return Array.isArray(current)
            ? current.find((w) => wallpaperEntryMatchesId(w, freshId))
            : undefined;
        } catch { return undefined; }
      })();
      if (!local) return fresh;
      const captured = pendingAtFetchStart?.get(freshId);
      const propPrefix = `prop:${freshId}:`;
      // Union of the pending set captured at fetch start and the set pending *now*:
      // a write started during the flight was not in the snapshot's read (the backend
      // had not received it yet), so the snapshot must not win over its optimistic
      // local value either. Writes pending at landing are captured at landing too.
      const livePropKeys = wallpaperWrites.pendingKeys(propPrefix).map((key) => propKeyFromSlicedWriteKey(key.slice(propPrefix.length)));
      // Plus every key whose write *started* after the snapshot's fetch-start capture:
      // started-and-settled during the flight is no longer pending now, but the snapshot
      // was read before that write landed backend-side, so the local value still wins.
      const startedPropKeys = captured
        ? wallpaperWrites.keysScheduledSince(propPrefix, captured.scheduledSinceSeq).map((key) => propKeyFromSlicedWriteKey(key.slice(propPrefix.length)))
        : [];
      const pendingPropKeys = captured ? [...new Set([...captured.propKeys, ...startedPropKeys, ...livePropKeys])] : livePropKeys;
      const adjustmentsPending = (captured?.adjustments ?? false)
        || wallpaperWrites.hasPending(adjustmentWriteKey(freshId))
        || (captured ? wallpaperWrites.scheduledSince(adjustmentWriteKey(freshId), captured.scheduledSinceSeq) : false);
      if (pendingPropKeys.length === 0 && !adjustmentsPending) return fresh;
      let merged: WallpaperItem;
      try { merged = { ...fresh }; } catch { return fresh; }
      if (pendingPropKeys.length > 0) {
        // Guarded property reads: a throwing `userProperties` getter on
        // either entry degrades that side to an empty map instead of
        // aborting the publish `set` mid-merge.
        let localProps: Record<string, unknown> = {};
        try {
          const lp: unknown = local.userProperties;
          if (lp && typeof lp === 'object') localProps = lp as Record<string, unknown>;
        } catch { localProps = {}; }
        let freshProps: Record<string, unknown> = {};
        try {
          const fp: unknown = fresh.userProperties;
          if (fp && typeof fp === 'object') freshProps = fp as Record<string, unknown>;
        } catch { freshProps = {}; }
        let userProperties: Record<string, unknown>;
        try { userProperties = { ...freshProps }; } catch { userProperties = {}; }
        for (const key of pendingPropKeys) {
          try {
            if (Object.hasOwn(localProps, key)) userProperties[key] = localProps[key];
          } catch { /* unreadable pending key: keep the fresh value */ }
        }
        merged.userProperties = userProperties as WallpaperItem['userProperties'];
      }
      if (adjustmentsPending) {
        try { merged.adjustments = local.adjustments; } catch { /* keep the fresh adjustments */ }
      }
      return merged;
    });
  };

  /**
   * Fresh monitors with this window's not-yet-sent state overlaid: a pending
   * monitor-volume debounce wins over the value read before it was sent (every reload
   * path, not just `refreshLive`), and optionally the locally-known paused state wins
   * over the reload (apply/delete paths, whose `monitors_list` can lag the toggle).
   */
  const mergeLiveMonitors = (
    current: MonitorInfo[],
    fresh: MonitorInfo[],
    preservePaused = false,
    pendingVolumeAtFetchStart?: ReadonlySet<string>,
    volumeScheduledSinceSeq?: number,
  ): MonitorInfo[] =>
    fresh.map((monitor) => {
      // Per-entry guarded merge: `loadAll` passes snapshot-validated
      // copies (their `volume`/`userPaused` were captured during
      // validation, so a throwing getter there soft-failed the monitors
      // slice before this merge ever runs), and the remaining raw reads
      // here — the existing entry's fields, a hostile `current` list —
      // degrade per entry to the fresh entry instead of escaping the
      // publish `set` and rejecting the whole load.
      try {
        let monitorId: unknown;
        try { monitorId = monitor.monitorId; } catch { return monitor; }
        const existing = ((): MonitorInfo | undefined => {
          try {
            return Array.isArray(current)
              ? current.find((m) => { try { return m?.monitorId === monitorId; } catch { return false; } })
              : undefined;
          } catch { return undefined; }
        })();
        if (!existing) return monitor;
        // Whole-key matching (see `pendingVolumeMonitorIds`). Union of the set captured
        // at fetch start, the set pending now, and writes that started-and-settled during
        // the flight (schedule generation): the snapshot read predates all of them, so
        // none may make its pre-write volume win over the local value.
        const volumePending = typeof monitorId === 'string' && ((pendingVolumeAtFetchStart?.has(monitorId) ?? false)
          || pendingVolumeMonitorIds().has(monitorId)
          || (volumeScheduledSinceSeq !== undefined
            && (wallpaperWrites.scheduledSince(monitorVolumeWriteKey(monitorId), volumeScheduledSinceSeq)
              || wallpaperWrites.scheduledSince(`monitor-volume:${monitorId}`, volumeScheduledSinceSeq))));
        let freshUserPaused: unknown;
        try { freshUserPaused = monitor.userPaused; } catch { freshUserPaused = undefined; }
        let freshVolume: unknown;
        try { freshVolume = monitor.volume; } catch { freshVolume = undefined; }
        let existingUserPaused: unknown;
        try { existingUserPaused = existing.userPaused; } catch { existingUserPaused = freshUserPaused; }
        let existingVolume: unknown;
        try { existingVolume = existing.volume; } catch { existingVolume = freshVolume; }
        const userPaused = preservePaused ? existingUserPaused : freshUserPaused;
        const volume = volumePending ? existingVolume : freshVolume;
        return userPaused === freshUserPaused && volume === freshVolume
          ? monitor
          : { ...monitor, userPaused: userPaused as boolean, volume: volume as number | undefined };
      } catch { return monitor; }
    });

  /**
   * Local mirror of the backend's delete scrub (playlists lose the wallpaper, playlists
   * it empties are dropped, displays falling back to Photos, selections repaired).
   * Used on success and on the failure path alike: the backend scrubs before it can
   * fail on file removal, so its writes must not leave stale local references behind.
   */
  const scrubDeletedWallpaper = (
    state: AppState,
    wallpaperId: string,
    listed?: WallpaperItem[],
  ): Partial<AppState> => {
    // Guarded filter: an entry whose id cannot be read is KEPT by identity
    // (unprovable ≠ the deleted id) instead of aborting the whole scrub.
    const wallpapers = listed ?? (Array.isArray(state.wallpapers)
      ? state.wallpapers.filter((w) => !wallpaperEntryMatchesId(w, wallpaperId))
      : state.wallpapers);
    // Mirror the backend scrub invariant: a playlist left with no item its mode
    // allows (not just an empty one — e.g. `workshop_only` left with only photo
    // draws) is deleted too, so its displays fall back like the backend's.
    const modeAllows = (p: Playlist, kind: string) =>
      p.mode === 'photos_only' ? kind !== 'workshop'
        : p.mode === 'workshop_only' ? kind === 'workshop'
          : true;
    // Guarded list leg (no bare `.flatMap`): a non-array live list keeps
    // its prior value verbatim, and a hostile ITERATION step discards the
    // partial accumulator and keeps the prior list — publishing a prefix
    // would silently drop every playlist after the throw. Per-entry reads
    // stay individually guarded inside the loop.
    let playlists: Playlist[];
    {
      const rawPlaylists: unknown = state.playlists;
      if (!Array.isArray(rawPlaylists)) {
        playlists = rawPlaylists as Playlist[];
      } else {
        const scrubbed: Playlist[] = [];
        let iterationFailed = false;
        try {
          for (const p of rawPlaylists as Playlist[]) {
            // Guarded items read: non-array `items`, a null/non-object entry, or
            // any throwing entry/`mode` read skips THIS playlist unchanged
            // instead of escaping the scrub (and aborting every other
            // playlist's scrub + the rest of the deletion landing).
            try {
              const rawItems: unknown = (p as { items?: unknown } | null | undefined)?.items;
              if (!Array.isArray(rawItems)) { scrubbed.push(p); continue; }
              let badEntry = false;
              for (const entry of rawItems) {
                if (!entry || typeof entry !== 'object') { badEntry = true; break; }
              }
              if (badEntry) { scrubbed.push(p); continue; }
              const items = rawItems as Playlist['items'];
              const contained = items.some((i) => i.kind === 'workshop' && i.wallpaperId === wallpaperId);
              if (!contained) { scrubbed.push(p); continue; }
              const nextItems = items.filter((i) => !(i.kind === 'workshop' && i.wallpaperId === wallpaperId));
              // Only a playlist that CONTAINED the deleted wallpaper and is now left
              // with no mode-allowed item is dropped (backend scrub invariant);
              // an unrelated playlist that was already empty/mode-invalid locally
              // is not this deletion's to drop or tombstone.
              if (nextItems.some((i) => modeAllows(p, i.kind))) {
                scrubbed.push({ ...p, items: nextItems });
              }
            } catch { scrubbed.push(p); }
          }
        } catch { iterationFailed = true; }
        playlists = iterationFailed ? (rawPlaylists as Playlist[]) : scrubbed;
      }
    }
    // Guarded dropped-compute: every `playlistId` read (original AND
    // surviving lists) is captured once under its own guard — a throwing
    // getter skips that entry instead of escaping the scrub and aborting
    // the whole deletion landing (tombstones, presets, monitor fallback).
    const survivingPlaylistIds = new Set<string>();
    try {
      for (const p of playlists) {
        try {
          const id: unknown = (p as { playlistId?: unknown } | null | undefined)?.playlistId;
          if (typeof id === 'string') survivingPlaylistIds.add(id);
        } catch { /* hostile surviving entry: not a known survivor */ }
      }
    } catch { /* hostile iteration: keep ids captured so far */ }
    const dropped = new Set<string>();
    try {
      for (const p of state.playlists) {
        let id: unknown;
        try { id = (p as { playlistId?: unknown } | null | undefined)?.playlistId; } catch { continue; }
        if (typeof id === 'string' && !survivingPlaylistIds.has(id)) dropped.add(id);
      }
    } catch { /* hostile iteration: keep drops captured so far */ }
    // Tombstone + seq-bump every playlist this deletion empties: an in-flight
    // `savePlaylist` for a dropped id must not resurrect it when its ack lands
    // (a fresh explicit save after the scrub clears the tombstone, as usual).
    for (const id of dropped) {
      deletedPlaylistTombstones.add(id);
      playlistSaveSeqById.set(id, (playlistSaveSeqById.get(id) ?? 0) + 1);
    }
    // Presets cascade-delete with the wallpaper backend-side (same transaction);
    // mirror that locally instead of leaving orphaned presets behind. Prune to the
    // landed wallpaper set, not just the target: a re-list that also drops other
    // wallpapers (concurrent backend deletes) must not orphan their presets either.
    const survivingIds = new Set<string>();
    try {
      if (Array.isArray(wallpapers)) {
        for (const w of wallpapers) {
          const wid: unknown = safeWallpaperId(w);
          if (typeof wid === 'string') survivingIds.add(wid);
        }
      }
    } catch { /* keep the ids captured so far */ }
    const presetsByWallpaper = Object.fromEntries(
      Object.entries(state.presetsByWallpaper ?? {}).filter(([id]) => survivingIds.has(id)),
    );
    // Diagnostics for the deleted wallpaper (and any other id no longer listed)
    // are stale once the scrub lands: prune them with the wallpaper itself.
    const diagnosticsByWallpaper = Object.fromEntries(
      Object.entries(state.diagnosticsByWallpaper ?? {}).filter(([id]) => survivingIds.has(id)),
    );
    // Guarded monitors leg (no bare `.map`): a non-array live list keeps
    // its prior value verbatim, a hostile iteration step discards the
    // partial accumulator and keeps the prior list, and per-monitor
    // `activeSource`/`activeWallpaperId` reads are captured once under
    // their own guards — a hostile monitor is kept unchanged instead of
    // aborting the whole scrub (and every other display's fallback).
    let monitors: MonitorInfo[];
    {
      const rawMonitors: unknown = state.monitors;
      if (!Array.isArray(rawMonitors)) {
        monitors = rawMonitors as MonitorInfo[];
      } else {
        const scrubbed: MonitorInfo[] = [];
        let iterationFailed = false;
        try {
          for (const m of rawMonitors as MonitorInfo[]) {
            try {
              let source: unknown;
              try { source = (m as { activeSource?: unknown } | null | undefined)?.activeSource; } catch { scrubbed.push(m); continue; }
              let sourceKind: unknown;
              try { sourceKind = (source as { kind?: unknown } | null | undefined)?.kind; } catch { scrubbed.push(m); continue; }
              // Source id fields read LAZILY per kind (mirroring the original
              // short-circuit): a playlist source whose unrelated
              // `wallpaperId` getter throws still falls back via its
              // playlist leg, and vice versa.
              let referencesDeleted = false;
              if (sourceKind === 'playlist') {
                let sourcePlaylistId: unknown;
                try { sourcePlaylistId = (source as { playlistId?: unknown }).playlistId; } catch { scrubbed.push(m); continue; }
                referencesDeleted = typeof sourcePlaylistId === 'string' && dropped.has(sourcePlaylistId);
              }
              let activeWallpaperId: unknown;
              try { activeWallpaperId = (m as { activeWallpaperId?: unknown } | null | undefined)?.activeWallpaperId; } catch { scrubbed.push(m); continue; }
              referencesDeleted = referencesDeleted || activeWallpaperId === wallpaperId;
              if (!referencesDeleted && sourceKind === 'workshop') {
                let sourceWallpaperId: unknown;
                try { sourceWallpaperId = (source as { wallpaperId?: unknown }).wallpaperId; } catch { scrubbed.push(m); continue; }
                referencesDeleted = sourceWallpaperId === wallpaperId;
              }
              scrubbed.push(referencesDeleted
                ? { ...(safeShallowCopy(m) as unknown as MonitorInfo), activeSource: { kind: 'photo_api' } as WallpaperSource, activeWallpaperId: null }
                : m);
            } catch { scrubbed.push(m); }
          }
        } catch { iterationFailed = true; }
        monitors = iterationFailed ? (rawMonitors as MonitorInfo[]) : scrubbed;
      }
    }
    return {
      presetsByWallpaper,
      diagnosticsByWallpaper,
      wallpapers,
      selectedWallpaperId: Array.isArray(wallpapers) && wallpapers.some((w) => wallpaperEntryMatchesId(w, state.selectedWallpaperId))
        ? state.selectedWallpaperId
        : null,
      playlists,
      selectedPlaylistId:
        state.selectedPlaylistId && dropped.has(state.selectedPlaylistId) ? null : state.selectedPlaylistId,
      // Fall back EVERY display referencing the deleted wallpaper, mirroring the
      // backend switch: direct workshop displays, displays whose playlist was
      // dropped by the scrub, and displays still sourced to a surviving playlist
      // while showing the deleted item (their next refresh re-advances them).
      monitors,
      pendingUntrustedApplication:
        state.pendingUntrustedApplication?.wallpaperId === wallpaperId
          ? null
          : state.pendingUntrustedApplication,
    };
  };

  const setSavedAlbums = (savedAlbums: SavedAlbum[]) => {
    albumsSeq += 1;
    set({ savedAlbums });
  };

  /** Landed-seq stamp compare for the album ops (add/toggle/remove): at
   *  action START capture `albumsSeq` plus a snapshot of this slug's local
   *  entry (presence + JSON). At landing time, a moved `albumsSeq` alone
   *  does not suppress the landing (an unrelated album's landing merges
   *  fine over the current list) — but a landing that TOUCHED this slug
   *  (its entry changed/appeared/vanished since the snapshot, or a newer
   *  same-slug mutation started after this op's start stamp) is fresher
   *  than this op's backend flight, so the op's upsert/flip/filter must
   *  NOT land over it. */
  type AlbumLandingStamp = {
    albumsSeqAtStart: number;
    startedSeq: number;
    entrySnapshot: string | null;
    entryPresentAtStart: boolean;
  };
  const findAlbumEntryBySlugKeys = (list: unknown, keys: string[]): unknown => {
    try {
      if (!Array.isArray(list)) return undefined;
      return list.find((a) => {
        try {
          if (!a || typeof a !== 'object') return false;
          const slug: unknown = (a as { albumSlug?: unknown }).albumSlug;
          return typeof slug === 'string' && keys.includes(slug);
        } catch { return false; }
      });
    } catch { return undefined; }
  };
  const albumEntrySnapshot = (entry: unknown): string | null => {
    if (entry === undefined) return null;
    try { return JSON.stringify(entry) ?? null; } catch { return null; }
  };
  const captureAlbumLandingStamp = (albumSlug: string, startedSeq: number): AlbumLandingStamp => {
    let entryPresentAtStart = false;
    let entrySnapshot: string | null = null;
    try {
      const keys = albumSlugStampKeys(albumSlug);
      const entry = findAlbumEntryBySlugKeys(get().savedAlbums, keys);
      entryPresentAtStart = entry !== undefined;
      entrySnapshot = albumEntrySnapshot(entry);
    } catch { /* snapshot unavailable: the stamp compare falls back to seqs */ }
    return { albumsSeqAtStart: albumsSeq, startedSeq, entrySnapshot, entryPresentAtStart };
  };
  const albumLandingSuperseded = (albumSlug: string, stamp: AlbumLandingStamp): boolean => {
    try {
      // A newer same-slug mutation started after this op's start stamp:
      // it owns the slug's local landing now.
      const keys = albumSlugStampKeys(albumSlug);
      if (keys.some((k) => (albumMutationSeqBySlug.get(k) ?? 0) > stamp.startedSeq)) return true;
      // No landing at all during the flight: land normally.
      if (albumsSeq === stamp.albumsSeqAtStart) return false;
      // Something landed during the flight: suppress only when that
      // landing touched THIS slug (entry presence/value changed since the
      // start snapshot). An untouched slug entry merges over the fresher
      // list exactly as before.
      const entry = findAlbumEntryBySlugKeys(get().savedAlbums, keys);
      const presentNow = entry !== undefined;
      if (presentNow !== stamp.entryPresentAtStart) return true;
      return albumEntrySnapshot(entry) !== stamp.entrySnapshot;
    } catch { return false; }
  };

  /** One-time move of albums kept only in localStorage into the backend.
   *  `mutationSeqBaseline` is the per-slug mutation epoch captured when the
   *  `backendAlbums` snapshot was READ (loadAll fetch start): the migrate
   *  list derives from that snapshot, so its baseline must too — otherwise
   *  a user op landing during the load flight is already inside a
   *  migration-start baseline and the loop misses it (re-adding a removed
   *  album / toggling off a user's toggle). Falls back to a start-of-run
   *  capture only for a caller with no snapshot read to pair with. */
  const migrateLegacyLists = (backendAlbums: SavedAlbum[], mutationSeqBaseline?: Map<string, number>, committedSeqBaseline?: Map<string, number>): Promise<void> => {
    // Shape guard: a non-array backend snapshot is a failed read, not an
    // empty backend — never migrate (and never write the migrated flag or
    // delete the legacy keys) on its strength.
    let isList = false;
    try { isList = Array.isArray(backendAlbums); } catch { isList = false; }
    if (!isList) return Promise.resolve();
    if (migrating) return migrating;
    migrating = runMigration(backendAlbums, mutationSeqBaseline, committedSeqBaseline).finally(() => { migrating = null; });
    return migrating;
  };
  const runMigration = async (backendAlbums: SavedAlbum[], mutationSeqBaseline?: Map<string, number>, committedSeqBaseline?: Map<string, number>) => {
    // Strict migrated check: only the boolean `true` written by a completed
    // migration counts — a truthy non-boolean leftover is not completion.
    if (readJson<unknown>(MIGRATED_KEY, false) === true) return;
    // Array-only iteration (defense in depth for direct runMigration-sized
    // shapes): a non-array snapshot returns here, before the try whose
    // catch would write the migrated flag and delete the legacy keys.
    let backendIsArray = false;
    try { backendIsArray = Array.isArray(backendAlbums); } catch { backendIsArray = false; }
    if (!backendIsArray) return;
    // Distinguished shape-throw: a getter that throws while the validation
    // snapshots below are captured is RETRYABLE (the catch must not write
    // the migrated flag or delete the legacy keys — the entries may be
    // perfectly valid on a later launch once the hostile read settles).
    let migrationShapeThrow = false;
    try {
      // Validate the stored payload: `readJson` returns whatever JSON was
      // stored (an older/corrupt build may have written a non-array), and a
      // non-array must migrate as empty instead of throwing in the filter.
      const rawLegacy = readJson<unknown>(LEGACY_ALBUMS_KEY, []);
      const legacyStored = Array.isArray(rawLegacy) ? (rawLegacy as SavedAlbum[]) : [];
      // Plain validation-time snapshots of BOTH lists (slug/displayName/
      // isEnabled read ONCE each, guarded by the flagging inner catch):
      // everything below — the filter, the slug maps, the per-album loop —
      // reads only these copies, never the source objects again, so a
      // getter throwing/varying on a later read cannot pair one read's
      // verdict with another's or abort the migration into the catch.
      const backendSnapshot: SavedAlbum[] = [];
      const legacyStoredSnapshot: SavedAlbum[] = [];
      try {
        for (const backendAlbum of backendAlbums) {
          if (!backendAlbum || typeof backendAlbum !== 'object') continue;
          const slug: unknown = (backendAlbum as { albumSlug?: unknown }).albumSlug;
          if (typeof slug !== 'string') continue;
          const snapshotDisplayName: unknown = (backendAlbum as { displayName?: unknown }).displayName;
          const snapshotIsEnabled: unknown = (backendAlbum as { isEnabled?: unknown }).isEnabled;
          backendSnapshot.push({ albumSlug: slug, displayName: snapshotDisplayName, isEnabled: snapshotIsEnabled } as SavedAlbum);
        }
        for (const legacyAlbum of legacyStored) {
          if (!legacyAlbum || typeof legacyAlbum !== 'object') continue;
          const slug: unknown = (legacyAlbum as { albumSlug?: unknown }).albumSlug;
          if (typeof slug !== 'string') continue;
          const snapshotDisplayName: unknown = (legacyAlbum as { displayName?: unknown }).displayName;
          const snapshotIsEnabled: unknown = (legacyAlbum as { isEnabled?: unknown }).isEnabled;
          legacyStoredSnapshot.push({ albumSlug: slug, displayName: snapshotDisplayName, isEnabled: snapshotIsEnabled } as SavedAlbum);
        }
      } catch (snapshotError) {
        migrationShapeThrow = true;
        throw snapshotError;
      }
      const legacy = legacyAlbumsToMigrate(legacyStoredSnapshot, backendSnapshot);
      // Per-slug mutation epoch baseline: the loop must recheck it before
      // EACH add/toggle (like the reload fallback below rechecks its
      // fetch-start snapshot). A user toggle/remove landing while an earlier
      // album's invoke is in flight stamps this epoch; without the recheck
      // the loop would go on to add/toggle that slug over the user's op.
      // The baseline is the epoch at the backendAlbums snapshot's read (see
      // `migrateLegacyLists`), so an op stamped at its action START during
      // that load flight — already backend-committed by migration start —
      // is > baseline here and owns its slug.
      const mutationSeqBySlugAtMigrationStart = mutationSeqBaseline ?? new Map(albumMutationSeqBySlug);
      const committedSeqBySlugAtMigrationStart = committedSeqBaseline ?? new Map(albumCommittedSeqBySlug);
      const stampKeysForSlug = (slug: string): string[] => {
        const canonical = parseCanonicalAlbumSlug(slug);
        return canonical && canonical !== slug ? [slug, canonical] : [slug];
      };
      // Snapshot-enabled started toggle-ON at/under the load baseline: a
      // `toggleAlbum(true)` STARTED before this load's baseline was captured
      // stamps the started registry at a seq the baseline already holds
      // (`<= baseline`, so the `> baseline` check below misses it), the
      // backend commits the enable before the invoke resolves (so the
      // snapshot row reads enabled while the legacy record reads disabled),
      // but the frontend COMMITTED stamp is only set post-invoke — while
      // that invoke is still gated the committed stamp is absent (or is an
      // older op's, allocated before this started stamp), so
      // `albumAnyCommittedToggleOn` misses it too and the migration's
      // post-add disable toggle would switch the album back off over the
      // user's in-flight toggle-ON. Treat exactly that shape — snapshot row
      // enabled, legacy record disabled, a started registry entry at a
      // stamp `<= baseline` that no committed stamp has overtaken yet, and
      // whose latest op is not a toggle-OFF — as STARTED: the loop defers
      // it and the end-of-run recheck retries next launch (or permanently
      // skips once the toggle commits), instead of toggling it back off.
      // A toggle-ON that already committed frontend-side allocates its
      // committed stamp AFTER its latest started stamp, so it reads as
      // committed (handled by `albumAnyCommittedToggleOn`), not in flight.
      const legacyAlbumBySlugKey = new Map<string, SavedAlbum>();
      for (const legacyAlbum of legacy) {
        if (!legacyAlbum || typeof legacyAlbum.albumSlug !== 'string') continue;
        for (const k of stampKeysForSlug(legacyAlbum.albumSlug)) legacyAlbumBySlugKey.set(k, legacyAlbum);
      }
      const backendAlbumBySlugKey = new Map<string, SavedAlbum>();
      for (const backendAlbum of backendSnapshot) {
        if (!backendAlbum || typeof backendAlbum.albumSlug !== 'string') continue;
        for (const k of stampKeysForSlug(backendAlbum.albumSlug)) backendAlbumBySlugKey.set(k, backendAlbum);
      }
      const albumSnapshotEnabledStartedToggleOn = (slug: string): boolean => {
        const keys = stampKeysForSlug(slug);
        const legacyRow = keys.map((k) => legacyAlbumBySlugKey.get(k)).find((row) => row !== undefined);
        if (!legacyRow || legacyRow.isEnabled !== false) return false;
        const backendRow = keys.map((k) => backendAlbumBySlugKey.get(k)).find((row) => row !== undefined);
        if (!backendRow || backendRow.isEnabled === false) return false;
        const startedAtOrBeforeBaseline = keys.some((k) => {
          const started = albumMutationSeqBySlug.get(k) ?? 0;
          const baseline = mutationSeqBySlugAtMigrationStart.get(k) ?? 0;
          return started > 0 && started <= baseline;
        });
        if (!startedAtOrBeforeBaseline) return false;
        const latestStarted = keys.reduce(
          (latest, k) => Math.max(latest, albumMutationSeqBySlug.get(k) ?? 0), 0,
        );
        const latestCommitted = keys.reduce(
          (latest, k) => Math.max(latest, albumCommittedSeqBySlug.get(k) ?? 0), 0,
        );
        if (latestCommitted >= latestStarted) return false;
        const latestToggleOff = keys.reduce(
          (latest, k) => Math.max(latest, albumToggleOffSeqBySlug.get(k) ?? 0), 0,
        );
        return !(latestToggleOff > 0 && latestToggleOff === latestStarted);
      };
      // STARTED > baseline: a user op is (or was) in flight for this slug —
      // skip while in flight, recheck at the end (committed → user owns;
      // failed-and-cleared → migrate now; still in flight → retry next launch).
      const albumStartedDuringMigration = (slug: string): boolean =>
        stampKeysForSlug(slug).some(
          (k) => (albumMutationSeqBySlug.get(k) ?? 0) > (mutationSeqBySlugAtMigrationStart.get(k) ?? 0),
        ) || albumSnapshotEnabledStartedToggleOn(slug);
      // COMMITTED > baseline: a user op actually landed backend-side — the
      // only stamp that permanently skips a legacy album (its backend state
      // already reflects the user's intent, so the legacy key may go).
      const albumCommittedDuringMigration = (slug: string): boolean =>
        stampKeysForSlug(slug).some(
          (k) => (albumCommittedSeqBySlug.get(k) ?? 0) > (committedSeqBySlugAtMigrationStart.get(k) ?? 0),
        );
      // A committed user op already INSIDE the load baseline compares EQUAL
      // to it (`> baseline` misses it): on a retry run after an earlier
      // failed migration, a committed REMOVE from before this load would
      // resurrect its album. The backend snapshot is the arbiter — a slug
      // with ANY committed stamp that is absent from it was deliberately
      // dealt with (removed), so skip it permanently too. A committed
      // add/toggle leaves the slug PRESENT in the snapshot and is covered
      // by the `> baseline` check / the legacy filter instead.
      const backendAlbumSlugKeys = new Set<string>();
      for (const backendAlbum of backendSnapshot) {
        if (!backendAlbum || typeof backendAlbum.albumSlug !== 'string') continue;
        backendAlbumSlugKeys.add(backendAlbum.albumSlug);
        const canonicalBackendSlug = parseCanonicalAlbumSlug(backendAlbum.albumSlug);
        if (canonicalBackendSlug) backendAlbumSlugKeys.add(canonicalBackendSlug);
      }
      const albumCommittedAndAbsentFromBackend = (slug: string): boolean =>
        stampKeysForSlug(slug).some((k) => (albumCommittedSeqBySlug.get(k) ?? 0) > 0)
        && !stampKeysForSlug(slug).some((k) => backendAlbumSlugKeys.has(k));
      // ANY committed toggle-ON stamp, not only `> baseline`: on a retry
      // run (the migrated flag is still unwritten, which is exactly when
      // this migration is running at all) a user toggle-ON that committed
      // BEFORE this load's baseline compares EQUAL to that baseline, so
      // `albumMutatedDuringMigration`'s `> baseline` checks miss it and
      // the migration's post-add disable toggle would switch the album
      // back off over the user's committed toggle-ON. Like the remove arm
      // above, honor ANY committed stamp (`> 0`) here. A committed
      // toggle-OFF is not a toggle-ON: its toggle-off stamp is still this
      // slug's newest started stamp (a toggle-ON/add clears that stamp),
      // so the disable toggle still runs after the add's enabled upsert
      // and leaves the album disabled as the user committed.
      const albumAnyCommittedToggleOn = (slug: string): boolean => {
        const keys = stampKeysForSlug(slug);
        if (!keys.some((k) => (albumCommittedSeqBySlug.get(k) ?? 0) > 0)) return false;
        const latestStarted = keys.reduce(
          (latest, k) => Math.max(latest, albumMutationSeqBySlug.get(k) ?? 0), 0,
        );
        const latestToggleOff = keys.reduce(
          (latest, k) => Math.max(latest, albumToggleOffSeqBySlug.get(k) ?? 0), 0,
        );
        return !(latestToggleOff > 0 && latestToggleOff === latestStarted);
      };
      const albumPermanentlySkippedByUserOp = (slug: string): boolean =>
        albumCommittedDuringMigration(slug) || albumCommittedAndAbsentFromBackend(slug);
      const albumMutatedDuringMigration = (slug: string): boolean =>
        albumStartedDuringMigration(slug) || albumCommittedDuringMigration(slug);
      // A user REMOVE still in flight for this slug: the newest started
      // stamp across its keys is a remove stamp that no committed stamp
      // has overtaken yet. This catches removes started AT/UNDER the load
      // baseline (stamp `<= baseline`, so every `> baseline` check above
      // misses them) exactly like the `> baseline` started arm — the
      // migration add must not run over an in-flight remove (it would
      // resurrect the album backend-side if the add lands after the
      // remove). The loop defers such slugs and rechecks at the end:
      // committed by then -> permanent skip; failed-and-cleared ->
      // migrate now; still in flight -> retry next launch.
      const albumRemoveStartedNotCommitted = (slug: string): boolean => {
        const keys = stampKeysForSlug(slug);
        const latestOf = (bySlug: Map<string, number>): number => keys.reduce(
          (latest, k) => Math.max(latest, bySlug.get(k) ?? 0), 0,
        );
        const latestRemove = latestOf(albumRemoveSeqBySlug);
        return latestRemove > 0
          && latestRemove === latestOf(albumMutationSeqBySlug)
          && latestOf(albumCommittedSeqBySlug) < latestRemove;
      };
      let failed = false;
      // Slugs skipped only because a user op was IN FLIGHT (started stamp,
      // not yet committed): rechecked after the main loop — committed by
      // then → user owns the slug (permanent skip); failed-and-cleared →
      // migrate now; still in flight → `failed` (retry next launch, legacy
      // keys kept). A started stamp alone must never reach the flag/key
      // deletion below as a silent skip: a failed-before-commit op would
      // otherwise lose a never-migrated album for good.
      const deferredAlbums: SavedAlbum[] = [];
      const migrateOneAlbum = async (album: SavedAlbum): Promise<void> => {
        const removeSeqAtAddStart = new Map(
          stampKeysForSlug(album.albumSlug).map((k) => [k, albumRemoveSeqBySlug.get(k) ?? 0] as const),
        );
        const toggleOffSeqAtAddStart = new Map(
          stampKeysForSlug(album.albumSlug).map((k) => [k, albumToggleOffSeqBySlug.get(k) ?? 0] as const),
        );
        try {
          await invoke<SavedAlbum>('photo_add_album', { urlOrSlug: album.albumSlug, displayName: album.displayName });
          // Recheck after the add too: a user REMOVE started/committed while
          // THIS add was in flight must not be undone by the add landing
          // after it — remove the just-migrated album again so the user's
          // removal stands. (A remove that failed-and-cleared its stamp
          // before this recheck does not trigger it.) Latest-op-wins: act
          // only when the newest started stamp across this slug's keys is
          // still that remove — a later re-add (which also clears the
          // remove stamp in `noteAlbumMutation`, per key it stamps) must
          // not be overwritten by a re-remove keyed on the older remove.
          const stampKeys = stampKeysForSlug(album.albumSlug);
          const latestStampSeqAcrossKeys = (bySlug: Map<string, number>): number => stampKeys.reduce(
            (latest, k) => Math.max(latest, bySlug.get(k) ?? 0), 0,
          );
          // `> removeSeqAtAddStart` covers a remove that STARTED during
          // this add; the in-flight arm additionally covers a remove that
          // was already started (still uncommitted) when this add began —
          // e.g. at/under the load baseline, or started reentrantly
          // between the loop gate's check and the capture above — which
          // the `>` comparison against the add-start capture would miss.
          const removedDuringAdd = albumRemoveStartedNotCommitted(album.albumSlug)
            || (stampKeys.some(
              (k) => (albumRemoveSeqBySlug.get(k) ?? 0) > (removeSeqAtAddStart.get(k) ?? 0),
            ) && latestStampSeqAcrossKeys(albumMutationSeqBySlug) === latestStampSeqAcrossKeys(albumRemoveSeqBySlug));
          if (removedDuringAdd) {
            try {
              await get().removeAlbum(album.albumSlug);
            } catch (error) {
              // A user remove that COMMITTED first (after this add landed,
              // before this re-remove) already removed the row, so the
              // re-remove rejects with the exact permanent shape
              // "Album '<slug>' is not saved": the user's removal stands and
              // this slug is permanently migrated-away — do not set
              // `failed`, or the flag/legacy keys are retained and the
              // album resurrects on the next launch. Any other error is a
              // genuine retryable failure.
              const message = (() => { try { return errorMessage(error); } catch { return safeErrorText(error); } })();
              const canonicalSlug = parseCanonicalAlbumSlug(album.albumSlug);
              const albumNotSaved = canonicalSlug !== null
                ? message === `Album '${canonicalSlug}' is not saved`
                : /^Album '[^']+' is not saved$/.test(message);
              if (!albumNotSaved) failed = true;
            }
            return;
          }
          // Recheck a user toggle-OFF during THIS add too: the add upsert
          // forces `is_enabled = 1`, overwriting a toggle-off that committed
          // while the add was in flight — and merely skipping the migration
          // toggle below (the mutated check) would preserve that wrong
          // enabled row, not the user's disabled intent. Re-disable now so
          // the user's toggle-off stands over the add's upsert.
          // Latest-op-wins, as for the remove recheck above: a toggle-ON
          // after the toggle-off supersedes it, so only re-disable when
          // the toggle-off is still this slug's newest started stamp.
          const toggledOffDuringAdd = stampKeys.some(
            (k) => (albumToggleOffSeqBySlug.get(k) ?? 0) > (toggleOffSeqAtAddStart.get(k) ?? 0),
          ) && latestStampSeqAcrossKeys(albumMutationSeqBySlug) === latestStampSeqAcrossKeys(albumToggleOffSeqBySlug);
          if (toggledOffDuringAdd) {
            await invoke('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
            return;
          }
          // Recheck before the disable toggle too: a user toggle/remove
          // landing while THIS add was in flight must not be overwritten by
          // the migration's legacy `isEnabled: false`. The any-committed
          // toggle-ON arm covers a toggle-ON committed before this load's
          // baseline (equal to it, so the `> baseline` mutated check above
          // misses it on a retry run with the migrated flag unwritten). The
          // snapshot-enabled started arm covers the remaining gap: a
          // toggle-ON started at/under that baseline whose frontend
          // committed stamp is not set yet (post-invoke only) — the backend
          // snapshot already reads enabled over the legacy-disabled record.
          if (album.isEnabled === false && !albumMutatedDuringMigration(album.albumSlug)
            && !albumAnyCommittedToggleOn(album.albumSlug)
            && !albumSnapshotEnabledStartedToggleOn(album.albumSlug)) {
            await invoke('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
          }
        } catch (error) {
          // An album deleted upstream will never succeed, so it must not block the flag.
          // The same goes for a permanent invalid-slug rejection (defense in
          // depth if the backend parser and the local pre-check ever diverge).
          // Match ONLY the backend's exact permanent shapes: `photo_add_album`
          // maps NoPhotos/InvalidParameters to "Album '<slug>' not found or
          // has no public photos", and both slug parsers reject with the exact
          // "Invalid album URL or slug" / "Invalid album slug" strings. A
          // loose /not found/i would also exempt the TRANSIENT
          // EndpointNotFound ("endpoint not found (HTTP 404)" — the server
          // route does not exist yet), writing MIGRATED_KEY and deleting the
          // legacy keys: every saved album would be lost permanently instead
          // of retrying next launch.
          const message = (() => { try { return errorMessage(error); } catch { return safeErrorText(error); } })();
          const canonicalSlug = parseCanonicalAlbumSlug(album.albumSlug);
          const albumGone = canonicalSlug !== null
            ? message === `Album '${canonicalSlug}' not found or has no public photos`
            : /^Album '[^']+' not found or has no public photos$/.test(message);
          const invalidSlug = message === 'Invalid album URL or slug' || message === 'Invalid album slug';
          // "is not saved" after a user remove (mutation seq advanced during
          // migration): the slug was intentionally removed, so dropping the
          // legacy entry is permanent — NOT a retryable failure that would
          // resurrect it on the next launch. Without the remove evidence,
          // "is not saved" stays retryable like any other failure.
          const albumNotSaved = canonicalSlug !== null
            ? message === `Album '${canonicalSlug}' is not saved`
            : /^Album '[^']+' is not saved$/.test(message);
          const notSavedAfterRemove = albumNotSaved && albumMutatedDuringMigration(album.albumSlug);
          if (!albumGone && !invalidSlug && !notSavedAfterRemove) failed = true; // offline, budget, or transient endpoint: try next launch
        }
      };
      for (const album of legacy) {
        // An unparseable legacy slug will NEVER succeed (the backend rejects
        // it before any network/limiter spend with "Invalid album URL or
        // slug"): drop the entry as migrated-skip instead of marking the
        // migration failed — otherwise MIGRATED_KEY is never written, the
        // legacy keys are never removed, and every launch re-runs the
        // doomed `photo_add_album` network+limiter attempt forever.
        // Retryable failures (offline/budget) still set `failed` below.
        if (typeof album.albumSlug !== 'string' || parseCanonicalAlbumSlug(album.albumSlug) === null) continue;
        // Defense in depth (see `legacyAlbumsToMigrate`): a present non-string
        // displayName is a permanent rejection, never a retryable failure —
        // skip it as migrated-skip so the flag can still be written.
        const migrationDisplayName: unknown = (album as { displayName?: unknown }).displayName;
        if (migrationDisplayName !== undefined && migrationDisplayName !== null && typeof migrationDisplayName !== 'string') continue;
        // A user add/toggle/remove for this slug COMMITTED after the
        // snapshot baseline (e.g. while an earlier album's invoke was in
        // flight): the user's op owns the slug now — permanent skip, the
        // legacy key may go with the rest. The committed-and-absent arm
        // covers a remove that committed before this load's baseline (it
        // compares equal to the baseline, so `>` alone would resurrect it
        // on a retry run).
        if (albumPermanentlySkippedByUserOp(album.albumSlug)) continue;
        // STARTED but not committed: a user op is in flight for this slug.
        // Defer and recheck after the loop instead of skipping permanently.
        // The remove arm covers a remove in flight at/under the load
        // baseline (its stamp compares `<= baseline`, so the `>` check in
        // `albumStartedDuringMigration` misses it): the add is skipped
        // for now rather than resurrecting the slug under the remove.
        if (albumStartedDuringMigration(album.albumSlug) || albumRemoveStartedNotCommitted(album.albumSlug)) {
          deferredAlbums.push(album);
          continue;
        }
        await migrateOneAlbum(album);
      }
      for (const album of deferredAlbums) {
        if (albumPermanentlySkippedByUserOp(album.albumSlug)) continue;
        if (albumStartedDuringMigration(album.albumSlug) || albumRemoveStartedNotCommitted(album.albumSlug)) {
          // Still in flight at the end: retry next launch with keys intact
          // rather than dropping a never-migrated album.
          failed = true;
          continue;
        }
        // The in-flight op failed before commit and cleared its started
        // stamp: nothing owns this slug, so migrate it now.
        await migrateOneAlbum(album);
      }
      // Only a fully-accounted migration writes the flag and deletes the
      // legacy keys: every slug above either migrated, hit a permanent
      // shape, or was permanently skipped by a COMMITTED user op. On
      // failure the flag/keys stay for the next launch — but the reload
      // below still lands (best-effort) so albums migrated before the
      // failure show up now instead of at some later load.
      if (!failed) {
      writeJson(MIGRATED_KEY, true);
      // Presets need no import: older builds saved each one through `wallpaper_save_preset`
      // (the backend table) and only mirrored it into localStorage, so the key is a stale copy.
      try {
        if (typeof localStorage !== 'undefined') {
          localStorage.removeItem(LEGACY_ALBUMS_KEY);
          localStorage.removeItem(LEGACY_PRESETS_KEY);
        }
      } catch { /* storage unavailable */ }
      }
      // Best-effort reload landing (also on the retryable-failure path):
      // albums migrated earlier in this run land in `savedAlbums` now.
      try {
      if (legacy.length > 0) {
        // Guarded landing like `loadAll`'s albums slice: capture `albumsSeq` at
        // fetch start and never land the snapshot over an add/toggle/remove
        // that landed during the flight (that local list is fresher than this
        // pre-action read). The migration's own adds do not bump the seq (no
        // local landing in the loop above), so only a genuine user action
        // during the flight trips the guard.
        // A user album op landing during the reload flight bumps `albumsSeq`
        // and makes this snapshot stale — but discarding it outright loses
        // the albums THIS migration just added (they are not in the user's
        // fresher local list), so they would stay missing until a reload.
        // Reload again instead: the next read carries both the migrated
        // albums and the user's op. Bounded retries, then merge the last
        // snapshot's albums over the current list as a fallback.
        let lastListedAlbums: SavedAlbum[] | null = null;
        let lastListedMutationSeqBySlug: Map<string, number> | null = null;
        let albumsAtLastListedFetch: SavedAlbum[] = [];
        for (let reloadAttempt = 0; reloadAttempt < 4; reloadAttempt += 1) {
          const startAlbumsSeq = albumsSeq;
          // Snapshot the per-album mutation epoch + the local list at THIS
          // fetch's start: the fallback merge below must not resurrect an
          // album removed (or overwrite a toggle) by a user op that landed
          // while this snapshot was in flight.
          const mutationSeqBySlugAtFetchStart = new Map(albumMutationSeqBySlug);
          const albumsAtFetchStart = get().savedAlbums;
          try {
            const listedAlbums = await invoke<SavedAlbum[]>('photo_list_albums');
            // Whole-payload entry validation: a malformed ENTRY (null /
            // non-object / slug-less) soft-fails the reload exactly like a
            // non-array resolution — nothing lands, nothing is recorded as
            // the last listed snapshot, prior albums survive.
            if (!isValidAlbumList(listedAlbums)) break;
            // Land the `snapshotSavedAlbumFields` copies captured HERE at
            // validation (never the raw resolution): the direct landing
            // and the fallback merge below both consume these plain
            // copies, so a per-read-varying getter cannot change the
            // albums after the validation verdict. An entry whose
            // critical fields cannot be snapshotted soft-fails the reload
            // exactly like a malformed entry (nothing lands/records).
            const listedAlbumSnaps = listedAlbums.map((a) => snapshotSavedAlbumFields(a));
            if (listedAlbumSnaps.some((snap) => snap === null)) break;
            lastListedAlbums = listedAlbumSnaps.map((snap) => (snap as NonNullable<typeof snap>).entry);
            lastListedMutationSeqBySlug = mutationSeqBySlugAtFetchStart;
            albumsAtLastListedFetch = albumsAtFetchStart;
            if (albumsSeq === startAlbumsSeq) {
              setSavedAlbums(lastListedAlbums);
              lastListedAlbums = null;
              lastListedMutationSeqBySlug = null;
              break;
            }
          } catch { break; }
        }
        if (lastListedAlbums) {
          const currentAlbums = get().savedAlbums;
          const albumSlugKeys = (a: SavedAlbum | undefined): string[] => {
            if (!a || typeof a.albumSlug !== 'string') return [];
            const canonical = parseCanonicalAlbumSlug(a.albumSlug);
            return canonical && canonical !== a.albumSlug ? [a.albumSlug, canonical] : [a.albumSlug];
          };
          let mergedAlbums = currentAlbums;
          for (const album of lastListedAlbums) {
            const keys = albumSlugKeys(album);
            // Mutated since the snapshot fetch started, two ways: the
            // per-album action epoch advanced for this slug, or the local
            // entry differs from the fetch-start entry (removed, toggled,
            // or newly added locally during the flight — a landing the
            // epoch above cannot see if it bypassed the actions). Either
            // means the local entry is fresher than this snapshot for this
            // id: skip the upsert instead of resurrecting/overwriting it.
            // A merely-migrated album is in neither set (no local landing
            // in the migration loop), so it still upserts; a pre-existing
            // album the migration toggled backend-side has identical
            // fetch-start/current local entries, so it upserts too.
            const mutatedByAction = keys.some(
              (k) => (albumMutationSeqBySlug.get(k) ?? 0) > (lastListedMutationSeqBySlug?.get(k) ?? 0),
            );
            const findByKeys = (list: SavedAlbum[]): SavedAlbum | undefined =>
              list.find((a) => albumSlugKeys(a).some((k) => keys.includes(k)));
            const atFetchStart = findByKeys(albumsAtLastListedFetch);
            const currentEntry = findByKeys(currentAlbums);
            const mutatedByDiff = atFetchStart
              ? !currentEntry || JSON.stringify(atFetchStart) !== JSON.stringify(currentEntry)
              : !!currentEntry;
            if (mutatedByAction || mutatedByDiff) continue;
            mergedAlbums = upsertSavedAlbum(mergedAlbums, album);
          }
          setSavedAlbums(mergedAlbums);
        }
      }
      } catch { /* best-effort reload: a landing failure must not fail (or un-fail) the migration */ }
    } catch {
      // Distinguished shape-throw (a getter threw while capturing the
      // validation snapshots above): RETRYABLE — return WITHOUT writing
      // the migrated flag or deleting the legacy keys, so the next
      // launch re-runs the migration instead of permanently losing
      // albums whose only fault was an unreadable read this time.
      if (migrationShapeThrow) return;
      // Any other migration error (a payload/argument shape the guards above
      // did not absorb) must never surface as the unhandled rejection of the
      // void `migrateLegacyLists` call in `loadAll` — and it must not retry
      // every launch forever: clean the legacy keys and mark done, exactly
      // like the success path. Per-album failures do NOT reach here (they set
      // `failed` and keep the keys/flag unset for the next-launch retry).
      writeJson(MIGRATED_KEY, true);
      try {
        if (typeof localStorage !== 'undefined') {
          localStorage.removeItem(LEGACY_ALBUMS_KEY);
          localStorage.removeItem(LEGACY_PRESETS_KEY);
        }
      } catch { /* storage unavailable */ }
    }
  };

  /**
   * Seed Smart Pause badges from a monitor snapshot (`monitors_list` carries the initial
   * state, since policy events emitted before this window subscribed are lost and a
   * monitor's first sighting is seeded silently on the backend) without regressing
   * live ones:
   * only monitors with no known state take the snapshot value (a `policy://state-changed`
   * event during the flight is fresher than the snapshot), and monitors absent from
   * the snapshot are pruned so removed displays do not linger in the map — UNLESS a
   * policy event for that id landed after `snapshotPolicySeq` (the epoch when the
   * snapshot was fetched): such a post-snapshot transition is fresher than the
   * snapshot and the id must survive the prune.
   */
  const mergePolicySeed = (
    current: Record<string, string>,
    monitors: MonitorInfo[],
    snapshotPolicySeq = 0,
  ): Record<string, string> => {
    const next: Record<string, string> = {};
    const inSnapshot = new Set<string>();
    // Per-entry guarded reads: `loadAll` passes snapshot-validated copies
    // (their `policyState` was captured during validation — a throwing
    // getter soft-failed the monitors slice there), and any remaining
    // raw/hostile entry here degrades to "not in snapshot / no seed"
    // instead of escaping the publish `set`.
    try {
      for (const m of monitors) {
        try {
          const monitorId: unknown = m?.monitorId;
          if (typeof monitorId !== 'string' || !monitorId) continue;
          inSnapshot.add(monitorId);
          let known: unknown;
          let hasKnown = false;
          try { hasKnown = Object.hasOwn(current, monitorId); if (hasKnown) known = current[monitorId]; } catch { hasKnown = false; }
          if (hasKnown) { next[monitorId] = known as string; continue; }
          let policyState: unknown;
          try { policyState = m.policyState; } catch { policyState = undefined; }
          if (policyState) next[monitorId] = policyState as string;
        } catch { /* hostile entry: keep seeding the rest */ }
      }
    } catch { /* hostile list iteration: prune against what was read */ }
    try {
      for (const [monitorId, state] of Object.entries(current)) {
        if (inSnapshot.has(monitorId)) continue;
        if ((policyEventSeqByMonitor.get(monitorId) ?? 0) > snapshotPolicySeq) next[monitorId] = state;
        else policyEventSeqByMonitor.delete(monitorId);
      }
    } catch { /* hostile current map: keep the snapshot seeds */ }
    return next;
  };

  /**
   * A `refreshLive` invalidated by an event landing must still land after the
   * in-progress `loadAll`: the landing snapshot preserves a during-flight refresh
   * by not bumping its seq, but an event landing during the same flight bumps
   * `refreshLiveSeq` and would drop it — and the snapshot (read before the event)
   * cannot stand in for it either. Re-run it so exactly one of them provides the
   * post-flight data. The invalidated seq is tracked independently of any load's
   * start epoch: ANY invalidated refresh that no newer refresh has landed since
   * qualifies, whenever it started. (Steady-state invalidations with no load in
   * flight are relaunched directly at settle; see `refreshLive`.)
   */
  const relaunchInvalidatedRefreshLive = () => {
    const inFlightInvalidated = refreshLiveInFlightSeq !== 0
      && refreshLiveSeq !== refreshLiveInFlightSeq
      && refreshLiveInFlightSeq > landedRefreshLiveSeq;
    // A refresh invalidated during this load may already have settled dropped (its
    // settle cleared the in-flight slot) before the load lands: the recorded seq
    // still makes that recognisable, unless a newer refresh already landed or a
    // current (`refreshLiveSeq`-matching) refresh is still in flight to land it.
    const settledInvalidated = invalidatedRefreshLiveSeq > landedRefreshLiveSeq
      && invalidatedRefreshLiveSeq !== 0
      && !(refreshLiveInFlightSeq !== 0 && refreshLiveSeq === refreshLiveInFlightSeq);
    if (inFlightInvalidated || settledInvalidated) {
      invalidatedRefreshLiveSeq = 0;
      void get().refreshLive().catch(() => {});
    }
  };

  /** Studio loads everything; the tray popover (`light`) only what it shows. */
  const loadAll = async (light: boolean) => {
      const seq = ++loadAllSeq;
      // Epochs + pending-write sets at fetch start: live events/writes during the
      // flight are fresher than this snapshot for the fields they own.
      const startPhotoSeq = photoStatusSeq;
      const startLiveSeq = refreshLiveSeq;
      // Landed-data epochs: only data that actually landed during the flight makes a
      // slice stale. A `refreshLive` that merely *started* (e.g. `monitors://changed`
      // during the initial load) does not, and must not suppress this snapshot.
      const startMonitorsLandedSeq = liveMonitorsLandedSeq;
      const startPhotoLandedSeq = livePhotoLandedSeq;
      const startWallpapersLandedSeq = liveWallpapersLandedSeq;
      const startSettingsSeq = settingsSeq;
      // A write already in flight at load start: this snapshot's `settings_get`
      // may have read before that write commits, so the snapshot is stale for
      // settings even though neither seq moves before the write publishes.
      const startSettingsInFlight = settingsInFlight;
      const startSettingsLandedSeq = settingsLandedSeq;
      const startSteamAccountLandedSeq = steamAccountLandedSeq;
      const startPlaylistsSeq = playlistsSeq;
      const startAlbumsSeq = albumsSeq;
      // Migration baseline from THIS load's snapshot read: the albums snapshot
      // below is read during this flight, so the per-slug mutation epoch must
      // be captured at the same read (fetch start), not when migration later
      // starts — a user op stamped at its action start during the flight is
      // then > baseline and the migration loop skips that slug, instead of
      // the op already sitting inside a migration-start baseline (missed).
      const albumMutationSeqBySlugAtLoadStart = new Map(albumMutationSeqBySlug);
      const albumCommittedSeqBySlugAtLoadStart = new Map(albumCommittedSeqBySlug);
      const startPresetsSeq = presetsSeq;
      const startPolicySeq = policyEventSeq;
      const startDiagnosticsSeq = diagnosticsArrivalSeq;
      const diagnosticsAtLoadStart = new Set(Object.keys(get().diagnosticsByWallpaper ?? {}));
      const pendingWrites = capturePendingWrites(get().wallpapers);
      const deleteInFlightAtLoadStart = deleteInFlightIdsAtStart();
      const pendingVolumes = pendingVolumeMonitorIds();
      const pendingVolumeSeq = wallpaperWrites.scheduleGeneration();
      if (light) {
        const [photoStatus, monitors, wallpapers, settings] = await Promise.all([
          invoke<PhotoStatus>('photo_get_status'),
          invoke<MonitorInfo[]>('monitors_list'),
          invoke<WallpaperItem[]>('library_list_wallpapers'),
          invoke<AppSettings>('settings_get'),
        ]);
        // A newer load started meanwhile; its snapshot is fresher than this one.
        if (seq !== loadAllSeq) return;
        // Live data that landed during the flight owns its slices; a live fetch that
        // only *started* does not (see the landed-epoch comment at fetch start). An
        // empty slice whose landed seq moved DID land (landed-empty), so it owns
        // its slice exactly like a non-empty one.
        const photoStale = livePhotoLandedSeq !== startPhotoLandedSeq;
        const monitorsStale = liveMonitorsLandedSeq !== startMonitorsLandedSeq;
        const wallpapersStale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
        const settingsStale = settingsSeq !== startSettingsSeq || settingsLandedSeq !== startSettingsLandedSeq
          || startSettingsInFlight > 0;
        // Shape guards: a malformed photo/settings resolution soft-fails
        // ONLY its slice (prior value kept, no landed-seq bump, no
        // confirmed note) instead of publishing garbage or rejecting the
        // whole load at the confirmed-settings note.
        const photoStatusValid = isValidPhotoStatusValue(photoStatus);
        const settingsValid = isValidSettingsValue(settings);
        // Snapshot copy (guarded spread) captured ONCE here: this exact
        // plain object is both published below and noted confirmed, so a
        // hostile/per-read-varying getter on the raw resolution can never
        // pair the publish with a different object than the note.
        const settingsSnapshot = settingsValid ? guardedSettingsSpread(settings) : settings;
        // Wallpaper-list guard (same rule): a malformed
        // `library_list_wallpapers` resolution (non-array, null/primitive
        // entry, missing/non-string id, non-string present title,
        // throwing getter/iterator) soft-fails ONLY the wallpaper slice —
        // prior list kept in the publish below, no landed-seq bump, and
        // no delete-tombstone spend for ids this snapshot never validly
        // carried. The validated snapshot (sanitized copies + captured
        // ids) is what the merge/spend below consume — the raw resolution
        // is never re-read for ids after validation.
        const wallpapersSnapshot = snapshotValidWallpaperList(wallpapers);
        const wallpapersValid = wallpapersSnapshot !== null;
        const wallpapersForMerge = wallpapersSnapshot?.items ?? [];
        const capturedWallpaperIds = wallpapersSnapshot?.ids ?? [];
        // Displays this snapshot removes (captured pre-landing): their per-monitor
        // landed seqs bump with the landing too, so an in-flight per-display list
        // fetch for one cannot re-insert it (same rule as `refreshLive`).
        // Monitor snapshot validated ONCE (ids + volume/userPaused/
        // policyState captures): a throwing critical getter soft-fails
        // ONLY this slice (`monitorsValid` false — prior monitors/policy
        // kept below) instead of rejecting the whole load in the merge.
        const monitorsSnapshot = snapshotValidMonitors(monitors);
        const monitorsValid = monitorsSnapshot !== null;
        const validSnapshotMonitorIds = monitorsSnapshot?.ids ?? [];
        const monitorsForMerge = monitorsSnapshot?.items ?? [];
        const snapshotMonitorIds = new Set(validSnapshotMonitorIds);
        const removedMonitorIds = ((): string[] => {
          if (monitorsStale || !monitorsValid) return [];
          try {
            const priorMonitors: unknown = get().monitors;
            if (!Array.isArray(priorMonitors)) return [];
            const removed: string[] = [];
            for (const m of priorMonitors) {
              try {
                const id: unknown = (m as { monitorId?: unknown } | null)?.monitorId;
                if (typeof id === 'string' && id && !snapshotMonitorIds.has(id)) removed.push(id);
              } catch { /* hostile prior entry: not a removable known id */ }
            }
            return removed;
          } catch { return []; }
        })();
        const selectedBeforeLanding = ((): string | null => {
          try {
            const value: unknown = get().selectedMonitorId;
            return typeof value === 'string' ? value : null;
          } catch { return null; }
        })();
        const selectedWasKnownBeforeLanding = ((): boolean => {
          if (selectedBeforeLanding === null) return false;
          try {
            const priorMonitors: unknown = get().monitors;
            return Array.isArray(priorMonitors)
              && priorMonitors.some((m) => { try { return (m as { monitorId?: unknown } | null)?.monitorId === selectedBeforeLanding; } catch { return false; } });
          } catch { return false; }
        })();
        // Malformed settings resolution (not stale — a fresher landing owns
        // the slice then): soft-fail visibly via `loadFailed` instead of
        // settling as a clean load over kept prior settings.
        const settingsSoftFailed = !settingsStale && !settingsValid;
        if (settingsSoftFailed) settingsSoftFailLoadSeq = seq;
        set((state) => {
          // Landed-empty is landed: a slice whose landed seq moved during the
          // flight keeps its (possibly empty) live value — array emptiness is
          // not a never-landed signal (the seq only moves on an actual landing).
          const keepLiveMonitors = monitorsStale || !monitorsValid;
          const effectiveWallpapers = wallpapersStale || !wallpapersValid ? state.wallpapers : mergeListedWallpapers(state.wallpapers, wallpapersForMerge, pendingWrites);
          // Effective id set with per-entry guarded reads: a hostile entry
          // in the kept-live list (throwing `wallpaperId` getter) degrades
          // to "no id" instead of aborting this publish `set`.
          const effectiveWallpaperIdSet = new Set<string>();
          try {
            if (Array.isArray(effectiveWallpapers)) {
              for (const w of effectiveWallpapers) {
                const wid: unknown = safeWallpaperId(w);
                if (typeof wid === 'string') effectiveWallpaperIdSet.add(wid);
              }
            }
          } catch { /* keep the ids captured so far */ }
          return {
            loaded: true,
            photoStatus: photoStale && state.photoStatus ? state.photoStatus : (photoStatusValid ? photoStatus : state.photoStatus),
            monitors: keepLiveMonitors ? state.monitors : mergeLiveMonitors(state.monitors, monitorsForMerge, false, pendingVolumes, pendingVolumeSeq),
            policyStateByMonitor: keepLiveMonitors ? state.policyStateByMonitor : mergePolicySeed(state.policyStateByMonitor, monitorsForMerge, startPolicySeq),
            wallpapers: effectiveWallpapers,
            // Diagnostics are keyed by wallpaper: ids the landed list no longer
            // contains are stale and dropped with the landing — unless they arrived
            // during the flight (listener arrival seq, or an id that was not in the
            // map at fetch start): that arrival is fresher than this snapshot even
            // when its wallpaper is absent from the landed list.
            diagnosticsByWallpaper: Object.fromEntries(
              Object.entries(state.diagnosticsByWallpaper ?? {})
                .filter(([id]) => effectiveWallpaperIdSet.has(id)
                  || (diagnosticsArrivalSeqById.get(id) ?? 0) > startDiagnosticsSeq
                  || !diagnosticsAtLoadStart.has(id)),
            ),
            settings: settingsStale || !settingsValid ? state.settings : settingsSnapshot,
            loadFailed: settingsSoftFailed ? true : state.loadFailed,
            selectedMonitorId: keepLiveMonitors ? state.selectedMonitorId
              : state.selectedMonitorId !== null && snapshotMonitorIds.has(state.selectedMonitorId)
                ? state.selectedMonitorId
                : validSnapshotMonitorIds[0] ?? null,
          };
        });
        // Seq-ordered by the READ's start seq, never the landing-time
        // settingsSeq: a write that started during this read is already
        // captured by settingsStale above, but a write started by a
        // subscriber during the publish set must not let this pre-write
        // snapshot overwrite confirmed values under its own seq.
        // Landed epoch: this publish is fresher than any settings consumption
        // re-read that started before it, so bump `settingsLandedSeq` (the
        // consumption `stillCurrent` guard reads it) alongside confirming.
        if (!settingsStale && settingsValid) { settingsLandedSeq += 1; noteConfirmedSettings(startSettingsSeq, settingsSnapshot); }
        // This authoritative snapshot actually landed for wallpapers: ids it carries
        // spend any earlier delete tombstone (a discarded/stale snapshot spends none,
        // and neither does a malformed wallpaper list).
        if (!wallpapersStale && wallpapersValid) spendDeletedWallpaperTombstones(capturedWallpaperIds, deleteInFlightAtLoadStart);
        emitSelectedMonitorRepairIfChanged(selectedBeforeLanding, selectedWasKnownBeforeLanding);
        // Monitor-removal / supersede landing: evict a trust occupant whose
        // monitor this landing removed (or whose apply a newer one superseded
        // during the flight) and promote the queue — the set above already
        // landed the monitor list the staleness check reads.
        promoteQueuedUntrustedApplication();
        // Landed-data epochs: this landing is fresher than any list fetch that
        // started before it (e.g. download completion), so those stale checks fire.
        // Per-monitor: only the displays this snapshot actually landed (not the
        // ones kept live) count as landed for in-flight per-display fetches.
        liveMonitorsLandedSeq += 1;
        if (!monitorsStale && monitorsValid) bumpMonitorsLanded([...validSnapshotMonitorIds, ...removedMonitorIds]);
        if (wallpapersValid) liveWallpapersLandedSeq += 1;
        // Invalidate only live fetches that started *before* this load: a refresh
        // that started during the flight is fresher than this snapshot and may land
        // after it, so bumping unconditionally would drop the only copy of its data.
        // A malformed photo slice never landed, so it invalidates nothing.
        if (photoStatusValid && photoStatusSeq === startPhotoSeq) photoStatusSeq += 1;
        if (refreshLiveSeq === startLiveSeq) refreshLiveSeq += 1;
        relaunchInvalidatedRefreshLive();
        return;
      }
      // Optional slices fail soft: one command's error must not wipe the state it already has.
      const [photoStatus, monitors, wallpapers, settings, playlists, steamAccount, savedAlbumsRaw, presets] = await Promise.all([
        invoke<PhotoStatus>('photo_get_status'),
        invoke<MonitorInfo[]>('monitors_list'),
        invoke<WallpaperItem[]>('library_list_wallpapers'),
        invoke<AppSettings>('settings_get'),
        invoke<Playlist[]>('playlist_list').catch(() => null),
        invoke<string | null>('steam_account').catch(() => undefined),
        invoke<SavedAlbum[]>('photo_list_albums').catch(() => null),
        invoke<Record<string, WallpaperPreset[]>>('wallpaper_list_presets').catch(() => null),
      ]);
      // Shape guard: a non-array resolution is a soft FAILURE (like the
      // caught-null path), never a landed list — normalize it to null so
      // the previous albums survive, `albumsLoadFailed` settles true, the
      // slice does not claim loaded, and migration is not called below
      // (no migrated flag / legacy-key deletion on a malformed read). The
      // caught-null throw path keeps its settled-loaded semantics above.
      let savedAlbums: SavedAlbum[] | null = null;
      let albumsShapeFailed = false;
      try {
        // Whole-payload ENTRY validation (not sanitize-drop): a list whose
        // ANY entry is malformed (null/non-object/slug-less) soft-fails
        // exactly like a non-array resolution — prior albums survive, the
        // slice does not claim loaded, success is not recorded, and
        // migration is not called below. The landed list is the
        // `snapshotSavedAlbumFields` COPIES captured here at validation
        // (slug/displayName/isEnabled each read once), never the raw
        // resolution — a per-read-varying getter must not pair the
        // validation verdict with a second read's values at landing.
        if (isValidAlbumList(savedAlbumsRaw)) {
          const albumSnaps = savedAlbumsRaw.map((a) => snapshotSavedAlbumFields(a));
          if (albumSnaps.some((snap) => snap === null)) albumsShapeFailed = true;
          else savedAlbums = albumSnaps.map((snap) => (snap as NonNullable<typeof snap>).entry);
        }
        else if (savedAlbumsRaw !== null) albumsShapeFailed = true;
      } catch { albumsShapeFailed = true; }
      // A newer load started meanwhile; its snapshot is fresher than this one.
      if (seq !== loadAllSeq) return;
      // Live data that landed during the flight owns its slices; settings/playlists/
      // albums/presets are epoch-protected the same way (their actions/events landing
      // during the flight publish fresher values than this snapshot's reads).
      const photoStale = livePhotoLandedSeq !== startPhotoLandedSeq;
      const monitorsStale = liveMonitorsLandedSeq !== startMonitorsLandedSeq;
      const wallpapersStale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
      const settingsStale = settingsSeq !== startSettingsSeq || settingsLandedSeq !== startSettingsLandedSeq
        || startSettingsInFlight > 0;
      const playlistsStale = playlistsSeq !== startPlaylistsSeq;
      const albumsStale = albumsSeq !== startAlbumsSeq;
      const presetsStale = presetsSeq !== startPresetsSeq;
      // Shape guards (light-path rule): malformed photo/settings slices
      // soft-fail in place — prior value kept, no seq bump, no note.
      const photoStatusValid = isValidPhotoStatusValue(photoStatus);
      const settingsValid = isValidSettingsValue(settings);
      // Snapshot copy (guarded spread) captured ONCE here, like the light
      // path: this exact plain object is both published below and noted
      // confirmed, never the raw resolution re-read at either site.
      const settingsSnapshot = settingsValid ? guardedSettingsSpread(settings) : settings;
      // Wallpaper-list guard (same rule as the light path): a malformed
      // `library_list_wallpapers` resolution soft-fails ONLY the wallpaper
      // slice — prior list kept in the publish below, no landed-seq bump,
      // and no delete-tombstone spend for ids it never validly carried.
      // The validated snapshot (sanitized copies + captured ids) is what
      // the merge/spend below consume — the raw resolution is never
      // re-read for ids after validation.
      const wallpapersSnapshot = snapshotValidWallpaperList(wallpapers);
      const wallpapersValid = wallpapersSnapshot !== null;
      const wallpapersForMerge = wallpapersSnapshot?.items ?? [];
      const capturedWallpaperIds = wallpapersSnapshot?.ids ?? [];
      // Displays this snapshot removes (captured pre-landing): bumped with the
      // landing below so an in-flight per-display fetch cannot re-insert them
      // (same rule as the light path / `refreshLive`). Monitor snapshot
      // validated ONCE (light-path rule): captured ids plus
      // volume/userPaused/policyState copies — a throwing critical getter
      // soft-fails ONLY the monitors slice, never rejects the load.
      const monitorsSnapshot = snapshotValidMonitors(monitors);
      const monitorsValid = monitorsSnapshot !== null;
      const validSnapshotMonitorIds = monitorsSnapshot?.ids ?? [];
      const monitorsForMerge = monitorsSnapshot?.items ?? [];
      const snapshotMonitorIds = new Set(validSnapshotMonitorIds);
      // Presets snapshot validated ONCE (same rule): captured entries are
      // what the publish below consumes — the raw grouped map is never
      // re-read inside the `set`. A capture failure soft-fails ONLY the
      // presets slice (`presetsValid` false: prior map kept/pruned below,
      // `presetsLoadFailed` settles), never the whole load.
      const presetsSnapshotEntries = presets !== null ? snapshotValidPresets(presets) : null;
      const presetsValid = presetsSnapshotEntries !== null;
      // Playlists snapshot validated ONCE (same rule): the publish below
      // lands these plain copies, never the raw `playlist_list` resolution
      // re-read inside the `set`.
      const playlistsSnapshot = playlists !== null ? snapshotValidPlaylists(playlists) : null;
      const playlistsValid = playlistsSnapshot !== null;
      const removedMonitorIds = ((): string[] => {
        if (monitorsStale || !monitorsValid) return [];
        try {
          const priorMonitors: unknown = get().monitors;
          if (!Array.isArray(priorMonitors)) return [];
          const removed: string[] = [];
          for (const m of priorMonitors) {
            try {
              const id: unknown = (m as { monitorId?: unknown } | null)?.monitorId;
              if (typeof id === 'string' && id && !snapshotMonitorIds.has(id)) removed.push(id);
            } catch { /* hostile prior entry: not a removable known id */ }
          }
          return removed;
        } catch { return []; }
      })();
      const selectedBeforeLanding = ((): string | null => {
        try {
          const value: unknown = get().selectedMonitorId;
          return typeof value === 'string' ? value : null;
        } catch { return null; }
      })();
      const selectedWasKnownBeforeLanding = ((): boolean => {
        if (selectedBeforeLanding === null) return false;
        try {
          const priorMonitors: unknown = get().monitors;
          return Array.isArray(priorMonitors)
            && priorMonitors.some((m) => { try { return (m as { monitorId?: unknown } | null)?.monitorId === selectedBeforeLanding; } catch { return false; } });
        } catch { return false; }
      })();
      // Malformed settings resolution (not stale — a fresher landing owns
      // the slice then): soft-fail visibly via `loadFailed` in the publish
      // below instead of settling as a clean load over kept prior settings.
      // SettingsView's partial-check reads `loadFailed` after a restore's
      // reload, so an invisible soft-fail there reported full success.
      const settingsSoftFailed = !settingsStale && !settingsValid;
      if (settingsSoftFailed) settingsSoftFailLoadSeq = seq;
      set((state) => {
        // Landed-empty is landed (see the light path): the landed seq moving
        // during the flight means a live landing owns the slice, empty or not.
        const keepLiveMonitors = monitorsStale || !monitorsValid;
        const effectiveWallpapers = wallpapersStale || !wallpapersValid
          ? state.wallpapers
          : mergeListedWallpapers(state.wallpapers, wallpapersForMerge, pendingWrites);
        const effectivePlaylists = playlistsStale || !playlistsValid ? state.playlists : (playlistsSnapshot as Playlist[]);
        // Prune presets to the effective wallpaper set either way: snapshot presets
        // for wallpapers this landing drops are orphans, and a stale-presets landing
        // keeps the live map only for ids the effective list still contains.
        // The valid branch publishes from the VALIDATION snapshot entries
        // captured before this `set` — no `Object.entries` re-read of the
        // raw grouped map here (the stale/invalid branch alone reads the
        // live state map it prunes).
        // Per-entry guarded id reads (same rule as the light path): a
        // hostile entry in the kept-live list degrades to "no id" instead
        // of aborting this publish `set`.
        const effectiveWallpaperIds = new Set<string>();
        try {
          if (Array.isArray(effectiveWallpapers)) {
            for (const w of effectiveWallpapers) {
              const wid: unknown = safeWallpaperId(w);
              if (typeof wid === 'string') effectiveWallpaperIds.add(wid);
            }
          }
        } catch { /* keep the ids captured so far */ }
        const effectivePresets = (presetsStale || !presetsValid)
          ? Object.fromEntries(
            Object.entries(state.presetsByWallpaper ?? {}).filter(([id]) => effectiveWallpaperIds.has(id)),
          )
          : Object.fromEntries(
            (presetsSnapshotEntries ?? []).filter(([id]) => effectiveWallpaperIds.has(id)),
          );
        return {
          loaded: true,
          // Albums land BELOW via `setSavedAlbums` (which bumps `albumsSeq`
          // with the landing, so concurrent loads/ops captured at an older
          // seq read this landing as fresher): the big publish keeps the
          // prior list here and the dedicated landing replaces it.
          savedAlbums: state.savedAlbums,
          // Per-slice soft-load flags (the PlaylistsView export/import gate
          // reads these names): a settled read is `loaded` whether it
          // succeeded or soft-failed (caught null), with `*LoadFailed`
          // marking the soft-failure. A stale (discarded) snapshot keeps
          // the prior flags, like `playlistsLoaded` below.
          savedAlbumsLoaded: albumsStale ? state.savedAlbumsLoaded : !albumsShapeFailed,
          albumsLoadFailed: albumsStale ? state.albumsLoadFailed : albumsShapeFailed || savedAlbums === null,
          presetsLoaded: presetsStale ? state.presetsLoaded : (presetsValid || presets === null),
          presetsLoadFailed: presetsStale ? state.presetsLoadFailed : !presetsValid,
          presetsByWallpaper: effectivePresets,
          // Epoch-guarded like settings: a login/logout landing during the flight owns
          // the account value; this snapshot's read predates it. Shape guard:
          // only a string|null `steam_account` resolution may land (the
          // `undefined` catch sentinel and any malformed non-string/null
          // resolution keep the prior account).
          steamAccount: (typeof steamAccount !== 'string' && steamAccount !== null) || steamAccountLandedSeq !== startSteamAccountLandedSeq
            ? state.steamAccount : steamAccount,
          photoStatus: photoStale && state.photoStatus ? state.photoStatus : (photoStatusValid ? photoStatus : state.photoStatus),
          monitors: keepLiveMonitors ? state.monitors : mergeLiveMonitors(state.monitors, monitorsForMerge, false, pendingVolumes, pendingVolumeSeq),
          policyStateByMonitor: keepLiveMonitors ? state.policyStateByMonitor : mergePolicySeed(state.policyStateByMonitor, monitorsForMerge, startPolicySeq),
          // A display can disappear between refreshes, so drop a stale selection.
          selectedMonitorId: keepLiveMonitors ? state.selectedMonitorId
            : state.selectedMonitorId !== null && snapshotMonitorIds.has(state.selectedMonitorId)
              ? state.selectedMonitorId
              : validSnapshotMonitorIds[0] ?? null,
          wallpapers: effectiveWallpapers,
          // Diagnostics keyed by wallpaper ids the landed list dropped are stale,
          // with the same during-flight arrival guard as the light path.
          diagnosticsByWallpaper: Object.fromEntries(
            Object.entries(state.diagnosticsByWallpaper ?? {})
              .filter(([id]) => effectiveWallpaperIds.has(id)
                || (diagnosticsArrivalSeqById.get(id) ?? 0) > startDiagnosticsSeq
                || !diagnosticsAtLoadStart.has(id)),
          ),
          selectedWallpaperId: state.selectedWallpaperId !== null && effectiveWallpaperIds.has(state.selectedWallpaperId) ? state.selectedWallpaperId : null,
          settings: settingsStale || !settingsValid ? state.settings : settingsSnapshot,
          loadFailed: settingsSoftFailed ? true : state.loadFailed,
          playlists: effectivePlaylists,
          // Exact gate for views normalizing a stored playlist filter: true only
          // when this load's `playlist_list` actually succeeded (null = soft
          // failure) AND its snapshot was adopted. When a fresher playlists
          // landing during the flight discards the snapshot, keep the prior
          // value instead of claiming this (discarded) load succeeded.
          playlistsLoaded: playlistsStale ? state.playlistsLoaded : playlistsValid,
          selectedPlaylistId: effectivePlaylists.some((p) => { try { return !!p && typeof p === 'object' && (p as { playlistId?: unknown }).playlistId === state.selectedPlaylistId; } catch { return false; } })
            ? state.selectedPlaylistId
            : null,
        };
      });
      // Albums landing through `setSavedAlbums` (bumps `albumsSeq`): only a
      // valid, non-stale snapshot lands — a soft-failed/malformed slice
      // keeps the prior list and bumps nothing. Done synchronously after
      // the big publish (no await can interleave a fresher albums landing).
      if (!albumsStale && savedAlbums !== null) setSavedAlbums(savedAlbums);
      // Landed-data epochs: this landing is fresher than any list fetch that
      // started before it (e.g. download completion), so those stale checks fire.
      // Per-monitor: only the displays this snapshot actually landed (not the
      // ones kept live) count as landed for in-flight per-display fetches.
      liveMonitorsLandedSeq += 1;
      if (!monitorsStale && monitorsValid) bumpMonitorsLanded([...validSnapshotMonitorIds, ...removedMonitorIds]);
      if (wallpapersValid) liveWallpapersLandedSeq += 1;
      // This snapshot supersedes live fetches that started before it; one that
      // started during the flight may still land after (and fresher).
      if (photoStatusValid && photoStatusSeq === startPhotoSeq) photoStatusSeq += 1;
      if (refreshLiveSeq === startLiveSeq) refreshLiveSeq += 1;
      relaunchInvalidatedRefreshLive();
      // Landed epoch, like the light path: bump so a consumption re-read
      // started before this publish cannot overwrite it after the fact.
      if (!settingsStale && settingsValid) { settingsLandedSeq += 1; noteConfirmedSettings(startSettingsSeq, settingsSnapshot); }
      if (!wallpapersStale && wallpapersValid) spendDeletedWallpaperTombstones(capturedWallpaperIds, deleteInFlightAtLoadStart);
      emitSelectedMonitorRepairIfChanged(selectedBeforeLanding, selectedWasKnownBeforeLanding);
      // Monitor-removal / supersede landing (same rule as the light path):
      // evict a trust occupant this landing orphaned and promote the queue.
      promoteQueuedUntrustedApplication();
      if (Array.isArray(savedAlbums)) void migrateLegacyLists(savedAlbums, albumMutationSeqBySlugAtLoadStart, albumCommittedSeqBySlugAtLoadStart);
  };

  /**
   * Surface the oldest queued trust prompt when the slot is free — only if it is
   * still the latest apply for its monitor and its wallpaper was not deleted
   * meanwhile. Stale queued entries are dropped. Called at every point the slot
   * settles empty (confirm success/failure without restore, dismiss, delete scrub).
   */
  /** Whether a slot occupant no longer owns its prompt: superseded by a
   *  newer apply for its monitor (seq mismatch), its wallpaper is delete-
   *  tombstoned (an uncertain failed delete keeps the tombstone; the dead
   *  occupant must not block the queue — promotion already skips tombstoned
   *  heads), or its monitor is gone from the live list. Such occupants are
   *  evicted (never promoted over,
   *  never queued behind) at every slot-freeing point. */
  const pendingOccupantStaleOrGone = (occupant: PendingUntrustedApplication): boolean =>
    (occupant.applySeq !== undefined && applySeqByMonitor.get(occupant.monitorId) !== occupant.applySeq)
    || deletedWallpaperTombstones.has(occupant.wallpaperId)
    || !get().monitors.some((m) => m.monitorId === occupant.monitorId);

  const promoteQueuedUntrustedApplication = (): void => {
    // Evict a stale/gone occupant EVEN WHEN THE QUEUE IS EMPTY: the loop
    // below only runs for a non-empty queue, so a dead prompt (superseded by
    // a newer apply, or its monitor removed by a landing) would otherwise
    // persist forever with nothing queued behind it. Landings that remove
    // monitors / land a superseding apply call this after their `set`, so
    // the occupant check reads the just-landed monitor list.
    const occupantAtEntry = get().pendingUntrustedApplication;
    if (occupantAtEntry && pendingOccupantStaleOrGone(occupantAtEntry)) {
      set({ pendingUntrustedApplication: null });
    }
    while (queuedUntrustedApplications.length > 0) {
      const occupant = get().pendingUntrustedApplication;
      if (occupant) {
        if (!pendingOccupantStaleOrGone(occupant)) return;
        // Evict the stale/gone occupant, then promote the queue head below.
        set({ pendingUntrustedApplication: null });
      }
      const [head, ...rest] = queuedUntrustedApplications;
      queuedUntrustedApplications = rest;
      if (deletedWallpaperTombstones.has(head.pending.wallpaperId)) continue;
      // Legacy exemption (mirroring `pendingOccupantStaleOrGone` and the
      // confirm restore gate): a restored candidate carrying no `applySeq`
      // has no monitor seq to match — its queue `seq` was synthesized
      // (`candidateSeq ?? 0`), and comparing it against an undefined/stale
      // monitor seq would drop a prompt that never had a seq to supersede.
      if (head.pending.applySeq !== undefined
        && applySeqByMonitor.get(head.pending.monitorId) !== head.seq) continue;
      if (!get().monitors.some((m) => m.monitorId === head.pending.monitorId)) continue;
      set({ pendingUntrustedApplication: head.pending });
      return;
    }
  };
  const purgeQueuedUntrustedApplications = (wallpaperId: string): void => {
    queuedUntrustedApplications = queuedUntrustedApplications.filter(
      (q) => q.pending.wallpaperId !== wallpaperId,
    );
  };

  return {
    photoStatus: null,
    publicCatalog: [],
    savedAlbums: [],
    wallpapers: [],
    loaded: false,
    loadFailed: false,
    monitors: [],
    selectedMonitorId: readSelectedMonitor(),
    selectedWallpaperId: null,
    selectedPhotoSource: false,
    selectedPlaylistId: null,
    playlists: [],
    playlistsLoaded: false,
    savedAlbumsLoaded: false,
    albumsLoadFailed: false,
    presetsLoaded: false,
    presetsLoadFailed: false,
    settings: null,
    systemPowerReasons: [],
    policyStateByMonitor: {},
    presetsByWallpaper: {},
    wallpaperErrors: {},
    diagnosticsByWallpaper: {},
    writeError: null,
    dismissWallpaperError: (monitorId) => set((state) => {
      const { [monitorId]: _dismissed, ...rest } = state.wallpaperErrors;
      return { wallpaperErrors: rest };
    }),
    dismissWriteError: () => set({ writeError: null }),
    recoverFromWriteError: async (error, wallpaperId) => {
      set({ writeError: `Could not save the change: ${errorMessage(error)}` });
      const pendingWrites = capturePendingWrites(get().wallpapers);
      const startWallpapersLandedSeq = liveWallpapersLandedSeq;
      // Guarded capture (same rule as the delete recovery): hostile current
      // entries are skipped instead of aborting the recovery re-list.
      const presentAtStart = new Set<string>();
      try {
        const atStart: unknown = get().wallpapers;
        if (Array.isArray(atStart)) {
          for (const w of atStart) {
            const wid: unknown = safeWallpaperId(w);
            if (typeof wid === 'string') presentAtStart.add(wid);
          }
        }
      } catch { /* keep the ids captured so far */ }
      const deleteGenerationsAtCapture = deleteGenerationsAtStart();
      const deleteInFlightAtStart = deleteInFlightIdsAtStart();
      // Diagnostics during-flight arrival guard, same logic as loadAll: arrivals
      // after this fetch started are fresher than the re-list and survive its prune.
      const startDiagnosticsSeq = diagnosticsArrivalSeq;
      const diagnosticsAtRecoveryStart = new Set(Object.keys(get().diagnosticsByWallpaper ?? {}));
      // Favorite-mutation epochs at recovery start (call-time seq + settled
      // seq), like the import landing: a favorite toggle for the item this
      // re-list lands that landed/settled during the flight is fresher than the
      // snapshot's `isFavorite`, checked against these at landing below.
      const favoriteSeqAtRecoveryStart = new Map(favoriteSeqByWallpaper);
      const favoriteSettledSeqAtRecoveryStart = new Map(favoriteSettledSeqByWallpaper);
      try {
        const listed = await invoke<WallpaperItem[]>('library_list_wallpapers');
        // Validate the re-list BEFORE any landed-seq bump or merge: a
        // malformed payload (non-array, null/primitive entry, missing/
        // non-string id, non-string present title, throwing getter) is a
        // failed recovery read — the catch below keeps the optimistic
        // values, and neither the landed epoch nor the presets epoch may
        // claim a landing that never happened.
        if (!isValidWallpaperList(listed)) throw new Error('library_list_wallpapers returned a malformed wallpaper list');
        // Landed during this fetch (a favorite mark, a delete scrub, a load): that
        // data is fresher than this snapshot, so skip the wholesale merge and only
        // upsert-check the failed item (or add missing items), like the download
        // stale branch. The epoch still bumps: this recovery did land.
        const stale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
        liveWallpapersLandedSeq += 1;
        // Targeted recovery: only the failed write's item takes the backend value; items
        // with still-pending debounced writes keep their optimistic edits.
        set((state) => {
          let wallpapers: WallpaperItem[];
          if (stale) {
            // Same resurrection guard as the download stale branch: an item deleted
            // during the flight (tombstoned by `deleteWallpaper`, or present at
            // fetch start and gone now) must not come back from this snapshot.
            // A still-shown failed item keeps its targeted recovery above all.
            // Guarded id reads throughout (mirroring the sync stale branch):
            // every id is captured ONCE per entry via `safeWallpaperId`, a
            // hostile snapshot/live entry (throwing `wallpaperId` getter,
            // null/primitive, non-string id) reads as no-match/excluded
            // instead of aborting this landing `set`.
            const liveWallpapers: WallpaperItem[] = Array.isArray(state.wallpapers) ? state.wallpapers : [];
            const resurrectsDeleted = (item: WallpaperItem): boolean => {
              const itemId: unknown = safeWallpaperId(item);
              if (typeof itemId !== 'string' || !itemId) return true;
              return wasDeletedDuringFlight(itemId, deleteGenerationsAtCapture, deleteInFlightAtStart)
                || (presentAtStart.has(itemId)
                  && !liveWallpapers.some((w) => wallpaperEntryMatchesId(w, itemId)));
            };
            const fresh = wallpaperId ? listed.find((w) => wallpaperEntryMatchesId(w, wallpaperId)) : undefined;
            const freshId: unknown = fresh ? safeWallpaperId(fresh) : undefined;
            // `mergeListedWallpapers` preserves only pending property/adjustment
            // fields: a favorite toggle that landed/settled during this recovery
            // re-list is fresher than the snapshot's stale `isFavorite` (the
            // backend read predates that toggle's commit), so preserve the
            // locally-settled value over it — the same guard as the import landing.
            const mergedFresh = fresh
              ? (mergeListedWallpapers(liveWallpapers, [fresh], pendingWrites)[0] ?? fresh)
              : undefined;
            const mergedFreshId: unknown = mergedFresh ? safeWallpaperId(mergedFresh) : undefined;
            const preservedFresh = mergedFresh && typeof mergedFreshId === 'string' && mergedFreshId
              ? preserveLocalFavoriteIfChangedSince(
                liveWallpapers.find((w) => wallpaperEntryMatchesId(w, mergedFreshId)),
                mergedFresh,
                {
                  seq: favoriteSeqAtRecoveryStart.get(mergedFreshId) ?? 0,
                  settled: favoriteSettledSeqAtRecoveryStart.get(mergedFreshId) ?? 0,
                },
              )
              : undefined;
            const freshResurrects = !fresh || typeof freshId !== 'string' || !freshId || resurrectsDeleted(fresh);
            const candidates = listed.filter((item) => !resurrectsDeleted(item));
            wallpapers = fresh && !freshResurrects && preservedFresh && typeof freshId === 'string'
              ? replaceWallpaper(liveWallpapers, [preservedFresh], freshId)
              : mergeNewWallpapers(liveWallpapers, candidates);
            // Items this stale snapshot actually re-adds spend their tombstones.
            spendDeletedWallpaperTombstones(
              fresh && !freshResurrects && typeof freshId === 'string'
                ? [freshId]
                : candidates.map((item) => safeWallpaperId(item)).filter((id): id is string => typeof id === 'string'),
              deleteInFlightAtStart,
            );
          } else {
            wallpapers = mergeListedWallpapers(state.wallpapers, listed, pendingWrites);
            spendDeletedWallpaperTombstones(
              listed.map((item) => safeWallpaperId(item)).filter((id): id is string => typeof id === 'string'),
              deleteInFlightAtStart,
            );
          }
          // The landed set owns the keyed-by-wallpaper maps: presets/diagnostics for
          // ids the landed list dropped (the failed item and any non-target drops
          // in this re-list) are stale and pruned with the landing.
          const landedIds = new Set<string>();
          try {
            if (Array.isArray(wallpapers)) {
              for (const w of wallpapers) {
                const wid: unknown = safeWallpaperId(w);
                if (typeof wid === 'string') landedIds.add(wid);
              }
            }
          } catch { /* keep the ids captured so far */ }
          return {
            wallpapers,
            presetsByWallpaper: Object.fromEntries(
              Object.entries(state.presetsByWallpaper ?? {}).filter(([id]) => landedIds.has(id)),
            ),
            diagnosticsByWallpaper: Object.fromEntries(
              Object.entries(state.diagnosticsByWallpaper ?? {}).filter(([id]) =>
                landedIds.has(id)
                || (diagnosticsArrivalSeqById.get(id) ?? 0) > startDiagnosticsSeq
                || !diagnosticsAtRecoveryStart.has(id)),
            ),
            selectedWallpaperId: Array.isArray(wallpapers) && wallpapers.some((w) => wallpaperEntryMatchesId(w, state.selectedWallpaperId))
              ? state.selectedWallpaperId
              : null,
          };
        });
        // Align the presets epoch with this landing's prune: a loadAll that started
        // before the recovery must not overwrite the pruned map with its snapshot.
        presetsSeq += 1;
      } catch {
        // Keep the optimistic values if the backend cannot be reached either.
      }
    },

    inspectedWorkshop: null,
    guestAvailability: {},
    downloadsById: {},
    authModalOpen: false,
    qrMatrix: null,
    need2Fa: null,
    steamAuthError: null,
    steamAccount: null,
    steamSigningIn: false,
    steamLoginAttempt: 0,
    pendingUntrustedApplication: null,
    confirmApplicationTrust: async (wallpaperId) => {
      // In-flight dedup keyed by pending identity (wallpaperId + monitorId +
      // applySeq + fingerprint of the CURRENT slot snapshot): a concurrent
      // call for the same pending shares this run's outcome; a call for a
      // different pending waits for the running confirm to settle first,
      // then re-reads the slot and runs its own confirm. When no matching
      // slot is visible at entry (the running confirm already cleared it),
      // a same-wallpaper run in flight IS this call's pending — share it.
      const slotAtEntry = get().pendingUntrustedApplication;
      let entryIdentityKey: string | null = null;
      if (slotAtEntry && slotAtEntry.wallpaperId === wallpaperId) {
        const parkedAtEntry = slotAtEntry as unknown as Record<string, unknown>;
        const fingerprintAtEntry = [slotAtEntry.expectedFingerprint, slotAtEntry.fingerprint, parkedAtEntry.fingerprintSha256, parkedAtEntry.sha256]
          .find((v): v is string => typeof v === 'string' && rustTrim(v).length > 0) ?? '';
        entryIdentityKey = `${wallpaperId}\u0000${slotAtEntry.monitorId}\u0000${slotAtEntry.applySeq ?? ''}\u0000${fingerprintAtEntry}`;
        const existingSameRun = confirmTrustInFlightByIdentity.get(entryIdentityKey);
        if (existingSameRun) return existingSameRun.promise;
      } else {
        const existingSameWallpaperRun = [...confirmTrustInFlightByIdentity.values()]
          .find((run) => run.wallpaperId === wallpaperId);
        if (existingSameWallpaperRun) return existingSameWallpaperRun.promise;
      }
      const existingOtherRun = [...confirmTrustInFlightByIdentity.values()][0];
      if (existingOtherRun) {
        try { await existingOtherRun.promise; } catch { /* the other run's outcome is not ours */ }
        return get().confirmApplicationTrust(wallpaperId);
      }
      const runIdentityKey = entryIdentityKey ?? `${wallpaperId}\u0000\u0000no-slot`;
      let resolveSharedRun!: () => void;
      let rejectSharedRun!: (error: unknown) => void;
      const sharedRun = new Promise<void>((resolve, reject) => {
        resolveSharedRun = resolve;
        rejectSharedRun = reject;
      });
      void sharedRun.catch(() => {});
      confirmTrustInFlightByIdentity.set(runIdentityKey, { wallpaperId, promise: sharedRun });
      let runFailed = false;
      let runError: unknown;
      try {
      const pending = get().pendingUntrustedApplication;
      if (!pending || pending.wallpaperId !== wallpaperId) return;
      set({ pendingUntrustedApplication: null });
      // The parked apply must still be the latest for its monitor to restore or
      // replay: a newer apply superseding it during these awaits owns the display
      // (externally seeded pendings carry no seq and keep the legacy behaviour).
      // Evaluated at USE time (restore / replay), not captured here: supersession
      // and tombstones landing during the awaits below must be observed.
      const stillLatestParkedApply = () => pending.applySeq === undefined
        || applySeqByMonitor.get(pending.monitorId) === pending.applySeq;
      // The parked display must still exist in the live list (same check
      // `pendingOccupantStaleOrGone` applies to slot occupants): a monitor
      // removed by a landing during these awaits can neither restore a
      // prompt (it would strand a gone-display prompt until the next
      // landing evicted it) nor replay (recording trust first would only
      // fail the replay on the missing monitor).
      const parkedMonitorExists = () => get().monitors.some((m) => m.monitorId === pending.monitorId);
      // Slot restore gate shared by the changed-since and generic branches: tombstone,
      // superseded and gone-monitor applies never restore. Local-list presence is NOT required:
      // the captured pending already matches this wallpaper (slot/wallpaper id), and
      // probe-parked prompts are for locally-unknown apps by construction.
      const canRestoreParked = () => !deletedWallpaperTombstones.has(wallpaperId)
        && stillLatestParkedApply() && parkedMonitorExists();
      // Restore the parked prompt into the (cleared) slot, or — when another park took
      // the slot during the awaits — QUEUE behind it (different-monitor refreshed
      // intent included) instead of silently dropping it; promotion re-checks
      // tombstone + latest-seq when the slot frees. A candidate that may no longer
      // restore (deleted/superseded) promotes the queue instead.
      const restoreParkedOrQueue = (candidate: PendingUntrustedApplication): void => {
        if (!canRestoreParked()) {
          promoteQueuedUntrustedApplication();
          return;
        }
        const occupant = get().pendingUntrustedApplication;
        // Mirror `parkUntrusted`: an occupant whose applySeq is no longer the
        // latest for ITS monitor is stale — evict it and take the slot instead
        // of queueing behind a ghost.
        const occupantStale = occupant !== null && pendingOccupantStaleOrGone(occupant);
        if (!occupant || occupantStale) {
          set({ pendingUntrustedApplication: candidate });
          return;
        }
        const candidateSeq = candidate.applySeq ?? applySeqByMonitor.get(candidate.monitorId) ?? 0;
        queuedUntrustedApplications = [
          ...queuedUntrustedApplications.filter((q) => q.pending.monitorId !== candidate.monitorId),
          { pending: candidate, seq: candidateSeq },
        ];
      };
      // Set when the parked fingerprint is missing: that rejection must not restore
      // the pending slot (see below), unlike a generic failure the user may retry.
      let missingParkedFingerprint = false;
      try {
        // Recheck right before recording trust: the fingerprint may already be trusted
        // (another window confirmed), and the apply below rechecks again before running.
        let trusted = false;
        try {
          // Strict `=== true`: a truthy NON-BOOLEAN answer (1, "true", an
          // object from a foreign/bridge invoke) is NOT a trust
          // confirmation — it must never take the already-trusted shortcut
          // below and skip recording trust for the reviewed bytes.
          trusted = (await invoke<boolean>('application_is_trusted', { wallpaperId })) === true;
        } catch {
          trusted = false;
        }
        // Consent binds to the fingerprint captured when the apply was parked; the
        // backend verifies it atomically, so bytes swapped during the prompt are
        // refused instead of silently trusted. A missing capture is NOT re-read at
        // click time — that would bind consent to bytes the user never reviewed.
        // Reject instead: the pending slot stays cleared and applying again
        // re-parks with a fresh capture (require re-park).
        const parked = pending as unknown as Record<string, unknown>;
        // Trim-check (Rust trim, like the backend's expected-fingerprint
        // read): a whitespace-only field is MISSING, not a capture — it
        // must neither shadow a later valid field nor sail through as a
        // fingerprint and loop against the backend; with no valid field
        // the require-re-park branch below fires.
        const expected = [pending.expectedFingerprint, pending.fingerprint, parked.fingerprintSha256, parked.sha256]
          .find((v): v is string => typeof v === 'string' && rustTrim(v).length > 0) ?? null;
        if (!expected) {
          // Deleted while the trust checks flew: silent cancellation, not
          // the fingerprint error toast (the wallpaper is gone).
          if (deletedWallpaperTombstones.has(wallpaperId)) throw new CancelledError();
          missingParkedFingerprint = true;
          throw new Error('No executable fingerprint was captured when this prompt was shown; apply the wallpaper again to review the current program before trusting it.');
        }
        let shortcutTrusted = false;
        if (trusted) {
          // The already-trusted shortcut only stands for the reviewed bytes: compare
          // the current fingerprint to the prompt-time one first. A mismatch throws
          // the "changed since" error below, which refreshes the parked fingerprint
          // and re-surfaces the prompt for the new bytes instead of applying them.
          let current: string | null = null;
          try {
            const fp = await invoke<string>('application_fingerprint', { wallpaperId });
            // Rust-trim-empty reads as MISSING, never as a fingerprint
            // (a whitespace-only string must not shortcut or mismatch).
            current = typeof fp === 'string' && rustTrim(fp).length > 0 ? fp : null;
          } catch { current = null; }
          if (current && !fingerprintMatches(expected, current)) {
            throw new Error('The Application executable changed since it was reviewed; refusing to trust it');
          }
          shortcutTrusted = current !== null;
        }
        if (!shortcutTrusted) {
          // Superseded (or deleted) BEFORE recording trust: a newer apply for
          // this monitor started while the trust checks above were in flight
          // and owns the display now. Recording `application_set_trusted`
          // here would persist trust for an apply the user is no longer
          // confirming (the post-trust replay check below would only cancel
          // the replay, after the trust already landed). Cancel first — the
          // catch below routes it through the generic branch, whose
          // `canRestoreParked` gate refuses to restore the superseded prompt
          // and promotes the queue instead.
          if (!canRestoreParked()) throw new CancelledError();
          await invoke('application_set_trusted', { wallpaperId, expectedFingerprint: expected });
        }
      } catch (error) {
        if (missingParkedFingerprint) {
          // Require re-park: do not restore the fingerprint-less pending slot.
          promoteQueuedUntrustedApplication();
          throw error;
        }
        if (/changed since it was (reviewed|trusted)|changed while it was being checked/i.test(safeErrorText(error))) {
          // The executable changed since the prompt: the parked fingerprint is stale
          // and retrying against it can only mismatch again. Refresh the parked
          // fingerprint to the current one and keep the pending slot carrying it, so
          // the prompt surfaces again for the NEW bytes and a retry binds to them.
          let refreshed: PendingUntrustedApplication | null = null;
          // Same tombstone/superseded gate as the generic branch below: a deleted or
          // superseded parked apply must not resurface with a refreshed fingerprint.
          if (canRestoreParked()) {
            try {
              const current = await invoke<string>('application_fingerprint', { wallpaperId });
              // Recheck AFTER the fingerprint await: a delete tombstone or a newer
              // apply landing during the flight must not resurface the refreshed slot.
              if (typeof current === 'string' && rustTrim(current).length > 0 && canRestoreParked()) {
                refreshed = { ...pending, fingerprint: current, expectedFingerprint: current };
              }
            } catch { refreshed = null; }
          }
          // Only the refreshed slot is restored: falling back to the stale parked
          // fingerprint would retry against the same mismatching expectation forever.
          // When the current fingerprint cannot be read, the slot stays cleared and
          // applying again re-parks with a fresh capture. An occupied slot queues
          // the refreshed intent instead of dropping it.
          if (refreshed) {
            restoreParkedOrQueue(refreshed);
          } else {
            promoteQueuedUntrustedApplication();
          }
        } else {
          // Keep the prompt so the user can retry instead of losing the pending apply —
          // but only when it may still restore (not deleted/tombstoned and not
          // superseded during the attempt; see `canRestoreParked`): resurrecting a
          // prompt for a gone wallpaper would strand it. Local-list presence is NOT
          // required — the captured slot already matches this wallpaper id, and
          // probe-parked prompts cover locally-unknown apps.
          restoreParkedOrQueue(pending);
        }
        throw error;
      }
      // Recheck tombstone + parked apply seq + monitor existence before replaying. Deleted meanwhile:
      // drop the replay (CancelledError below — silent, but not a success — the
      // wallpaper is gone). Superseded: a newer apply for this monitor started while trust was
      // being recorded owns the display now — the trust stands (the user confirmed
      // it), but replaying would overwrite newer intent, and reporting success
      // would lie to the caller, so reject with the cancelled indication callers
      // already handle (no success toast, no error toast).
      if (deletedWallpaperTombstones.has(wallpaperId)) {
        promoteQueuedUntrustedApplication();
        // Not a success: the replay never ran. CancelledError is the silent
        // refusal callers already swallow (no success or error toast).
        throw new CancelledError();
      }
      if (!stillLatestParkedApply()) {
        promoteQueuedUntrustedApplication();
        throw new CancelledError();
      }
      // Gone meanwhile (a landing removed the parked display while trust was
      // being recorded): the trust stands (the user confirmed it), but there
      // is no display to replay onto — cancel silently like the superseded
      // case instead of surfacing the replay's missing-monitor error.
      if (!parkedMonitorExists()) {
        promoteQueuedUntrustedApplication();
        throw new CancelledError();
      }
      try {
        await get().applyMonitorSource(pending.monitorId, pending.source);
      } finally {
        promoteQueuedUntrustedApplication();
      }
      } catch (error) {
        runFailed = true;
        runError = error;
        throw error;
      } finally {
        if (confirmTrustInFlightByIdentity.get(runIdentityKey)?.promise === sharedRun) {
          confirmTrustInFlightByIdentity.delete(runIdentityKey);
        }
        if (runFailed) rejectSharedRun(runError);
        else resolveSharedRun();
      }
    },
    dismissUntrustedApplication: () => {
      set({ pendingUntrustedApplication: null });
      promoteQueuedUntrustedApplication();
    },
    refreshAll: async (options) => {
      // Guard `loadFailed` on both paths: only the newest load may clear/set it, so a
      // stale success dropped by `loadAll` cannot clear a newer failure, and a stale
      // failure landing after a newer success cannot flag it.
      const running = loadAll(options?.light ?? false);
      const seq = loadAllSeq;
      try {
        await running;
        // A load that soft-failed its settings slice published
        // `loadFailed: true` itself (see `loadAll`): clearing it here as an
        // ordinary success would erase that visible failure before any
        // caller (SettingsView's partial check) can read it.
        if (seq === loadAllSeq && settingsSoftFailLoadSeq !== seq && get().loadFailed) set({ loadFailed: false });
      } catch (error) {
        if (seq === loadAllSeq) set({ loadFailed: true });
        throw error;
      }
    },

    refreshLive: async () => {
      const seq = ++refreshLiveSeq;
      refreshLiveInFlightSeq = seq;
      const pendingVolumes = pendingVolumeMonitorIds();
      const pendingVolumeSeq = wallpaperWrites.scheduleGeneration();
      const startPolicySeq = policyEventSeq;
      // Photo-landing epochs at flight start (like `loadAll`): a photo action
      // (`refreshPhotoStatus`) or event landing DURING this flight bumps
      // `livePhotoLandedSeq` (and `photoStatusSeq`) without bumping
      // `refreshLiveSeq`, so the seq check below alone cannot see it — the
      // landing must compare this epoch instead of blindly overwriting (and
      // blindly invalidating in-flight photo fetches started after us).
      const startLivePhotoLandedSeq = livePhotoLandedSeq;
      const startPhotoStatusSeq = photoStatusSeq;
      try {
        const [photoStatus, monitors] = await Promise.all([
          invoke<PhotoStatus>('photo_get_status'),
          invoke<MonitorInfo[]>('monitors_list'),
        ]);
        // A newer refresh, a full load, or a live event superseded this snapshot meanwhile.
        if (seq !== refreshLiveSeq) return;
        // Validate the monitors snapshot BEFORE any seq bump or publish:
        // a non-array resolution or ANY malformed entry (null/primitive/
        // array entry, missing/non-string `monitorId`, throwing getter)
        // is a NO-OP monitors landing — no landed-refresh bump, no
        // monitors landed-epoch bump, no per-monitor bumps, no monitors/
        // policy/selection publish. The photo slice below still lands on
        // its own validity rule, exactly like a malformed photo slice
        // soft-fails while the monitors slice lands.
        const monitorsSnap = snapshotValidMonitors(monitors);
        const snapshotMonitorIdsList = monitorsSnap ? monitorsSnap.ids : null;
        const monitorsValid = snapshotMonitorIdsList !== null;
        const landedMonitors = monitorsSnap ? monitorsSnap.items : monitors;
        const photoLandedDuringFlight = livePhotoLandedSeq !== startLivePhotoLandedSeq;
        // Shape guard: a malformed photo slice is a NO-OP landing — the
        // live status stands and NEITHER photo seq bumps for it (the
        // monitors slice still lands normally below).
        const photoStatusValid = isValidPhotoStatusValue(photoStatus);
        if (monitorsValid) landedRefreshLiveSeq = Math.max(landedRefreshLiveSeq, seq);
        // Invalidate only photo fetches that started *before* this refresh:
        // a fetch that started during the flight is fresher than this
        // snapshot and may still land after it (`loadAll`'s rule) — bumping
        // unconditionally would drop the only copy of its data.
        if (photoStatusValid && photoStatusSeq === startPhotoStatusSeq) photoStatusSeq += 1;
        if (snapshotMonitorIdsList !== null) {
          liveMonitorsLandedSeq += 1;
          // Displays this snapshot REMOVED count as landed too: bumping their
          // per-monitor seq makes an in-flight `applyMonitorSource` list fetch
          // for one fail its staleness check instead of re-inserting it. The
          // snapshot ids are the VALIDATED single reads captured above.
          const snapshotMonitorIds = new Set(snapshotMonitorIdsList);
          bumpMonitorsLanded([
            ...snapshotMonitorIdsList,
            ...get().monitors.map((m) => m.monitorId).filter((id) => !snapshotMonitorIds.has(id)),
          ]);
        }
        // This landing owns the photo slice only when no fresher photo
        // landing happened during the flight; otherwise the live value
        // stands (and already bumped the landed epoch itself).
        if (photoStatusValid && !photoLandedDuringFlight) livePhotoLandedSeq += 1;
        const selectedBeforeLanding = monitorsValid ? get().selectedMonitorId : null;
        const selectedWasKnownBeforeLanding = monitorsValid && selectedBeforeLanding !== null
          && get().monitors.some((m) => m.monitorId === selectedBeforeLanding);
        set((state) => (monitorsValid ? ({
          photoStatus: photoLandedDuringFlight && state.photoStatus ? state.photoStatus : (photoStatusValid ? photoStatus : state.photoStatus),
          // A volume change still waiting to be sent wins over the value read just before it.
          monitors: mergeLiveMonitors(state.monitors, landedMonitors, false, pendingVolumes, pendingVolumeSeq),
          // Same seeding as loadAll: a monitor first seen by a live refresh (plug/resize)
          // must seed its Smart Pause badge, not sit at the default until a transition.
          policyStateByMonitor: mergePolicySeed(state.policyStateByMonitor, landedMonitors, startPolicySeq),
          selectedMonitorId: landedMonitors.some((m) => m.monitorId === state.selectedMonitorId)
            ? state.selectedMonitorId
            : landedMonitors[0]?.monitorId ?? null,
        }) : ({
          // Malformed monitors snapshot: the photo slice still lands; the
          // monitors/policy/selection slices keep their live values.
          photoStatus: photoLandedDuringFlight && state.photoStatus ? state.photoStatus : (photoStatusValid ? photoStatus : state.photoStatus),
        })));
        if (monitorsValid) {
          emitSelectedMonitorRepairIfChanged(selectedBeforeLanding, selectedWasKnownBeforeLanding);
          // Monitor-removal / supersede landing: this snapshot may have removed
          // the monitor a trust prompt is parked for (or a newer apply may have
          // superseded it during the flight) — evict the dead occupant and
          // promote the queue now that the landed list is in state.
          promoteQueuedUntrustedApplication();
        }
      } finally {
        // Record an invalidated settle independently of the in-flight slot: a load
        // still in flight must relaunch this refresh after it lands even though the
        // slot is gone by then. A throw with a moved seq is likewise a dropped refresh.
        if (seq !== refreshLiveSeq) invalidatedRefreshLiveSeq = Math.max(invalidatedRefreshLiveSeq, seq);
        if (refreshLiveInFlightSeq === seq) refreshLiveInFlightSeq = 0;
        // Steady state (no load landing coming to rescue it): an event invalidated
        // this refresh and it settled dropped, so its snapshot would simply be
        // lost. Relaunch immediately — unless a newer refresh is in flight or has
        // already landed since, which provides the data instead. (During a load
        // flight the relaunched refresh is fresher than the load snapshot and may
        // land before it; the load's landed-epoch guards keep the live slices.)
        if (seq !== refreshLiveSeq
          && refreshLiveInFlightSeq === 0
          && invalidatedRefreshLiveSeq > landedRefreshLiveSeq) {
          invalidatedRefreshLiveSeq = 0;
          void get().refreshLive().catch(() => {});
        }
      }
    },

    initAppListeners: async (options) => {
      // Pre-repair restored selection, captured BEFORE the initial loadAll
      // repairs it: the post-load init emit must use this id (see below).
      const restoredMonitorIdBeforeLoad = get().selectedMonitorId;
      let pendingDisplayUpdates: Array<() => void> | null = [];
      const updateDisplay = (update: () => void) => {
        if (pendingDisplayUpdates) pendingDisplayUpdates.push(update);
        else update();
      };
      // Arrival ordering for queued `wallpaper://changed` vs immediate
      // `wallpaper://error`: a queued change must not clear an error that arrived
      // AFTER it (but before the post-load flush applied it).
      let wallpaperEventSeq = 0;
      const wallpaperErrorSeqByMonitor = new Map<string, number>();

      const subscriptions: Array<Promise<UnlistenFn>> = [
        listen<WallpaperChangedPayload>('wallpaper://changed', (event) => {
          // Payload/currentItem guards: a null/array/string payload (or a
          // missing/blank monitorId, or a non-object source) drops the
          // event entirely BEFORE any seq bump — the old destructuring
          // threw on null and the `in` checks threw on string items,
          // escaping the listener. A malformed `currentItem` (string /
          // array / non-object, or a non-string id field) degrades to
          // "no item" while the monitor/source half still lands.
          let monitorId: string;
          let source: WallpaperSource;
          let currentItem: unknown;
          try {
            const payload: unknown = (event as { payload?: unknown } | null | undefined)?.payload;
            if (!isPlainObjectValue(payload)) return;
            const mid: unknown = payload.monitorId;
            const src: unknown = payload.source;
            if (typeof mid !== 'string' || !mid) return;
            if (!isPlainObjectValue(src)) return;
            monitorId = mid;
            // Arrival SNAPSHOT copy of the source (plain object, each field
            // read once under its own guard, dropped if unreadable): the
            // deferred flush lands ONLY this copy — mutating the payload
            // (or a per-read-varying getter) after arrival, while the
            // landing waits behind the initial load, can neither rewrite
            // the source this event carried nor throw at flush time.
            const sourceSnapshot: Record<string, unknown> = {};
            try {
              let sourceKeys: string[] = [];
              try { sourceKeys = Object.keys(src); } catch { sourceKeys = []; }
              for (const key of sourceKeys) {
                try { sourceSnapshot[key] = (src as Record<string, unknown>)[key]; } catch { /* drop the unreadable field */ }
              }
            } catch { /* the (possibly partial) snapshot stands */ }
            source = sourceSnapshot as unknown as WallpaperSource;
            currentItem = payload.currentItem;
          } catch { return; }
          const changedSeq = ++wallpaperEventSeq;
          let wallpaper: WallpaperItem | null = null;
          let photo: PhotoItem | null = null;
          // Per-half INDEPENDENT guards: the wallpaperId/title reads live in
          // their own try, SEPARATE from the albumSlug read try below, so a
          // throwing albumSlug getter cannot null a valid wallpaper half
          // (and a throwing wallpaperId getter cannot null the photo half).
          // The validated wid is captured ONCE into `capturedWallpaperId`
          // and reused for every later tombstone/upsert/monitor read — the
          // deferred flush never re-reads `wallpaper.wallpaperId` (a
          // per-read-varying/throwing getter at flush time must not pair
          // one read's id with another read's verdict).
          let capturedWallpaperId: string | null = null;
          if (isPlainObjectValue(currentItem)) {
            let wid: unknown;
            let widReadOk = true;
            try { wid = currentItem.wallpaperId; } catch { widReadOk = false; }
            // Validate `title` is a string BEFORE the item can land or be
            // compared in the sorted upsert (the compare runs string
            // operations on the title): a missing/non-string/throwing
            // title degrades the wallpaper half to "no item" (its own
            // guarded read, so the photo half below still lands) while
            // the monitor/source half still applies. A per-read-varying
            // title getter is decided by this single read.
            let capturedTitle: string | null = null;
            if (widReadOk) {
              try {
                const title: unknown = currentItem.title;
                if (typeof title === 'string') capturedTitle = title;
              } catch { capturedTitle = null; }
            }
            if (widReadOk && typeof wid === 'string' && wid && capturedTitle !== null) {
              capturedWallpaperId = wid;
              // Captured wid/title SNAPSHOT copy: a plain object built
              // NOW from the single captured reads (wid/title override
              // whatever a re-read would yield; every other own field is
              // copied with its own guard, dropped if unreadable). The
              // deferred flush's preserve/upsert reads ONLY this copy —
              // `wallpaper.wallpaperId`/`title` getters on the source
              // payload are never consulted again at flush time.
              const wallpaperSnapshot: Record<string, unknown> = {
                wallpaperId: wid,
                title: capturedTitle,
              };
              try {
                let itemKeys: string[] = [];
                try { itemKeys = Object.keys(currentItem); } catch { itemKeys = []; }
                for (const key of itemKeys) {
                  if (key === 'wallpaperId' || key === 'title') continue;
                  try { wallpaperSnapshot[key] = currentItem[key]; } catch { /* drop the unreadable field */ }
                }
              } catch { /* keys enumeration guarded above; wid/title snapshot stands */ }
              wallpaper = wallpaperSnapshot as unknown as WallpaperItem;
            }
            try {
              const slug: unknown = currentItem.albumSlug;
              if (typeof slug === 'string' && slug) {
                // Arrival SNAPSHOT copy of the photo (plain object; the
                // captured slug overrides any re-read): the deferred flush
                // lands ONLY this copy, so a payload mutated (or a getter
                // varying) after arrival cannot rewrite the photo half.
                const photoSnapshot: Record<string, unknown> = { albumSlug: slug };
                try {
                  let itemKeys: string[] = [];
                  try { itemKeys = Object.keys(currentItem); } catch { itemKeys = []; }
                  for (const key of itemKeys) {
                    if (key === 'albumSlug') continue;
                    try { photoSnapshot[key] = currentItem[key]; } catch { /* drop the unreadable field */ }
                  }
                } catch { /* slug snapshot stands */ }
                photo = photoSnapshot as unknown as PhotoItem;
              }
            } catch { photo = null; }
          }
          const eventWallpaperId: string | null = capturedWallpaperId;
          // Photo landed-epoch at ARRIVAL: a photo landing fresher than
          // this event during a deferred flush owns the photo slice (see
          // the flush gate below).
          const photoLandedSeqAtArrival = livePhotoLandedSeq;
          // Favorite epochs at this payload's ARRIVAL (its snapshot point for
          // the frontend): the landing below may be deferred behind the
          // initial load (`updateDisplay` queue), and a favorite that
          // lands/settles after this arrival but before the deferred flush
          // is fresher than the payload's possibly-stale `isFavorite`.
          const favoriteEpochAtArrival: FavoriteEpochSnapshot = wallpaper && eventWallpaperId
            ? favoriteEpochsFor(eventWallpaperId)
            : { seq: 0, settled: 0 };
          // Write-schedule state at this payload's ARRIVAL (same snapshot
          // point as the favorite epoch): the deferred-flush guard needs
          // both the schedule generation (writes STARTED after arrival,
          // settled or not, stay visible via `keysScheduledSince`) and
          // the writes still PENDING at arrival (settling during the
          // delete flight makes them fresher than this payload too).
          const writeScheduleSeqAtArrival = eventWallpaperId ? wallpaperWrites.scheduleGeneration() : 0;
          const propKeysPendingAtArrival: string[] = eventWallpaperId
            ? wallpaperWrites.pendingKeys(`prop:${eventWallpaperId}:`) : [];
          const adjustmentsPendingAtArrival = eventWallpaperId
            ? wallpaperWrites.hasPending(adjustmentWriteKey(eventWallpaperId)) : false;
          updateDisplay(() => {
            // Photo landed-epoch gate: a photo landing that arrived after
            // this event (landed seq advanced since ARRIVAL — e.g. during
            // the deferred-flush wait behind the initial load) is fresher
            // than this event's photo half. Skip the photo part entirely
            // and do NOT bump `photoStatusSeq`/`livePhotoLandedSeq` for it:
            // bumping would drop that fresher fetch's landing-in-flight
            // successors and claim a photo landing that never happened.
            // The monitor/wallpaper halves still land below.
            const photoLandedSinceArrival = livePhotoLandedSeq !== photoLandedSeqAtArrival;
            // Write-schedule state at ARRIVAL consult (mirroring the deferred
            // re-add flush): a property/adjustment write pending at arrival
            // (captured above) or scheduled after arrival — even if it has
            // since settled during a deferred-flush wait behind the initial
            // load — is fresher than this payload, so the immediate landing
            // below must not overwrite the local item either.
            const writeScheduledSinceArrival = (() => {
              try {
                if (!eventWallpaperId) return false;
                if (propKeysPendingAtArrival.length > 0 || adjustmentsPendingAtArrival) return true;
                if (wallpaperWrites.keysScheduledSince(`prop:${eventWallpaperId}:`, writeScheduleSeqAtArrival).length > 0) return true;
                return wallpaperWrites.scheduledSince(adjustmentWriteKey(eventWallpaperId), writeScheduleSeqAtArrival);
              } catch { return false; }
            })();
            // Tombstone guard for the wallpaper part of this event: tombstoned
            // with the delete already SETTLED → ignore the upsert/spend
            // entirely (a stale/queued event must not resurrect a deleted
            // wallpaper or spend its tombstone). Tombstoned with the delete
            // still IN FLIGHT → defer both: record the pending re-add, spent
            // only when the delete settles (flushed on failure-with-row-intact,
            // discarded on success — see `deleteWallpaper`).
            const wallpaperTombstoned = wallpaper && eventWallpaperId ? deletedWallpaperTombstones.has(eventWallpaperId) : false;
            const wallpaperDeleteInFlight = wallpaper && eventWallpaperId
              ? (wallpaperDeleteInvokeInFlight.get(eventWallpaperId) ?? 0) > 0 : false;
            const wallpaperBlocked = wallpaperTombstoned && !wallpaperDeleteInFlight;
            const wallpaperDeferred = wallpaperTombstoned && wallpaperDeleteInFlight;
            // Seq bumps AFTER the tombstone-blocked verdict (evaluated
            // above, before any bump): a blocked stale event lands no
            // monitor/wallpaper/photo slice below, so it must bump no
            // landed/start seq either — bumping would invalidate fresher
            // in-flight fetches and claim landings that never happened.
            // A deferred event (delete still in flight) still lands its
            // monitor/photo halves below and bumps exactly as before.
            if (!wallpaperBlocked) {
              // Fresher than any live fetch still in flight: stale responses must not land.
              if (!photoLandedSinceArrival) photoStatusSeq += 1;
              refreshLiveSeq += 1;
              liveMonitorsLandedSeq += 1;
              bumpMonitorsLanded([monitorId]);
              if (!photoLandedSinceArrival) livePhotoLandedSeq += 1;
            }
            if (wallpaper && wallpaperDeferred && eventWallpaperId) {
              pendingWallpaperChangedReAdds.set(eventWallpaperId, {
                item: wallpaper,
                favoriteEpochAtCapture: favoriteEpochAtArrival,
                // Write-schedule state at capture (the payload's arrival):
                // a property/adjustment write that starts (and settles)
                // after it during the delete flight — or was already
                // pending at arrival and settles during the flight — is
                // fresher than the deferred item; the flush consults
                // both via `keysScheduledSince` and these pending keys.
                writeScheduleSeqAtCapture: writeScheduleSeqAtArrival,
                propKeysPendingAtCapture: propKeysPendingAtArrival,
                adjustmentsPendingAtCapture: adjustmentsPendingAtArrival,
              });
            }
            // Local-item reads guarded + captured ONCE (per-entry guarded
            // id reads): a hostile entry in the live list (throwing
            // `wallpaperId` getter) reads as no-match instead of escaping
            // the landed-seq check or the publish `set` below, and both
            // sites decide by this single captured entry.
            const localWallpaperAtLanding = ((): WallpaperItem | undefined => {
              try {
                if (!eventWallpaperId) return undefined;
                const list: unknown = get().wallpapers;
                return Array.isArray(list)
                  ? list.find((w) => wallpaperEntryMatchesId(w, eventWallpaperId))
                  : undefined;
              } catch { return undefined; }
            })();
            const localWallpaperPresentAtLanding = localWallpaperAtLanding !== undefined;
            if (wallpaper && eventWallpaperId && !wallpaperBlocked && !wallpaperDeferred && !(localWallpaperPresentAtLanding && (hasPendingWrites(eventWallpaperId) || writeScheduledSinceArrival))) {
              liveWallpapersLandedSeq += 1;
              // A `wallpaper://changed` event naming this wallpaper is an
              // authoritative re-add (the backend is showing it): spend its
              // delete tombstone so later stale snapshots do not treat the
              // re-added id as deleted.
              spendDeletedWallpaperTombstones([eventWallpaperId]);
            }
            // Per-leg guarded landing: each slice (errors/monitors/
            // wallpapers/photo) reads and builds under its OWN guard, so a
            // hostile live value in one leg (a throwing `monitorId`/
            // `currentPhotoByMonitor` getter, a non-array monitors list, a
            // wallpaperErrors map whose entries cannot be read) keeps that
            // leg's prior value instead of aborting the whole landing.
            set((state) => {
              const result: Partial<AppState> = {};
              // An error newer than this (queued) change survives the flush.
              try {
                const rawErrors: unknown = state.wallpaperErrors;
                let newerError = false;
                try { newerError = (wallpaperErrorSeqByMonitor.get(monitorId) ?? 0) > changedSeq; } catch { newerError = false; }
                if (newerError) {
                  result.wallpaperErrors = rawErrors as AppState['wallpaperErrors'];
                } else {
                  try {
                    result.wallpaperErrors = Object.fromEntries(
                      Object.entries((rawErrors ?? {}) as Record<string, unknown>).filter(([id]) => id !== monitorId),
                    ) as AppState['wallpaperErrors'];
                  } catch { result.wallpaperErrors = rawErrors as AppState['wallpaperErrors']; }
                }
              } catch { /* keep the prior errors leg */ }
              // A tombstone-blocked stale event must not revert the monitor
              // (or its photo half below) to the deleted wallpaper: the
              // delete scrub already fell this display back, and this
              // stale event carries the pre-delete source/item.
              try {
                const rawMonitors: unknown = state.monitors;
                if (wallpaperBlocked || !Array.isArray(rawMonitors)) {
                  result.monitors = rawMonitors as MonitorInfo[];
                } else {
                  const nextMonitors: MonitorInfo[] = [];
                  let iterationFailed = false;
                  try {
                    for (const m of rawMonitors as MonitorInfo[]) {
                      try {
                        const mid: unknown = (m as { monitorId?: unknown } | null | undefined)?.monitorId;
                        nextMonitors.push(mid === monitorId
                          ? { ...(safeShallowCopy(m) as unknown as MonitorInfo), activeSource: source, activeWallpaperId: eventWallpaperId }
                          : m);
                      } catch { nextMonitors.push(m); }
                    }
                  } catch { iterationFailed = true; }
                  result.monitors = iterationFailed ? (rawMonitors as MonitorInfo[]) : nextMonitors;
                }
              } catch { /* keep the prior monitors leg */ }
              // Insert in backend (title) order; an item with pending edits keeps its local value.
              // Tombstone-blocked/deferred wallpapers (above) never upsert here.
              // A favorite that landed/settled after this payload arrived (but
              // before a deferred flush landed it) keeps its local value over
              // the payload's stale `isFavorite`.
              try {
                result.wallpapers = wallpaper && eventWallpaperId && !wallpaperBlocked && !wallpaperDeferred
                  ? (localWallpaperPresentAtLanding && (hasPendingWrites(eventWallpaperId) || writeScheduledSinceArrival)
                      ? state.wallpapers
                      : upsertWallpaper(state.wallpapers, preserveLocalFavoriteIfChangedSince(
                          localWallpaperAtLanding,
                          wallpaper,
                          favoriteEpochAtArrival,
                        )))
                  : state.wallpapers;
              } catch {
                try { result.wallpapers = state.wallpapers; } catch { /* keep the prior wallpapers leg */ }
              }
              try {
                const rawPhotoStatus: unknown = state.photoStatus;
                if (wallpaperBlocked || photoLandedSinceArrival || !rawPhotoStatus) {
                  result.photoStatus = rawPhotoStatus as PhotoStatus | null;
                } else {
                  let rawByMonitor: unknown;
                  let byMonitorReadOk = true;
                  try { rawByMonitor = (rawPhotoStatus as { currentPhotoByMonitor?: unknown }).currentPhotoByMonitor; } catch { byMonitorReadOk = false; }
                  if (!byMonitorReadOk) {
                    result.photoStatus = rawPhotoStatus as PhotoStatus;
                  } else {
                    const byMonitorCopy = safeShallowCopy(
                      rawByMonitor && (typeof rawByMonitor === 'object' || typeof rawByMonitor === 'function') ? rawByMonitor : {},
                    );
                    result.photoStatus = {
                      ...(safeShallowCopy(rawPhotoStatus) as unknown as PhotoStatus),
                      currentPhotoByMonitor: {
                        ...byMonitorCopy,
                        [monitorId]: photo,
                      } as PhotoStatus['currentPhotoByMonitor'],
                    };
                  }
                }
              } catch { /* keep the prior photo leg */ }
              return result;
            });
          });
        }),

        listen<WallpaperErrorPayload>('wallpaper://error', ({ payload }) => {
          wallpaperErrorSeqByMonitor.set(payload.monitorId, ++wallpaperEventSeq);
          set((state) => ({
            wallpaperErrors: {
              ...state.wallpaperErrors,
              [payload.monitorId]: { wallpaperId: payload.wallpaperId, message: payload.message },
            },
          }));
        }),
        // A wallpaper loaded fine on that display, so its error card is stale.
        listen<WallpaperLoadedPayload>('wallpaper://loaded', ({ payload }) => {
          set((state) => state.wallpaperErrors[payload.monitorId]
            ? { wallpaperErrors: Object.fromEntries(Object.entries(state.wallpaperErrors).filter(([id]) => id !== payload.monitorId)) }
            : state);
        }),
        // Web, video and application wallpapers cannot span; the backend says so once per load.
        listen<{ monitorId: string; wallpaperId: string | null; message: string }>('wallpaper://span-unsupported', (event) => {
          // The backend sends one per display; show the message once per wallpaper.
          const key = event.payload?.wallpaperId ?? '';
          const now = Date.now();
          if (key === lastSpanToast.key && now - lastSpanToast.at < 3000) return;
          lastSpanToast = { key, at: now };
          toast.info("This wallpaper type can't span displays, so it stays on one display.");
        }),
        // Every load reports its own list, so it replaces the previous one (an empty list clears it).
        listen<WallpaperDiagnosticsPayload>('wallpaper://diagnostics', (event) => {
          // Payload guards: a null/non-object payload, a missing/non-string
          // wallpaperId, or a non-array `messages` drops the event BEFORE
          // any arrival-seq bump — the old destructuring threw on a null
          // event/payload and on a missing messages list, escaping the
          // listener. The messages list is copied once into a plain array
          // (a hostile iterable/array getter throws here, dropping the
          // event, never publishing a half-read list).
          let wallpaperId: string;
          let messages: string[];
          try {
            const payload: unknown = (event as { payload?: unknown } | null | undefined)?.payload;
            if (!isPlainObjectValue(payload)) return;
            const wid: unknown = payload.wallpaperId;
            if (typeof wid !== 'string' || !wid) return;
            const rawMessages: unknown = payload.messages;
            if (!Array.isArray(rawMessages)) return;
            messages = [...rawMessages] as string[];
            wallpaperId = wid;
          } catch { return; }
          diagnosticsArrivalSeqById.set(wallpaperId, ++diagnosticsArrivalSeq);
          set((state) => {
            const { [wallpaperId]: _old, ...rest } = state.diagnosticsByWallpaper;
            return { diagnosticsByWallpaper: messages.length > 0 ? { ...rest, [wallpaperId]: messages } : rest };
          });
        }),
        // Another window changed the display; apply it without re-emitting (no echo loop).
        // The seq token orders selections across windows: a stale event arriving after a
        // newer selection was already applied must not revert it.
        listen<{ monitorId: string; seq?: number }>(SELECTED_MONITOR_EVENT, ({ payload }) => {
          // Garbage validation mirroring the backend listener: a non-string or
          // blank/whitespace-only `monitorId`, or a present-but-invalid `seq`
          // (non-number, non-integer, negative, non-finite), ignores the event
          // ENTIRELY — no selection change and no seq record, so a garbage
          // token cannot block a later legitimate event.
          if (!payload || typeof payload.monitorId !== 'string' || !payload.monitorId.trim()
            || payload.monitorId.trim() !== payload.monitorId) return;
          if (payload.seq !== undefined
            && (typeof payload.seq !== 'number' || !Number.isSafeInteger(payload.seq) || payload.seq < 0)) return;
          if (typeof payload.seq === 'number') {
            if (payload.seq < appliedSelectedMonitorSeq) return;
            // Equal seq applies only when it carries a DIFFERENT monitor than the
            // last applied one (backend/tray re-emits reuse the seq); an equal-seq
            // same-monitor echo (including our own emit) is dropped.
            if (payload.seq === appliedSelectedMonitorSeq && payload.monitorId === appliedSelectedMonitorId) return;
            appliedSelectedMonitorSeq = payload.seq;
          }
          appliedSelectedMonitorId = payload.monitorId;
          if (payload.monitorId === get().selectedMonitorId) return;
          writeJson(SELECTED_MONITOR_KEY, payload.monitorId);
          set({ selectedMonitorId: payload.monitorId });
        }),

        // A display was plugged in, unplugged or resized: reload the display list.
        listen('monitors://changed', () => {
          void get().refreshLive().catch(() => {});
        }),
        listen<PhotoStatus>('photo-queue://updated', (event) => {
          // Landed-epoch at ARRIVAL + shape guard: a malformed payload is
          // a no-op (no seq bumps at all); a deferred flush whose landed
          // seq advanced since arrival (a fresher photo landing during
          // the wait) is SKIPPED entirely — landing it would overwrite
          // the fresher status, and bumping `photoStatusSeq` would drop
          // fresher in-flight fetches.
          let payload: unknown;
          try { payload = event?.payload; } catch { return; }
          if (!isValidPhotoStatusValue(payload)) return;
          const photoLandedSeqAtArrival = livePhotoLandedSeq;
          updateDisplay(() => {
            if (livePhotoLandedSeq !== photoLandedSeqAtArrival) return;
            photoStatusSeq += 1;
            refreshLiveSeq += 1;
            livePhotoLandedSeq += 1;
            set({ photoStatus: payload });
          });
        }),
        listen<AppSettings>('settings://changed', (event) => {
          // Shape guard FIRST (before any seq bump): a null/array/string
          // payload soft-fails this slice — no arrival seq, no queueing,
          // no landed/published bump, no confirmed note, no publish — so a
          // malformed broadcast can neither reject the deferred flush
          // (boot) nor poison the rollback target.
          let payload: AppSettings;
          try {
            const rawPayload: unknown = (event as { payload?: unknown } | null | undefined)?.payload;
            if (!isValidSettingsValue(rawPayload)) return;
            // Snapshot copy (guarded spread) captured ONCE at arrival:
            // queued, deferred and direct landings all consume this plain
            // copy, never the raw event payload re-read (a deferred flush
            // previously had to re-validate because the raw reference
            // could have mutated while deferred).
            payload = guardedSettingsSpread(rawPayload);
          } catch { return; }
          const arrivalSeq = ++settingsChangedSeq;
          // Seq-ordered confirmed settings: attribute this payload to the
          // write seq at ARRIVAL, never to whatever seq is current when a
          // deferred landing eventually runs.
          const seqAtArrival = settingsSeq;
          const cacheLandedSeqAtArrival = settingsCacheLandedSeq;
          const invokeEnteredSeqAtArrival = settingsInvokeEnteredSeq;
          const invokePendingSeqAtArrival = settingsInvokeInFlightSeq;
          const inFlightAtArrival = settingsInFlight;
          if (settingsInFlight > 0) {
            // Don't flicker the optimistic value mid-write, but don't drop the change
            // either: queue the latest one so the settling write re-reads after publish.
            // Seq-compare: never overwrite a newer queued arrival with an older one.
            if (arrivalSeq > queuedSettingsChangedSeq) {
              queuedSettingsChangedSeq = arrivalSeq;
              queuedSettingsWriteSeq = seqAtArrival;
              queuedSettingsCacheSeq = cacheLandedSeqAtArrival;
              queuedSettingsInvokeEnteredSeq = invokeEnteredSeqAtArrival;
              queuedSettingsInvokePendingSeq = invokePendingSeqAtArrival;
              queuedSettingsInFlightAtArrival = inFlightAtArrival;
              queuedSettingsPayload = payload;
            }
            return;
          }
          updateDisplay(() => {
            // Deferred while the initial load was in flight: a write may
            // have started (or started+confirmed) since this arrival. A
            // write now in flight owns the settings — re-queue for its
            // settle consumption instead of publishing over its optimistic
            // value; a write that CONFIRMED past this arrival makes the
            // payload stale — drop it (marked published so consumption
            // cannot resurrect it). A write that merely STARTED (settingsSeq
            // moved) but double-failed without ever confirming a re-read
            // does NOT supersede: the payload is the freshest known backend
            // value and must still land (consult
            // `settingsWriteConfirmedSeq`, like the queued-consumption
            // fallback in `updateSettings` — `confirmedSettingsSeq` is
            // seeded at write start, before any confirmation).
            if (settingsInFlight > 0) {
              // Seq-compare (the deferred flush may run AFTER a newer event
              // queued directly during the write): keep the newest queued
              // payload instead of unconditionally overwriting it with
              // this older deferred arrival.
              if (arrivalSeq > queuedSettingsChangedSeq) {
                queuedSettingsChangedSeq = arrivalSeq;
                queuedSettingsWriteSeq = seqAtArrival;
                queuedSettingsCacheSeq = cacheLandedSeqAtArrival;
                queuedSettingsInvokeEnteredSeq = invokeEnteredSeqAtArrival;
                queuedSettingsInvokePendingSeq = invokePendingSeqAtArrival;
              queuedSettingsInFlightAtArrival = inFlightAtArrival;
                queuedSettingsPayload = payload;
              }
              return;
            }
            // Re-validate at the flush (the payload reference could have
            // been mutated while deferred): a malformed value soft-fails
            // here with no landed/published bump and no confirmed note.
            if (!isValidSettingsValue(payload)) return;
            // Strict coverage: a write CONFIRMED/SYNTHESIZED past the
            // backend-entry seq captured at ARRIVAL supersedes this
            // payload — including a chain-delayed write at seq ==
            // `seqAtArrival` whose invoke was still blocked behind a
            // predecessor invoke pending at arrival (its commit, and its
            // read, land after this payload was generated; seq-equality
            // alone must not cover it). A write that had already entered
            // before the payload was generated (seq <=
            // `invokeEnteredSeqAtArrival`), or above it with NO invoke
            // pending at arrival (not chain-delayed — the payload, from a
            // backend commit after its entry in backend order, is
            // fresher), IS covered and the payload lands.
            const chainDelayedAtArrival = invokeEnteredSeqAtArrival < seqAtArrival
              && (invokePendingSeqAtArrival !== 0 || inFlightAtArrival > 1);
            const confirmedSupersedes = settingsWriteConfirmedSeq > invokeEnteredSeqAtArrival
              && (settingsWriteConfirmedSeq > seqAtArrival || chainDelayedAtArrival);
            const synthesizedSupersedes = settingsSynthesizedSeq > invokeEnteredSeqAtArrival
              && (settingsSynthesizedSeq > seqAtArrival || chainDelayedAtArrival);
            if (confirmedSupersedes || synthesizedSupersedes || arrivalSeq <= publishedSettingsSeq) {
              // Also drop when a NEWER settings event already published:
              // this older deferred payload must never republish over it
              // (and poison the rollback target via `noteConfirmedSettings`).
              // A post-arrival SYNTHESIZED write (landed backend-side, both
              // verification reads failed — `settingsWriteConfirmedSeq` is
              // deliberately NOT advanced for it) supersedes this payload
              // exactly like a confirmed re-read: its intended value already
              // published locally, so republishing over it would also poison
              // the rollback target.
              publishedSettingsSeq = Math.max(publishedSettingsSeq, arrivalSeq);
              return;
            }
            settingsLandedSeq += 1;
            publishedSettingsSeq = Math.max(publishedSettingsSeq, arrivalSeq);
            // Deferred/direct landing gate (like the queued-consumption
            // fallback in `updateSettings`): a cache mirror that landed
            // AFTER this payload's arrival (`settingsCacheLandedSeq`
            // advanced past `cacheLandedSeqAtArrival`) committed a newer
            // limit than the payload (generated before that commit) — merge
            // the latest confirmed limit in before noting/publishing, or
            // the verbatim landing regresses the cache limit and poisons
            // the confirmed rollback target. A mirror that had already
            // landed by arrival is included in the captured seq, so no
            // merge runs and the payload's own limit stands.
            const landedPayload = guardedSettingsSpread(settingsCacheLandedSeq !== cacheLandedSeqAtArrival
              ? withLatestCacheLimit(payload) : payload);
            noteConfirmedSettings(seqAtArrival, landedPayload);
            set({ settings: landedPayload });
          });
        }),
        listen<PlaybackPauseChanged>('playback://pause-changed', ({ payload }) => {
          updateDisplay(() => {
            refreshLiveSeq += 1;
            liveMonitorsLandedSeq += 1;
            bumpMonitorsLanded(payload.monitorId === null ? get().monitors.map((m) => m.monitorId) : [payload.monitorId]);
            set((state) => ({
              monitors: state.monitors.map((monitor) => payload.monitorId === null || monitor.monitorId === payload.monitorId
                ? { ...monitor, userPaused: payload.paused }
                : monitor),
            }));
          });
        }),

        listen<SteamDownloadProgress>('steam-download://progress', (event) => {
          // Guarded payload capture: a null/non-object payload, a missing/
          // non-string `workshopId`, a missing/non-string `state`, or a
          // missing/non-finite `progressPercent` drops the event BEFORE any
          // read of it can escape the listener (the old `event.payload`
          // destructure + field reads threw on all of those). Critical
          // fields are read ONCE into a sanitized plain copy (extra fields
          // per-field safe-copied); a throwing `title`/`error`/`previewUrl`
          // getter degrades only that field.
          let prog: SteamDownloadProgress;
          try {
            const payload: unknown = (event as { payload?: unknown } | null | undefined)?.payload;
            if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return;
            const record = payload as Record<string, unknown>;
            let workshopId: unknown;
            try { workshopId = record.workshopId; } catch { return; }
            if (typeof workshopId !== 'string' || !workshopId) return;
            let stateValue: unknown;
            try { stateValue = record.state; } catch { return; }
            if (typeof stateValue !== 'string' || !stateValue) return;
            let progressPercent: unknown;
            try { progressPercent = record.progressPercent; } catch { return; }
            if (typeof progressPercent !== 'number' || !Number.isFinite(progressPercent)) return;
            let titleValue: unknown;
            try { titleValue = record.title; } catch { titleValue = undefined; }
            let errorValue: unknown;
            try { errorValue = record.error; } catch { errorValue = undefined; }
            let payloadPreviewUrl: unknown;
            try { payloadPreviewUrl = record.previewUrl; } catch { payloadPreviewUrl = undefined; }
            const copy = safeShallowCopy(payload);
            copy.workshopId = workshopId;
            copy.state = stateValue;
            copy.progressPercent = progressPercent;
            copy.title = typeof titleValue === 'string' ? titleValue : '';
            if (typeof errorValue === 'string') copy.error = errorValue;
            else delete copy.error;
            if (typeof payloadPreviewUrl === 'string' || payloadPreviewUrl === null) copy.previewUrl = payloadPreviewUrl;
            else delete copy.previewUrl;
            prog = copy as unknown as SteamDownloadProgress;
          } catch { return; }
          if (isCancelledDownload(prog)) {
            // The user stopped it: forget the card instead of showing a failure.
            // Drop the cached preview too (like the completed/error path
            // below): a stale preview would otherwise resurface on a later
            // preview-less download reusing this workshop id.
            downloadPreviews.delete(prog.workshopId);
            set((state) => {
              try {
                const rest = safeShallowCopy(state.downloadsById);
                delete rest[prog.workshopId];
                return { downloadsById: rest as Record<string, SteamDownloadProgress> };
              } catch { return {}; }
            });
            return;
          }
          // Guarded previous-card reads: a hostile stored card (throwing
          // `state`/`progressPercent`/`previewUrl` getter) reads as no
          // previous card instead of escaping the listener.
          let previousPreviewUrl: string | null | undefined;
          {
            let previous: SteamDownloadProgress | undefined;
            try {
              const byId: unknown = get().downloadsById;
              previous = byId && typeof byId === 'object'
                ? (byId as Record<string, SteamDownloadProgress>)[prog.workshopId]
                : undefined;
            } catch { previous = undefined; }
            let previousState: unknown;
            let previousPercent: unknown;
            try { previousState = previous?.state; } catch { previousState = undefined; }
            try { previousPercent = previous?.progressPercent; } catch { previousPercent = undefined; }
            try {
              const pv: unknown = previous?.previewUrl;
              previousPreviewUrl = typeof pv === 'string' || pv === null ? pv : undefined;
            } catch { previousPreviewUrl = undefined; }
            // Whole-percent steps are enough for the bar; skipping the rest avoids re-rendering on every chunk.
            if (previous && previousState === prog.state
              && typeof previousPercent === 'number' && Number.isFinite(previousPercent)
              && Math.floor(previousPercent) === Math.floor(prog.progressPercent)) return;
          }
          const previewUrl = prog.previewUrl ?? previousPreviewUrl ?? downloadPreviews.get(prog.workshopId) ?? null;
          if (prog.state !== 'downloading') downloadPreviews.delete(prog.workshopId);
          set((state) => {
            try {
              const base = safeShallowCopy(state.downloadsById);
              base[prog.workshopId] = { ...prog, previewUrl };
              return { downloadsById: base as Record<string, SteamDownloadProgress> };
            } catch { return {}; }
          });
          if (prog.state === 'completed') {
            // Add new items and refresh this one (a re-download); other edits in flight stay.
            // Pending-aware merge (not a wholesale replace): a debounced edit for the
            // downloaded wallpaper that is still in flight must keep its local value.
            // Each attempt re-captures its pending-write set + landed epoch at ITS
            // fetch start, so a retry reads against the then-current state.
            const landDownloaded = async (): Promise<void> => {
              const pendingWrites = capturePendingWrites(get().wallpapers);
              const startWallpapersLandedSeq = liveWallpapersLandedSeq;
              // Guarded capture: hostile current entries are skipped instead
              // of aborting the download-completion landing.
              const presentAtStart = new Set<string>();
              try {
                const atStart: unknown = get().wallpapers;
                if (Array.isArray(atStart)) {
                  for (const w of atStart) {
                    const wid: unknown = safeWallpaperId(w);
                    if (typeof wid === 'string') presentAtStart.add(wid);
                  }
                }
              } catch { /* keep the ids captured so far */ }
              const deleteGenerationsAtCapture = deleteGenerationsAtStart();
              const deleteInFlightAtStart = deleteInFlightIdsAtStart();
              const listed = await invoke<WallpaperItem[]>('library_list_wallpapers');
              // Validate BEFORE the landed-epoch bump: a malformed re-list
              // (non-array, null/primitive entry, missing/non-string id,
              // non-string present title, throwing getter) is a failed
              // landing read — it bumps nothing and publishes nothing, and
              // the caller's retry/toast failure path handles it (the
              // download DID complete, so the failure must not be silent).
              if (!isValidWallpaperList(listed)) throw new Error('library_list_wallpapers returned a malformed wallpaper list');
              // Landed-epoch guard like the other landings: wallpaper data that landed
              // during this fetch (a favorite mark, a delete scrub, a changed event)
              // is fresher than this snapshot, so the wholesale merge must not land.
              // Only the just-downloaded item is still added when it is missing locally;
              // everything already shown keeps its fresher local state.
              const stale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
              liveWallpapersLandedSeq += 1;
              if (!stale) {
                // This authoritative snapshot carries the item, so any earlier delete
                // tombstone for it is spent (a fresh re-download landed legitimately).
                // Guarded id reads: a hostile listed entry (throwing `wallpaperId`)
                // must not abort the landing.
                spendDeletedWallpaperTombstones(
                  listed.map((item) => safeWallpaperId(item)).filter((v): v is string => typeof v === 'string'),
                  deleteInFlightAtStart,
                );
              }
              set((state) => {
                if (stale) {
                  let downloaded: WallpaperItem | undefined;
                  try {
                    downloaded = listed.find((w) => {
                      try { return (w as { workshopId?: unknown } | null | undefined)?.workshopId === prog.workshopId; } catch { return false; }
                    }) ?? listed.find((w) => wallpaperEntryMatchesId(w, `workshop:${prog.workshopId}`));
                  } catch { downloaded = undefined; }
                  const downloadedId = downloaded ? safeWallpaperId(downloaded) : undefined;
                  if (!downloaded || typeof downloadedId !== 'string' || !downloadedId
                    || state.wallpapers.some((w) => wallpaperEntryMatchesId(w, downloadedId))) return state;
                  // Missing because it was deleted during the flight (tombstoned by
                  // `deleteWallpaper`, or present at fetch start and gone now) must
                  // not be resurrected; only a never-present download is added.
                  const deletedDuringFlight = wasDeletedDuringFlight(
                    downloadedId, deleteGenerationsAtCapture, deleteInFlightAtStart,
                  );
                  if (deletedDuringFlight || presentAtStart.has(downloadedId)) return state;
                  // This stale upsert actually re-adds the id: spend its tombstone.
                  spendDeletedWallpaperTombstones([downloadedId], deleteInFlightAtStart);
                  return { wallpapers: upsertWallpaper(state.wallpapers, downloaded) };
                }
                const mergedListed = mergeListedWallpapers(state.wallpapers, listed, pendingWrites);
                let listedIds: Set<string>;
                try {
                  listedIds = new Set(listed.map((w) => safeWallpaperId(w)).filter((v): v is string => typeof v === 'string'));
                } catch { listedIds = new Set<string>(); }
                const localOnly = state.wallpapers.filter((w) => {
                  const wid = safeWallpaperId(w);
                  return typeof wid !== 'string' || !listedIds.has(wid);
                });
                return { wallpapers: mergeNewWallpapers(mergedListed, localOnly) };
              });
            };
            void landDownloaded().catch(async () => {
              // A failed re-list must not be swallowed silently: the download
              // DID complete (its card is already finished/gone), so losing
              // this fetch would leave the new wallpaper out of the library
              // until restart. Retry the landing once; only if the retry also
              // fails, surface the error instead of dropping it.
              try {
                await landDownloaded();
              } catch (retryError) {
                toast.error(retryError, 'Download finished but the library could not be refreshed');
              }
            });
          }
        }),

        listen<QrMatrixPayload>('steam-auth://qr-matrix', (event) => {
          // Only the running sign-in may show a QR code, and it never reopens a closed
          // window. Events carry no run id, so the attempt token is the gate: it is set
          // at login start, bumped/cleared on close/cancel/complete, and a re-seeded
          // `steamSigningIn` without a matching attempt (attempt 0 = none started
          // through the actions, accepted for externally seeded state) is dropped.
          if (authEventAllowed()) set({ qrMatrix: event.payload.matrix });
        }),

        listen<Need2FaPayload>('steam-auth://need-2fa', (event) => {
          if (authEventAllowed()) set({ need2Fa: event.payload });
        }),

        listen<PolicyStatePayload>('policy://state-changed', (event) => {
          policyEventSeq += 1;
          policyEventSeqByMonitor.set(event.payload.monitorId, policyEventSeq);
          set((state) => ({
            policyStateByMonitor: {
              ...state.policyStateByMonitor,
              [event.payload.monitorId]: event.payload.state,
            },
          }));
        }),

        listen<{ kind: 'pause' | 'resume'; reason: string }>('system-power', (event) => {
          // System sleep/lock must not erase the user's explicit pause on resume.
          const { kind, reason } = event.payload;
          set((state) => ({ systemPowerReasons: kind === 'pause'
            ? [...new Set([...state.systemPowerReasons, reason])]
            : state.systemPowerReasons.filter((r) => r !== reason) }));
        }),
      ];

      const settled = await Promise.allSettled(subscriptions);
      const unlisteners = settled.flatMap((r) => (r.status === 'fulfilled' ? [r.value] : []));
      const rejected = settled.find((r): r is PromiseRejectedResult => r.status === 'rejected');
      if (rejected) {
        unlisteners.forEach((unlisten) => { try { unlisten(); } catch { /* keep cleaning up the rest */ } });
        throw rejected.reason;
      }
      try {
        await get().refreshAll(options);
        // Per-update guard: one queued display update throwing (a throwing
        // subscriber or hostile entry inside its landing) must neither skip
        // the remaining queued updates nor leave the queue unflushed (and
        // its init path in the catch below, unlistening everything).
        try {
          for (const update of pendingDisplayUpdates ?? []) {
            try { update(); } catch { /* this update only */ }
          }
        } finally {
          pendingDisplayUpdates = null;
        }
        // Flushed updates bump `refreshLiveSeq`, which may have invalidated a refresh
        // started during the initial load and still in flight: re-run it so post-load
        // live data still lands instead of both being suppressed.
        if (refreshLiveInFlightSeq !== 0 && refreshLiveSeq !== refreshLiveInFlightSeq) {
          void get().refreshLive().catch(() => {});
        }
        // Migrate a restored localStorage-only selection into the backend's
        // persisted selection (controls.rs seeds hotkey/tray targeting from
        // its setting at startup): emit the restored selection once so the
        // backend listener applies + persists it.
        const restoredMonitorId = restoredMonitorIdBeforeLoad;
        // Only the PRE-REPAIR restored id migrates into the backend, and only
        // when the landing kept it as the selection: if the load repaired an
        // unknown restored id (stale localStorage GDI name) to the
        // `monitors[0]` fallback, the init emit is suppressed entirely —
        // broadcasting the fallback as a restored selection would overwrite
        // the backend's own migrated selection.
        if (restoredMonitorId && get().selectedMonitorId === restoredMonitorId
          && get().monitors.some((m) => m.monitorId === restoredMonitorId)) {
          // Minted past the last applied token (never a blind `Date.now()`), through
          // the shared emit helper (no same-id early return).
          emitSelectedMonitorSelection(restoredMonitorId);
        }
      } catch (error) {
        unlisteners.forEach((unlisten) => { try { unlisten(); } catch { /* keep cleaning up the rest */ } });
        throw error;
      }

      return () => {
        for (const unlisten of unlisteners) {
          try { unlisten(); } catch { /* keep cleaning up the rest */ }
        }
      };
    },

    rotateNextPhoto: async (monitorId) => {
      await invoke<PhotoItem>('photo_rotate_next', { monitorId });
      await refreshPhotoStatusBestEffort();
    },

    triggerPhotoRefill: async () => {
      await invoke('photo_trigger_refill');
    },

    retryPhotoNow: async () => {
      await invoke('photo_retry_now');
      await refreshPhotoStatusBestEffort();
    },

    fetchPublicCatalog: async () => {
      const seq = ++catalogSeq;
      try {
        const publicCatalog = await invoke<PublicCatalogAlbum[]>('photo_fetch_public_catalog');
        // Shape guard: a non-array resolution — or ANY malformed ENTRY
        // (null/non-object/array/string entry, whole-payload fail rather
        // than a sanitize-drop that would keep success semantics for a
        // payload the backend never sent) — is a fetch FAILURE, never a
        // success: do not record it as the last successful catalog and do
        // not publish it over `publicCatalog` (the catch below restores the
        // last successful catalog for the newest fetch and rethrows, so a
        // caller waiting on ready/error sees the failure, not a bogus ready).
        let catalogShapeValid = false;
        try { catalogShapeValid = isValidCatalogList(publicCatalog); } catch { catalogShapeValid = false; }
        if (!catalogShapeValid) throw new Error('photo_fetch_public_catalog returned a malformed catalog');
        // Record the newest success: a newer fetch failing later falls back to
        // it, and an older success resolving after that failure still lands
        // (its seq is then the newest success). A stale success resolving after
        // a NEWER success must not overwrite it. The caller still gets the
        // value it fetched either way.
        if (seq > lastSuccessfulCatalogSeq) {
          lastSuccessfulCatalogSeq = seq;
          lastSuccessfulCatalog = publicCatalog;
        }
        if (seq === lastSuccessfulCatalogSeq) set({ publicCatalog });
        return publicCatalog;
      } catch (error) {
        // The newest fetch failed: restore the last successful catalog instead
        // of discarding it (an older fetch may still resolve after this and
        // supersede it as the newest success). The failure still propagates.
        if (seq === catalogSeq && lastSuccessfulCatalog) {
          set({ publicCatalog: lastSuccessfulCatalog });
        }
        throw error;
      }
    },

    addAlbum: async (urlOrSlug, displayName) => {
      // Stamp at action START (before the invoke): the backend commits the
      // add before its invoke resolves back here, so a migration recheck
      // during the flight must already see this slug as user-owned. The
      // post-invoke stamp below additionally covers the returned slug.
      const stampsBeforeStart = snapshotAlbumStamps(urlOrSlug);
      const startedSeq = noteAlbumMutation(urlOrSlug);
      // Landed-seq stamp at action start (see `captureAlbumLandingStamp`):
      // compared before the post-commit upsert lands.
      const landingStamp = captureAlbumLandingStamp(urlOrSlug, startedSeq);
      let album: SavedAlbum;
      try {
        album = await invoke<SavedAlbum>('photo_add_album', { urlOrSlug, displayName });
      } catch (error) {
        // Failed before commit: clear the START stamp so the migration does
        // not permanently skip a never-added legacy album (the commit stamp
        // below is only ever set on success).
        clearAlbumMutationStart(urlOrSlug, startedSeq, stampsBeforeStart);
        throw error;
      }
      // Guard the resolved album: the backend has ALREADY committed by the
      // time this resolves, so a malformed payload (null/non-object, a
      // missing/non-string `albumSlug`, or a throwing getter) must never
      // throw post-commit from the stamp/upsert reads below. Read the slug
      // ONCE into a local; when it is not a usable string, fall back to the
      // requested slug for the stamps and for `upsertSavedAlbum`, clear the
      // START stamp finally-style, and return the synthesized usable album.
      let resolvedSlug: string | null = null;
      try {
        if (album && typeof album === 'object' && !Array.isArray(album)) {
          const slugValue: unknown = (album as { albumSlug?: unknown }).albumSlug;
          if (typeof slugValue === 'string' && slugValue) resolvedSlug = slugValue;
        }
      } catch { resolvedSlug = null; }
      const usableAlbum: SavedAlbum = resolvedSlug !== null ? (() => {
        // Valid-slug ack snapshot-NORMALIZE (plain copy, guarded fields):
        // never store/return the backend object verbatim — its getters
        // could throw on a later read, or carry wrong-typed/non-finite
        // sibling fields (addedAt NaN/Infinity, isEnabled "yes", ...).
        // One spread reads each getter once into a plain base; every
        // field is then re-emitted only when correctly typed (addedAt
        // and imageCount additionally finite), else the request-derived
        // fallback for the resolved slug wins. A throwing spread
        // degrades to that plain fallback.
        const canonical = parseCanonicalAlbumSlug(resolvedSlug);
        const fallback: SavedAlbum = {
          albumSlug: resolvedSlug,
          displayName: displayName || (canonical ? canonical.replace(/-/g, ' ') : resolvedSlug),
          albumUrl: `https://iantruongphotography.com/album/${canonical ?? resolvedSlug}`,
          isEnabled: true,
          coverThumbnailUrl: null,
          imageCount: null,
          addedAt: Date.now(),
        };
        try {
          const base = { ...(album as unknown as Record<string, unknown>) };
          // Plain copy first (correctly-typed sparse rows stay byte-equal:
          // an `albumUrl: ''` string is kept, absent OPTIONAL fields
          // (cover/imageCount) stay absent), then each required field is
          // guarded: wrong-typed/absent displayName/isEnabled/albumUrl
          // repair from the fallback, and addedAt is kept only when a
          // finite number (NaN/Infinity/wrong-typed/absent → fresh
          // timestamp). Present-but-wrong-typed optional fields repair
          // to null; extras ride the plain copy untouched.
          const normalized: Record<string, unknown> = { ...base, albumSlug: resolvedSlug };
          normalized.displayName = typeof base.displayName === 'string' && base.displayName
            ? base.displayName : fallback.displayName;
          normalized.albumUrl = typeof base.albumUrl === 'string' ? base.albumUrl : fallback.albumUrl;
          normalized.isEnabled = typeof base.isEnabled === 'boolean' ? base.isEnabled : true;
          if ('coverThumbnailUrl' in base) {
            normalized.coverThumbnailUrl = typeof base.coverThumbnailUrl === 'string' || base.coverThumbnailUrl === null
              ? base.coverThumbnailUrl : null;
          }
          if ('imageCount' in base) {
            normalized.imageCount = (typeof base.imageCount === 'number' && Number.isFinite(base.imageCount)) || base.imageCount === null
              ? base.imageCount : null;
          }
          normalized.addedAt = typeof base.addedAt === 'number' && Number.isFinite(base.addedAt)
            ? base.addedAt : Date.now();
          return normalized as unknown as SavedAlbum;
        } catch { return fallback; }
      })() : (() => {
        const canonical = parseCanonicalAlbumSlug(urlOrSlug);
        const fallback: SavedAlbum = {
          albumSlug: urlOrSlug,
          displayName: displayName || (canonical ? canonical.replace(/-/g, ' ') : urlOrSlug),
          albumUrl: `https://iantruongphotography.com/album/${canonical ?? urlOrSlug}`,
          isEnabled: true,
          coverThumbnailUrl: null,
          imageCount: null,
          addedAt: Date.now(),
        };
        try {
          if (!album || typeof album !== 'object' || Array.isArray(album)) return fallback;
          const base = { ...(album as unknown as Record<string, unknown>) };
          return {
            ...fallback,
            ...(typeof base.displayName === 'string' && base.displayName ? { displayName: base.displayName } : {}),
            ...(typeof base.albumUrl === 'string' && base.albumUrl ? { albumUrl: base.albumUrl } : {}),
            ...(typeof base.isEnabled === 'boolean' ? { isEnabled: base.isEnabled } : {}),
            ...(typeof base.coverThumbnailUrl === 'string' || base.coverThumbnailUrl === null
              ? { coverThumbnailUrl: base.coverThumbnailUrl as string | null } : {}),
            ...((typeof base.imageCount === 'number' && Number.isFinite(base.imageCount)) || base.imageCount === null
              ? { imageCount: base.imageCount as number | null } : {}),
            ...(typeof base.addedAt === 'number' && Number.isFinite(base.addedAt) ? { addedAt: base.addedAt } : {}),
          };
        } catch { return fallback; }
      })();
      try {
        // Landed-seq stamp compare BEFORE stamping/landing (our own
        // post-invoke stamp must not self-supersede): a fresher landing
        // that touched THIS slug during the flight (or a newer same-slug
        // mutation) wins locally — skip the upsert instead of resurrecting
        // /overwriting it. The committed stamps below still record this
        // op's backend commit for the migration guards.
        const landingSuperseded = albumLandingSuperseded(urlOrSlug, landingStamp)
          || (resolvedSlug !== null && resolvedSlug !== urlOrSlug
            && albumSlugStampKeys(resolvedSlug).some((k) => (albumMutationSeqBySlug.get(k) ?? 0) > startedSeq));
        if (resolvedSlug !== null) {
          noteAlbumMutation(resolvedSlug);
          noteAlbumCommitted(urlOrSlug);
          if (resolvedSlug !== urlOrSlug) noteAlbumCommitted(resolvedSlug);
        } else {
          noteAlbumMutation(urlOrSlug);
          noteAlbumCommitted(urlOrSlug);
        }
        if (!landingSuperseded) setSavedAlbums(upsertSavedAlbum(get().savedAlbums, usableAlbum));
        // Refresh status like `toggleAlbum`: the backend refill emit cannot be
        // relied on here (it is refused+swallowed during the updater install
        // window), so the add's status change would otherwise never land
        // locally. Best-effort: the mutation already succeeded.
        await refreshPhotoStatusBestEffort();
        return usableAlbum;
      } finally {
        // Malformed post-commit payload: clear the START stamp (finally-
        // style, on both the return and any late throw) so the in-flight
        // start stamp can never strand the migration for this slug.
        if (resolvedSlug === null) clearAlbumMutationStart(urlOrSlug, startedSeq, stampsBeforeStart);
      }
    },

    toggleAlbum: async (albumSlug, enabled) => {
      // Stamp at action START (before the invoke): the backend commits the
      // toggle well before this invoke resolves (it awaits refill/status
      // work after committing), so a migration post-add recheck during the
      // flight must already see this slug as user-owned — otherwise the
      // migration toggles it back over the user's committed op.
      const stampsBeforeStart = snapshotAlbumStamps(albumSlug);
      const startedSeq = noteAlbumMutation(albumSlug, false, enabled === false);
      const landingStamp = captureAlbumLandingStamp(albumSlug, startedSeq);
      try {
        await invoke('photo_toggle_album', { albumSlug, enabled });
      } catch (error) {
        clearAlbumMutationStart(albumSlug, startedSeq, stampsBeforeStart);
        throw error;
      }
      // Landed-seq stamp compare BEFORE stamping/landing (see `addAlbum`):
      // a fresher same-slug landing/mutation during the flight wins — skip
      // the flip instead of reverting it.
      const landingSuperseded = albumLandingSuperseded(albumSlug, landingStamp);
      noteAlbumMutation(albumSlug, false, enabled === false);
      noteAlbumCommitted(albumSlug);
      // The backend canonicalizes the slug (URL/case/whitespace spellings all
      // resolve to the canonical row), so match local rows by canonical slug
      // too — an exact-only match would leave the canonical row's `isEnabled`
      // stale (and a legacy non-canonical row untouched) until the next load.
      const canonicalSlug = parseCanonicalAlbumSlug(albumSlug);
      if (!landingSuperseded) setSavedAlbums(
        get().savedAlbums.map((a) => (
          a.albumSlug === albumSlug
            || (canonicalSlug !== null && typeof a.albumSlug === 'string'
              && parseCanonicalAlbumSlug(a.albumSlug) === canonicalSlug)
            ? { ...a, isEnabled: enabled } : a
        ))
      );
      // Refresh status like the other photo mutations: the backend refill
      // emit cannot be relied on here (it is refused+swallowed during the
      // updater install window), so the toggle's status change would
      // otherwise never land locally.
      await refreshPhotoStatusBestEffort();
    },

    removeAlbum: async (albumSlug) => {
      // Stamp at action START (before the invoke): the backend commits the
      // removal before this invoke resolves, so a migration recheck during
      // the flight must already see this slug as user-owned — otherwise
      // the migration resurrects the album on the next launch.
      const stampsBeforeStart = snapshotAlbumStamps(albumSlug);
      const startedSeq = noteAlbumMutation(albumSlug, true);
      const landingStamp = captureAlbumLandingStamp(albumSlug, startedSeq);
      try {
        await invoke('photo_remove_album', { albumSlug });
      } catch (error) {
        clearAlbumMutationStart(albumSlug, startedSeq, stampsBeforeStart);
        throw error;
      }
      // Landed-seq stamp compare BEFORE stamping/landing (see `addAlbum`):
      // a fresher same-slug landing/mutation during the flight wins — skip
      // the filter instead of deleting under it.
      const landingSuperseded = albumLandingSuperseded(albumSlug, landingStamp);
      noteAlbumMutation(albumSlug, true);
      noteAlbumCommitted(albumSlug);
      // Canonical-slug match like `toggleAlbum`: the backend removes the
      // canonical row for any URL/case/whitespace spelling, so an exact-only
      // local filter would leave a ghost card behind.
      const canonicalSlug = parseCanonicalAlbumSlug(albumSlug);
      if (!landingSuperseded) setSavedAlbums(get().savedAlbums.filter((a) => !(
        a.albumSlug === albumSlug
        || (canonicalSlug !== null && typeof a.albumSlug === 'string'
          && parseCanonicalAlbumSlug(a.albumSlug) === canonicalSlug)
      )));
      // Refresh status like `toggleAlbum`: the backend refill emit cannot be
      // relied on here (it is refused+swallowed during the updater install
      // window), so the removal's status change would otherwise never land
      // locally. Best-effort: the mutation already succeeded.
      await refreshPhotoStatusBestEffort();
    },

    setPhotoFilter: async (mode, featuredOnly) => {
      await invoke('photo_set_filter', { mode, featuredOnly });
      await refreshPhotoStatusBestEffort();
    },

    setPhotoFavorite: async (photoId, favorite) => {
      await invoke('photo_set_favorite', { photoId, favorite });
      await refreshPhotoStatusBestEffort();
    },

    applyFavoritePhoto: async (monitorId, photoId) => {
      await invoke('photo_apply_favorite', { monitorId, photoId });
      await refreshPhotoStatusBestEffort();
    },

    blacklistAndSkipPhoto: async (photoId) => {
      await invoke('photo_blacklist_and_skip', { photoId });
      await refreshPhotoStatusBestEffort();
    },

    setCacheLimit: async (maxBytes) => {
      const seq = ++cacheLimitSeq;
      // Serialized like `settings_update`: this call's invoke (and its
      // mirror/converge + status refresh) waits for the previous call to
      // settle, so concurrent calls commit backend-side in call order and an
      // earlier mirror can never land after a later one. The chain tail never
      // rejects, so a failed predecessor does not block this call.
      const run = cacheLimitChain.then(async () => {
        // Settings epochs at invoke start: a settings write that lands (or
        // even starts) while this invoke is in flight may commit its cache
        // field backend-side AFTER this call's commit (the eviction step is
        // what makes the invoke slow), so the mirror below must not blindly
        // patch `maxPhotoCacheBytes` over it.
        const settingsSeqAtInvokeStart = settingsSeq;
        const settingsLandedAtInvokeStart = settingsLandedSeq;
        // Event-arrival seq at this commit's start: the deferred-event
        // merge gate compares the mirror's commit against a payload's
        // arrival in exactly this domain.
        try {
          await invoke('photo_set_cache_limit', { maxBytes });
        } catch (error) {
          // The backend commits the DB row + in-memory limit BEFORE the eviction
          // step that can fail (and before its status emit), so an invoke error
          // does not mean the limit stayed unchanged: converge local status and
          // settings best-effort (the re-read also covers pre-commit errors,
          // which simply re-land the unchanged backend value), then surface the
          // ORIGINAL failure — never swallow it into a false success.
          await refreshPhotoStatusBestEffort();
          await convergeSettingsAfterCacheLimitError();
          throw error;
        }
        // Mirror into the local settings copy on success: this command emits
        // no `settings://changed`, so without the mirror the local
        // `maxPhotoCacheBytes` (and the confirmed rollback target) stay stale
        // and a later settings rollback would republish the old limit over
        // the backend's new one. Landed through the landed/cache epochs
        // (backend-clamped value) so a concurrent write's re-read predating
        // this change cannot publish or note its stale limit over the mirror
        // either. Seq-ordered: only the latest-started call applies its
        // mirror — a superseded call's mirror is skipped because the newer
        // call (serialized behind this one) lands the final value, or its
        // error-path converge re-reads the backend value this call committed.
        if (seq === cacheLimitSeq) {
          if (settingsInFlight === 0
            && settingsSeq === settingsSeqAtInvokeStart
            && settingsLandedSeq === settingsLandedAtInvokeStart) {
            landPhotoCacheLimitMirror(maxBytes);
          } else {
            // A settings write landed/started during the eviction flight,
            // OR one started BEFORE this invoke is still in flight at
            // mirror time (its seqs are already in the snapshot above, so
            // the seq check alone cannot see it — its verification re-read
            // / rollback may still publish or confirm a pre-commit limit
            // over a mirror landing now): its cache field may be the
            // backend-final one, so skip the stale mirror and converge via
            // a fresh `settings_get` instead (deferred/requeued by the
            // converge path while that write is still in flight, landing
            // the backend-final value after it settles rather than
            // overwriting it with this call's value).
            await convergeSettingsAfterCacheLimitError();
          }
        }
        await refreshPhotoStatusBestEffort();
      });
      cacheLimitChain = run.then(() => undefined, () => undefined);
      await run;
    },

    clearPhotoCache: async () => {
      await invoke('photo_clear_cache');
      await refreshPhotoStatusBestEffort();
    },

    resetPhotoHistory: async (albumSlug) => {
      await invoke('photo_reset_history', { albumSlug });
      await refreshPhotoStatusBestEffort();
    },

    inspectWorkshopUrl: async (urlOrId) => {
      const request = ++previewRequest;
      const preview = await invoke<WorkshopPreview>('steam_inspect_url', { urlOrId });
      if (request === previewRequest) set({ inspectedWorkshop: preview });
      return preview;
    },

    closeWorkshopPreview: () => { previewRequest++; set({ inspectedWorkshop: null }); },

    cancelWorkshopDownload: async (workshopId) => {
      return (await invoke<boolean>('steam_cancel_download', { urlOrId: workshopId })) !== false;
    },

    downloadWorkshopItem: async (urlOrId, source) => {
      // Finished downloads are hidden by the list, so drop them here to keep the map small.
      // Failures stay until the user retries or dismisses them.
      set((state) => {
        const live = pruneDownloads(state.downloadsById);
        return Object.keys(live).length === Object.keys(state.downloadsById).length ? state : { downloadsById: live };
      });
      const retried = get().downloadsById[urlOrId]?.previewUrl;
      if (retried) downloadPreviews.set(urlOrId, retried);
      const inspected = get().inspectedWorkshop;
      // Exact `id` query-param match only: `?id=1234` must not prefix-match a
      // preview of `123` (a substring `includes('id=123')` aliased the preview
      // and chosen source onto the wrong download).
      const exactIdParamMatches = typeof urlOrId === 'string' && !!inspected
        && (() => {
          const match = urlOrId.match(/[?&#]id=([^&#]*)/);
          return match !== null && match[1] === inspected.workshopId;
        })();
      const isInspected = !!inspected && (urlOrId === inspected.workshopId || exactIdParamMatches);
      if (isInspected && inspected?.previewUrl) {
        downloadPreviews.set(inspected.workshopId, inspected.previewUrl);
      }
      const idParam = typeof urlOrId === 'string' ? urlOrId.match(/[?&#]id=([^&#]*)/)?.[1] : undefined;
      const chosen = source ?? downloadSources.get(urlOrId)
        ?? (idParam ? downloadSources.get(idParam) : undefined);
      if (chosen) {
        downloadSources.set(urlOrId, chosen);
        if (idParam) downloadSources.set(idParam, chosen);
        if (isInspected && inspected) downloadSources.set(inspected.workshopId, chosen);
      }
      await invoke<string>('steam_download_workshop_item', chosen ? { urlOrId, source: chosen } : { urlOrId });
    },

    syncLocalSteamFolders: async () => {
      const startWallpapersLandedSeq = liveWallpapersLandedSeq;
      // Guarded capture: hostile current entries (throwing `wallpaperId`
      // getter, null/primitive, non-string id) are SKIPPED instead of
      // aborting the scan before its invoke ever runs.
      const presentAtStart = new Set<string>();
      try {
        const currentWallpapers: unknown = get().wallpapers;
        if (Array.isArray(currentWallpapers)) {
          for (const w of currentWallpapers) {
            const wid: unknown = safeWallpaperId(w);
            if (typeof wid === 'string') presentAtStart.add(wid);
          }
        }
      } catch { /* keep the ids captured so far */ }
      const deleteGenerationsAtCapture = deleteGenerationsAtStart();
      const deleteInFlightAtStart = deleteInFlightIdsAtStart();
      // Pending-write snapshot at scan start: the authoritative merge below
      // (non-stale path) preserves only writes pending at fetch start or
      // started during the flight, exactly like every other list landing.
      const pendingWrites = capturePendingWrites(get().wallpapers);
      const listed = await invoke<WallpaperItem[]>('steam_sync_local_folders');
      // Validate BEFORE the landed-epoch bump (same rule as the download
      // landing): a malformed scan (non-array, null/primitive entry,
      // missing/non-string id, non-string present title, throwing getter)
      // bumps nothing and publishes nothing; the throw surfaces through
      // the caller's error toast instead of a false "refreshed" success.
      if (!isValidWallpaperList(listed)) throw new Error('steam_sync_local_folders returned a malformed wallpaper list');
      // Wallpaper data that landed during the scan (a delete scrub, a favorite
      // mark, a load) is fresher than this scan's snapshot: skip resurrections
      // of items deleted during the flight (tombstone / present-at-start-gone),
      // like the download stale branch. A non-stale scan is authoritative, so
      // its items spend any earlier delete tombstones.
      const stale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
      liveWallpapersLandedSeq += 1;
      if (!stale) {
        spendDeletedWallpaperTombstones(
          listed.map((item) => safeWallpaperId(item)).filter((id): id is string => typeof id === 'string'),
          deleteInFlightAtStart,
        );
      }
      set((state) => {
        const candidates = stale
          ? listed.filter((item) => {
              const itemId: unknown = safeWallpaperId(item);
              if (typeof itemId !== 'string') return false;
              return !(wasDeletedDuringFlight(itemId, deleteGenerationsAtCapture, deleteInFlightAtStart)
                || (presentAtStart.has(itemId)
                  && !(Array.isArray(state.wallpapers) && state.wallpapers.some((w) => wallpaperEntryMatchesId(w, itemId)))));
            })
          : listed;
        // Candidates this landing actually merges spend their tombstones (stale
        // candidates passed the during-flight delete guard above).
        spendDeletedWallpaperTombstones(
          candidates.map((item) => safeWallpaperId(item)).filter((id): id is string => typeof id === 'string'),
          deleteInFlightAtStart,
        );
        if (stale) {
          // A fresher landing during the scan owns the existing items: only
          // genuinely new candidates are added (never resurrect/revert).
          return { wallpapers: mergeNewWallpapers(state.wallpapers, candidates) };
        }
        // Non-stale scan is authoritative for EXISTING ids too: the backend
        // fields (title/preview/type/bytes/projectJson/…) win over the local
        // mirror, so a Steam-side update followed by Refresh does not leave
        // stale metadata on screen for the whole session. Only fields with a
        // still-pending debounced write keep their optimistic local value
        // (`mergeListedWallpapers`); local-only items the scan does not list
        // are preserved, like the download-completion landing.
        const mergedListed = mergeListedWallpapers(state.wallpapers, candidates, pendingWrites);
        const candidateIds = new Set<string>();
        for (const item of candidates) {
          const cid: unknown = safeWallpaperId(item);
          if (typeof cid === 'string') candidateIds.add(cid);
        }
        const localOnly = (Array.isArray(state.wallpapers) ? state.wallpapers : [])
          .filter((w) => !candidateIds.has(safeWallpaperId(w) as string));
        return { wallpapers: mergeNewWallpapers(mergedListed, localOnly) };
      });
    },

    // --- GGNetwork availability & local import (self-contained) ---
    loadGuestAvailability: async (workshopIds) => {
      const known = get().guestAvailability;
      const wanted = [...new Set(workshopIds)].filter((id) => known[id] !== 'available' && known[id] !== 'unavailable').slice(0, 30);
      if (wanted.length === 0) return;
      try {
        const result = await invoke<Record<string, GuestAvailability>>('steam_guest_availability', { workshopIds: wanted });
        set((state) => ({ guestAvailability: { ...state.guestAvailability, ...result } }));
      } catch {
        // The badge is a hint only; a failed check leaves the item unmarked.
      }
    },

    importLocalWallpaper: async (path) => {
      // Capture tombstone state at flight START (like every list landing):
      // an import invoke that started before a delete of the same id must
      // not resurrect (or spend the tombstone of) the deleted row when its
      // pre-delete snapshot lands after the delete settled.
      const deleteGenerationsAtCapture = deleteGenerationsAtStart();
      const deleteInFlightAtStart = deleteInFlightIdsAtStart();
      // Pending-write snapshot at flight START (like every other landing):
      // re-importing a wallpaper that is already present must not clobber a
      // debounced property/adjustment edit that is locally pending — the
      // bare upsert would revert it locally while its backend write lands,
      // snapping back until the next refresh. The merge below preserves the
      // pending fields over the imported snapshot, exactly like the other
      // landings (capture at start + union with writes started during the
      // flight inside `mergeListedWallpapers`).
      const pendingWrites = capturePendingWrites(get().wallpapers);
      // Favorite-mutation epochs at flight start (call-time seq + settled
      // seq): a favorite toggle for the re-imported id that lands or settles
      // during the flight is fresher than the import snapshot's `isFavorite`,
      // checked against these at landing below.
      const favoriteSeqAtFlightStart = new Map(favoriteSeqByWallpaper);
      const favoriteSettledSeqAtFlightStart = new Map(favoriteSettledSeqByWallpaper);
      const rawItem = await invoke<WallpaperItem>('library_import_local', { path });
      // Shape guard (post-commit): the backend has ALREADY imported the row
      // when this resolves, so a malformed payload (null/non-object, a
      // missing/non-string `wallpaperId`, wrong-typed core fields, or a
      // throwing getter) must never throw here — that would report a
      // landed import as failed and skip the upsert/selection. Snapshot
      // the readable fields ONCE (the spread is the single guarded read;
      // a throwing getter degrades the whole snapshot to null), resolve
      // the id from the returned id fields, and synthesize a usable item
      // from the request path for anything missing/invalid. The
      // tombstone-suppressed path below still throws CancelledError.
      let itemBase: Record<string, unknown> | null = null;
      try {
        if (rawItem && typeof rawItem === 'object' && !Array.isArray(rawItem)) {
          itemBase = { ...(rawItem as unknown as Record<string, unknown>) };
        }
      } catch { itemBase = null; }
      const pathSegments = (() => {
        try { return String(path ?? '').split(/[\\/]+/).filter(Boolean); } catch { return [] as string[]; }
      })();
      const lastSegment = pathSegments[pathSegments.length - 1] ?? 'wallpaper';
      const stemFromPath = lastSegment.replace(/\.[^.]*$/, '') || lastSegment;
      const slugFromPath = stemFromPath.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 40) || 'item';
      const resolvedItemId = ((): string | null => {
        if (!itemBase) return null;
        for (const field of ['wallpaperId', 'id', 'wallpaper_id'] as const) {
          try {
            const value: unknown = itemBase[field];
            if (typeof value === 'string' && value) return value;
          } catch { /* try the next id field */ }
        }
        return null;
      })();
      const usableTitle = typeof itemBase?.title === 'string' && itemBase.title ? itemBase.title : (stemFromPath || 'Untitled');
      const usableType: WallpaperItem['type'] = (
        itemBase?.type === 'scene' || itemBase?.type === 'web' || itemBase?.type === 'video'
        || itemBase?.type === 'application' || itemBase?.type === 'photo'
          ? itemBase.type
          : (/\.(mp4|mov|webm|mkv|avi|m4v)$/i.test(lastSegment) ? 'video' : 'scene')
      );
      // Usable-id fast path: land the snapshotted returned item as-is
      // (mirroring addAlbum's resolved-slug path) — later reads use this
      // plain snapshot, never the returned object's getters again. Fields
      // PRESENT but wrong-typed are normalized to the synthesized values
      // (a numeric title would throw in the sorted upsert); fields absent
      // stay absent, preserving sparse returned items exactly.
      let fastPathItem: WallpaperItem | null = null;
      if (resolvedItemId !== null && itemBase) {
        const snap: Record<string, unknown> = { ...itemBase, wallpaperId: resolvedItemId };
        if (Object.hasOwn(snap, 'title') && !(typeof snap.title === 'string' && snap.title)) snap.title = usableTitle;
        if (Object.hasOwn(snap, 'type') && snap.type !== 'scene' && snap.type !== 'web' && snap.type !== 'video' && snap.type !== 'application' && snap.type !== 'photo') snap.type = usableType;
        if (Object.hasOwn(snap, 'previewPath') && typeof snap.previewPath !== 'string') snap.previewPath = '';
        if (Object.hasOwn(snap, 'installDir') && !(typeof snap.installDir === 'string' && snap.installDir)) snap.installDir = String(path ?? '');
        if (Object.hasOwn(snap, 'bytes') && !(typeof snap.bytes === 'number' && Number.isFinite(snap.bytes) && snap.bytes >= 0)) snap.bytes = 0;
        if (Object.hasOwn(snap, 'audioReactive') && typeof snap.audioReactive !== 'boolean') snap.audioReactive = false;
        if (Object.hasOwn(snap, 'windowsOnly') && typeof snap.windowsOnly !== 'boolean') snap.windowsOnly = false;
        if (Object.hasOwn(snap, 'projectJson') && !(snap.projectJson && typeof snap.projectJson === 'object' && !Array.isArray(snap.projectJson))) {
          snap.projectJson = { title: usableTitle, type: usableType, file: usableType === 'video' ? `${slugFromPath}.mp4` : 'scene.json', general: { properties: {} } };
        }
        if (Object.hasOwn(snap, 'userProperties') && !(snap.userProperties && typeof snap.userProperties === 'object' && !Array.isArray(snap.userProperties))) snap.userProperties = {};
        if (Object.hasOwn(snap, 'adjustments') && !(snap.adjustments && typeof snap.adjustments === 'object' && !Array.isArray(snap.adjustments))) {
          snap.adjustments = { volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
        }
        if (Object.hasOwn(snap, 'isFavorite') && typeof snap.isFavorite !== 'boolean') delete snap.isFavorite;
        if (Object.hasOwn(snap, 'workshopId') && !(typeof snap.workshopId === 'string' && snap.workshopId)) delete snap.workshopId;
        fastPathItem = snap as unknown as WallpaperItem;
      }
      const item: WallpaperItem = fastPathItem ?? {
        wallpaperId: `local:${slugFromPath}`,
        ...(typeof itemBase?.workshopId === 'string' && itemBase.workshopId ? { workshopId: itemBase.workshopId } : {}),
        title: usableTitle,
        type: usableType,
        previewPath: typeof itemBase?.previewPath === 'string' ? itemBase.previewPath : '',
        installDir: typeof itemBase?.installDir === 'string' && itemBase.installDir ? itemBase.installDir : String(path ?? ''),
        bytes: typeof itemBase?.bytes === 'number' && Number.isFinite(itemBase.bytes) && itemBase.bytes >= 0 ? itemBase.bytes : 0,
        audioReactive: typeof itemBase?.audioReactive === 'boolean' ? itemBase.audioReactive : false,
        windowsOnly: typeof itemBase?.windowsOnly === 'boolean' ? itemBase.windowsOnly : false,
        projectJson: itemBase?.projectJson && typeof itemBase.projectJson === 'object' && !Array.isArray(itemBase.projectJson)
          ? itemBase.projectJson as WallpaperItem['projectJson']
          : { title: usableTitle, type: usableType, file: usableType === 'video' ? `${slugFromPath}.mp4` : 'scene.json', general: { properties: {} } },
        userProperties: itemBase?.userProperties && typeof itemBase.userProperties === 'object' && !Array.isArray(itemBase.userProperties)
          ? itemBase.userProperties as WallpaperItem['userProperties']
          : {},
        adjustments: itemBase?.adjustments && typeof itemBase.adjustments === 'object' && !Array.isArray(itemBase.adjustments)
          ? itemBase.adjustments as WallpaperItem['adjustments']
          : { volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 },
        ...(typeof itemBase?.isFavorite === 'boolean' ? { isFavorite: itemBase.isFavorite } : {}),
      };
      if (wasDeletedDuringFlight(item.wallpaperId, deleteGenerationsAtCapture, deleteInFlightAtStart)) {
        // Tombstone-suppressed is NOT a success: the row was deleted while
        // this import flew, so reporting the import as landed would be
        // false (same discipline as savePreset).
        throw new CancelledError();
      }
      // A successful import authoritatively re-adds the id: spend its tombstone.
      spendDeletedWallpaperTombstones([item.wallpaperId], deleteInFlightAtStart);
      liveWallpapersLandedSeq += 1;
      set((state) => {
        const mergedItem = mergeListedWallpapers(state.wallpapers, [item], pendingWrites)[0] ?? item;
        const localItem = state.wallpapers.find((w) => w.wallpaperId === item.wallpaperId);
        // `mergeListedWallpapers` preserves only pending property/adjustment
        // fields: a favorite toggle that landed/settled during the import
        // flight's local `isFavorite` is fresher than the snapshot's stale
        // one (the backend read predates that toggle's commit), so preserve
        // the locally-settled value over the snapshot.
        const preservedItem = localItem
          && ((favoriteSeqByWallpaper.get(item.wallpaperId) ?? 0)
              > (favoriteSeqAtFlightStart.get(item.wallpaperId) ?? 0)
            || (favoriteSettledSeqByWallpaper.get(item.wallpaperId) ?? 0)
              > (favoriteSettledSeqAtFlightStart.get(item.wallpaperId) ?? 0))
          ? { ...mergedItem, isFavorite: localItem.isFavorite }
          : mergedItem;
        return {
          wallpapers: upsertWallpaper(state.wallpapers, preservedItem),
          selectedWallpaperId: item.wallpaperId,
          selectedPhotoSource: false,
          selectedPlaylistId: null,
        };
      });
      return item;
    },

    deleteWallpaper: async (wallpaperId) => {
      deletedWallpaperTombstones.add(wallpaperId);
      // Bump the delete generation even when the tombstone set already held
      // this id (a re-delete): fetch-start generation captures must see this
      // delete as landing during their flights.
      wallpaperDeleteGenerationById.set(wallpaperId, (wallpaperDeleteGenerationById.get(wallpaperId) ?? 0) + 1);
      // Track this delete invoke as unsettled until it settles (either path):
      // snapshot landings must not spend tombstones for ids whose delete invoke
      // is still in flight (see `spendDeletedWallpaperTombstones`).
      wallpaperDeleteInvokeInFlight.set(wallpaperId, (wallpaperDeleteInvokeInFlight.get(wallpaperId) ?? 0) + 1);
      let deleteInvokeSettled = false;
      const markDeleteInvokeSettled = (): void => {
        if (deleteInvokeSettled) return;
        deleteInvokeSettled = true;
        const remaining = (wallpaperDeleteInvokeInFlight.get(wallpaperId) ?? 1) - 1;
        if (remaining <= 0) wallpaperDeleteInvokeInFlight.delete(wallpaperId);
        else wallpaperDeleteInvokeInFlight.set(wallpaperId, remaining);
      };
      try {
        await invoke('library_delete_wallpaper', { wallpaperId });
        markDeleteInvokeSettled();
        // The row is gone: a changed re-add deferred during the flight is
        // discarded (the scrub below removes the wallpaper regardless).
        pendingWallpaperChangedReAdds.delete(wallpaperId);
      } catch (error) {
        // FAILED deletes stay marked in-flight until the re-list/scrub
        // recovery below has LANDED (finally): snapshot landings during the
        // recovery flight must not spend this tombstone or resurrect from a
        // snapshot read before the recovery decision.
        let recoveryRowGone = false;
        let recoveryProvedRowIntact = false;
        let recoveryFlushDeferredReAdd = false;
        try {
        // The library entry can be gone even when its files could not be deleted (locked on
        // Windows), and the backend has already scrubbed playlists/monitors by then —
        // but only for post-row failures (see the `rowGone` check below): reload the
        // list so no card is left that cannot be removed again, preserve unrelated
        // items whose own writes are still pending, and mirror the same
        // playlist/monitor scrub locally so no stale references survive either.
        const pendingWrites = capturePendingWrites(get().wallpapers);
        const startWallpapersLandedSeq = liveWallpapersLandedSeq;
        // Guarded present-at-start capture: each `wallpaperId` is read once
        // under its own guard and hostile entries (throwing getter,
        // null/non-object, non-string id) are skipped instead of escaping
        // the delete recovery as a `.map` TypeError over the original error.
        const presentAtStart = new Set<string>();
        try {
          const atStart: unknown = get().wallpapers;
          if (Array.isArray(atStart)) {
            for (const w of atStart) {
              try {
                const id: unknown = (w as { wallpaperId?: unknown } | null | undefined)?.wallpaperId;
                if (typeof id === 'string') presentAtStart.add(id);
              } catch { /* skip hostile entry */ }
            }
          }
        } catch { /* hostile list read: present set stays partial */ }
        const deleteGenerationsAtCapture = deleteGenerationsAtStart();
        const deleteInFlightAtStart = deleteInFlightIdsAtStart();
        const listedResolved = await invoke<WallpaperItem[]>('library_list_wallpapers').catch(() => null);
        // Guard the resolved value like the migration reload (mirror): a
        // non-array resolution (or a hostile value `Array.isArray` itself
        // rejects on) reads exactly like the null re-list-failure path
        // below — the original delete error and its scrub logic survive
        // instead of a `.some` TypeError escaping the recovery.
        let listed: WallpaperItem[] | null = null;
        // Entry validation: a re-list ARRAY carrying malformed entries
        // (null/primitive/array entries, a missing/non-string id, a
        // throwing getter) proves NOTHING about the target row — the
        // target could be the unreadable entry. Treat it as an unknown
        // re-list result (exactly like a failed re-list below): the row
        // is neither confirmed gone (no spurious scrub — only the
        // post-row error wording can confirm that) nor confirmed intact,
        // the ORIGINAL delete error is preserved (no `.some` TypeError
        // over a null entry may replace it), and a deferred
        // `wallpaper://changed` re-add flushes in the finally below.
        let recoveryListedMalformed = false;
        // Captured ids from the validated snapshot: the row-gone `.some`
        // check below consumes THESE instead of re-reading `wallpaperId`
        // getters on the raw resolution (a per-read-varying/throwing id
        // getter must not flip or abort the recovery verdict).
        let listedCapturedIds: string[] = [];
        try {
          if (Array.isArray(listedResolved)) {
            const listedSnapshot = snapshotValidWallpaperList(listedResolved);
            if (listedSnapshot) {
              listed = listedSnapshot.items;
              listedCapturedIds = listedSnapshot.ids;
            } else recoveryListedMalformed = true;
          }
        } catch { listed = null; listedCapturedIds = []; }
        // Backend `library_delete_wallpaper` ordering: pre-row aborts (row not in
        // the library, tombstone/owner-token writes, the row delete itself failing
        // with tombstone rollback) leave EVERYTHING intact — no playlist/monitor
        // scrub has happened. Only post-row failures come after the row delete
        // and its scrub — ALL of their wordings count: the file-removal
        // "Removed from library but deleting files …" leg, the post-row
        // "Deleted … but could not record/claim/rebind its pending-delete
        // ownership …" legs (final-path rebind/claim after the row went), and
        // a `JoinError` from the post-row removal task (`task N panicked…` /
        // `task N was cancelled`). So scrub locally only when the row's
        // deletion is confirmed: the re-list no longer contains it, or, when
        // the re-list itself failed, one of those post-row wordings.
        const errorTextForRowGone = safeErrorText(error);
        const errorIsJoinError = ((): boolean => {
          try {
            if (errorTextForRowGone.includes('JoinError')) return true;
            if (/^task \d+ (?:was cancelled|panicked)\b/.test(errorTextForRowGone)) return true;
            const name: unknown = (error as { name?: unknown } | null)?.name;
            return name === 'JoinError';
          } catch { return false; }
        })();
        const rowGone = listed !== null
          ? !listedCapturedIds.includes(wallpaperId)
          : errorTextForRowGone.startsWith('Removed from library')
            || /^Deleted .* could not (?:record|claim|rebind) its pending-delete ownership\b/.test(errorTextForRowGone)
            || errorIsJoinError;
        recoveryRowGone = rowGone;
        if (!rowGone) {
          // Row still there: leave local state intact. Drop this attempt's
          // tombstone when the row's intactness is PROVEN — the re-list
          // confirmed its presence, or the re-list failed but the error itself
          // proves a pre-row abort from THIS call (recording the pending
          // deletion failed before anything was touched) — so later landings
          // are not blocked by a delete that never happened. NOTE: an
          // "is not in the library" error proves the row's ABSENCE (it was
          // already gone at the preamble), not its intactness — the
          // tombstone stays. A generic/uncertain error with a failed re-list
          // proves neither: keep the tombstone.
          const provesPreRow = safeErrorText(error).startsWith('Could not record the pending deletion');
          recoveryProvedRowIntact = listed !== null || provesPreRow;
          // Malformed-entries re-list (unknown row presence): flush a
          // deferred changed re-add in the finally (the backend showed
          // the item during the flight; the flush spends the tombstone
          // for that id itself). Without a deferral this changes nothing
          // — the tombstone/intactness proof above stays unchanged.
          recoveryFlushDeferredReAdd = recoveryListedMalformed;
          // Drop the tombstone only when no OTHER delete invoke for this id
          // is still in flight (this attempt is still counted until the
          // finally below settles it): a concurrent re-delete's tombstone
          // must survive this attempt's recovery — dropping it here would
          // unblock resurrection of the row the re-delete is removing.
          if (recoveryProvedRowIntact
            && (wallpaperDeleteInvokeInFlight.get(wallpaperId) ?? 0) <= 1) {
            deletedWallpaperTombstones.delete(wallpaperId);
          }
          // Promote/evict queued trust prompts here too, like the
          // row-gone and success paths below: on the uncertain-failure
          // throw the tombstone stays, so a slot occupant for this
          // wallpaper is tombstone-stale and must be evicted (and the
          // queue promoted) instead of stranding behind this throw.
          promoteQueuedUntrustedApplication();
          throw error;
        }
        // Wallpaper/monitor data that landed while this re-list was in flight is
        // fresher than the snapshot: the wholesale merge must not land over it
        // (it would drop items added during the flight and resurrect deleted
        // ones). Stale branch is upsert-only over the scrubbed local list.
        const stale = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
        liveWallpapersLandedSeq += 1;
        // The scrub below rewrites monitors/playlists locally, so it is a
        // monitors landing for any snapshot still in flight. Bumping
        // `refreshLiveSeq` too invalidates a pre-delete `refreshLive` whose
        // snapshot would otherwise resurrect the scrubbed monitors.
        refreshLiveSeq += 1;
        liveMonitorsLandedSeq += 1;
        bumpMonitorsLanded(currentMonitorIds());
        playlistsSeq += 1;
        presetsSeq += 1;
        set((state) => {
          if (!listed) return scrubDeletedWallpaper(state, wallpaperId);
          if (!stale) {
            // Non-target ids this authoritative re-list carries spend their tombstones.
            spendDeletedWallpaperTombstones(
              listed
                .map((item) => safeWallpaperId(item))
                .filter((id): id is string => typeof id === 'string' && id !== wallpaperId),
              deleteInFlightAtStart,
            );
            return scrubDeletedWallpaper(
              state,
              wallpaperId,
              mergeListedWallpapers(state.wallpapers, listed, pendingWrites),
            );
          }
          // Guarded id reads throughout (mirroring the sync-scan stale
          // branch): a hostile live entry (throwing `wallpaperId` getter,
          // null/primitive) inside the recovery `set` must neither abort
          // this filter — masking the original delete error with a
          // TypeError — nor be mistaken for the target row. Each id is
          // read ONCE per entry into a captured local.
          const liveWallpapers: WallpaperItem[] = Array.isArray(state.wallpapers) ? state.wallpapers : [];
          const base = liveWallpapers.filter((w) => !wallpaperEntryMatchesId(w, wallpaperId));
          const candidates = listed.filter((item) => {
            const itemId: unknown = safeWallpaperId(item);
            if (typeof itemId !== 'string') return false;
            return itemId !== wallpaperId
              && !(wasDeletedDuringFlight(itemId, deleteGenerationsAtCapture, deleteInFlightAtStart)
                || (presentAtStart.has(itemId)
                  && !liveWallpapers.some((w) => wallpaperEntryMatchesId(w, itemId))));
          });
          spendDeletedWallpaperTombstones(
            candidates.map((item) => safeWallpaperId(item)).filter((id): id is string => typeof id === 'string'),
            deleteInFlightAtStart,
          );
          return scrubDeletedWallpaper(state, wallpaperId, mergeNewWallpapers(base, candidates));
        });
        purgeQueuedUntrustedApplications(wallpaperId);
        promoteQueuedUntrustedApplication();
        throw error;
        } finally {
          // Recovery has landed (or thrown): settle the in-flight marker now.
          // Row gone → the deferred changed re-add is discarded; row intact →
          // flush it (spend + upsert) now that the marker no longer blocks.
          markDeleteInvokeSettled();
          if (recoveryRowGone) pendingWallpaperChangedReAdds.delete(wallpaperId);
          // Flush on proven row intactness — or on the malformed-entries
          // unknown outcome above (the re-list carried entries nothing
          // could be read from; the deferral is the backend's own
          // during-flight evidence for this id): with any OTHER uncertain
          // outcome (re-list failed, generic error wording) the row may
          // already be gone backend-side, and flushing the deferred
          // re-add would resurrect it. The deferral stays recorded; a
          // fresh post-delete list that legitimately carries the row
          // re-adds it (and spends the deferral) instead.
          else if (recoveryProvedRowIntact || recoveryFlushDeferredReAdd) flushPendingWallpaperChangedReAdd(wallpaperId);
        }
      }
      // The backend scrubs the wallpaper out of every playlist (deleting playlists it
      // empties and falling their displays back to Photos); mirror that locally so no
      // stale references survive until the next full refresh.
      liveWallpapersLandedSeq += 1;
      // The scrub rewrites monitors locally (fallback displays), so a list
      // snapshot still in flight must see this as a monitors landing. Bumping
      // `refreshLiveSeq` too invalidates a pre-delete `refreshLive` whose
      // snapshot would otherwise resurrect the scrubbed monitors (no
      // `wallpaper://changed` cover is guaranteed for the scrub itself).
      refreshLiveSeq += 1;
      liveMonitorsLandedSeq += 1;
      bumpMonitorsLanded(currentMonitorIds());
      playlistsSeq += 1;
      presetsSeq += 1;
      set((state) => scrubDeletedWallpaper(state, wallpaperId));
      purgeQueuedUntrustedApplications(wallpaperId);
      promoteQueuedUntrustedApplication();
    },

    setWallpaperFavorite: async (wallpaperId, favorite) => {
      const mark = (value: boolean | undefined) => {
        // Landed-data epoch: a loadAll snapshot read before this mark landed must not
        // overwrite the favorite with its older value.
        liveWallpapersLandedSeq += 1;
        set((state) => ({
          wallpapers: state.wallpapers.map((w) => (w.wallpaperId === wallpaperId ? { ...w, isFavorite: value } : w)),
        }));
      };
      const seq = (favoriteSeqByWallpaper.get(wallpaperId) ?? 0) + 1;
      favoriteSeqByWallpaper.set(wallpaperId, seq);
      const isLatestToggle = () => favoriteSeqByWallpaper.get(wallpaperId) === seq;
      // Serialize backend writes per wallpaper: this toggle's invoke waits for the
      // previous toggle's invoke to settle, so the backend sees them in call order
      // even when an older invoke is slow. The optimistic mark still applies at once.
      const chainTail = favoriteChainByWallpaper.get(wallpaperId);
      if (!chainTail) {
        // Chain drained: the current local value is the last backend-confirmed one.
        confirmedFavoriteByWallpaper.set(
          wallpaperId,
          get().wallpapers.find((w) => w.wallpaperId === wallpaperId)?.isFavorite,
        );
      }
      mark(favorite);
      const runToggle = async (): Promise<void> => {
        try {
          await invoke('library_set_favorite', { wallpaperId, favorite });
          noteFavoriteSettled(wallpaperId);
          confirmedFavoriteByWallpaper.set(wallpaperId, favorite);
          // Restore the committed value on backend success: a loadAll that started
          // after the optimistic mark (capturing its epoch) but read the list before
          // this commit landed may have overwritten the optimistic value with its
          // pre-commit snapshot while the invoke was in flight. Pending-aware: only
          // re-apply the value when still the latest toggle for this wallpaper (the
          // epoch bump itself always lands, so snapshots are still seen as stale).
          if (isLatestToggle()) {
            mark(favorite);
          } else {
            liveWallpapersLandedSeq += 1;
          }
        } catch (error) {
          noteFavoriteSettled(wallpaperId);
          // Roll back to the last backend-CONFIRMED value, not this toggle's
          // predecessor optimistic value (which may itself never have confirmed).
          if (isLatestToggle()) mark(confirmedFavoriteByWallpaper.get(wallpaperId));
          else liveWallpapersLandedSeq += 1;
          throw error;
        }
      };
      const task = chainTail ? chainTail.then(runToggle) : runToggle();
      const tail = task.catch(() => {});
      favoriteChainByWallpaper.set(wallpaperId, tail);
      void tail.then(() => {
        if (favoriteChainByWallpaper.get(wallpaperId) === tail) favoriteChainByWallpaper.delete(wallpaperId);
      });
      return task;
    },

    dismissDownload: (workshopId) => set((state) => {
      const { [workshopId]: _gone, ...rest } = state.downloadsById;
      return { downloadsById: rest };
    }),

    deletePlaylist: async (playlistId) => {
      let deleteError: unknown = null;
      try {
        await invoke('playlist_delete', { playlistId });
      } catch (error) {
        // Backend `playlist_delete` deletes the row (and the persisted Photo-API
        // fallback) BEFORE refreshing each affected display; a refresh failure
        // after that surfaces as "Playlist deleted, but …" with the row already
        // gone. Only then run the local repair below and surface the error after
        // it; pre-row aborts (updater gate, DB errors) leave local state intact.
        if (!errorMessage(error).startsWith('Playlist deleted, but')) throw error;
        deleteError = error;
      }
      // Tombstone + save-seq bump at the delete landing: a `playlist_save` still in
      // flight from before the delete must not upsert the deleted playlist back.
      deletedPlaylistTombstones.add(playlistId);
      playlistSaveSeqById.set(playlistId, (playlistSaveSeqById.get(playlistId) ?? 0) + 1);
      playlistsSeq += 1;
      // The local repair below is a monitors landing (globally, not just for
      // the affected displays): bump the landed epoch and invalidate any
      // pre-delete `refreshLive` flight, so a snapshot read before the delete
      // cannot resurrect the deleted playlist as still playing. The reload
      // below captures its start epoch after this bump, so it is unaffected.
      refreshLiveSeq += 1;
      liveMonitorsLandedSeq += 1;
      bumpMonitorsLanded(get().monitors
        .filter((m) => m.activeSource?.kind === 'playlist' && m.activeSource.playlistId === playlistId)
        .map((m) => m.monitorId));
      set((state) => ({
        playlists: state.playlists.filter((p) => p.playlistId !== playlistId),
        // Deleting the selected playlist clears the selection instead of leaving it stale.
        selectedPlaylistId: state.selectedPlaylistId === playlistId ? null : state.selectedPlaylistId,
        // Displays that played it fall back to Photos on the backend; repair locally too,
        // so a failed reload below cannot leave the deleted playlist "playing".
        monitors: state.monitors.map((m) =>
          m.activeSource?.kind === 'playlist' && m.activeSource.playlistId === playlistId
            ? { ...m, activeSource: { kind: 'photo_api' } as WallpaperSource, activeWallpaperId: null }
            : m
        ),
      }));
      try {
        const pendingVolumes = pendingVolumeMonitorIds();
        const pendingVolumeSeq = wallpaperWrites.scheduleGeneration();
        const startPolicySeq = policyEventSeq;
        const startMonitorsLandedSeq = liveMonitorsLandedSeq;
        const monitors = await invoke<MonitorInfo[]>('monitors_list');
        // Snapshot-validate like loadAll/refreshLive: a hostile entry
        // (throwing volume/userPaused/policyState) soft-fails ONLY this
        // reload landing — the deletion + local repair above stand.
        const monitorsSnap = snapshotValidMonitors(monitors);
        // Monitor data that landed during this reload (an apply, a changed
        // event, a refresh) is fresher than this snapshot: landing it would
        // revert that display, so skip the reload entirely. Otherwise this
        // landing bumps the epoch so snapshots started before it go stale.
        if (monitorsSnap && liveMonitorsLandedSeq === startMonitorsLandedSeq) {
          const monitors = monitorsSnap.items;
          liveMonitorsLandedSeq += 1;
          // Displays this reload removes count as landed too (see `refreshLive`).
          const reloadMonitorIds = new Set(monitors.map((m) => m.monitorId));
          bumpMonitorsLanded([
            ...monitors.map((m) => m.monitorId),
            ...get().monitors.map((m) => m.monitorId).filter((id) => !reloadMonitorIds.has(id)),
          ]);
          const selectedBeforeLanding = get().selectedMonitorId;
          const selectedWasKnownBeforeLanding = selectedBeforeLanding !== null
            && get().monitors.some((m) => m.monitorId === selectedBeforeLanding);
          set((state) => {
            // Local paused state and any unsent volume debounce win over this reload.
            const mergedMonitors = mergeLiveMonitors(state.monitors, monitors, true, pendingVolumes, pendingVolumeSeq);
            return {
              monitors: mergedMonitors,
              // A display can disappear in this reload: repair a selection that
              // pointed at it instead of leaving a stale selectedMonitorId.
              selectedMonitorId: mergedMonitors.some((m) => m.monitorId === state.selectedMonitorId)
                ? state.selectedMonitorId
                : mergedMonitors[0]?.monitorId ?? null,
              policyStateByMonitor: mergePolicySeed(state.policyStateByMonitor, monitors, startPolicySeq),
            };
          });
          emitSelectedMonitorRepairIfChanged(selectedBeforeLanding, selectedWasKnownBeforeLanding);
          // This landing may have removed the display a parked trust prompt
          // belongs to (or superseded its apply): promote/evict the queue
          // like every other monitors landing, instead of stranding a
          // prompt for a display that is gone.
          promoteQueuedUntrustedApplication();
        }
      } catch { /* the next refresh will catch up */ }
      // The row was deleted but a display refresh failed backend-side: the local
      // repair above has landed, now surface the original error.
      if (deleteError) throw deleteError;
    },

    exportBackup: async (path) => {
      await invoke('backup_export', { path });
    },

    importBackup: async (path) => {
      const summary = await invoke<BackupImportSummary>('backup_import', { path });
      // The restore committed backend-side: bump the settings landed epoch
      // AT COMMIT (before the refresh loop below captures its own start
      // epoch), so every in-flight settings mirror/consumption/re-read
      // that started before the restore stale-checks against the pre-restore
      // epoch and keeps the restored values instead of landing its stale
      // pre-restore snapshot over them. Only `settingsLandedSeq` bumps:
      // the consumption guard compares `settingsLandedSeq -
      // settingsCacheLandedSeq`, so this advances it exactly like any
      // non-cache landing, while a cache-mirror bump would not.
      settingsLandedSeq += 1;
      // The restore itself succeeded; a failed refresh must not reject as a failed
      // restore and discard the summary (refreshAll already flags loadFailed).
      // Superseded-flight guard: `loadAll` drops a snapshot whose flight was
      // superseded by a newer load (resolving its `refreshAll` promise
      // WITHOUT landing), so resolving on that first settle could return
      // the summary over a library that never refreshed. Re-run the
      // refresh until one of THIS import's flights actually lands
      // (its captured `loadAllSeq` still current at settle), bounded to
      // 3 flights so a continuous stream of newer loads cannot strand
      // the import result forever — after the bound, resolve anyway and
      // let the newest in-flight load own the landing.
      for (let attempt = 0; attempt < 3; attempt += 1) {
        let refreshPromise: Promise<unknown>;
        let flightSeq: number;
        let refreshThrewSync = false;
        try {
          refreshPromise = Promise.resolve(get().refreshAll());
          flightSeq = loadAllSeq;
        } catch (error) {
          // A sync-throwing `refreshAll` never started a flight: the
          // unchanged `loadAllSeq` must NOT be faked into a landed flight
          // below. Mark the load failed (the refresh's own failure path
          // never ran) and retry within the bound instead of breaking as
          // if this import's refresh had landed.
          refreshThrewSync = true;
          flightSeq = loadAllSeq;
          refreshPromise = Promise.reject(error);
          try { set({ loadFailed: true }); } catch { /* state applied before notification */ }
        }
        await refreshPromise.catch(() => {});
        if (refreshThrewSync) continue;
        if (flightSeq === loadAllSeq) break;
      }
      return summary;
    },

    openSteamAuthModal: () => set({ authModalOpen: true, steamAuthError: null }),
    closeSteamAuthModal: () => {
      const signingIn = get().steamSigningIn;
      steamLoginRun += 1;
      activeSteamLoginAttempt = 0;
      // Bump the visible attempt token too, so late events from the cancelled attempt
      // cannot match even if signing-in state is re-seeded without a new start.
      set({ authModalOpen: false, qrMatrix: null, need2Fa: null, steamAuthError: null, steamSigningIn: false, steamLoginAttempt: steamLoginRun });
      // Stop the downloader too, or its refreshed QR codes keep arriving. A new attempt
      // started right after closing awaits this same cancellation before publishing.
      if (signingIn) void cancelSteamLoginBackend();
    },

    startSteamQrLogin: async () => {
      const begun = beginSteamLoginAttempt();
      const run = typeof begun === 'number' ? begun : await begun;
      if (run === null) return;
      set({ qrMatrix: null, need2Fa: null, authModalOpen: true, steamAuthError: null, steamSigningIn: true, steamLoginAttempt: run });
      try {
        const account = await invoke<string>('steam_login_qr');
        if (run === steamLoginRun) {
          if (activeSteamLoginAttempt === run) activeSteamLoginAttempt = 0;
          // Shape guard: only a string|null account may land (bumping the
          // landed epoch); a malformed resolution keeps the prior account
          // and bumps nothing, while the sign-in surface still settles.
          const accountValue: unknown = account;
          if (typeof accountValue === 'string' || accountValue === null) {
            steamAccountLandedSeq += 1;
            set({ steamAccount: accountValue, steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
          } else {
            set({ steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
          }
        }
      } catch (err) {
        // A newer sign-in or a closed window replaced this run, so its error is stale.
        if (run === steamLoginRun) {
          if (activeSteamLoginAttempt === run) activeSteamLoginAttempt = 0;
          set({ steamAuthError: errorMessage(err), steamSigningIn: false, qrMatrix: null, need2Fa: null });
        }
      }
    },

    submitSteamCredentials: async (username, password) => {
      const begun = beginSteamLoginAttempt();
      const run = typeof begun === 'number' ? begun : await begun;
      if (run === null) return;
      set({ qrMatrix: null, need2Fa: null, steamAuthError: null, steamSigningIn: true, steamLoginAttempt: run });
      try {
        const account = await invoke<string>('steam_login_credentials', { username, password });
        if (run === steamLoginRun) {
          if (activeSteamLoginAttempt === run) activeSteamLoginAttempt = 0;
          // Shape guard: only a string|null account may land (bumping the
          // landed epoch); a malformed resolution keeps the prior account
          // and bumps nothing, while the sign-in surface still settles.
          const accountValue: unknown = account;
          if (typeof accountValue === 'string' || accountValue === null) {
            steamAccountLandedSeq += 1;
            set({ steamAccount: accountValue, steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
          } else {
            set({ steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null, steamAuthError: null });
          }
        }
      } catch (err) {
        if (run === steamLoginRun) {
          if (activeSteamLoginAttempt === run) activeSteamLoginAttempt = 0;
          set({ steamAuthError: errorMessage(err), steamSigningIn: false, qrMatrix: null, need2Fa: null });
        }
      }
    },

    submitSteam2FaCode: async (code) => {
      // Same run guard as the QR/credentials siblings (captured, not started: the code
      // belongs to the sign-in already running). A result landing after the modal was
      // closed or a newer sign-in started must not clear the new run's prompt or error.
      const run = steamLoginRun;
      try {
        await invoke('steam_submit_2fa_code', { code });
        if (run === steamLoginRun) set({ qrMatrix: null, need2Fa: null, steamAuthError: null });
      } catch (err) {
        if (run === steamLoginRun) set({ steamAuthError: errorMessage(err) });
      }
    },

    steamLogout: async () => {
      // Capture the attempt at sign-out start: a sign-in started while the sign-out is
      // in flight owns the UI state when it lands, so this sign-out must not bump the
      // tokens or clear its prompts afterwards (the backend gate serializes the actual
      // account save either way).
      const attemptAtStart = steamLoginRun;
      const accountAtStart = get().steamAccount;
      const landedAtStart = steamAccountLandedSeq;
      await invoke('steam_logout');
      if (steamLoginRun !== attemptAtStart) {
        // A superseding sign-in owns the attempt/UI state, but if it produced no
        // account (still running, cancelled or failed — no account landing since
        // sign-out started, and the shown account is still the pre-logout one) the
        // backend signed-out state must still land instead of leaving the old
        // account displayed. A landed superseding login (epoch moved, account
        // changed) is left untouched.
        if (get().steamAccount === accountAtStart && steamAccountLandedSeq === landedAtStart) {
          steamAccountLandedSeq += 1;
          set({ steamAccount: null });
        }
        return;
      }
      // End any sign-in surface too: bump both tokens so late QR/2FA events from the
      // old attempt stay dropped, and clear both prompts.
      steamLoginRun += 1;
      activeSteamLoginAttempt = 0;
      steamAccountLandedSeq += 1;
      set({ steamAccount: null, steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null, steamLoginAttempt: steamLoginRun });
    },

    selectMonitor: (monitorId) => {
      if (monitorId === get().selectedMonitorId) return;
      writeJson(SELECTED_MONITOR_KEY, monitorId);
      set({ selectedMonitorId: monitorId });
      emitSelectedMonitorSelection(monitorId);
    },
    selectWallpaper: (wallpaperId) => set({ selectedWallpaperId: wallpaperId, selectedPhotoSource: false, selectedPlaylistId: null }),
    selectPhotoSource: () => set({ selectedWallpaperId: null, selectedPhotoSource: true, selectedPlaylistId: null }),
    selectPlaylist: (playlistId) => set({ selectedWallpaperId: null, selectedPhotoSource: false, selectedPlaylistId: playlistId }),
    playbackNext: async (monitorId) => {
      const monitor = get().monitors.find((m) => m.monitorId === monitorId);
      if (monitor?.activeSource?.kind === 'photo_api') { await get().rotateNextPhoto(monitorId); return; }
      await invoke('playback_next', { monitorId });
    },

    applyMonitorSource: async (monitorId, source) => {
      // Consume this display's apply seq synchronously at entry — BEFORE any trust/
      // fingerprint await — so a newer apply (including one that parks for trust)
      // supersedes an older apply's post-apply list landing even while the older
      // apply is still parked in its trust checks.
      const seq = (applySeqByMonitor.get(monitorId) ?? 0) + 1;
      applySeqByMonitor.set(monitorId, seq);
      // Whether this display was in the local list at entry: the pre-apply
      // recheck below cancels only a display that DISAPPEARED during the
      // awaits (unplug), not one that was never locally known (its backend
      // result still surfaces, and the trust-park path queues it instead).
      const monitorExistedAtApplyEntry = get().monitors.some((m) => m.monitorId === monitorId);
      if (source.kind === 'workshop') {
        let wallpaper = get().wallpapers.find((w) => w.wallpaperId === source.wallpaperId);
        // Distinguishes a FAILED list fetch from a confirmed local miss below.
        let libraryFetchFailed = false;
        if (!wallpaper) {
          // Local-list miss (stale/absent local mirror): fetch the wallpaper by id
          // from the backend list so the trust gate below still runs instead of
          // falling through to a generic backend refusal with no trust prompt.
          const pendingWrites = capturePendingWrites(get().wallpapers);
          const startWallpapersLandedSeq = liveWallpapersLandedSeq;
          const deleteGenerationsAtCapture = deleteGenerationsAtStart();
          const deleteInFlightAtStart = deleteInFlightIdsAtStart();
          try {
            const listed = await invoke<WallpaperItem[]>('library_list_wallpapers');
            // Validate the fetched LIST before any find/bump/spend: a
            // malformed list (non-array, null/primitive entry,
            // missing/non-string id, non-string present title, throwing
            // getter/iterator) is a FAILED fetch exactly like a rejected
            // invoke — no target is taken from it, nothing bumps or
            // spends, and the probe branch below decides (see
            // `libraryFetchFailed`).
            if (!isValidWallpaperList(listed)) {
              libraryFetchFailed = true;
            } else {
              const targetId: unknown = source.wallpaperId;
              // Guarded per-entry find: capture each entry's id once; a
              // throwing id getter skips that entry instead of aborting
              // the scan (or landing a half-read row).
              let fetched: WallpaperItem | undefined;
              for (const entry of listed) {
                let entryId: unknown;
                try { entryId = entry.wallpaperId; } catch { continue; }
                if (entryId === targetId) { fetched = entry; break; }
              }
              // Validate the TARGET entry itself before any bump/spend:
              // a per-read-varying getter could have turned the matched
              // row invalid between the list validation and this find —
              // such a row is a failed fetch, never a landing.
              let fetchedId: string | null = null;
              if (fetched) {
                try {
                  const capturedId: unknown = fetched.wallpaperId;
                  if (typeof capturedId === 'string' && capturedId && capturedId === targetId && isValidWallpaperEntry(fetched)) {
                    fetchedId = capturedId;
                  }
                } catch { fetchedId = null; }
                if (fetchedId === null) libraryFetchFailed = true;
              }
              if (fetched && fetchedId !== null) {
                wallpaper = fetched;
                // Tombstone discipline with the at-fetch-start capture: a tombstone
                // that existed BEFORE this fetch means the fetched row is a legit
                // re-add — spend the tombstone and upsert. A tombstone added DURING
                // the fetch (a delete landed while the list was in flight) wins:
                // skip the upsert entirely.
                const tombstonedDuringFetch = wasDeletedDuringFlight(
                  fetchedId, deleteGenerationsAtCapture, deleteInFlightAtStart,
                );
                if (!tombstonedDuringFetch) {
                  // Spend is a no-op when no tombstone is present, and its
                  // in-flight guards refuse to spend for a delete still (or
                  // formerly, at capture) in flight — safe to call plainly.
                  spendDeletedWallpaperTombstones([fetchedId], deleteInFlightAtStart);
                  // Landed-seq discipline: data that landed during the fetch is
                  // fresher than this snapshot. Only upsert when the id is still
                  // ABSENT locally; when it landed during the flight, skip the
                  // fetched fields instead of overwriting the fresher local ones.
                  const landedDuringFetch = liveWallpapersLandedSeq !== startWallpapersLandedSeq;
                  const presentNow = get().wallpapers.some((w) => w.wallpaperId === fetchedId);
                  const skipFetchedFields = landedDuringFetch && presentNow;
                  if (!skipFetchedFields) {
                    // A landed upsert: bump the landed epoch (like every other landing)
                    // so an in-flight loadAll snapshot predating it reads as stale.
                    liveWallpapersLandedSeq += 1;
                  }
                  // Pending-aware merge (not a wholesale replace): a debounced edit
                  // that arrived locally for this id during the fetch keeps its value.
                  set((state) => {
                    if (skipFetchedFields && state.wallpapers.some((w) => w.wallpaperId === fetchedId)) {
                      return state;
                    }
                    const merged = mergeListedWallpapers(state.wallpapers, [fetched], pendingWrites)[0];
                    return { wallpapers: merged ? upsertWallpaper(state.wallpapers, merged) : state.wallpapers };
                  });
                }
              }
            }
          } catch { libraryFetchFailed = true; /* still unknown locally: the backend probe below decides */ }
        }
        // Park this apply for the trust prompt, rechecking the apply seq first: a
        // superseded apply must neither occupy nor queue the prompt slot. Occupied
        // slot: SAME monitor — this newer intent replaces the parked one; DIFFERENT
        // monitor — queue behind the occupant (replacing any queued entry for this
        // monitor) and surface it when the slot frees if still latest. The parked
        // path throws CancelledError so callers show no spurious error toast.
        const parkUntrusted = (fingerprint: string, probeParked = false): never => {
          if (applySeqByMonitor.get(monitorId) !== seq) throw new CancelledError();
          if (deletedWallpaperTombstones.has(source.wallpaperId)) throw new CancelledError();
          const pending: PendingUntrustedApplication = {
            wallpaperId: source.wallpaperId, monitorId, source, fingerprint, expectedFingerprint: fingerprint,
            applySeq: seq, ...(probeParked ? { probeParked: true } : {}),
          };
          // Monitor-existence recheck at park time, after the trust/
          // fingerprint awaits above (mirroring confirm/restore/promote, which
          // all gate on the parked monitor still existing): a display
          // unplugged during those awaits must NOT occupy the prompt slot —
          // the stranded gone-display prompt would block every queued prompt
          // behind it until the next landing/dismiss, and Trust & run would
          // silently cancel. Queue this intent instead (promotion re-checks
          // existence when the slot frees, so a replugged display can still
          // surface it and a still-gone one is dropped there), then promote:
          // a free/stale slot discards the gone entry and surfaces the next
          // queued prompt instead of stranding it behind this one.
          if (!get().monitors.some((m) => m.monitorId === monitorId)) {
            queuedUntrustedApplications = [
              ...queuedUntrustedApplications.filter((q) => q.pending.monitorId !== monitorId),
              { pending, seq },
            ];
            promoteQueuedUntrustedApplication();
            throw new CancelledError();
          }
          const occupant = get().pendingUntrustedApplication;
          // An occupant whose applySeq is no longer the latest for ITS monitor is
          // stale: evict it and take the slot instead of queueing behind a ghost.
          const occupantStale = occupant !== null && pendingOccupantStaleOrGone(occupant);
          if (!occupant || occupantStale || occupant.monitorId === monitorId) {
            set({ pendingUntrustedApplication: pending });
          } else {
            queuedUntrustedApplications = [
              ...queuedUntrustedApplications.filter((q) => q.pending.monitorId !== monitorId),
              { pending, seq },
            ];
          }
          throw new CancelledError();
        };
        // No alreadyHere bypass: a fingerprint change must re-enter the trust prompt
        // even when this display already shows the wallpaper, or every retry is refused
        // by the backend with no re-trust path.
        if (wallpaper && isApplicationWallpaperType(wallpaper.type)) {
          // Backend trust (enforced again at spawn) is the only trust that counts. When it
          // is missing, park the apply in `pendingUntrustedApplication` for the UI to
          // confirm and throw CancelledError so callers show no spurious error toast.
          let trusted = false;
          try {
            // Strict `=== true` only skips the park: a truthy non-boolean
            // answer must still park for the trust prompt.
            trusted = (await invoke<boolean>('application_is_trusted', { wallpaperId: wallpaper.wallpaperId })) === true;
          } catch {
            trusted = false;
          }
          if (!trusted) {
            // Bind the coming consent to the bytes on screen now: capture the current
            // fingerprint at park time so confirm can pass it as `expectedFingerprint`
            // (a swap before the user clicks is then refused backend-side).
            let fingerprint: string | null = null;
            try {
              const current = await invoke<string>('application_fingerprint', { wallpaperId: wallpaper.wallpaperId });
              // Rust-trim-empty reads as MISSING: never park a blank fingerprint.
              fingerprint = typeof current === 'string' && rustTrim(current).length > 0 ? current : null;
            } catch { fingerprint = null; }
            if (!fingerprint) {
              // Superseded during the fingerprint await: cancelled, not a spurious error.
              if (applySeqByMonitor.get(monitorId) !== seq) throw new CancelledError();
              // Deleted meanwhile: silent cancellation too, not the error toast.
              if (deletedWallpaperTombstones.has(wallpaper.wallpaperId)) throw new CancelledError();
              // Abort BEFORE prompting (mirror `applicationTrust`): consent cannot
              // bind to bytes that could not be read, so never park a null fingerprint.
              // Promote first: this apply may have superseded the parked
              // occupant (or its monitor may be gone), and throwing straight
              // out would leave that stale occupant blocking the queue.
              promoteQueuedUntrustedApplication();
              throw new Error(`Could not read the current executable fingerprint of “${wallpaper.title ?? wallpaper.wallpaperId}” before prompting to trust it; refusing to ask.`);
            }
            parkUntrusted(fingerprint);
          }
        } else if (!wallpaper) {
          // Still unknown after the backend fetch: probe backend-side. A readable
          // fingerprint means an Application executable the backend knows — run the
          // same trust gate on it. Without one, fall through to the normal apply so
          // the backend surfaces its own (correct) error for unknown/non-app ids —
          // EXCEPT when the list fetch FAILED: then "no fingerprint" cannot
          // distinguish a confirmed non-app from an Application whose fingerprint
          // is unreadable, so abort like the known path instead of applying blind.
          let fingerprint: string | null = null;
          try {
            const current = await invoke<string>('application_fingerprint', { wallpaperId: source.wallpaperId });
            fingerprint = typeof current === 'string' && rustTrim(current).length > 0 ? current : null;
          } catch { fingerprint = null; }
          if (fingerprint) {
            let trusted = false;
            try {
              trusted = (await invoke<boolean>('application_is_trusted', { wallpaperId: source.wallpaperId })) === true;
            } catch {
              trusted = false;
            }
            if (!trusted) parkUntrusted(fingerprint, true);
          } else if (libraryFetchFailed) {
            if (applySeqByMonitor.get(monitorId) !== seq) throw new CancelledError();
            if (deletedWallpaperTombstones.has(source.wallpaperId)) throw new CancelledError();
            // Promote first (as on the known-locally path above): throwing
            // straight out would leave a stale occupant this apply
            // superseded blocking every queued prompt behind it.
            promoteQueuedUntrustedApplication();
            throw new Error(`Could not read the current executable fingerprint of “${source.wallpaperId}” before prompting to trust it; refusing to ask.`);
          }
        }
      }
      const showList = async () => {
        const pendingVolumes = pendingVolumeMonitorIds();
        const pendingVolumeSeq = wallpaperWrites.scheduleGeneration();
        const startMonitorLandedSeq = monitorsLandedSeqByMonitor.get(monitorId) ?? 0;
        const monitors = await invoke<MonitorInfo[]>('monitors_list');
        // An older apply on *this* display can finish after a newer one; its display
        // list would be stale for it. Applies on other displays use their own counter
        // and must not discard this list.
        if (applySeqByMonitor.get(monitorId) !== seq) return;
        // A landing for THIS display during this fetch (a changed event for it, a
        // refresh covering it, another apply) is fresher than this snapshot for
        // the entry below: landing the snapshot would revert that display to its
        // pre-landing source. Landings on OTHER displays must not discard this
        // apply's own result — the merge below is single-entry, so they stand.
        if ((monitorsLandedSeqByMonitor.get(monitorId) ?? 0) !== startMonitorLandedSeq) {
          // Dropped landing (a fresher landing for this display — e.g. the
          // backend `wallpaper://changed` for this very apply — bumped the
          // landed seq during the fetch): the snapshot must not land, but the
          // trust-promotion/eviction the landed path runs still must. Without
          // it, a prompt this superseding apply just made stale (occupant seq
          // mismatch, or its monitor removed by the fresher landing) stays
          // visible until a click or an unrelated landing. Confirm still
          // refuses stale replays on its own seq rechecks.
          promoteQueuedUntrustedApplication();
          return;
        }
        // Snapshot-validate like loadAll/refreshLive: a hostile entry in
        // the fetched list skips this landing entirely (prior entry +
        // policy preserved); the backend apply already landed, so the
        // status catches up on the next refresh/event.
        const monitorsSnap = snapshotValidMonitors(monitors);
        if (!monitorsSnap) {
          promoteQueuedUntrustedApplication();
          return;
        }
        // This monitor landing is fresher than any list fetch started before it.
        liveMonitorsLandedSeq += 1;
        bumpMonitorsLanded([monitorId]);
        // Merge per-monitor: only the entry for the display this apply touched is
        // replaced from the fetched list. Landing the whole list would overwrite a
        // newer apply on another display that landed while this fetch was in flight.
        const selectedBeforeLanding = get().selectedMonitorId;
        const selectedWasKnownBeforeLanding = selectedBeforeLanding !== null
          && get().monitors.some((m) => m.monitorId === selectedBeforeLanding);
        set((state) => {
          const fresh = monitorsSnap.items.find((m) => m.monitorId === monitorId);
          let mergedMonitors: MonitorInfo[];
          if (!fresh) {
            mergedMonitors = state.monitors.filter((m) => m.monitorId !== monitorId);
          } else {
            // Local paused state and any unsent volume debounce win over this reload.
            const mergedFresh = mergeLiveMonitors(state.monitors, [fresh], true, pendingVolumes, pendingVolumeSeq);
            if (state.monitors.some((m) => m.monitorId === monitorId)) {
              mergedMonitors = state.monitors.map((m) => (m.monitorId === monitorId ? mergedFresh[0] : m));
            } else {
              // Target absent locally (e.g. first sighting): merge the single entry
              // into the existing list at its backend position — never replace the
              // whole list with just `[fresh]`.
              const at = Math.min(monitorsSnap.items.findIndex((m) => m.monitorId === monitorId), state.monitors.length);
              mergedMonitors = [...state.monitors.slice(0, at), mergedFresh[0], ...state.monitors.slice(at)];
            }
          }
          // Policy likewise: seed only this display when unknown, keep the rest as-is.
          let policyStateByMonitor = state.policyStateByMonitor;
          if (fresh && !Object.hasOwn(policyStateByMonitor, monitorId) && fresh.policyState) {
            policyStateByMonitor = { ...policyStateByMonitor, [monitorId]: fresh.policyState };
          } else if (!fresh && Object.hasOwn(policyStateByMonitor, monitorId)) {
            const rest = { ...policyStateByMonitor };
            delete rest[monitorId];
            policyStateByMonitor = rest;
          }
          return {
            monitors: mergedMonitors,
            policyStateByMonitor,
            // The applied display may have disappeared in this reload: repair a
            // selection that pointed at a now-absent monitor.
            selectedMonitorId: mergedMonitors.some((m) => m.monitorId === state.selectedMonitorId)
              ? state.selectedMonitorId
              : mergedMonitors[0]?.monitorId ?? null,
          };
        });
        emitSelectedMonitorRepairIfChanged(selectedBeforeLanding, selectedWasKnownBeforeLanding);
        // Same landing rule as `loadAll`/`refreshLive`: this apply's landing may
        // have removed the monitor a trust prompt is parked for, or a newer
        // same-window apply may have superseded the occupant during the flight —
        // evict the dead occupant and promote the queue so a stale prompt never
        // blocks the queued ones.
        promoteQueuedUntrustedApplication();
      };
      // Recheck the apply seq AFTER every library-fetch/trust await and BEFORE the
      // backend apply: a newer apply for this display superseded this one meanwhile,
      // and invoking now would overwrite the newer intent on the display.
      if (applySeqByMonitor.get(monitorId) !== seq) throw new CancelledError();
      // Deleted during the awaits above: never invoke the backend apply for a
      // tombstoned wallpaper — silent cancellation (no spurious error toast).
      if (source.kind === 'workshop' && deletedWallpaperTombstones.has(source.wallpaperId)) {
        throw new CancelledError();
      }
      // Unplugged during the awaits above: the confirm-trust replay already
      // rechecked existence before calling in, but a display removed while
      // THIS apply's library/trust awaits were in flight must cancel
      // silently here too instead of surfacing the backend's
      // missing-monitor error from `monitor_apply_wallpaper`.
      if (monitorExistedAtApplyEntry && !get().monitors.some((m) => m.monitorId === monitorId)) {
        throw new CancelledError();
      }
      try {
        await invoke('monitor_apply_wallpaper', { monitorId, source });
      } catch (error) {
        // A failed apply can still have changed a display; show what the backend has now.
        try { await showList(); } catch { /* keep the old list */ }
        throw error;
      }
      // The backend apply already landed: a `monitors_list` refresh failure
      // must not reject the whole apply (the confirm/trust replay would
      // falsely report failure for an apply that succeeded). Best-effort,
      // mirroring the failure path above — the status catches up later.
      try { await showList(); } catch { /* landed apply still resolves; keep the old list */ }
    },

    updateWallpaperProperty: async (wallpaperId, propKey, propValue) => {
      get().setLocalWallpaperProperty(wallpaperId, propKey, propValue);
      try {
        await wallpaperWrites.schedule(propertyWriteKey(wallpaperId, propKey), () =>
          invoke('monitor_update_property', { wallpaperId, propKey, propValue }));
      } catch (error) {
        await get().recoverFromWriteError(error, wallpaperId);
        throw error;
      }
    },

    updateWallpaperAdjustments: async (wallpaperId, adjustments) => {
      get().setLocalWallpaperAdjustments(wallpaperId, adjustments);
      try {
        await wallpaperWrites.schedule(adjustmentWriteKey(wallpaperId), () =>
          invoke('monitor_update_adjustments', { wallpaperId, adjustments }));
      } catch (error) {
        await get().recoverFromWriteError(error, wallpaperId);
        throw error;
      }
    },

    setLocalWallpaperProperty: (wallpaperId, propKey, propValue) => {
      set((state) => {
        // Guarded id read per entry: a hostile sibling (throwing
        // `wallpaperId` getter) must not abort the optimistic write. The
        // MATCHED entry is copied per-field (`safeShallowCopy`): a bare
        // `{ ...w, userProperties: { ...w.userProperties, ... } }` spread
        // aborts on any one throwing field getter, losing the optimistic
        // value entirely — the safe copy keeps every readable field, drops
        // only the unreadable one, and overlays the new property.
        try {
          const raw: unknown = state.wallpapers;
          if (!Array.isArray(raw)) return { wallpapers: raw as WallpaperItem[] };
          const next: WallpaperItem[] = [];
          let iterationFailed = false;
          try {
            for (const w of raw as WallpaperItem[]) {
              try {
                if (!wallpaperEntryMatchesId(w, wallpaperId)) { next.push(w); continue; }
                let currentProps: unknown;
                try { currentProps = (w as { userProperties?: unknown }).userProperties; } catch { currentProps = undefined; }
                const propsCopy = safeShallowCopy(
                  currentProps && (typeof currentProps === 'object' || typeof currentProps === 'function') ? currentProps : {},
                );
                const copy = safeShallowCopy(w) as unknown as WallpaperItem;
                copy.userProperties = { ...propsCopy, [propKey]: propValue } as unknown as WallpaperItem['userProperties'];
                copy.wallpaperId = wallpaperId;
                next.push(copy);
              } catch { next.push(w); }
            }
          } catch { iterationFailed = true; }
          return { wallpapers: iterationFailed ? (raw as WallpaperItem[]) : next };
        } catch { return {}; }
      });
    },

    setLocalWallpaperAdjustments: (wallpaperId, adjustments) => {
      set((state) => {
        // Same guarded/per-field-safe-copy rule as the property writer.
        try {
          const raw: unknown = state.wallpapers;
          if (!Array.isArray(raw)) return { wallpapers: raw as WallpaperItem[] };
          const next: WallpaperItem[] = [];
          let iterationFailed = false;
          try {
            for (const w of raw as WallpaperItem[]) {
              try {
                if (!wallpaperEntryMatchesId(w, wallpaperId)) { next.push(w); continue; }
                const copy = safeShallowCopy(w) as unknown as WallpaperItem;
                copy.adjustments = adjustments;
                copy.wallpaperId = wallpaperId;
                next.push(copy);
              } catch { next.push(w); }
            }
          } catch { iterationFailed = true; }
          return { wallpapers: iterationFailed ? (raw as WallpaperItem[]) : next };
        } catch { return {}; }
      });
    },

    savePreset: async (wallpaperId, presetName) => {
      // Landed seq is per-preset (wallpaperId + name, backend-trimmed): a newer save
      // of a DIFFERENT preset landing first must not suppress this preset's landing.
      const presetKey = `${wallpaperId}\u0000${rustTrim(presetName)}`;
      const seq = (presetSaveSeqByWallpaper.get(presetKey) ?? 0) + 1;
      presetSaveSeqByWallpaper.set(presetKey, seq);
      const deleteGenerationsAtCapture = deleteGenerationsAtStart();
      const deleteInFlightAtStart = deleteInFlightIdsAtStart();
      // The backend snapshots its stored values, so land every pending debounced write
      // for this wallpaper first or the preset would capture stale slider values.
      wallpaperWrites.flush(`prop:${wallpaperId}:`);
      wallpaperWrites.flush(adjustmentWriteKey(wallpaperId));
      await drainWallpaperWrites(wallpaperId);
      const preset = await invoke<WallpaperPreset>('wallpaper_save_preset', {
        wallpaperId,
        presetName,
      });
      // Delete-tombstone/seq guard like savePlaylist: a delete scrub during the
      // invoke (or a newer save that already landed) must not be undone locally by
      // resurrecting the preset. A newer save that failed without landing does not
      // suppress this older success.
      const supersededByLanded = (presetLandedSeqByWallpaper.get(presetKey) ?? 0) > seq;
      // Tombstone added DURING the flight (the scrub-during-invoke case): a delete
      // that predates this save already failed backend-side at the invoke.
      const tombstonedDuringFlight = wasDeletedDuringFlight(wallpaperId, deleteGenerationsAtCapture, deleteInFlightAtStart);
      // Tombstone-suppressed is NOT a success: the delete removed the
      // wallpaper (and its presets) while this save flew, so returning the
      // preset would falsely report a saved preset. CancelledError (silent,
      // no success/error toast), exactly like the parked-apply replays.
      if (tombstonedDuringFlight) throw new CancelledError();
      if (!supersededByLanded) {
        presetLandedSeqByWallpaper.set(presetKey, seq);
        presetsSeq += 1;
        set((state) => ({
          presetsByWallpaper: {
            ...state.presetsByWallpaper,
            [wallpaperId]: [
              ...(state.presetsByWallpaper[wallpaperId] ?? []).filter((p) => p.presetId !== preset.presetId),
              preset,
            ],
          },
        }));
      }
      return preset;
    },

    applyPreset: async (wallpaperId, presetId) => {
      // Drain pending debounced writes first: one firing after the preset lands would
      // overwrite the preset's values with the pre-preset slider value.
      wallpaperWrites.flush(`prop:${wallpaperId}:`);
      wallpaperWrites.flush(adjustmentWriteKey(wallpaperId));
      await drainWallpaperWrites(wallpaperId);
      // Recheck point for writes scheduled after the drain: the preset invoke and
      // landing below are async, so a slider write can be scheduled (optimistically
      // shown, not yet sent) while they are in flight. Fields written since this
      // generation must keep their local value instead of the preset's snapshot.
      const scheduleAfterDrain = wallpaperWrites.scheduleGeneration();
      const pendingAtDrain = capturePendingWrites(get().wallpapers);
      await invoke('wallpaper_apply_preset', { wallpaperId, presetId });
      // Guarded preset capture (single reads): a hostile presets map/list/
      // entry (throwing `presetId`/`properties`/`adjustments` getter) reads
      // as "no local preset" (the re-list branch below) or a degraded
      // properties copy instead of escaping this landing.
      const preset = ((): WallpaperPreset | undefined => {
        try {
          const byId: unknown = get().presetsByWallpaper;
          if (!byId || typeof byId !== 'object') return undefined;
          const list: unknown = (byId as Record<string, unknown>)[wallpaperId];
          if (!Array.isArray(list)) return undefined;
          return list.find((p) => {
            try { return (p as { presetId?: unknown } | null | undefined)?.presetId === presetId; } catch { return false; }
          }) as WallpaperPreset | undefined;
        } catch { return undefined; }
      })();
      // Landed-data epoch (both branches): a loadAll snapshot read before this preset
      // landing must not overwrite the applied values with its older ones.
      liveWallpapersLandedSeq += 1;
      if (preset) {
        // Capture the preset's properties/adjustments ONCE (guarded): the
        // landing below never re-reads the preset entry per wallpaper.
        let presetPropertiesCopy: Record<string, unknown> = {};
        try {
          const props: unknown = (preset as { properties?: unknown }).properties;
          presetPropertiesCopy = safeShallowCopy(
            props && (typeof props === 'object' || typeof props === 'function') ? props : {},
          );
        } catch { presetPropertiesCopy = {}; }
        let presetAdjustments: unknown;
        let presetAdjustmentsReadOk = true;
        try { presetAdjustments = (preset as { adjustments?: unknown }).adjustments; } catch { presetAdjustmentsReadOk = false; }
        set((state) => {
          try {
            const raw: unknown = state.wallpapers;
            if (!Array.isArray(raw)) return { wallpapers: raw as WallpaperItem[] };
            const next: WallpaperItem[] = [];
            let iterationFailed = false;
            try {
              for (const w of raw as WallpaperItem[]) {
                try {
                  // Guarded id read per entry: a hostile sibling (throwing
                  // `wallpaperId` getter) is kept unchanged instead of
                  // aborting the preset landing for every other entry.
                  if (!wallpaperEntryMatchesId(w, wallpaperId)) { next.push(w); continue; }
                  const propPrefix = `prop:${wallpaperId}:`;
                  const userProperties: Record<string, unknown> = { ...presetPropertiesCopy };
                  // Local properties captured ONCE under their own guard.
                  let localProps: Record<string, unknown> | null = null;
                  try {
                    const lp: unknown = (w as { userProperties?: unknown }).userProperties;
                    localProps = lp && (typeof lp === 'object' || typeof lp === 'function')
                      ? lp as Record<string, unknown>
                      : null;
                  } catch { localProps = null; }
                  let scheduledKeys: string[] = [];
                  try { scheduledKeys = wallpaperWrites.keysScheduledSince(propPrefix, scheduleAfterDrain); } catch { scheduledKeys = []; }
                  for (const key of scheduledKeys) {
                    try {
                      const propKey = propKeyFromSlicedWriteKey(key.slice(propPrefix.length));
                      if (localProps && Object.hasOwn(localProps, propKey)) {
                        userProperties[propKey] = localProps[propKey];
                      }
                    } catch { /* this key only */ }
                  }
                  let scheduledAdjustments = false;
                  try { scheduledAdjustments = wallpaperWrites.scheduledSince(adjustmentWriteKey(wallpaperId), scheduleAfterDrain); } catch { scheduledAdjustments = false; }
                  let adjustments: unknown;
                  if (scheduledAdjustments) {
                    try { adjustments = (w as { adjustments?: unknown }).adjustments; } catch { adjustments = undefined; }
                  } else if (presetAdjustmentsReadOk) {
                    adjustments = presetAdjustments;
                  } else {
                    try { adjustments = (w as { adjustments?: unknown }).adjustments; } catch { adjustments = undefined; }
                  }
                  // Per-field safe copy of the matched entry (never a bare
                  // spread, which one throwing getter would abort).
                  const copy = safeShallowCopy(w) as unknown as WallpaperItem;
                  copy.userProperties = userProperties as WallpaperItem['userProperties'];
                  copy.adjustments = adjustments as WallpaperItem['adjustments'];
                  copy.wallpaperId = wallpaperId;
                  next.push(copy);
                } catch { next.push(w); }
              }
            } catch { iterationFailed = true; }
            return { wallpapers: iterationFailed ? (raw as WallpaperItem[]) : next };
          } catch { return {}; }
        });
      } else {
        // Not in the local list: take the applied values from the backend instead,
        // pending-aware against the after-drain capture so fields written since the
        // drain keep their local values over the listed snapshot.
        const startWallpapersLandedSeq = liveWallpapersLandedSeq;
        // Guarded capture: hostile current entries are skipped instead of
        // aborting the preset-apply re-list.
        const presentAtStart = new Set<string>();
        try {
          const atStart: unknown = get().wallpapers;
          if (Array.isArray(atStart)) {
            for (const w of atStart) {
              const wid: unknown = safeWallpaperId(w);
              if (typeof wid === 'string') presentAtStart.add(wid);
            }
          }
        } catch { /* keep the ids captured so far */ }
        const deleteGenerationsAtCapture = deleteGenerationsAtStart();
        const deleteInFlightAtStart = deleteInFlightIdsAtStart();
        // Favorite epochs at re-list start (like `recoverFromWriteError`):
        // a favorite toggle for this wallpaper landing/settling during the
        // flight is fresher than the snapshot's `isFavorite`, so the
        // stale-branch targeted replace below must preserve the local
        // favorite over it instead of reverting to the snapshot value.
        const favoriteSeqAtListStart = new Map(favoriteSeqByWallpaper);
        const favoriteSettledSeqAtListStart = new Map(favoriteSettledSeqByWallpaper);
        const listed = await invoke<WallpaperItem[]>('library_list_wallpapers');
        // Validate the re-list BEFORE the set (and the tombstone spends
        // inside it): a malformed payload (non-array, null/primitive
        // entry, missing/non-string id, non-string present title,
        // throwing getter/iterator) is a failed landing read — it
        // publishes nothing and spends nothing, and the caller surfaces
        // the failure like any other preset-land error.
        if (!isValidWallpaperList(listed)) throw new Error('library_list_wallpapers returned a malformed wallpaper list');
        set((state) => {
          // A wallpaper deleted during the flight (tombstoned, or present at
          // fetch start and gone now) must not be brought back by the preset
          // landing — skip the replace in that case (the epoch bump above
          // already landed this preset).
          const deletedDuringFlight = wasDeletedDuringFlight(wallpaperId, deleteGenerationsAtCapture, deleteInFlightAtStart);
          const goneNow = presentAtStart.has(wallpaperId)
            && !(Array.isArray(state.wallpapers) && state.wallpapers.some((w) => wallpaperEntryMatchesId(w, wallpaperId)));
          if (deletedDuringFlight || goneNow) {
            return state;
          }
          // A landing during this re-list is fresher than the snapshot for
          // everything EXCEPT this preset application: discarding the whole
          // re-list would lose the applied preset values entirely (the epoch
          // bump above only guards other snapshots, it lands nothing here).
          // Land a TARGETED replace instead, mirroring
          // `recoverFromWriteError`'s stale branch: only this wallpaper
          // takes the listed value, merged over the pending/scheduled-since
          // fields `mergeListedWallpapers` preserves (pending fields and
          // fields settled during the flight) and with a favorite toggled
          // since the re-list started preserved from local state.
          if (liveWallpapersLandedSeq !== startWallpapersLandedSeq) {
            const fresh = listed.find((w) => wallpaperEntryMatchesId(w, wallpaperId));
            if (!fresh) return state;
            const mergedFresh = mergeListedWallpapers(state.wallpapers, [fresh], pendingAtDrain)[0] ?? fresh;
            const preservedFresh = preserveLocalFavoriteIfChangedSince(
              Array.isArray(state.wallpapers) ? state.wallpapers.find((w) => wallpaperEntryMatchesId(w, wallpaperId)) : undefined,
              mergedFresh,
              {
                seq: favoriteSeqAtListStart.get(wallpaperId) ?? 0,
                settled: favoriteSettledSeqAtListStart.get(wallpaperId) ?? 0,
              },
            );
            spendDeletedWallpaperTombstones([wallpaperId], deleteInFlightAtStart);
            return {
              wallpapers: replaceWallpaper(state.wallpapers, [preservedFresh], wallpaperId),
            };
          }
          if (listed.some((w) => wallpaperEntryMatchesId(w, wallpaperId))) {
            spendDeletedWallpaperTombstones([wallpaperId], deleteInFlightAtStart);
          }
          return {
            wallpapers: replaceWallpaper(
              state.wallpapers,
              mergeListedWallpapers(state.wallpapers, listed, pendingAtDrain),
              wallpaperId,
            ),
          };
        });
      }
    },

    setPlaybackPaused: async (paused, monitorId) => {
      await invoke('playback_set_paused', { monitorId, paused });
    },

    savePlaylist: async (playlist) => {
      // Seq is keyed consistently by the TRIMMED input id (the backend trims ids, so
      // a padded id and its saved form share one counter). Empty-id creates get a
      // unique temp key each, aliased to the backend saved id on landing.
      const trimmedInputId = rustTrim(playlist.playlistId ?? '');
      const inputId = trimmedInputId || `__create__${++playlistCreateSeq}`;
      const seq = (playlistSaveSeqById.get(inputId) ?? 0) + 1;
      playlistSaveSeqById.set(inputId, seq);
      // A fresh explicit save supersedes an earlier delete tombstone for this id;
      // a delete landing AFTER this save started re-tombstones it (see deletePlaylist).
      if (trimmedInputId) deletedPlaylistTombstones.delete(trimmedInputId);
      const saved = await invoke<Playlist>('playlist_save', { playlist });
      // Per-playlist landing guard: a slow ack superseded by a newer save that
      // actually LANDED (or by a delete that landed while it flew) must not upsert
      // its stale value back. A newer save that failed without landing does not
      // suppress this older success — it may still land.
      const superseded = (playlistLandedSeqById.get(inputId) ?? 0) > seq
        || (saved.playlistId !== inputId && (playlistLandedSeqById.get(saved.playlistId) ?? 0) > seq);
      const tombstoned = deletedPlaylistTombstones.has(inputId)
        || deletedPlaylistTombstones.has(saved.playlistId);
      if (!superseded && !tombstoned) {
        playlistLandedSeqById.set(inputId, seq);
        if (saved.playlistId !== inputId) {
          playlistLandedSeqById.set(saved.playlistId, seq);
          // Alias the save counter onto the saved id so later saves addressed by
          // the backend id continue this seq space instead of restarting at 1.
          if (seq > (playlistSaveSeqById.get(saved.playlistId) ?? 0)) {
            playlistSaveSeqById.set(saved.playlistId, seq);
          }
        }
        playlistsSeq += 1;
        // Re-insert at the backend (name) position: saving keeps the edited/selected playlist
        // in the list with its server-trimmed name and clamped interval.
        set((state) => ({ playlists: upsertPlaylist(state.playlists, saved) }));
      }
      return saved;
    },

    updateSettings: async (partial) => {
      const seq = ++settingsSeq;
      const startChangedSeq = settingsChangedSeq;
      // Cache-limit epoch at write start: a mirror landing after this point
      // postdates this write's verification reads' backend snapshots (a read
      // issued for this write can resolve with a pre-commit snapshot even
      // when the mirror landed before the read was issued), so the read
      // guards below merge the latest confirmed limit whenever this moved.
      const cacheLandedAtWriteStart = settingsCacheLandedSeq;
      // Reserve this write's slot on the global invoke chain SYNCHRONOUSLY
      // at entry — BEFORE the `before` settings read, the patch snapshot,
      // and the optimistic set below, any of which can reenter
      // `updateSettings` (a throwing/per-read-varying getter on the
      // caller's patch or on state, a subscriber answering the optimistic
      // set). Registering only after those reads would let the reentrant
      // write take the earlier chain slot and reach the backend FIRST,
      // inverting call order. The chained callback reads
      // `partialSnapshot` at execution time (microtasks cannot run until
      // this synchronous entry section yields at the `await` below, by
      // which point the snapshot has landed); a snapshot/optimistic-set
      // throw flags `invokeAborted` so the reserved slot resolves without
      // ever invoking — exactly like the pre-reservation code, where the
      // throw happened before registration.
      let partialSnapshot: Partial<AppSettings> = {};
      let invokeAborted = false;
      // The pre-write settings snapshot, read INSIDE the guarded region
      // below (declared here with the chain reservation): an unguarded
      // entry read threw BEFORE the try while this slot was already
      // reserved, and the queued callback then phantom-invoked `{}`.
      let before: AppSettings | null = null;
      const chainedUpdate = settingsUpdateChain.then(() => {
        if (invokeAborted) return undefined;
        // Record backend entry for THIS write seq (see
        // `settingsInvokeEnteredSeq`): `settings://changed` arrivals
        // capture it to tell a write that had already reached the
        // backend at payload generation from a chain-delayed write
        // whose commit lands after it.
        settingsInvokeEnteredSeq = Math.max(settingsInvokeEnteredSeq, seq);
        settingsInvokeInFlightSeq = seq;
        return invoke('settings_update', { settings: partialSnapshot });
      });
      // Clear the in-flight marker when THIS invoke settles (a newer
      // write's entry overwrites it by then and must stand).
      const clearSettingsInvokeInFlight = (): void => {
        if (settingsInvokeInFlightSeq === seq) settingsInvokeInFlightSeq = 0;
      };
      void chainedUpdate.then(clearSettingsInvokeInFlight, clearSettingsInvokeInFlight);
      settingsUpdateChain = chainedUpdate.then(() => undefined, () => undefined);
      // Set once THIS write's `settings_update` invoke has resolved: only
      // then can a catch below be a verification-read failure on a LANDED
      // write (see the superseded intended-check in the catch).
      let updateLanded = false;
      // The ONE snapshot of the caller's patch for this run (see
      // `snapshotSettingsPatch`): read once at entry — inside the try, so a
      // throwing getter still drains the counters below — wire-round-tripped,
      // and used for EVERY downstream read (optimistic apply, invoke,
      // landed-patch tracking, rollback intended-check, synthesis) instead
      // of re-reading the caller's object five times. Stays `{}` when the
      // snapshot read itself threw, which is exactly the vacuous patch the
      // rollback path then reasons about before rethrowing that error.
      // (Declared at entry above, with the chain reservation.)
      try {
        // Counters increment INSIDE the try (with the optimistic spread/set):
        // a throw there (a throwing getter on `partial`/`before`, a throwing
        // subscriber) must still reach the `finally` that decrements them —
        // incremented before the try, such a throw stuck both counters
        // forever (`settingsInFlight`/`settingsWriteRuns` never draining
        // wedges every later write gate and cache converge).
        // Captured before the increment: seed the last-confirmed value only
        // when nothing was in flight at entry (then the local value IS
        // confirmed): a write starting behind another write's optimistic
        // value must roll back to that confirmed value, never to the
        // predecessor's still-unconfirmed optimistic one.
        const nothingInFlightAtEntry = settingsInFlight === 0;
        settingsInFlight++;
        settingsWriteRuns++;
        try {
          // The `before` settings read lives INSIDE this guarded region:
          // a throwing `get().settings` read flags `invokeAborted` below
          // so the already-reserved chain slot resolves without ever
          // phantom-invoking settings_update with the default `{}`.
          before = get().settings;
          if (nothingInFlightAtEntry) { confirmedSettings = before; confirmedSettingsSeq = seq; }
          partialSnapshot = snapshotSettingsPatch(partial);
          // Show the change at once; the backend value replaces it when the write returns.
          if (before) set({ settings: { ...before, ...partialSnapshot } });
        } catch (snapshotError) {
          // The reserved chain slot must not invoke with a patch this
          // write never snapshotted/applied (see the entry reservation):
          // flag the abort before the outer catch's awaits can let the
          // chained callback run, then let the rollback path proceed.
          invokeAborted = true;
          throw snapshotError;
        }
        // Serialized globally: this invoke waits for the previous write's
        // `settings_update` invoke to settle (the optimistic value above is
        // already shown). The chain tail never rejects, so a failed predecessor
        // does not block this write.
        await chainedUpdate;
        updateLanded = true;
        // Track the landed-but-unverified patch: if both verification
        // reads fail, the synthesis below builds on it (and a later
        // chained write's synthesis can merge it — see there).
        landedUnverifiedSettingsPatches.push({ seq, patch: { ...partialSnapshot } });
        const cacheLandedBeforeSuccessRead = settingsCacheLandedSeq;
        const landedBeforeSuccessRead = settingsLandedSeq;
        const settings = await invoke<AppSettings>('settings_get');
        // Shape guard BEFORE any mutation (no confirmed note, no
        // confirmed-seq advance, no patch prune, no publish): a malformed
        // re-read is a read FAILURE, so the catch below runs the rollback
        // re-read / synthesis path exactly like a rejected `settings_get`.
        if (!isValidSettingsValue(settings)) throw new Error('settings_get returned a malformed settings value');
        // A cache-limit mirror (or other fresher settings landing) during this
        // read: the read predates it, so its cache field is stale — merge the
        // latest confirmed limit before noting/publishing, or this read would
        // poison the confirmed rollback target and republish the old limit
        // over the mirror.
        const guardedSettings = guardedSettingsSpread((settingsCacheLandedSeq !== cacheLandedAtWriteStart
          || settingsCacheLandedSeq !== cacheLandedBeforeSuccessRead
          || settingsLandedSeq !== landedBeforeSuccessRead)
          ? withLatestCacheLimit(settings) : settings);
        // This read is backend-confirmed whichever write is latest (like favorites):
        // a superseded success still advances the rollback target to what the
        // backend actually holds, even though only the latest write may publish —
        // but ordered by write seq: a stale read completing after a NEWER write's
        // read must not overwrite that newer confirmed value.
        noteConfirmedSettings(seq, guardedSettings);
        settingsWriteConfirmedSeq = Math.max(settingsWriteConfirmedSeq, seq);
        // This verified read is a full backend snapshot issued after every
        // landed update up to this seq: those patches are accounted for.
        landedUnverifiedSettingsPatches = landedUnverifiedSettingsPatches.filter((p) => p.seq > seq);
        // A newer write is still in flight and will publish the final state.
        // Recheck the landed epoch at publish (not only the cache epoch
        // merged above): a fresher NON-cache settings landing during this
        // read owns the settings now, and this read predates it — publishing
        // would overwrite it with the stale snapshot. Cache-mirror landings
        // bump both seqs together and are excluded (their limit was merged
        // into `guardedSettings` above), mirroring the consumption guard.
        if (seq === settingsSeq
          && (settingsLandedSeq - settingsCacheLandedSeq)
            === (landedBeforeSuccessRead - cacheLandedBeforeSuccessRead)) {
          // Landed epoch bump at publish: a loadAll begun after this write started
          // (seq already captured) must see the confirmed settings as landed during
          // its flight, not land its pre-commit snapshot over them.
          settingsLandedSeq += 1;
          set({ settings: guardedSettings });
        }
      } catch (error) {
        // Set when the rollback re-read proves this write actually landed:
        // `settings_update` succeeded and only the verifying `settings_get`
        // failed, so the write must resolve, not throw a false failure.
        let rollbackShowsIntended = false;
        // Run the intended-check when this write is still latest OR when
        // its `settings_update` already LANDED (`updateLanded`): a newer
        // write may have started while this write's verification read was
        // in flight (after the update landed), and skipping the check then
        // falsely rejects a write that actually landed. The re-read may
        // still RESOLVE this write below when it shows the intended
        // values, but it must not PUBLISH over the newer seq: the publish
        // stays gated on `seq === settingsSeq` after the re-read, and
        // `noteConfirmedSettings` is seq-ordered, so a stale re-read
        // cannot overwrite a newer confirmed value either. (A superseded
        // write whose UPDATE itself failed never landed, so it keeps the
        // no-read/no-publish fast path and simply rejects.)
        if (updateLanded || seq === settingsSeq) {
          // Landed evidence captured BEFORE this re-read advances the
          // confirmed seq itself (see the resolve decision below).
          const confirmedSeqBeforeRollbackRead = settingsWriteConfirmedSeq;
          const landedSeqBeforeRollbackRead = settingsLandedSeq;
          const cacheLandedSeqBeforeRollbackRead = settingsCacheLandedSeq;
          const changedSeqBeforeRollbackRead = settingsChangedSeq;
          const queuedChangedSeqBeforeRollbackRead = queuedSettingsChangedSeq;
          try {
            const settings = await invoke<AppSettings>('settings_get');
            // Shape guard BEFORE any mutation (see the success read): a
            // malformed rollback re-read lands in the inner catch below
            // (synthesis for a landed write / rollback otherwise) instead
            // of advancing the confirmed seq over a garbage value.
            if (!isValidSettingsValue(settings)) throw new Error('settings_get returned a malformed settings value');
            // A cache-limit landing during this re-read: the read predates the
            // backend cache commit, so merge the latest confirmed limit before
            // noting/publishing — verbatim, this stale read would poison
            // `confirmedSettings` with the old limit and publish it over the
            // mirror. (The intended-value match below still runs against the
            // re-read itself: it proves THIS write landed, cache field aside.)
            const cacheLandedDuringRollbackRead = settingsCacheLandedSeq !== cacheLandedAtWriteStart
              || settingsCacheLandedSeq !== cacheLandedSeqBeforeRollbackRead
              || settingsLandedSeq !== landedSeqBeforeRollbackRead;
            const guardedSettings = guardedSettingsSpread(cacheLandedDuringRollbackRead
              ? withLatestCacheLimit(settings) : settings);
            // Seq-ordered like the success read: this rollback read may complete
            // after a newer write's confirmed read and must not overwrite it.
            noteConfirmedSettings(seq, guardedSettings);
            settingsWriteConfirmedSeq = Math.max(settingsWriteConfirmedSeq, seq);
            // The rollback re-read is a full backend snapshot issued after
            // this write's landed update: patches up to this seq are in it.
            landedUnverifiedSettingsPatches = landedUnverifiedSettingsPatches.filter((p) => p.seq > seq);
            // The re-read carries every intended (patched) value: the update
            // landed backend-side and only the first verification read
            // failed — resolve below instead of throwing. Compared against
            // the SANITIZED intended value: the backend stores canonicalized
            // forms (e.g. lowercase `photoSchemeColor`, legacy transition
            // aliases mapped, invalid enums clamped to defaults), so a
            // verbatim compare would falsely reject a landed write, while
            // the re-read itself is already backend-sanitized and compared
            // as-is. (Canonicalizing the re-read too would collapse
            // distinct invalid values onto the same default and falsely
            // resolve a write that never landed.)
            const rollbackValuesMatch = Object.entries(partialSnapshot).every(([key, intended]) => {
              if (intended === undefined) return true;
              // Backend merge ignores non-AppSettings keys, so the re-read
              // can never carry one: comparing it would false-fail a landed
              // write forever. Known keys only.
              if (!KNOWN_APP_SETTINGS_KEYS.has(key)) return true;
              const actual = (settings as unknown as Record<string, unknown>)[key];
              const canonical = canonicalizeSettingsPatchValue(key, intended);
              // A field the wire omits (incl. a caption map whose `toJSON`
              // returns undefined) never reached the backend — the backend
              // kept its old value — so there is no intended value to match:
              // vacuous-true like an explicit undefined, never a compare
              // against the omission sentinel.
              if (canonical === SETTINGS_WIRE_OMITTED) return true;
              // f32-typed fields: the backend wire value is the shortest repr
              // of the stored f32, the canonical intended is that f32 widened
              // to a double — compare `fround` on both sides so `1.2` matches
              // `Math.fround(1.2)` without canonicalizing the re-read (which
              // would collapse distinct invalid values onto the default).
              if (F32_SETTINGS_KEYS.has(key)
                && typeof actual === 'number' && typeof canonical === 'number') {
                return Math.fround(actual) === Math.fround(canonical);
              }
              return jsonValueEqual(actual, canonical);
            });
            // Landed evidence, NOT value-equality alone, decides resolve:
            // - the write's own `settings_update` invoke must have been
            //   ACCEPTED (`updateLanded`). A REJECTED write whose intended
            //   value merely equals the already-stored one (a same-value
            //   hotkey save the backend refused) must still reject — the
            //   stored==intended coincidence proves nothing landed.
            // - a LANDED write that a NEWER write on the same field has
            //   since superseded must still resolve even though the re-read
            //   now shows the newer value, not this write's intended one:
            //   this write landed (and was then overwritten), so rejecting
            //   it would be a false failure.
            // Only a landed write with no superseding evidence needs the
            // canonical value match above. Superseding evidence (all read
            // against state captured BEFORE this re-read, which just
            // advanced `settingsWriteConfirmedSeq` to at least `seq`):
            // a newer local write started (`seq !== settingsSeq`), a
            // confirmed seq already at/past this write (a newer write's
            // read, or a landed `settings://changed` attributed to this
            // seq), a fresher settings landing during the re-read
            // (event/load) that overwrote this write's field afterwards,
            // or a queued external `settings://changed` arrival during
            // this write's flight (another window overwrote the field
            // after this write landed but before the rollback re-read:
            // the arrival is queued, not landed, while this write is in
            // flight, so neither the landed nor the confirmed seq moves —
            // only the changed/queued arrival seqs advance, counted here
            // against both this write's start baseline and the rollback
            // read's start).
            rollbackShowsIntended = updateLanded
              && (rollbackValuesMatch
                || seq !== settingsSeq
                || confirmedSeqBeforeRollbackRead >= seq
                || settingsLandedSeq !== landedSeqBeforeRollbackRead
                // A cache-limit landing after this write started (during the
                // re-read or before it, with the re-read resolving a
                // pre-commit snapshot) is superseding evidence exactly like
                // a landed-settings change: this write landed, then the
                // cache commit superseded its snapshot.
                || settingsCacheLandedSeq !== cacheLandedAtWriteStart
                || settingsCacheLandedSeq !== cacheLandedSeqBeforeRollbackRead
                || queuedSettingsChangedSeq > queuedChangedSeqBeforeRollbackRead
                || settingsChangedSeq !== changedSeqBeforeRollbackRead
                || queuedSettingsChangedSeq > startChangedSeq
                || settingsChangedSeq > startChangedSeq);
            // Recheck AFTER the re-read resolves: a newer write that started while
            // this rollback read was in flight owns the settings now, and publishing
            // this stale rollback would overwrite its (newer) optimistic value.
            // The guarded value (latest cache limit merged when a cache landing
            // raced the read) is what publishes, never the predating snapshot.
            // The landed epoch is rechecked too (excluding cache-mirror
            // bumps, whose limit was merged above): a fresher non-cache
            // landing during the re-read owns the settings now.
            if (seq === settingsSeq
              && (settingsLandedSeq - settingsCacheLandedSeq)
                === (landedSeqBeforeRollbackRead - cacheLandedSeqBeforeRollbackRead)) {
              settingsLandedSeq += 1;
              set({ settings: guardedSettings });
            }
          } catch {
            if (updateLanded) {
              // The backend accepted `settings_update` (persisted Ok is
              // authoritative) and only BOTH verification reads failed:
              // never throw as-if-failed and never rollback-publish the
              // pre-write state over a landed write. Resolve with the
              // intended CANONICAL value noted confirmed instead — the
              // same canonicalization the re-read match above compares
              // against, applied over the last confirmed base.
              rollbackShowsIntended = true;
              const intendedBase = confirmedSettings ?? before;
              if (intendedBase) {
                // Include earlier chained writes' landed patches: this
                // synthesis may run BEFORE an earlier write's own
                // synthesis (its verification reads are still failing
                // slower), and `confirmedSettings` predates that patch —
                // noting this synthesis would then gate the earlier one
                // out and lose its patch from both the published settings
                // and the confirmed rollback target. The tracked
                // landed-but-unverified patches are the base here.
                // Guarded spread: a throwing getter on the (possibly
                // just-returned) base must not escape this rollback catch
                // and mask the original verification failure.
                const intendedSettings: AppSettings = guardedSettingsSpread(withEarlierLandedSettingsPatches(intendedBase, seq));
                for (const [key, intended] of Object.entries(partialSnapshot)) {
                  if (intended === undefined) continue;
                  // Known AppSettings keys only: the backend merge ignores
                  // stray keys, so synthesizing one into the confirmed
                  // settings would poison the rollback target with it.
                  if (!KNOWN_APP_SETTINGS_KEYS.has(key)) continue;
                  const canonical = canonicalizeSettingsPatchValue(key, intended);
                  // Wire-omitted fields (incl. a caption `toJSON` →
                  // undefined) keep the base value: omit the key from the
                  // canonical patch instead of assigning the sentinel.
                  if (canonical === SETTINGS_WIRE_OMITTED) continue;
                  (intendedSettings as unknown as Record<string, unknown>)[key] = canonical;
                }
                // A cache-limit landing during this write predates the base
                // snapshot: merge the latest confirmed limit when this
                // write did not itself patch that field.
                const guardedIntended = guardedSettingsSpread((partialSnapshot as Record<string, unknown>).maxPhotoCacheBytes === undefined
                  && settingsCacheLandedSeq !== cacheLandedAtWriteStart
                  ? withLatestCacheLimit(intendedSettings) : intendedSettings);
                noteConfirmedSettings(seq, guardedIntended);
                // Synthesis-only knowledge must NOT advance
                // `settingsWriteConfirmedSeq`: no backend re-read succeeded.
                // It DOES advance the distinct `settingsSynthesizedSeq`:
                // this write landed backend-side and its intended value is
                // what's published/noted, so a queued external
                // `settings://changed` arrival from BEFORE this write must
                // not publish over it at settle-time consumption (or in the
                // deferred-event landing) — those gates consult BOTH seqs,
                // so synthesis supersedes older arrivals without pretending
                // a verification re-read succeeded.
                settingsSynthesizedSeq = Math.max(settingsSynthesizedSeq, seq);
                // This synthesis (with the earlier landed patches merged
                // above) now accounts for every patch up to this seq.
                landedUnverifiedSettingsPatches = landedUnverifiedSettingsPatches.filter((p) => p.seq > seq);
                // Landed-epoch recheck (excluding cache-mirror bumps, whose
                // limit was merged into `guardedIntended` above): a fresher
                // non-cache landing during the failed rollback re-read owns
                // the settings now — this synthesis must not publish over it.
                if (seq === settingsSeq
                  && (settingsLandedSeq - settingsCacheLandedSeq)
                    === (landedSeqBeforeRollbackRead - cacheLandedSeqBeforeRollbackRead)) {
                  settingsLandedSeq += 1;
                  set({ settings: guardedIntended });
                }
              }
            } else {
              // Both calls failed: publish the last CONFIRMED settings, not this
              // write's (possibly unconfirmed) predecessor optimistic value.
              // Earlier chained writes that DID land (both their reads
              // failed too) belong in that rollback value even when their
              // synthesis has not noted them into `confirmedSettings` yet.
              const rollbackBase = confirmedSettings ?? before;
              const rollbackSettings = rollbackBase ? guardedSettingsSpread(withEarlierLandedSettingsPatches(rollbackBase, seq)) : rollbackBase;
              if (seq === settingsSeq && rollbackSettings) { settingsLandedSeq += 1; set({ settings: rollbackSettings }); }
            }
          }
        }
        if (rollbackShowsIntended) return;
        throw error;
      } finally {
        settingsInFlight--;
        // A `settings://changed` arrived while a write was in flight and was queued
        // instead of dropped. Once the last in-flight write settles, re-read the
        // backend and publish it (above the write's own publish) when the queued
        // arrival is not yet published: newer than this write's start baseline OR
        // newer than the last published settings seq at consumption time. The
        // second comparison covers a last settler that STARTED after the queued
        // arrival (its start baseline already includes it) while its own read
        // raced the broadcast and never published it. The queue is NOT cleared
        // before the re-read completes: if a write started (or a newer event
        // arrived) during the re-read, the queued arrival stays queued for that
        // write's settle / the newer event's landing to reconsume, instead of
        // being dropped with the superseded re-read. Cleared only on publish, or
        // when a newer published seq already covers it.
        try {
        if (settingsInFlight === 0 && queuedSettingsChangedSeq > 0
          && (queuedSettingsChangedSeq > startChangedSeq || queuedSettingsChangedSeq > publishedSettingsSeq)) {
          const consumedSeq = queuedSettingsChangedSeq;
          const consumedPayload = queuedSettingsPayload;
          const consumedCacheSeq = queuedSettingsCacheSeq;
          const consumedInvokeEnteredSeq = queuedSettingsInvokeEnteredSeq;
          const consumedInvokePendingSeq = queuedSettingsInvokePendingSeq;
          const consumedInFlightAtArrival = queuedSettingsInFlightAtArrival;
          const consumedWriteSeq = queuedSettingsWriteSeq;
          const settingsSeqAtConsume = settingsSeq;
          const settingsLandedSeqAtConsume = settingsLandedSeq;
          const settingsCacheLandedSeqAtConsume = settingsCacheLandedSeq;
          // `settingsLandedSeq` belongs in the guard: a `loadAll` publishing
          // its settings snapshot during this consumption re-read bumps it
          // (see the load publishes), and that fresher snapshot must not be
          // overwritten by this older re-read/fallback landing after it.
          // The cache mirror (`landPhotoCacheLimitMirror`) is the one landing
          // that must NOT falsify the guard on its own: it bumps BOTH landed
          // seqs (its cache field is merged into the publish below, and the
          // queued external change is still unconsumed — no later writer or
          // event is guaranteed to reconsume it, so discarding here would
          // strand it until the next write/load/event). Compare the landed
          // seq EXCLUDING mirror bumps: `settingsLandedSeq -
          // settingsCacheLandedSeq` advances only on non-cache landings
          // (every cache landing bumps the two seqs together).
          const stillCurrent = () => settingsSeq === settingsSeqAtConsume
            && settingsChangedSeq === consumedSeq
            && (settingsLandedSeq - settingsCacheLandedSeq)
              === (settingsLandedSeqAtConsume - settingsCacheLandedSeqAtConsume);
          const clearIfOurs = () => {
            if (queuedSettingsChangedSeq === consumedSeq) {
              queuedSettingsChangedSeq = 0;
              queuedSettingsWriteSeq = 0;
              queuedSettingsCacheSeq = 0;
              queuedSettingsInvokeEnteredSeq = 0;
              queuedSettingsInvokePendingSeq = 0;
              queuedSettingsInFlightAtArrival = 0;
              queuedSettingsPayload = null;
            }
          };
          try {
            const settings = await invoke<AppSettings>('settings_get');
            // Shape guard BEFORE any mutation: a malformed re-read is a
            // read failure — it must not clear the queue, bump the landed
            // seq, note confirmed, or publish. Throwing routes to the
            // payload-fallback catch below (stillCurrent-guarded there).
            if (!isValidSettingsValue(settings)) throw new Error('settings_get returned a malformed settings value');
            if (stillCurrent()) {
              clearIfOurs();
              settingsLandedSeq += 1;
              publishedSettingsSeq = Math.max(publishedSettingsSeq, consumedSeq);
              // A cache mirror landing during this re-read is allowed by the
              // guard above, but the read may predate its backend commit:
              // merge the latest confirmed cache limit instead of publishing
              // the stale one over the mirror.
              const guardedSettings = guardedSettingsSpread(settingsCacheLandedSeq !== settingsCacheLandedSeqAtConsume
                ? withLatestCacheLimit(settings) : settings);
              noteConfirmedSettings(settingsSeqAtConsume, guardedSettings);
              set({ settings: guardedSettings });
            } else if (publishedSettingsSeq >= consumedSeq) {
              // A newer landing/write already published past this arrival.
              clearIfOurs();
            }
            // Otherwise leave it queued: the write that started during the re-read
            // reconsumes it from its own finally when it settles.
          } catch {
            // Strict coverage gate: a confirmed/synthesized seq PAST the
            // backend-entry seq captured at the payload's arrival
            // supersedes it when it is either past the arrival's write seq
            // OR a chain-delayed write AT that seq (its invoke was still
            // blocked behind a predecessor invoke pending at arrival, so
            // its commit and read land after the payload was generated —
            // seq-equality must not cover it). Writes already entered at
            // arrival (seq <= the captured entered seq), or above it with
            // no invoke pending at arrival (not chain-delayed), are
            // covered: the payload postdates their backend entry.
            const chainDelayedAtArrival = consumedInvokeEnteredSeq < consumedWriteSeq
              && (consumedInvokePendingSeq !== 0 || consumedInFlightAtArrival > 1);
            const supersededByPostEntryWrite = (settingsWriteConfirmedSeq > consumedInvokeEnteredSeq
              || settingsSynthesizedSeq > consumedInvokeEnteredSeq)
              && (settingsWriteConfirmedSeq > consumedWriteSeq
                || settingsSynthesizedSeq > consumedWriteSeq
                || chainDelayedAtArrival);
            if (stillCurrent() && consumedPayload && isValidSettingsValue(consumedPayload)
              && !supersededByPostEntryWrite) {
              // No write confirmed/synthesized past the arrival's
              // backend-entry seq (see the strict gate above): the payload
              // is the freshest known backend value, so it is the fallback
              // publish. Only when a superseding write truly
              // confirmed/re-read — or landed backend-side with both reads
              // failing, i.e. SYNTHESIZED its intended value without
              // advancing `settingsWriteConfirmedSeq` (the distinct
              // `settingsSynthesizedSeq` gate above) — is the payload stale
              // vs its own published value (the superseded branch below):
              // publishing it would overwrite the synthesized write locally
              // and, via `noteConfirmedSettings`, poison the rollback target
              // with the pre-write payload.
              clearIfOurs();
              settingsLandedSeq += 1;
              publishedSettingsSeq = Math.max(publishedSettingsSeq, consumedSeq);
              // A cache mirror landed after this payload arrived: its cache
              // field predates that commit, so merge the latest confirmed
              // limit instead of republishing the old one over the mirror.
              const payloadToPublish = guardedSettingsSpread(settingsCacheLandedSeq !== consumedCacheSeq
                ? withLatestCacheLimit(consumedPayload) : consumedPayload);
              noteConfirmedSettings(settingsSeqAtConsume, payloadToPublish);
              set({ settings: payloadToPublish });
            } else if (stillCurrent() && consumedPayload) {
              // Superseded fallback — the intervening write ACTUALLY
              // confirmed/re-read or landed-and-synthesized PAST the
              // arrival's backend-entry seq (see the strict gate above;
              // synthesis deliberately does not advance the confirmed seq,
              // hence the distinct synthesized seq), so a merely
              // double-failed intervening write cannot drop this backend
              // change: clear without publishing the stale payload over
              // that confirmed/synthesized value.
              clearIfOurs();
              publishedSettingsSeq = Math.max(publishedSettingsSeq, consumedSeq);
            } else if (publishedSettingsSeq >= consumedSeq) {
              clearIfOurs();
            }
            // Read failed and not superseded by a publish: keep the queue for the
            // next settler to retry instead of losing the arrival.
          }
        }
        } finally {
          // The full run (write + this settle consumption) is over: wake a
          // cache-limit converge deferred while this write was in flight so it
          // can re-read the backend-committed limit now that nothing owns the
          // settings (and a rollback above cannot republish the old limit).
          settingsWriteRuns -= 1;
          notifySettingsWritesIdle();
        }
      }
    },

    exportPlaylists: async (path, contents) => {
      await invoke('playlist_export', { path, contents });
    },
  };
});

export const useWallpaperStore = useAppStore;
