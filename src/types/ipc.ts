// src/types/ipc.ts

export type FilterMode = 'all' | 'featured' | 'albums';
export type WallpaperType = 'photo' | 'scene' | 'video' | 'web' | 'application';
export type FitMode = 'fill' | 'fit_blur' | 'fit_black' | 'stretch';
/** Includes the legacy spellings the backend renderer still parses (`smooth_crossfade`, `liquid_glass_morph`). */
export type TransitionType = 'crossfade' | 'smooth_crossfade' | 'blur_dissolve' | 'liquid_glass' | 'liquid_glass_morph';

export interface RuntimeMemoryUsage {
  residentBytes: number;
}

export interface PhotoItem {
  id: string;
  albumSlug: string;
  albumUrl: string;
  filePath: string;
  width: number | null;
  height: number | null;
  bytes: number;
  featured: boolean;
  isFavorite: boolean;
  downloadedAt: number;
  lastShownAt: number | null;
}

export interface SavedAlbum {
  albumSlug: string;
  displayName: string;
  albumUrl: string;
  isEnabled: boolean;
  /** Backend sends `null` (not absent) when the album has no known cover/count. */
  coverThumbnailUrl?: string | null;
  imageCount?: number | null;
  addedAt: number;
}

export interface PublicCatalogAlbum {
  albumId: string;
  type: 'photo';
  title: string;
  description: string;
  category: string;
  imageCount: number;
  coverImageUrl: string;
  coverThumbnailUrl: string;
  coverBlurhash: string;
  slug: string;
}

export interface PhotoStatus {
  filterMode: FilterMode;
  featuredOnly: boolean;
  /** Raw persisted featured-only preference (unlike the derived `featuredOnly`,
   *  which the filter mode forces). Optional for back-compat with older backends.
   *  The backend serializes it camelCase (`featuredOnlyPersisted`); the snake_case
   *  alias is kept for callers/tests addressing the persisted field by its
   *  backend name. The store passes the status through unchanged either way. */
  featuredOnlyPersisted?: boolean;
  featured_only_persisted?: boolean;
  unusedQueue: PhotoItem[];
  favoritePhotos: PhotoItem[];
  currentPhotoByMonitor: Record<string, PhotoItem | null>;
  cachedBytes: number;
  maxCacheBytes: number;
  historyCount: number;
  blacklistCount: number;
  isRefilling: boolean;
  rateLimitRemaining: number;
  offline: boolean;
  showingCachedOnly: boolean;
  /** New photos downloaded today, and the daily limit. */
  downloadsToday?: number;
  downloadsPerDay?: number;
  /** Known album titles, `slug -> title`. */
  albumTitles?: Record<string, string>;
}

export interface ProjectJsonComboOption {
  label: string;
  value: string | number;
}

export interface ProjectJsonProperty {
  type: 'slider' | 'bool' | 'color' | 'combo' | 'text' | 'file' | 'scenetexture' | 'directory' | 'group' | 'groupend' | 'title' | 'textinput' | 'divider' | 'image' | 'usershortcut';
  text?: string;
  value?: string | number | boolean;
  order?: number;
  min?: number;
  max?: number;
  step?: number;
  fraction?: boolean;
  precision?: number;
  options?: ProjectJsonComboOption[];
  condition?: string;
  /** `image` entries: the image path/URL and its alignment. */
  image?: string;
  url?: string;
  alignment?: string;
  /** `divider` entries: rule style and tint. */
  style?: string;
  color?: string;
  hue?: number;
  /** `text` entries: alert style. */
  alerttype?: string;
  /** `file`/`directory` entries: picker file filter / mode. */
  fileType?: string;
  mode?: string;
}

/**
 * The backend forwards the raw `project.json` document (`{}` when unreadable), so every
 * field the file does not guarantee is optional and `type` is a plain string — the
 * normalized `WallpaperItem.type` is the field views should branch on.
 */
export interface ProjectJsonSchema {
  title?: string;
  type?: string;
  file?: string;
  preview?: string;
  description?: string;
  tags?: string[];
  workshopid?: string | number;
  general?: {
    supportsaudioprocessing?: boolean;
    properties?: Record<string, ProjectJsonProperty>;
    localization?: Record<string, Record<string, string>>;
  };
}

