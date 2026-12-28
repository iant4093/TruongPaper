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
} from '../types/ipc';
import { CancelledError, confirmAction, toast } from './feedback';
import { sourceKey } from '../lib/paperFormat';
import { adjustmentWriteKey, propertyWriteKey, wallpaperWrites } from '../lib/writeQueue';
import { removeWallpaperFromDrafts } from './playlistDrafts';

export interface SteamDownloadProgress {
  workshopId: string;
  title: string;
  progressPercent: number;
  state: 'downloading' | 'completed' | 'error';
  error?: string;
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

// A login start can finish loading (or fail) before either window exists. Seed each
// window once, then replay newer events. Ordinary refreshes must respect Dismiss.
function initialPlayback(monitors: MonitorInfo[]) {
  const policyStateByMonitor: Record<string, string> = {};
  const wallpaperErrors: Record<string, WallpaperLoadError> = {};
  for (const { monitorId, policyState, loadError, activeWallpaperId } of monitors) {
    if (policyState) policyStateByMonitor[monitorId] = policyState;
    if (loadError)
      wallpaperErrors[monitorId] = { wallpaperId: activeWallpaperId, message: loadError };
  }
  return { policyStateByMonitor, wallpaperErrors };
}

export function currentWallpaperForMonitor(
  monitor: MonitorInfo | undefined,
  wallpapers: WallpaperItem[],
  photoStatus: PhotoStatus | null,
) {
  const wallpaper = monitor?.activeWallpaperId
    ? wallpapers.find((item) => item.wallpaperId === monitor.activeWallpaperId)
    : undefined;
  const photo =
    monitor &&
    !monitor.activeWallpaperId &&
    monitor.activeSource?.kind !== 'workshop' &&
    monitor.activeSource?.kind !== 'none'
      ? photoStatus?.currentPhotoByMonitor?.[monitor.monitorId]
      : undefined;
  return { wallpaper, photo };
}

export interface LoadOptions {
  light?: boolean;
}

export interface AppState {
  photoStatus: PhotoStatus | null;
  publicCatalog: PublicCatalogAlbum[];
  savedAlbums: SavedAlbum[];
  wallpapers: WallpaperItem[];
  removingWallpaperIds: string[];
  /** False until the first `refreshAll` finishes. */
  loaded: boolean;
  /** The last `refreshAll` failed (cleared by the next success). */
  loadFailed: boolean;
  studioVisible: boolean;
  monitors: MonitorInfo[];
  selectedMonitorId: string | null;
  selectedWallpaperId: string | null;
  selectedPhotoSource: boolean;
  /** Playlist whose details are open (exclusive with the two above). */
  selectedPlaylistId: string | null;
  playlists: Playlist[];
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
  /** Report a failed debounced write and re-sync the library from the backend. */
  recoverFromWriteError: (error: unknown) => Promise<void>;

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
  blacklistAndSkipPhoto: (photoId: string) => Promise<boolean>;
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
  applyMonitorSource: (
    monitorId: string,
    source: WallpaperSource,
    retryWallpaperId?: string | null,
  ) => Promise<void>;
  /** Asks before an Application wallpaper first runs (or after its program changed). False when declined. */
  approveApplication: (wallpaperId: string) => Promise<boolean>;
  updateWallpaperProperty: (
    wallpaperId: string,
    key: string,
    value: string | number | boolean,
  ) => Promise<void>;
  updateWallpaperAdjustments: (
    wallpaperId: string,
    adjustments: UniversalAdjustments,
  ) => Promise<void>;
  /** Local-only optimistic updates (used by PropertyInspector, which invokes the backend itself). */
  setLocalWallpaperProperty: (
    wallpaperId: string,
    key: string,
    value: string | number | boolean,
  ) => void;
  setLocalWallpaperAdjustments: (wallpaperId: string, adjustments: UniversalAdjustments) => void;
  savePreset: (wallpaperId: string, presetName: string) => Promise<WallpaperPreset>;
  applyPreset: (wallpaperId: string, presetId: string) => Promise<void>;
  setPlaybackPaused: (paused: boolean, monitorId?: string) => Promise<void>;
  savePlaylist: (playlist: Playlist) => Promise<Playlist>;
  updateSettings: (partial: Partial<AppSettings>) => Promise<void>;
  exportPlaylists: (path: string, contents: string) => Promise<void>;
}

// Albums and presets live in the backend (`photo_list_albums`, `wallpaper_list_presets`).
/** Older builds kept the Application wallpapers the user agreed to run only here. */
const LEGACY_TRUSTED_APPS_KEY = 'truongpaper.trustedApplications';
/** The tray popover has no confirm dialog; there the backend's refusal is the answer. */
let canAskToRunPrograms = true;

// These localStorage keys are older mirrors, read once to move albums the backend lacks.
const LEGACY_ALBUMS_KEY = 'truongpaper.savedAlbums';
const LEGACY_PRESETS_KEY = 'truongpaper.presets';
const MIGRATED_KEY = 'truongpaper.backendListsMigrated';
const SELECTED_MONITOR_KEY = 'truongpaper.selectedMonitor';
/** Cross-window event keeping Studio and the tray popover on the same display. */
export const SELECTED_MONITOR_EVENT = 'ui://selected-monitor';
/** Counts sign-in attempts so a replaced attempt cannot change the sign-in window. */
let steamLoginRun = 0;
/** Counts wallpaper applies so a slow older one cannot overwrite the display list. */
let applySeq = 0;
/** Counts settings writes so only the newest one may overwrite local settings. */
let settingsSeq = 0;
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

function publishMonitor(monitorId: string | null) {
  if (!monitorId) return; // Preserve the saved choice during a temporary disconnect.
  writeJson(SELECTED_MONITOR_KEY, monitorId);
  try {
    void emit(SELECTED_MONITOR_EVENT, { monitorId }).catch(() => {});
  } catch {
    // Browser preview has no native listener.
  }
}

// A display snapshot can sit behind a slow photo or Library read. Keep playback
// events received in the meantime, without losing refreshed geometry or volume.
function reconcileMonitors(
  before: MonitorInfo[],
  current: MonitorInfo[],
  listed: MonitorInfo[],
  keepPause = false,
) {
  return listed.map((monitor) => {
    const id = monitor.monitorId;
    const live = current.find((m) => m.monitorId === id);
    if (!live) return monitor;
    const old = before.find((m) => m.monitorId === id);
    const next = { ...monitor };
    if (
      old &&
      (old.activeWallpaperId !== live.activeWallpaperId ||
        (old.activeSource !== live.activeSource &&
          sourceKey(old.activeSource) !== sourceKey(live.activeSource)))
    ) {
      next.activeSource = live.activeSource;
      next.activeWallpaperId = live.activeWallpaperId;
      next.loadError = live.loadError;
    } else if (
      monitor.activeWallpaperId === live.activeWallpaperId &&
      old?.loadError !== live.loadError
    ) {
      next.loadError = live.loadError;
    }
    if (keepPause || old?.userPaused !== live.userPaused) next.userPaused = live.userPaused;
    if (wallpaperWrites.hasPending(`monitor-volume:${id}`)) next.volume = live.volume;
    return next;
  });
}

function displaySnapshot(
  previous: AppState,
  state: AppState,
  listed: MonitorInfo[],
  photoStatus: PhotoStatus,
) {
  const monitors = reconcileMonitors(previous.monitors, state.monitors, listed);
  // Span and hotplug can replace an assignment without a wallpaper change event.
  // Keep newer failures and approval prompts for a pending application.
  const playback = !state.loaded
    ? initialPlayback(monitors)
    : {
        wallpaperErrors: Object.fromEntries(
          Object.entries(state.wallpaperErrors).filter(([id, error]) => {
            if (previous.wallpaperErrors[id] !== error) return true;
            const next = monitors.find((m) => m.monitorId === id);
            if (!next) return false;
            const old = state.monitors.find((m) => m.monitorId === id);
            return (
              old?.activeWallpaperId !== error.wallpaperId ||
              (next.activeWallpaperId === error.wallpaperId && !!next.loadError)
            );
          }),
        ),
      };
  return {
    ...playback,
    photoStatus: previous.photoStatus === state.photoStatus ? photoStatus : state.photoStatus,
    monitors,
    selectedMonitorId: monitors.some((m) => m.monitorId === state.selectedMonitorId)
      ? state.selectedMonitorId
      : (monitors[0]?.monitorId ?? null),
  };
}

/** `listed` items that `current` lacks are appended; items already shown keep their local edits. */
export function mergeNewWallpapers(
  current: WallpaperItem[],
  listed: WallpaperItem[],
): WallpaperItem[] {
  const known = new Set(current.map((w) => w.wallpaperId));
  const added = listed.filter((w) => !known.has(w.wallpaperId));
  return added.length > 0 ? [...current, ...added] : current;
}

/** A scan is a complete snapshot. Keep edits and arrivals made during the scan. */
export function reconcileLibrary(
  before: WallpaperItem[],
  current: WallpaperItem[],
  listed: WallpaperItem[],
  writing: ReadonlySet<string> = new Set(),
): WallpaperItem[] {
  const start = new Map(before.map((w) => [w.wallpaperId, w]));
  const live = new Map(current.map((w) => [w.wallpaperId, w]));
  const result: WallpaperItem[] = [];
  for (const fresh of listed) {
    const id = fresh.wallpaperId;
    const local = live.get(id);
    if (!local) {
      if (!start.has(id)) result.push(fresh); // Deleted while the scan ran.
      continue;
    }
    live.delete(id);
    const previous = start.get(id);
    if (!previous || local.projectJson !== previous.projectJson) {
      result.push(local);
      continue;
    }
    const keep = writing.has(id) || writingWallpaper(id);
    result.push({
      ...fresh,
      userProperties:
        keep || previous.userProperties !== local.userProperties
          ? local.userProperties
          : fresh.userProperties,
      adjustments:
        keep || previous.adjustments !== local.adjustments ? local.adjustments : fresh.adjustments,
      isFavorite: previous.isFavorite !== local.isFavorite ? local.isFavorite : fresh.isFavorite,
    });
  }
  for (const item of live.values()) {
    if (
      !start.has(item.wallpaperId) ||
      item.projectJson !== start.get(item.wallpaperId)?.projectJson
    )
      result.push(item);
  }
  return result;
}

function writingWallpaper(id: string) {
  return (
    wallpaperWrites.hasUnsettled(`prop:${id}:`) ||
    wallpaperWrites.hasUnsettled(adjustmentWriteKey(id))
  );
}

function installedDownloads(
  downloads: Record<string, SteamDownloadProgress>,
  items: WallpaperItem[],
) {
  const installed = new Set(items.map((w) => w.workshopId));
  return Object.fromEntries(
    Object.entries(downloads).filter(
      ([id, progress]) => progress.state !== 'completed' || installed.has(id),
    ),
  );
}

export const errorMessage = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** `listed` replaces only the item `id`; every other item keeps its local state. */
export function replaceWallpaper(
  current: WallpaperItem[],
  listed: WallpaperItem[],
  id: string,
): WallpaperItem[] {
  const fresh = listed.find((w) => w.wallpaperId === id);
  if (!fresh) return current;
  return current.some((w) => w.wallpaperId === id)
    ? current.map((w) => (w.wallpaperId === id ? fresh : w))
    : [...current, fresh];
}

/** A cancelled download is dropped, not shown as a failure. */
export const isCancelMessage = (err: unknown) => /^download cancelled/i.test(errorMessage(err));

export function isCancelledDownload(d: { state: string; error?: string | null }): boolean {
  return (
    d.state === 'cancelled' || (d.state === 'error' && /^download cancelled/i.test(d.error ?? ''))
  );
}

/** Keep unread failures and completed downloads whose Library refresh is still in flight. */
export function pruneDownloads<T extends { state: string }>(
  downloads: Record<string, T>,
  refreshing?: WeakSet<T>,
): Record<string, T> {
  return Object.fromEntries(
    Object.entries(downloads).filter(
      ([, d]) => d.state === 'downloading' || d.state === 'error' || refreshing?.has(d),
    ),
  );
}

/** Presets by wallpaper from the backend; one failed list must not break a refresh. */
export function presetsFrom(raw: unknown): Record<string, WallpaperPreset[]> {
  return raw && typeof raw === 'object' ? (raw as Record<string, WallpaperPreset[]>) : {};
}

/**
 * Albums saved by older builds (localStorage only) that the backend does not have.
 * Run once; the keys are then removed.
 */
export function legacyAlbumsToMigrate(local: SavedAlbum[], backend: SavedAlbum[]): SavedAlbum[] {
  const known = new Set(backend.map((a) => a.albumSlug));
  return local.filter((a) => a && typeof a.albumSlug === 'string' && !known.has(a.albumSlug));
}

/** Only one migration runs at a time, however many refreshes start it. */
let migrating: Promise<void> | null = null;

export const useAppStore = create<AppState>((set, get) => {
  let previewRequest = 0;
  let selectionRequest = 0;
  const refreshingDownloads = new WeakSet<SteamDownloadProgress>();
  const refreshPhotoStatus = async () => {
    const photoStatus = await invoke<PhotoStatus>('photo_get_status');
    set({ photoStatus });
  };

  const setSavedAlbums = (savedAlbums: SavedAlbum[]) => set({ savedAlbums });

  /** One-time move of albums kept only in localStorage into the backend. */
  const migrateLegacyLists = (backendAlbums: SavedAlbum[]): Promise<void> => {
    if (migrating) return migrating;
    migrating = runMigration(backendAlbums).finally(() => {
      migrating = null;
    });
    return migrating;
  };
  const runMigration = async (backendAlbums: SavedAlbum[]) => {
    if (readJson<boolean>(MIGRATED_KEY, false)) return;
    const legacy = legacyAlbumsToMigrate(
      readJson<SavedAlbum[]>(LEGACY_ALBUMS_KEY, []),
      backendAlbums,
    );
    let failed = false;
    for (const album of legacy) {
      try {
        await invoke<SavedAlbum>('photo_add_album', {
          urlOrSlug: album.albumSlug,
          displayName: album.displayName,
        });
        if (album.isEnabled === false)
          await invoke('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
      } catch (error) {
        // An album deleted upstream will never succeed, so it must not block the flag.
        if (!/not found/i.test(errorMessage(error))) failed = true; // offline or budget reached: try next launch
      }
    }
    if (failed) return;
    writeJson(MIGRATED_KEY, true);
    // Presets need no import: older builds saved each one through `wallpaper_save_preset`
    // (the backend table) and only mirrored it into localStorage, so the key is a stale copy.
    try {
      if (typeof localStorage !== 'undefined') {
        localStorage.removeItem(LEGACY_ALBUMS_KEY);
        localStorage.removeItem(LEGACY_PRESETS_KEY);
      }
    } catch {
      /* storage unavailable */
    }
    if (legacy.length > 0) {
      try {
        set({ savedAlbums: await invoke<SavedAlbum[]>('photo_list_albums') });
      } catch {
        /* next refresh */
      }
    }
  };

  /** One-time move of the "Run program?" answers kept in localStorage into the backend. */
  const migrateTrustedApplications = async () => {
    let ids: string[];
    try {
      ids = JSON.parse(localStorage.getItem(LEGACY_TRUSTED_APPS_KEY) ?? '[]') as string[];
    } catch {
      return;
    }
    if (!Array.isArray(ids) || ids.length === 0) return;
    for (const wallpaperId of ids) {
      // A wallpaper no longer in the library has nothing to approve.
      try {
        await invoke('wallpaper_approve_application', { wallpaperId });
      } catch {
        /* skipped */
      }
    }
    try {
      localStorage.removeItem(LEGACY_TRUSTED_APPS_KEY);
    } catch {
      /* storage unavailable */
    }
  };

  /** Studio loads everything; the tray popover (`light`) only what it shows. */
  const loadAll = async (light: boolean) => {
    const previous = get();
    if (light) {
      canAskToRunPrograms = false;
      const [photoStatus, monitors, wallpapers, settings] = await Promise.all([
        invoke<PhotoStatus>('photo_get_status'),
        invoke<MonitorInfo[]>('monitors_list'),
        invoke<WallpaperItem[]>('library_list_wallpapers'),
        invoke<AppSettings>('settings_get'),
      ]);
      set((state) => ({
        ...displaySnapshot(previous, state, monitors, photoStatus),
        loaded: true,
        wallpapers,
        settings,
      }));
      return;
    }
    const [
      photoStatus,
      monitors,
      wallpapers,
      settings,
      playlists,
      steamAccount,
      savedAlbums,
      presets,
    ] = await Promise.all([
      invoke<PhotoStatus>('photo_get_status'),
      invoke<MonitorInfo[]>('monitors_list'),
      invoke<WallpaperItem[]>('library_list_wallpapers'),
      invoke<AppSettings>('settings_get'),
      invoke<Playlist[]>('playlist_list').catch(() => [] as Playlist[]),
      invoke<string | null>('steam_account').catch(() => null),
      invoke<SavedAlbum[]>('photo_list_albums').catch(() => null),
      invoke<Record<string, WallpaperPreset[]>>('wallpaper_list_presets').catch(() => null),
    ]);
    set((state) => ({
      ...displaySnapshot(previous, state, monitors, photoStatus),
      loaded: true,
      savedAlbums: savedAlbums ?? state.savedAlbums,
      presetsByWallpaper: presets ? presetsFrom(presets) : state.presetsByWallpaper,
      steamAccount,
      wallpapers,
      selectedWallpaperId: wallpapers.some((w) => w.wallpaperId === state.selectedWallpaperId)
        ? state.selectedWallpaperId
        : null,
      settings,
      playlists,
    }));
    if (savedAlbums) void migrateLegacyLists(savedAlbums);
    void migrateTrustedApplications();
  };

  return {
    photoStatus: null,
    publicCatalog: [],
    savedAlbums: [],
    wallpapers: [],
    removingWallpaperIds: [],
    loaded: false,
    loadFailed: false,
    studioVisible: true,
    monitors: [],
    selectedMonitorId: readSelectedMonitor(),
    selectedWallpaperId: null,
    selectedPhotoSource: false,
    selectedPlaylistId: null,
    playlists: [],
    settings: null,
    systemPowerReasons: [],
    policyStateByMonitor: {},
    presetsByWallpaper: {},
    wallpaperErrors: {},
    diagnosticsByWallpaper: {},
    writeError: null,
    dismissWallpaperError: (monitorId) =>
      set((state) => {
        const { [monitorId]: _dismissed, ...rest } = state.wallpaperErrors;
        return { wallpaperErrors: rest };
      }),
    dismissWriteError: () => set({ writeError: null }),
    recoverFromWriteError: async (error) => {
      set({ writeError: `Could not save the change: ${errorMessage(error)}` });
      try {
        const wallpapers = await invoke<WallpaperItem[]>('library_list_wallpapers');
        set({ wallpapers });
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
    refreshAll: async (options) => {
      try {
        await loadAll(options?.light ?? false);
        // The tray menu and global Next shortcut use a native in-memory selection.
        // Replay the display restored from storage even without a user click.
        publishMonitor(get().selectedMonitorId);
        if (get().loadFailed) set({ loadFailed: false });
      } catch (error) {
        set({ loadFailed: true });
        throw error;
      }
    },

    refreshLive: async () => {
      const previous = get();
      const [photoStatus, monitors] = await Promise.all([
        invoke<PhotoStatus>('photo_get_status'),
        invoke<MonitorInfo[]>('monitors_list'),
      ]);
      const before = get().selectedMonitorId;
      set((state) => displaySnapshot(previous, state, monitors, photoStatus));
      if (before !== get().selectedMonitorId) publishMonitor(get().selectedMonitorId);
    },

    initAppListeners: async (options) => {
      let pendingDisplayUpdates: Array<() => void> | null = [];
      const updateDisplay = (update: () => void) => {
        if (pendingDisplayUpdates) pendingDisplayUpdates.push(update);
        else update();
      };

      const subscriptions: Array<Promise<UnlistenFn>> = [
        listen<boolean>('studio://visibility', ({ payload }) => set({ studioVisible: payload }), {
          target: 'main',
        }),
        listen<WallpaperChangedPayload>('wallpaper://changed', ({ payload }) => {
          const { monitorId, source, currentItem } = payload;
          const wallpaper = currentItem && 'wallpaperId' in currentItem ? currentItem : null;
          const photo = currentItem && 'albumSlug' in currentItem ? currentItem : null;
          updateDisplay(() =>
            set((state) => ({
              wallpaperErrors: Object.fromEntries(
                Object.entries(state.wallpaperErrors).filter(
                  ([id, error]) =>
                    id !== monitorId || (wallpaper && error.wallpaperId === wallpaper.wallpaperId),
                ),
              ),
              monitors: state.monitors.map((m) =>
                m.monitorId === monitorId
                  ? {
                      ...m,
                      activeSource: source,
                      activeWallpaperId: wallpaper?.wallpaperId ?? null,
                      loadError:
                        wallpaper &&
                        state.wallpaperErrors[monitorId]?.wallpaperId === wallpaper.wallpaperId
                          ? state.wallpaperErrors[monitorId].message
                          : undefined,
                    }
                  : m,
              ),
              wallpapers:
                wallpaper && !state.wallpapers.some((w) => w.wallpaperId === wallpaper.wallpaperId)
                  ? [...state.wallpapers, wallpaper]
                  : state.wallpapers,
              photoStatus: state.photoStatus && {
                ...state.photoStatus,
                currentPhotoByMonitor: {
                  ...state.photoStatus.currentPhotoByMonitor,
                  [monitorId]: photo,
                },
              },
            })),
          );
        }),

        listen<WallpaperErrorPayload>('wallpaper://error', ({ payload }) => {
          updateDisplay(() =>
            set((state) => ({
              // Dismiss closes the card. It does not restart the failed player.
              monitors: state.monitors.map((m) =>
                m.monitorId === payload.monitorId &&
                (m.activeWallpaperId === payload.wallpaperId ||
                  (m.activeSource?.kind === 'workshop' &&
                    m.activeSource.wallpaperId === payload.wallpaperId))
                  ? { ...m, loadError: payload.message }
                  : m,
              ),
              wallpaperErrors: {
                ...state.wallpaperErrors,
                [payload.monitorId]: { wallpaperId: payload.wallpaperId, message: payload.message },
              },
            })),
          );
        }),
        // A wallpaper loaded fine on that display, so its error card is stale.
        listen<WallpaperLoadedPayload>('wallpaper://loaded', ({ payload }) => {
          updateDisplay(() =>
            set((state) => {
              const { [payload.monitorId]: card, ...rest } = state.wallpaperErrors;
              const failed = state.monitors.find(
                (m) =>
                  m.monitorId === payload.monitorId &&
                  m.loadError &&
                  m.activeWallpaperId === payload.wallpaperId,
              );
              const clearCard = card?.wallpaperId === payload.wallpaperId;
              if (!failed && !clearCard) return state;
              return {
                wallpaperErrors: clearCard ? rest : state.wallpaperErrors,
                monitors: failed
                  ? state.monitors.map((m) => (m === failed ? { ...m, loadError: undefined } : m))
                  : state.monitors,
              };
            }),
          );
        }),
        // Web, video and application wallpapers cannot span; the backend says so once per load.
        listen<{ monitorId: string; wallpaperId: string | null; message: string }>(
          'wallpaper://span-unsupported',
          (event) => {
            // The backend sends one per display; show the message once per wallpaper.
            const key = event.payload?.wallpaperId ?? '';
            const now = Date.now();
            if (key === lastSpanToast.key && now - lastSpanToast.at < 3000) return;
            lastSpanToast = { key, at: now };
            toast.info("This wallpaper type can't span displays, so it stays on one display.");
          },
        ),
        // Every load reports its own list, so it replaces the previous one (an empty list clears it).
        listen<WallpaperDiagnosticsPayload>('wallpaper://diagnostics', ({ payload }) => {
          if (!payload.wallpaperId) return;
          const wallpaperId = payload.wallpaperId;
          set((state) => {
            const { [wallpaperId]: _old, ...rest } = state.diagnosticsByWallpaper;
            return {
              diagnosticsByWallpaper:
                payload.messages.length > 0 ? { ...rest, [wallpaperId]: payload.messages } : rest,
            };
          });
        }),
        // Another window changed the display; apply it without re-emitting (no echo loop).
        listen<{ monitorId: string }>(SELECTED_MONITOR_EVENT, ({ payload }) => {
          if (!payload?.monitorId || payload.monitorId === get().selectedMonitorId) return;
          writeJson(SELECTED_MONITOR_KEY, payload.monitorId);
          set({ selectedMonitorId: payload.monitorId });
        }),

        // A display was plugged in, unplugged or resized: reload the display list.
        listen('monitors://changed', () => {
          const previous = get().selectedMonitorId;
          void get()
            .refreshLive()
            .then(() => {
              if (get().selectedMonitorId === previous) publishMonitor(previous);
            })
            .catch(() => {});
        }),
        listen<PhotoStatus>('photo-queue://updated', (event) => {
          updateDisplay(() => set({ photoStatus: event.payload }));
        }),
        listen<AppSettings>('settings://changed', ({ payload }) => {
          if (settingsInFlight > 0) return; // the write's own refresh publishes the final state
          updateDisplay(() => set({ settings: payload }));
        }),
        listen<PlaybackPauseChanged>('playback://pause-changed', ({ payload }) => {
          updateDisplay(() =>
            set((state) => ({
              monitors: state.monitors.map((monitor) =>
                payload.monitorId === null || monitor.monitorId === payload.monitorId
                  ? { ...monitor, userPaused: payload.paused }
                  : monitor,
              ),
            })),
          );
        }),

        listen<SteamDownloadProgress>('steam-download://progress', (event) => {
          const prog = event.payload;
          if (isCancelledDownload(prog)) {
            // The user stopped it: forget the card instead of showing a failure.
            set((state) => {
              const { [prog.workshopId]: _gone, ...rest } = state.downloadsById;
              return { downloadsById: rest };
            });
            return;
          }
          const previous = get().downloadsById[prog.workshopId];
          // Whole-percent steps are enough for the bar; skipping the rest avoids re-rendering on every chunk.
          if (
            previous &&
            previous.state === prog.state &&
            Math.floor(previous.progressPercent) === Math.floor(prog.progressPercent)
          )
            return;
          const previewUrl =
            prog.previewUrl ??
            previous?.previewUrl ??
            downloadPreviews.get(prog.workshopId) ??
            null;
          if (prog.state !== 'downloading') downloadPreviews.delete(prog.workshopId);
          const progress = { ...prog, previewUrl };
          if (prog.state === 'completed') refreshingDownloads.add(progress);
          set((state) => ({
            downloadsById: { ...state.downloadsById, [prog.workshopId]: progress },
          }));
          if (prog.state === 'completed') {
            // Add new items and refresh this one (a re-download); other edits in flight stay.
            void Promise.all([
              invoke<WallpaperItem[]>('library_list_wallpapers'),
              invoke<Record<string, WallpaperPreset[]>>('wallpaper_list_presets').catch(() => null),
            ])
              .then(([listed, presets]) =>
                set((state) => {
                  const id = `workshop:${prog.workshopId}`;
                  if (state.downloadsById[prog.workshopId] !== progress) return state;
                  return {
                    wallpapers: replaceWallpaper(
                      mergeNewWallpapers(state.wallpapers, listed),
                      listed,
                      id,
                    ),
                    presetsByWallpaper: presets?.[id]
                      ? { ...state.presetsByWallpaper, [id]: presets[id] }
                      : state.presetsByWallpaper,
                  };
                }),
              )
              .catch(() => {})
              .finally(() => refreshingDownloads.delete(progress));
          }
        }),

        listen<{ matrix: boolean[][] }>('steam-auth://qr-matrix', (event) => {
          // Only the running sign-in may show a QR code, and it never reopens a closed window.
          if (get().steamSigningIn) set({ qrMatrix: event.payload.matrix });
        }),

        listen<Steam2FaPrompt>('steam-auth://need-2fa', (event) => {
          if (get().steamSigningIn) set({ need2Fa: event.payload });
        }),

        listen<{ monitorId: string; state: string }>('policy://state-changed', (event) => {
          updateDisplay(() =>
            set((state) => ({
              policyStateByMonitor: {
                ...state.policyStateByMonitor,
                [event.payload.monitorId]: event.payload.state,
              },
            })),
          );
        }),

        listen<{ kind: 'pause' | 'resume'; reason: string }>('system-power', (event) => {
          // System sleep/lock must not erase the user's explicit pause on resume.
          const { kind, reason } = event.payload;
          set((state) => ({
            systemPowerReasons:
              kind === 'pause'
                ? [...new Set([...state.systemPowerReasons, reason])]
                : state.systemPowerReasons.filter((r) => r !== reason),
          }));
        }),
      ];

      const settled = await Promise.allSettled(subscriptions);
      const unlisteners = settled.flatMap((r) => (r.status === 'fulfilled' ? [r.value] : []));
      const rejected = settled.find((r): r is PromiseRejectedResult => r.status === 'rejected');
      if (rejected) {
        unlisteners.forEach((unlisten) => unlisten());
        throw rejected.reason;
      }
      try {
        await get().refreshAll(options);
        for (const update of pendingDisplayUpdates) update();
        pendingDisplayUpdates = null;
      } catch (error) {
        unlisteners.forEach((unlisten) => unlisten());
        throw error;
      }

      return () => {
        for (const unlisten of unlisteners) {
          unlisten();
        }
      };
    },

    rotateNextPhoto: async (monitorId) => {
      await invoke<PhotoItem>('photo_rotate_next', { monitorId });
      await refreshPhotoStatus();
    },

    triggerPhotoRefill: async () => {
      await invoke('photo_trigger_refill');
    },

    retryPhotoNow: async () => {
      await invoke('photo_retry_now');
      await refreshPhotoStatus();
    },

    fetchPublicCatalog: async () => {
      const publicCatalog = await invoke<PublicCatalogAlbum[]>('photo_fetch_public_catalog');
      set({ publicCatalog });
      return publicCatalog;
    },

    addAlbum: async (urlOrSlug, displayName) => {
      const album = await invoke<SavedAlbum>('photo_add_album', { urlOrSlug, displayName });
      setSavedAlbums([...get().savedAlbums.filter((a) => a.albumSlug !== album.albumSlug), album]);
      return album;
    },

    toggleAlbum: async (albumSlug, enabled) => {
      await invoke('photo_toggle_album', { albumSlug, enabled });
      setSavedAlbums(
        get().savedAlbums.map((a) =>
          a.albumSlug === albumSlug ? { ...a, isEnabled: enabled } : a,
        ),
      );
    },

    removeAlbum: async (albumSlug) => {
      await invoke('photo_remove_album', { albumSlug });
      setSavedAlbums(get().savedAlbums.filter((a) => a.albumSlug !== albumSlug));
    },

    setPhotoFilter: async (mode, featuredOnly) => {
      await invoke('photo_set_filter', { mode, featuredOnly });
      await refreshPhotoStatus();
    },

    setPhotoFavorite: async (photoId, favorite) => {
      await invoke('photo_set_favorite', { photoId, favorite });
      await refreshPhotoStatus();
    },

    applyFavoritePhoto: async (monitorId, photoId) => {
      await invoke('photo_apply_favorite', { monitorId, photoId });
      await refreshPhotoStatus();
    },

    blacklistAndSkipPhoto: async (photoId) => {
      const waiting = await invoke<boolean>('photo_blacklist_and_skip', { photoId });
      await refreshPhotoStatus();
      return waiting;
    },

    setCacheLimit: async (maxBytes) => {
      await invoke('photo_set_cache_limit', { maxBytes });
      await refreshPhotoStatus();
    },

    clearPhotoCache: async () => {
      await invoke('photo_clear_cache');
      await refreshPhotoStatus();
    },

    resetPhotoHistory: async (albumSlug) => {
      await invoke('photo_reset_history', { albumSlug });
      await refreshPhotoStatus();
    },

    inspectWorkshopUrl: async (urlOrId) => {
      const request = ++previewRequest;
      const preview = await invoke<WorkshopPreview>('steam_inspect_url', { urlOrId });
      if (request === previewRequest) set({ inspectedWorkshop: preview });
      return preview;
    },

    closeWorkshopPreview: () => {
      previewRequest++;
      set({ inspectedWorkshop: null });
    },

    cancelWorkshopDownload: async (workshopId) => {
      return (await invoke<boolean>('steam_cancel_download', { urlOrId: workshopId })) !== false;
    },

    downloadWorkshopItem: async (urlOrId, source) => {
      // Finished downloads are hidden by the list, so drop them here to keep the map small.
      // Failures stay until the user retries or dismisses them.
      set((state) => {
        const live = pruneDownloads(state.downloadsById, refreshingDownloads);
        return Object.keys(live).length === Object.keys(state.downloadsById).length
          ? state
          : { downloadsById: live };
      });
      const retried = get().downloadsById[urlOrId]?.previewUrl;
      if (retried) downloadPreviews.set(urlOrId, retried);
      const inspected = get().inspectedWorkshop;
      const isInspected =
        !!inspected &&
        (urlOrId === inspected.workshopId || urlOrId.includes(`id=${inspected.workshopId}`));
      if (isInspected && inspected?.previewUrl) {
        downloadPreviews.set(inspected.workshopId, inspected.previewUrl);
      }
      const chosen = source ?? downloadSources.get(urlOrId);
      if (chosen) {
        downloadSources.set(urlOrId, chosen);
        if (isInspected && inspected) downloadSources.set(inspected.workshopId, chosen);
      }
      await invoke<string>(
        'steam_download_workshop_item',
        chosen ? { urlOrId, source: chosen } : { urlOrId },
      );
    },

    syncLocalSteamFolders: async () => {
      const { wallpapers: before, presetsByWallpaper: previousPresets } = get();
      const writing = new Set(before.map((w) => w.wallpaperId).filter(writingWallpaper));
      const listed = await invoke<WallpaperItem[]>('steam_sync_local_folders');
      const presets = await invoke<Record<string, WallpaperPreset[]>>(
        'wallpaper_list_presets',
      ).catch(() => null);
      set((state) => {
        const wallpapers = reconcileLibrary(before, state.wallpapers, listed, writing);
        // Returning Workshop items can restore more presets for an existing ID.
        // Only saves made during this scan should override the backend's list.
        const presetsByWallpaper = { ...state.presetsByWallpaper };
        for (const [id, restored] of Object.entries(presets ?? {})) {
          const current = presetsByWallpaper[id];
          const previous = previousPresets[id];
          if (!current && previous) continue; // deleted during the scan
          const added = current?.filter((preset) => !previous?.includes(preset)) ?? [];
          presetsByWallpaper[id] = [
            ...restored.filter((preset) => !added.some((p) => p.presetId === preset.presetId)),
            ...added,
          ];
        }
        return {
          presetsByWallpaper,
          wallpapers,
          selectedWallpaperId: wallpapers.some((w) => w.wallpaperId === state.selectedWallpaperId)
            ? state.selectedWallpaperId
            : null,
          downloadsById: installedDownloads(state.downloadsById, wallpapers),
        };
      });
    },

    // --- GGNetwork availability & local import (self-contained) ---
    loadGuestAvailability: async (workshopIds) => {
      const known = get().guestAvailability;
      const wanted = [...new Set(workshopIds)]
        .filter((id) => known[id] !== 'available' && known[id] !== 'unavailable')
        .slice(0, 30);
      if (wanted.length === 0) return;
      try {
        const result = await invoke<Record<string, GuestAvailability>>('steam_guest_availability', {
          workshopIds: wanted,
        });
        set((state) => ({ guestAvailability: { ...state.guestAvailability, ...result } }));
      } catch {
        // The badge is a hint only; a failed check leaves the item unmarked.
      }
    },

    importLocalWallpaper: async (path) => {
      // Opening details (even for the previous selection) takes precedence over a slow copy.
      const request = ++selectionRequest;
      const item = await invoke<WallpaperItem>('library_import_local', { path });
      set((state) => ({
        wallpapers: [...state.wallpapers.filter((w) => w.wallpaperId !== item.wallpaperId), item],
        ...(request === selectionRequest && {
          selectedWallpaperId: item.wallpaperId,
          selectedPhotoSource: false,
          selectedPlaylistId: null,
        }),
      }));
      return item;
    },

    deleteWallpaper: async (wallpaperId) => {
      if (get().removingWallpaperIds.includes(wallpaperId))
        throw new Error('Removal already in progress');
      set((s) => ({ removingWallpaperIds: [...s.removingWallpaperIds, wallpaperId] }));
      try {
        const expectedRevision = get().wallpapers.find((w) => w.wallpaperId === wallpaperId)
          ?.projectJson?.truongpaper?.revision;
        await invoke('library_delete_wallpaper', {
          wallpaperId,
          ...(expectedRevision ? { expectedRevision } : {}),
        });
        removeWallpaperFromDrafts(wallpaperId);
        set((state) => {
          const removed = state.wallpapers.find((w) => w.wallpaperId === wallpaperId);
          const downloadsById = { ...state.downloadsById };
          if (removed?.workshopId && downloadsById[removed.workshopId]?.state === 'completed')
            delete downloadsById[removed.workshopId];
          const presetsByWallpaper = { ...state.presetsByWallpaper };
          delete presetsByWallpaper[wallpaperId];
          return {
            downloadsById,
            presetsByWallpaper,
            wallpapers: state.wallpapers.filter((w) => w.wallpaperId !== wallpaperId),
            playlists: state.playlists.map((p) => {
              const items = p.items.filter(
                (i) => i.kind !== 'workshop' || i.wallpaperId !== wallpaperId,
              );
              return p.items.length === items.length ? p : { ...p, items };
            }),
            selectedWallpaperId:
              state.selectedWallpaperId === wallpaperId ? null : state.selectedWallpaperId,
          };
        });
      } catch (error) {
        const before = get().wallpapers;
        const listed = await invoke<WallpaperItem[]>('library_list_wallpapers').catch(() => null);
        if (listed)
          set((state) => ({ wallpapers: reconcileLibrary(before, state.wallpapers, listed) }));
        throw error;
      } finally {
        set((s) => ({
          removingWallpaperIds: s.removingWallpaperIds.filter((id) => id !== wallpaperId),
        }));
      }
    },

    setWallpaperFavorite: async (wallpaperId, favorite) => {
      const mark = (value: boolean | undefined) =>
        set((state) => ({
          wallpapers: state.wallpapers.map((w) =>
            w.wallpaperId === wallpaperId ? { ...w, isFavorite: value } : w,
          ),
        }));
      const before = get().wallpapers.find((w) => w.wallpaperId === wallpaperId)?.isFavorite;
      mark(favorite);
      try {
        await invoke('library_set_favorite', { wallpaperId, favorite });
      } catch (error) {
        mark(before);
        throw error;
      }
    },

    dismissDownload: (workshopId) =>
      set((state) => {
        const { [workshopId]: _gone, ...rest } = state.downloadsById;
        return { downloadsById: rest };
      }),

    deletePlaylist: async (playlistId) => {
      await invoke('playlist_delete', { playlistId });
      set((state) => ({ playlists: state.playlists.filter((p) => p.playlistId !== playlistId) }));
      // Displays that played it fall back to something else on the backend.
      try {
        const before = get().monitors;
        const monitors = await invoke<MonitorInfo[]>('monitors_list');
        set((state) => ({ monitors: reconcileMonitors(before, state.monitors, monitors) }));
      } catch {
        /* the next refresh will catch up */
      }
    },

    exportBackup: async (path) => {
      await invoke('backup_export', { path });
    },

    importBackup: async (path) => {
      const summary = await invoke<BackupImportSummary>('backup_import', { path });
      await get().refreshAll();
      return summary;
    },

    openSteamAuthModal: () => set({ authModalOpen: true, steamAuthError: null }),
    closeSteamAuthModal: () => {
      const signingIn = get().steamSigningIn;
      steamLoginRun += 1;
      set({
        authModalOpen: false,
        qrMatrix: null,
        need2Fa: null,
        steamAuthError: null,
        steamSigningIn: false,
      });
      // Stop the downloader too, or its refreshed QR codes keep arriving.
      if (signingIn) void invoke('steam_cancel_login').catch(() => {});
    },

    startSteamQrLogin: async () => {
      const run = ++steamLoginRun;
      set({
        qrMatrix: null,
        need2Fa: null,
        authModalOpen: true,
        steamAuthError: null,
        steamSigningIn: true,
      });
      try {
        const account = await invoke<string>('steam_login_qr');
        if (run === steamLoginRun)
          set({
            steamAccount: account,
            steamSigningIn: false,
            authModalOpen: false,
            qrMatrix: null,
          });
      } catch (err) {
        // A newer sign-in or a closed window replaced this run, so its error is stale.
        if (run === steamLoginRun)
          set({ steamAuthError: errorMessage(err), steamSigningIn: false, qrMatrix: null });
      }
    },

    submitSteamCredentials: async (username, password) => {
      const run = ++steamLoginRun;
      set({ need2Fa: null, steamAuthError: null, steamSigningIn: true });
      try {
        const account = await invoke<string>('steam_login_credentials', { username, password });
        if (run === steamLoginRun)
          set({
            steamAccount: account,
            steamSigningIn: false,
            authModalOpen: false,
            need2Fa: null,
          });
      } catch (err) {
        if (run === steamLoginRun)
          set({ steamAuthError: errorMessage(err), steamSigningIn: false, need2Fa: null });
      }
    },

    submitSteam2FaCode: async (code) => {
      try {
        await invoke('steam_submit_2fa_code', { code });
        set({ need2Fa: null, steamAuthError: null });
      } catch (err) {
        set({ steamAuthError: errorMessage(err) });
      }
    },

    steamLogout: async () => {
      await invoke('steam_logout');
      set({ steamAccount: null, steamSigningIn: false });
    },

    selectMonitor: (monitorId) => {
      set({ selectedMonitorId: monitorId });
      publishMonitor(monitorId);
    },
    selectWallpaper: (wallpaperId) => {
      selectionRequest++;
      set({
        selectedWallpaperId: wallpaperId,
        selectedPhotoSource: false,
        selectedPlaylistId: null,
      });
    },
    selectPhotoSource: () => {
      selectionRequest++;
      set({ selectedWallpaperId: null, selectedPhotoSource: true, selectedPlaylistId: null });
    },
    selectPlaylist: (playlistId) => {
      selectionRequest++;
      set({
        selectedWallpaperId: null,
        selectedPhotoSource: false,
        selectedPlaylistId: playlistId,
      });
    },
    playbackNext: async (monitorId) => {
      const monitor = get().monitors.find((m) => m.monitorId === monitorId);
      if (monitor?.activeSource.kind === 'photo_api') {
        await get().rotateNextPhoto(monitorId);
        return;
      }
      await invoke('playback_next', { monitorId });
    },

    approveApplication: async (wallpaperId) => {
      const wallpaper = get().wallpapers.find((w) => w.wallpaperId === wallpaperId);
      // A program that cannot run on this OS is refused by the backend; nothing to approve.
      if (wallpaper?.type !== 'application' || wallpaper.windowsOnly || !canAskToRunPrograms)
        return true;
      if (await invoke<boolean>('wallpaper_application_approved', { wallpaperId })) return true;
      const ok = await confirmAction(
        `Run “${wallpaper.title}”?`,
        'Run program',
        'This wallpaper is a program from the Workshop and runs with your account’s access to files. Only run wallpapers you trust.',
      );
      if (ok) await invoke('wallpaper_approve_application', { wallpaperId });
      return ok;
    },

    applyMonitorSource: async (monitorId, source, retryWallpaperId) => {
      if (source.kind === 'workshop' && !(await get().approveApplication(source.wallpaperId))) {
        throw new CancelledError();
      }
      const seq = ++applySeq;
      const showList = async () => {
        const before = get().monitors;
        const monitors = await invoke<MonitorInfo[]>('monitors_list');
        // An older apply can finish after a newer one; its display list would be stale.
        if (seq !== applySeq) return;
        set((state) => ({ monitors: reconcileMonitors(before, state.monitors, monitors, true) }));
      };
      try {
        await invoke('monitor_apply_wallpaper', {
          monitorId,
          source,
          ...(source.kind === 'playlist' && retryWallpaperId ? { retryWallpaperId } : {}),
        });
      } catch (error) {
        // A failed apply can still have changed a display; show what the backend has now.
        try {
          await showList();
        } catch {
          /* keep the old list */
        }
        throw error;
      }
      await showList();
    },

    updateWallpaperProperty: async (wallpaperId, propKey, propValue) => {
      get().setLocalWallpaperProperty(wallpaperId, propKey, propValue);
      try {
        await wallpaperWrites.schedule(propertyWriteKey(wallpaperId, propKey), () =>
          invoke('monitor_update_property', { wallpaperId, propKey, propValue }),
        );
      } catch (error) {
        await get().recoverFromWriteError(error);
        throw error;
      }
    },

    updateWallpaperAdjustments: async (wallpaperId, adjustments) => {
      get().setLocalWallpaperAdjustments(wallpaperId, adjustments);
      try {
        await wallpaperWrites.schedule(adjustmentWriteKey(wallpaperId), () =>
          invoke('monitor_update_adjustments', { wallpaperId, adjustments }),
        );
      } catch (error) {
        await get().recoverFromWriteError(error);
        throw error;
      }
    },

    setLocalWallpaperProperty: (wallpaperId, propKey, propValue) => {
      set((state) => ({
        wallpapers: state.wallpapers.map((w) =>
          w.wallpaperId === wallpaperId
            ? { ...w, userProperties: { ...w.userProperties, [propKey]: propValue } }
            : w,
        ),
      }));
    },

    setLocalWallpaperAdjustments: (wallpaperId, adjustments) => {
      set((state) => ({
        wallpapers: state.wallpapers.map((w) =>
          w.wallpaperId === wallpaperId ? { ...w, adjustments } : w,
        ),
      }));
    },

    savePreset: async (wallpaperId, presetName) => {
      const preset = await invoke<WallpaperPreset>('wallpaper_save_preset', {
        wallpaperId,
        presetName,
      });
      set((state) => ({
        presetsByWallpaper: {
          ...state.presetsByWallpaper,
          [wallpaperId]: [
            ...(state.presetsByWallpaper[wallpaperId] ?? []).filter(
              (p) => p.presetId !== preset.presetId,
            ),
            preset,
          ],
        },
      }));
      return preset;
    },

    applyPreset: async (wallpaperId, presetId) => {
      await invoke('wallpaper_apply_preset', { wallpaperId, presetId });
      const preset = get().presetsByWallpaper[wallpaperId]?.find((p) => p.presetId === presetId);
      if (preset) {
        set((state) => ({
          wallpapers: state.wallpapers.map((w) =>
            w.wallpaperId === wallpaperId
              ? { ...w, userProperties: { ...preset.properties }, adjustments: preset.adjustments }
              : w,
          ),
        }));
      } else {
        // Not in the local list: take the applied values from the backend instead.
        const listed = await invoke<WallpaperItem[]>('library_list_wallpapers');
        set((state) => ({ wallpapers: replaceWallpaper(state.wallpapers, listed, wallpaperId) }));
      }
    },

    setPlaybackPaused: async (paused, monitorId) => {
      await invoke('playback_set_paused', { monitorId, paused });
    },

    savePlaylist: async (playlist) => {
      const { removingWallpaperIds } = get();
      if (
        playlist.items.some(
          (item) => item.kind === 'workshop' && removingWallpaperIds.includes(item.wallpaperId),
        )
      ) {
        throw new Error('Wait for wallpaper removal to finish before saving this playlist.');
      }
      const saved = await invoke<Playlist>('playlist_save', { playlist });
      set((state) => ({
        playlists: [...state.playlists.filter((p) => p.playlistId !== saved.playlistId), saved],
      }));
      return saved;
    },

    updateSettings: async (partial) => {
      const seq = ++settingsSeq;
      settingsInFlight++;
      const before = get().settings;
      // Show the change at once; the backend value replaces it when the write returns.
      if (before) set({ settings: { ...before, ...partial } });
      try {
        await invoke('settings_update', { settings: partial });
        const settings = await invoke<AppSettings>('settings_get');
        // A newer write is still in flight and will publish the final state.
        if (seq === settingsSeq) set({ settings });
      } catch (error) {
        if (seq === settingsSeq) {
          try {
            set({ settings: await invoke<AppSettings>('settings_get') });
          } catch {
            if (before)
              set({ settings: before }); /* both calls failed: show the last known value */
          }
        }
        throw error;
      } finally {
        settingsInFlight--;
      }
    },

    exportPlaylists: async (path, contents) => {
      await invoke('playlist_export', { path, contents });
    },
  };
});

export const useWallpaperStore = useAppStore;