export interface UniversalAdjustments {
  volume: number;         // 0.0 .. 1.0
  muted: boolean;
  audioSensitivity: number; // 0.0 .. 5.0
  playbackSpeed: number;  // 0.1 .. 2.0
  fitMode: FitMode;
  zoom: number;           // 0.5 .. 2.0
  offsetX: number;        // -1.0 .. 1.0
  offsetY: number;        // -1.0 .. 1.0
  brightness: number;     // -0.5 .. 0.5 (default 0.0)
  contrast: number;       // 0.5 .. 2.0  (default 1.0)
  saturation: number;     // 0.0 .. 2.0  (default 1.0)
  hueShift: number;       // -3.14159 .. 3.14159 (default 0.0)
}

export interface WallpaperItem {
  wallpaperId: string;    // "workshop:<id>" or "local:<hash>"
  workshopId?: string;
  title: string;
  type: WallpaperType;
  previewPath: string;
  installDir: string;
  bytes: number;
  audioReactive: boolean;
  windowsOnly: boolean;
  projectJson: ProjectJsonSchema;
  userProperties: Record<string, string | number | boolean>;
  adjustments: UniversalAdjustments;
  /** Starred by the user (`library_set_favorite`). */
  isFavorite?: boolean;
}

export interface BackupSummary {
  settings: boolean;
  hotkeysSkipped: boolean;
  autostartSkipped?: boolean;
  refreshFailures: string[];
  playlists: number;
  favorites: number;
  wallpapers: number;
  missingWorkshopIds: string[];
}

export interface WallpaperPreset {
  presetId: string;
  wallpaperId: string;
  name: string;
  properties: Record<string, string | number | boolean>;
  adjustments: UniversalAdjustments;
}

export type WorkshopDownloadSource = 'steam' | 'ggnetwork';
export type GuestAvailability = 'available' | 'unavailable' | 'unknown';
export type GuestAvailabilityMap = Record<string, GuestAvailability>;

export type WorkshopSort = 'trending' | 'most_subscribed' | 'newest' | 'top_rated';
export interface WorkshopBrowseQuery {
  search: string;
  sort: WorkshopSort;
  page: number;
  days: number;
  tags: string[];
}
export interface WorkshopBrowseItem extends WorkshopPreview {
  author: string;
  subscribers: number;
  rating: number;
}
export interface WorkshopBrowsePage {
  items: WorkshopBrowseItem[];
  page: number;
  totalPages: number;
  totalItems: number;
  tagGroups: Array<{name: string; tags: Array<{tag: string; label: string}>}>;
}

export interface WorkshopPreview {
  workshopId: string;
  title: string;
  description: string;
  previewUrl: string;
  fileSizeBytes: number;
  tags: string[];
  timeUpdated: number;
}

export interface MonitorInfo {
  monitorId: string;
  name: string;
  width: number;
  height: number;
  scaleFactor: number;
  /** Always sent by the backend; this is what the `display_native` fps cap resolves to. */
  refreshRateHz: number;
  isPrimary: boolean;
  isPortrait: boolean;
  userPaused: boolean;
  /** Smart Pause state ('playing' | 'paused_fullscreen' | ...); seeds the policy badge at load. */
  policyState?: string;
  activeSource: WallpaperSource;
  activeWallpaperId: string | null;
  /** Per-display output volume 0..1 (multiplies the wallpaper's own volume); omitted = 1. */
  volume?: number;
  /** Routed span-source monitor id while spanning (backend evidence); omitted otherwise. */
  spanSourceId?: string;
}

export interface PlaybackPauseChanged {
  monitorId: string | null;
  paused: boolean;
}

export type WallpaperSource =
  | { kind: 'photo_api' }
  | { kind: 'workshop'; wallpaperId: string }
  | { kind: 'playlist'; playlistId: string }
  /** No TruongPaper wallpaper: the display shows the system wallpaper. */
  | { kind: 'none' };

export interface Playlist {
  playlistId: string;
  name: string;
  mode: 'photos_only' | 'workshop_only' | 'mixed';
  /** `0` = never (manual only), preserved by the backend; other values clamp to 10..86400. */
  intervalSeconds: number;
  items: Array<{ kind: 'photo_api_draw' } | { kind: 'workshop'; wallpaperId: string }>;
  /** Own photo transition; absent follows the Photography setting. */
  transition?: PlaylistTransition;
}

export interface PlaylistTransition {
  type: TransitionType;
  durationSeconds: number;
}

export interface AppSettings {
  rotationIntervalSeconds: number;
  transitionType: TransitionType;
  transitionDurationSeconds: number;
  skipMismatchedOrientation: boolean;
  defaultFitMode: FitMode;
  exhaustionAutoReset: boolean;
  maxPhotoCacheBytes: number;
  fpsCap: 30 | 60 | 120 | 'display_native';
  qualityPreset: 'low' | 'medium' | 'high' | 'ultra';
  pauseOnFullscreen: boolean;
  pauseOnMaximized: boolean;
  batteryPolicy: 'continue_playing' | 'pause_animations' | 'switch_to_photo';
  launchAtLogin: boolean;
  syncLockScreen: boolean;
  multiMonitorMode: 'independent' | 'span' | 'clone';
  /** Global shortcut (Tauri accelerator, e.g. `CmdOrCtrl+Alt+Right`) for Next wallpaper; empty = disabled. */
  nextHotkey: string;
  /** Global shortcut for Pause / Resume all displays; empty = disabled. */
  pauseHotkey: string;
  /** GPU for photos and scenes: `auto` (default: the displays' GPU), `integrated`, `dedicated` or `adapter:<name>`. */
  renderGpu: string;
  /** Windows: the primary display's wallpaper sets the accent color from its scheme color. */
  adjustWindowsColor?: boolean;
  /** New photos downloaded per day (1-50, default 48; 0 = unlimited); rotation reuses photos already on disk. */
  photoDownloadsPerDay?: number;
  /** Photo caption: clock and date (bottom left). */
  photoShowTime?: boolean;
  /** Photo caption: album name (bottom right). */
  photoShowAlbum?: boolean;
  /** Photo caption: camera settings from EXIF (bottom right). */
  photoShowExif?: boolean;
  /** Photo caption per display (`monitorId -> parts`); displays without an entry use the three above. */
  photoCaptionByMonitor?: Record<string, PhotoCaptionParts>;
  /** Windows accent color while the primary display shows photos: `''` leaves it alone, `'auto'` matches each photo, or `#rrggbb`. */
  photoSchemeColor?: string;
}

/** Which parts of the photo caption one display shows. */
export interface PhotoCaptionParts {
  time: boolean;
  album: boolean;
  exif: boolean;
}

/** A GPU the desktop renderer can use (`gpu_list_adapters`). */
export interface GpuAdapterInfo {
  name: string;
  kind: 'integrated' | 'dedicated' | 'other';
  inUse: boolean;
  /** The GPU `auto` picks: the one driving the displays. */
  recommended?: boolean;
}

// ---------------------------------------------------------------------------
// Tauri v2 IPC command & event registry (single source of truth for the
// frontend, the browser-preview mock and the contract tests).
// ---------------------------------------------------------------------------

export const IPC_COMMANDS = [
  // Photo API & Cache
  'photo_get_status',
  'photo_fetch_public_catalog',
  'photo_rotate_next',
  'photo_trigger_refill',
  'photo_retry_now',
  'photo_add_album',
  'photo_list_albums',
  'photo_toggle_album',
  'photo_remove_album',
  'photo_set_filter',
  'photo_set_favorite',
  'photo_apply_favorite',
  'photo_blacklist_and_skip',
  'photo_set_cache_limit',
  'photo_clear_cache',
  'photo_reset_history',
  // Steam Workshop & Wallpaper Engine
  'steam_browse_workshop',
  'steam_guest_availability',
  'steam_inspect_url',
  'steam_download_workshop_item',
  'steam_login_qr',
  'steam_login_credentials',
  'steam_submit_2fa_code',
  'steam_logout',
  'steam_cancel_login',
  'steam_cancel_download',
  'steam_account',
  'steam_sync_local_folders',
  'library_list_wallpapers',
  'library_import_local',
  'library_delete_wallpaper',
  'library_set_favorite',
  // Monitor, Playback & Property Customization
  'monitors_list',
  'monitor_apply_wallpaper',
  'wallpaper_set_lock_screen',
  'monitor_update_property',
  'monitor_update_adjustments',
  'wallpaper_save_preset',
  'wallpaper_apply_preset',
  'wallpaper_list_presets',
  'playback_set_paused',
  'playback_next',
  'monitor_set_volume',
  'application_is_trusted',
  'application_fingerprint',
  'application_set_trusted',
  // Playlists, Auto-Updater & Global Settings
  'playlist_list',
  'playlist_save',
  'playlist_delete',
  'settings_get',
  'settings_update',
  'gpu_list_adapters',
  'update_feed_status',
  'runtime_shutdown_for_update',
  'restart_app_after_update',
  'runtime_get_memory_usage',
  'tray_is_reopenable',
  'backup_export',
  'backup_import',
  'playlist_export',
] as const;

export type IpcCommand = (typeof IPC_COMMANDS)[number];

/**
 * Rust → frontend event channels, with one direction exception:
 * `ui://selected-monitor` is FRONTEND-emitted — windows broadcast their
 * selection to each other and the backend listener in `controls.rs`
 * applies/persists it (it is not a Rust-originated event).
 */
export const IPC_EVENTS = [
  'wallpaper://changed',
  'photo-queue://updated',
  'settings://changed',
  'steam-download://progress',
  'steam-auth://qr-matrix',
  'steam-auth://need-2fa',
  'policy://state-changed',
  'wallpaper://error',
  'wallpaper://diagnostics',
  'playback://pause-changed',
  'system-power',
  'wallpaper://loaded',
  'wallpaper://span-unsupported',
  'monitors://changed',
  'ui://selected-monitor',
] as const;

export type IpcEvent = (typeof IPC_EVENTS)[number];

/** Payload of `wallpaper://span-unsupported`. */
export interface SpanUnsupportedPayload {
  monitorId: string;
  wallpaperId: string | null;
  message: string;
}

export type PolicyState =
  | 'playing'
  | 'paused_fullscreen'
  | 'paused_maximized'
  | 'paused_battery'
  | 'paused_display_sleep';

export interface WallpaperChangedPayload {
  monitorId: string;
  source: WallpaperSource;
  currentItem: WallpaperItem | PhotoItem | null;
  transitionUsed: TransitionType;
}

export interface WallpaperErrorPayload {
  monitorId: string;
  wallpaperId: string | null;
  message: string;
}

/** A wallpaper finished loading on a display (clears that display's error card). */
export interface WallpaperLoadedPayload {
  monitorId: string;
  wallpaperId: string | null;
}

/** Result of `backup_import`. */
export interface BackupImportSummary {
  settings: boolean;
  hotkeysSkipped: boolean;
  autostartSkipped?: boolean;
  refreshFailures: string[];
  playlists: number;
  favorites: number;
  wallpapers: number;
  missingWorkshopIds: string[];
}

export interface WallpaperDiagnosticsPayload {
  monitorId: string;
  wallpaperId: string | null;
  messages: string[];
}

export interface SystemPowerPayload {
  kind: 'pause' | 'resume';
  reason: 'sleep' | 'display' | 'lock' | 'console_disconnect' | 'remote_disconnect';
}

/** Payload of `steam-download://progress` (`SteamDownloadProgress` in Rust `models.rs`). */
export interface SteamDownloadProgress {
  workshopId: string;
  title: string;
  progressPercent: number;
  state: 'downloading' | 'completed' | 'error' | 'cancelled';
  error?: string;
}

/** Payload of `steam-auth://qr-matrix` (`QrMatrixPayload` in Rust `models.rs`). */
export interface QrMatrixPayload {
  matrix: boolean[][];
}

/** Payload of `steam-auth://need-2fa` (`Need2FaPayload` in Rust `models.rs`). */
export interface Need2FaPayload {
  kind: 'totp' | 'email';
  prompt: string;
}

/** Payload of `policy://state-changed` (`PolicyStatePayload` in Rust `models.rs`). */
export interface PolicyStatePayload {
  monitorId: string;
  state: PolicyState;
}
