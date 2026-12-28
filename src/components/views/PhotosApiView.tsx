// src/components/views/PhotosApiView.tsx
// View 1: "Ian's Photos API" Studio View
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open as openExternal } from '@tauri-apps/plugin-shell';
import { AnimatePresence, motion } from 'framer-motion';
import {
  BookOpen,
  ExternalLink,
  EyeOff,
  Heart,
  History,
  Plus,
  RefreshCw,
  SkipForward,
  Trash2,
  Monitor as MonitorIcon,
} from 'lucide-react';
import { useAppStore } from '../../store/useAppStore';
import { confirmAction, toast } from '../../store/feedback';
import { WriteQueue } from '../../lib/writeQueue';
import { parseImportLink } from '../../lib/importLinks';
import {
  ALL_DISPLAYS,
  captionFor,
  captionOverrides,
  captionPatch,
  followDefaultCaptionPatch,
  hasOwnCaption,
} from '../../lib/photoCaption';
import {
  FIT_MODE_HINT,
  FIT_MODE_LABEL,
  GB,
  MB,
  OFFLINE_NOTICE,
  PHOTO_POOL_OPTIONS,
  PHOTO_ROTATION_INTERVALS,
  formatBytes,
  offlinePhotosForDisplay,
  photoAlbumTitle,
  photosForDisplay,
  photoPreviewSrc,
  plural,
  safeAlbumUrl,
} from '../../lib/paperFormat';
import type {
  AppSettings,
  FitMode,
  MonitorInfo,
  PhotoCaptionParts,
  PhotoItem,
} from '../../types/ipc';
import { Badge, SectionTitle, SegmentedControl, ToggleRow, ViewHeader } from '../ui';
import { Thumb, cardGrid } from '../Thumb';
import { Dropdown } from '../Dropdown';
import { ColorPicker, normalizeHex } from '../ColorPicker';
import { isWindowsPlatform } from '../WindowControls';
import { PhotoTransitionControls } from '../SourceDetails';

const MIN_CACHE = 100 * MB;
const MAX_CACHE = 10 * GB;

/** New photo downloads per day; `0` is unlimited. */
const DEFAULT_PHOTO_DOWNLOADS_PER_DAY = 48;

const DOWNLOADS_PER_DAY = [
  [1, '1 a day'],
  [3, '3 a day'],
  [10, '10 a day'],
  [25, '25 a day'],
  [48, '48 a day'],
  [0, 'Unlimited'],
] as const;

const photoDims = (p: PhotoItem) =>
  p.width && p.height ? `${p.width} × ${p.height}` : 'High-quality JPEG';

/** Album titles from the latest photo status (read where a tile renders). */
const photoAlbumName = (photo: PhotoItem) =>
  photoAlbumTitle(photo, useAppStore.getState().photoStatus?.albumTitles);

const PhotoBadges: React.FC<{ photo: PhotoItem }> = ({ photo }) => (
  <div className="photo-badges" title={photoAlbumName(photo)}>
    <Badge>{photoAlbumName(photo)}</Badge>
    {photo.featured && <Badge tone="warn">Featured</Badge>}
  </div>
);

/** Photo status events replace every photo object, so compare by what the tile shows. */
const PhotoTileMedia = React.memo(
  ({ photo }: { photo: PhotoItem }) => (
    <>
      <Thumb
        src={photoPreviewSrc(photo, 'tile')}
        alt={photoAlbumName(photo)}
        height={112}
        lazy
        contain
      />
      <PhotoBadges photo={photo} />
      <div className="photo-meta">
        {photoDims(photo)} · {formatBytes(photo.bytes)}
      </div>
    </>
  ),
  (a, b) =>
    a.photo.id === b.photo.id &&
    a.photo.featured === b.photo.featured &&
    a.photo.bytes === b.photo.bytes &&
    a.photo.albumSlug === b.photo.albumSlug,
);

const PhotoTile: React.FC<{ photo: PhotoItem; children: React.ReactNode }> = ({
  photo,
  children,
}) => (
  <article className="card photo-tile">
    <PhotoTileMedia photo={photo} />
    <div className="photo-actions">{children}</div>
  </article>
);

/** "On the wallpaper": the caption parts, for every display or one display at a time. */
export const CaptionControls: React.FC<{
  settings: AppSettings | null;
  monitors: MonitorInfo[];
  onChange: (patch: Partial<AppSettings>) => void;
}> = ({ settings, monitors, onChange }) => {
  const [scope, setScope] = useState<string | null>(null);
  // A display that was unplugged falls back to "All displays".
  const soleOverride =
    monitors.length === 1 && hasOwnCaption(settings, monitors[0].monitorId)
      ? monitors[0].monitorId
      : undefined;
  const current =
    scope === ALL_DISPLAYS ||
    (scope && (monitors.length > 1 || soleOverride) && monitors.some((m) => m.monitorId === scope))
      ? scope
      : (soleOverride ?? ALL_DISPLAYS);
  const parts = captionFor(settings, current);
  const own = hasOwnCaption(settings, current);
  const nameOf = (id: string) => monitors.find((m) => m.monitorId === id)?.name;
  const withOwn = Object.keys(captionOverrides(settings))
    .map(nameOf)
    .filter((n): n is string => !!n);
  const toggle = (part: keyof PhotoCaptionParts, label: string, description?: string) => (
    <ToggleRow
      label={label}
      description={description}
      checked={parts[part]}
      onChange={(next) => onChange(captionPatch(settings, current, part, next))}
    />
  );
  return (
    <>
      <div style={{ fontSize: 13, fontWeight: 600, margin: '14px 0 4px' }}>On the wallpaper</div>
      {(monitors.length > 1 || soleOverride) && (
        <div className="settings-field" style={{ marginBottom: 4 }}>
          <span>Display</span>
          <Dropdown<string>
            label="Caption display"
            value={current}
            options={[
              [ALL_DISPLAYS, 'All displays'] as const,
              ...monitors.map((m) => [m.monitorId, m.name] as const),
            ]}
            onChange={setScope}
          />
          <span className="view-subtitle">
            {current === ALL_DISPLAYS
              ? withOwn.length > 0
                ? `${withOwn.join(', ')} ${withOwn.length === 1 ? 'has its' : 'have their'} own caption.`
                : 'Every display shows the same caption. Pick a display to change only that one.'
              : own
                ? 'This display has its own caption.'
                : 'This display follows All displays until you change something here.'}
          </span>
          {own && (
            <div>
              <button
                type="button"
                className="button"
                style={{ marginTop: 6 }}
                onClick={() => onChange(followDefaultCaptionPatch(settings, current))}
              >
                Use All displays setting
              </button>
            </div>
          )}
        </div>
      )}
      {toggle('time', 'Time and date')}
      {toggle('album', 'Album name')}
      {toggle(
        'exif',
        'Camera settings',
        "Camera, lens, aperture, shutter and ISO from the photo's EXIF.",
      )}
    </>
  );
};

/** Starting color when "Custom color" is picked (the Windows default blue). */
const DEFAULT_PHOTO_SCHEME_COLOR = '#0078D4';

/** Windows: the accent color while the primary display shows photos (they have no scheme color). */
export const PhotoSchemeColorControls: React.FC<{
  settings: AppSettings | null;
  onChange: (patch: Partial<AppSettings>) => void;
}> = ({ settings, onChange }) => {
  const raw = settings?.photoSchemeColor ?? '';
  const custom = normalizeHex(raw);
  const mode = raw === 'auto' ? 'auto' : custom ? 'custom' : '';
  const turnedOff = settings?.adjustWindowsColor === false;
  return (
    <div className="settings-field" style={{ marginTop: 12 }}>
      <span>Windows color</span>
      <Dropdown<string>
        label="Windows color for photos"
        value={mode}
        options={[
          ['', 'Don’t change'],
          ['auto', 'Match each photo'],
          ['custom', 'Custom color'],
        ]}
        onChange={(next) =>
          onChange({
            photoSchemeColor: next === 'custom' ? (custom ?? DEFAULT_PHOTO_SCHEME_COLOR) : next,
          })
        }
      />
      {mode === 'custom' && (
        <ColorPicker
          label="Color"
          value={custom ?? DEFAULT_PHOTO_SCHEME_COLOR}
          onChange={(hex) => onChange({ photoSchemeColor: hex })}
        />
      )}
      <span className="view-subtitle">
        {turnedOff
          ? 'Turned off in Settings › Windows color.'
          : 'The accent color Windows uses while the main display shows photos.'}
      </span>
    </div>
  );
};

/** Long lists show this many tiles first. */
const TILE_PAGE = 60;

const ShowMore: React.FC<{ shown: number; total: number; onMore: () => void }> = ({
  shown,
  total,
  onMore,
}) =>
  total > shown ? (
    <div style={{ marginTop: 10 }}>
      <button type="button" className="button" onClick={onMore}>
        Show more ({total - shown})
      </button>
    </div>
  ) : null;

export const PhotosApiView: React.FC = () => {
  const photoStatus = useAppStore((s) => s.photoStatus);
  const settings = useAppStore((s) => s.settings);
  const savedAlbums = useAppStore((s) => s.savedAlbums);
  const publicCatalog = useAppStore((s) => s.publicCatalog);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const setPhotoFilter = useAppStore((s) => s.setPhotoFilter);
  const fetchPublicCatalog = useAppStore((s) => s.fetchPublicCatalog);
  const addAlbum = useAppStore((s) => s.addAlbum);
  const toggleAlbum = useAppStore((s) => s.toggleAlbum);
  const removeAlbum = useAppStore((s) => s.removeAlbum);
  const rotateNextPhoto = useAppStore((s) => s.rotateNextPhoto);
  const setPhotoFavorite = useAppStore((s) => s.setPhotoFavorite);
  const applyFavoritePhoto = useAppStore((s) => s.applyFavoritePhoto);
  const blacklistAndSkipPhoto = useAppStore((s) => s.blacklistAndSkipPhoto);
  const setCacheLimit = useAppStore((s) => s.setCacheLimit);
  const clearPhotoCache = useAppStore((s) => s.clearPhotoCache);
  const resetPhotoHistory = useAppStore((s) => s.resetPhotoHistory);
  const triggerPhotoRefill = useAppStore((s) => s.triggerPhotoRefill);
  const updateSettings = useAppStore((s) => s.updateSettings);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const retryPhotoNow = useAppStore((s) => s.retryPhotoNow);

  const [catalogOpen, setCatalogOpen] = useState(false);
  const [catalogError, setCatalogError] = useState<string | null>(null);
  const [albumInput, setAlbumInput] = useState('');
  const [albumMsg, setAlbumMsg] = useState<string | null>(null);
  const [cacheDraft, setCacheDraft] = useState<number | null>(null);
  // A counter, so the first action to finish does not re-enable buttons while another still runs.
  const [pendingActions, setPendingActions] = useState(0);
  const photoActionPending = pendingActions > 0;
  const [favoritesShown, setFavoritesShown] = useState(TILE_PAGE);
  const [queueShown, setQueueShown] = useState(TILE_PAGE);
  const favoritesSection = useRef<HTMLElement>(null);
  const catalogSection = useRef<HTMLDivElement>(null);
  const albumField = useRef<HTMLInputElement>(null);

  const mode = photoStatus?.filterMode ?? 'featured';
  const noAlbums = photoStatus?.noAlbumsSelected;
  const featuredOnly = photoStatus?.featuredOnly ?? false;
  const downloadsPerDay =
    settings?.photoDownloadsPerDay ??
    photoStatus?.downloadsPerDay ??
    DEFAULT_PHOTO_DOWNLOADS_PER_DAY;
  const maxCache = photoStatus?.maxCacheBytes ?? settings?.maxPhotoCacheBytes ?? 250 * MB;
  const cached = photoStatus?.cachedBytes ?? 0;
  const storagePercent = Math.min(100, (cached / Math.max(maxCache, 1)) * 100);
  const activeMonitor =
    monitors.find((monitor) => monitor.monitorId === selectedMonitorId) ?? monitors[0];
  const activeMonitorId = activeMonitor?.monitorId;
  const onPhotos = activeMonitor?.activeSource.kind === 'photo_api';
  const playlistDraw =
    activeMonitor?.activeSource.kind === 'playlist' && !activeMonitor.activeWallpaperId;
  const currentPhoto =
    activeMonitorId && (onPhotos || playlistDraw)
      ? photoStatus?.currentPhotoByMonitor?.[activeMonitorId]
      : null;
  const playlistPhoto = playlistDraw && !!currentPhoto;
  const matchOrientation = settings?.skipMismatchedOrientation ?? true;
  const queue = offlinePhotosForDisplay(photoStatus, activeMonitor, matchOrientation);
  // Every saved photo, not only the ones not shown yet: rotation repeats them, also offline.
  // Asked for here only (not sent with every status update), again whenever the status changes.
  const [savedPhotos, setSavedPhotos] = useState<PhotoItem[] | null>(null);
  useEffect(() => {
    let cancelled = false;
    invoke<PhotoItem[]>('photo_list_saved').then(
      (photos) => {
        if (!cancelled) setSavedPhotos(photos);
      },
      () => {
        /* keeps the not-shown-yet list below */
      },
    );
    return () => {
      cancelled = true;
    };
  }, [photoStatus]);
  const saved = savedPhotos
    ? photosForDisplay(savedPhotos, activeMonitor, matchOrientation)
    : queue;
  const notShown = useMemo(
    () => new Set((photoStatus?.unusedQueue ?? []).map((p) => p.id)),
    [photoStatus],
  );
  const favorites = photoStatus?.favoritePhotos ?? [];

  const runPhotoAction = async (action: () => Promise<void>, done?: string) => {
    setPendingActions((n) => n + 1);
    try {
      await action();
      if (done) toast.success(done);
    } catch (error) {
      toast.error(error);
    } finally {
      setPendingActions((n) => n - 1);
    }
  };

  // Keep only the last slider position, including when leaving Photography mid-debounce.
  const [cacheWrites] = useState(() => new WriteQueue(400));
  useEffect(() => () => cacheWrites.flush(), [cacheWrites]);
  const changeCacheLimit = (value: number) => {
    setCacheDraft(value);
    void cacheWrites.schedule('limit', () =>
      setCacheLimit(value)
        .catch((error) => toast.error(error, 'Could not change the storage limit'))
        .finally(() => setCacheDraft((draft) => (draft === value ? null : draft))),
    );
  };

  const openCatalog = async () => {
    const next = !catalogOpen;
    setCatalogOpen(next);
    if (next) {
      setCatalogError(null);
      requestAnimationFrame(() =>
        catalogSection.current?.scrollIntoView?.({ block: 'start', behavior: 'smooth' }),
      );
      try {
        await fetchPublicCatalog();
      } catch (err) {
        setCatalogError(err instanceof Error ? err.message : String(err));
      }
    }
  };

  const useHere = () => {
    if (!activeMonitorId) return;
    void runPhotoAction(
      () => applyMonitorSource(activeMonitorId, { kind: 'photo_api' }),
      `Photos are now on ${activeMonitor?.name ?? 'this display'}`,
    );
  };
  const hide = (photo: PhotoItem) =>
    runPhotoAction(async () => {
      const waiting = await blacklistAndSkipPhoto(photo.id);
      if (waiting) {
        toast.info('Photo hidden. The system wallpaper will show until another photo is ready.');
      } else {
        toast.success(
          'Photo hidden. “Show all photos again” in Storage brings hidden photos back.',
        );
      }
    });
  const clearCache = async () => {
    if (
      !(await confirmAction(
        `Clear ${formatBytes(cached)} of cached photos?`,
        'Clear cache',
        'They will be downloaded again when needed. Favorites stay.',
      ))
    )
      return;
    await runPhotoAction(clearPhotoCache, 'Cache cleared');
  };
  const removeSavedAlbum = async (slug: string, name: string) => {
    if (
      !(await confirmAction(
        `Remove the album “${name}”?`,
        'Remove album',
        'Its photos will no longer be used.',
      ))
    )
      return;
    await runPhotoAction(() => removeAlbum(slug), `Removed ${name}`);
  };

  const submitAlbum = async (e: React.FormEvent) => {
    e.preventDefault();
    const parsed = parseImportLink(albumInput);
    if (!parsed || parsed.kind !== 'photo_album') {
      setAlbumMsg('Enter an iantruongphotography.com album URL or slug');
      return;
    }
    try {
      const saved = await addAlbum(parsed.albumSlug);
      setAlbumMsg(null);
      toast.success(`Saved “${saved.displayName}”`);
      setAlbumInput('');
    } catch (err) {
      setAlbumMsg(err instanceof Error ? err.message : String(err));
    }
  };

  const savedSlugs = new Set(savedAlbums.map((a) => a.albumSlug));
  const displayedCache = cacheDraft ?? maxCache;

  return (
    <div>
      <ViewHeader
        title="Ian Truong Photography"
        subtitle="Photo wallpapers from iantruongphotography.com"
        actions={
          <>
            <button
              type="button"
              className="button"
              onClick={() => favoritesSection.current?.scrollIntoView({ block: 'start' })}
            >
              <Heart size={14} /> Favorites
            </button>
            <button type="button" className="button" onClick={() => void openCatalog()}>
              <BookOpen size={14} /> {catalogOpen ? 'Close catalog' : 'Album catalog'}
            </button>
          </>
        }
      />
      {photoStatus?.offline && (
        <div role="status" className="offline-notice">
          <span>{OFFLINE_NOTICE}</span>
          <button
            type="button"
            className="button"
            onClick={() => void runPhotoAction(retryPhotoNow)}
          >
            Retry now
          </button>
        </div>
      )}

      {/* Current wallpaper comes first: it is what this page is for. */}
      <SectionTitle>Current wallpaper</SectionTitle>
      {!onPhotos && activeMonitorId && (
        <div className="card photo-use-here">
          <MonitorIcon size={16} aria-hidden="true" />
          <span>
            {activeMonitor?.name}{' '}
            {playlistPhoto ? 'is showing a photo from a playlist.' : 'is not showing photos.'}
          </span>
          <button
            type="button"
            className="button button-primary"
            disabled={photoActionPending}
            onClick={useHere}
          >
            {playlistPhoto ? 'Switch to Photos' : 'Use photos here'}
          </button>
        </div>
      )}
      {currentPhoto ? (
        <div className="card photo-current">
          <Thumb
            src={photoPreviewSrc(currentPhoto)}
            alt={photoAlbumName(currentPhoto)}
            height={260}
            contain
            lazy
          />
          <div className="photo-current-details">
            <PhotoBadges photo={currentPhoto} />
            <div className="photo-meta">
              {photoDims(currentPhoto)} · {formatBytes(currentPhoto.bytes)}
            </div>
            <div className="photo-actions">
              <button
                type="button"
                className="button"
                disabled={!activeMonitorId || photoActionPending || noAlbums}
                onClick={() => void runPhotoAction(() => rotateNextPhoto(activeMonitorId))}
              >
                <SkipForward size={14} /> Next photo
              </button>
              <button
                type="button"
                className="button"
                aria-pressed={currentPhoto.isFavorite}
                disabled={photoActionPending}
                onClick={() =>
                  void runPhotoAction(() =>
                    setPhotoFavorite(currentPhoto.id, !currentPhoto.isFavorite),
                  )
                }
              >
                <Heart size={14} fill={currentPhoto.isFavorite ? 'currentColor' : 'none'} />
                {currentPhoto.isFavorite ? 'Favorited' : 'Add to favorites'}
              </button>
              <button
                type="button"
                className="button"
                disabled={photoActionPending}
                onClick={() => void hide(currentPhoto)}
              >
                <EyeOff size={14} /> Hide
              </button>
              <button
                type="button"
                className="button"
                onClick={() => void openExternal(safeAlbumUrl(currentPhoto))}
              >
                <ExternalLink size={14} /> View album
              </button>
            </div>
          </div>
        </div>
      ) : (
        <div className="view-subtitle">
          {onPhotos || playlistDraw
            ? 'Showing the system wallpaper until a photo is ready.'
            : 'No photo on this display yet.'}
        </div>
      )}

      {/* Filter Controls Card */}
      <div className="card" style={{ padding: 16, marginTop: 16 }}>
        <div style={{ fontSize: 13, fontWeight: 600, marginBottom: 10 }}>Photo source</div>
        <SegmentedControl
          value={mode}
          options={PHOTO_POOL_OPTIONS}
          onChange={(next) =>
            void runPhotoAction(() =>
              setPhotoFilter(next, next === 'featured' ? true : featuredOnly),
            )
          }
        />
        {mode === 'albums' && (
          <div style={{ marginTop: 12 }}>
            {noAlbums && (
              <div className="offline-notice" role="status">
                <span>Add or enable a saved album to resume photo rotation.</span>
                <button
                  type="button"
                  className="button"
                  onClick={() => albumField.current?.focus()}
                >
                  Manage albums
                </button>
              </div>
            )}
            <ToggleRow
              label="Featured only"
              checked={featuredOnly}
              onChange={(next) => void runPhotoAction(() => setPhotoFilter('albums', next))}
            />
          </div>
        )}
        <div className="settings-field" style={{ marginTop: 12 }}>
          <span>Change photo every</span>
          <Dropdown<number>
            label="Change photo every"
            value={settings?.rotationIntervalSeconds ?? 1800}
            options={PHOTO_ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const)}
            onChange={(rotationIntervalSeconds) =>
              void runPhotoAction(() => updateSettings({ rotationIntervalSeconds }), 'Saved')
            }
          />
        </div>
        <PhotoTransitionControls />
        <div className="settings-field" style={{ marginTop: 12 }}>
          <span>Photo fit</span>
          <Dropdown<FitMode>
            label="Photo fit"
            value={settings?.defaultFitMode ?? 'fill'}
            options={(Object.keys(FIT_MODE_LABEL) as FitMode[]).map(
              (k) => [k, FIT_MODE_LABEL[k]] as const,
            )}
            onChange={(defaultFitMode) =>
              void runPhotoAction(() => updateSettings({ defaultFitMode }), 'Saved')
            }
          />
          <span className="view-subtitle">{FIT_MODE_HINT[settings?.defaultFitMode ?? 'fill']}</span>
        </div>
        <div style={{ marginTop: 12 }}>
          <ToggleRow
            label="Match display orientation"
            checked={settings?.skipMismatchedOrientation ?? true}
            onChange={(next) =>
              void runPhotoAction(() => updateSettings({ skipMismatchedOrientation: next }))
            }
          />
        </div>
        <CaptionControls
          settings={settings}
          monitors={monitors}
          onChange={(patch) => void runPhotoAction(() => updateSettings(patch))}
        />
        {isWindowsPlatform() && (
          <PhotoSchemeColorControls
            settings={settings}
            onChange={(patch) => void runPhotoAction(() => updateSettings(patch))}
          />
        )}
      </div>

      {/* Storage & history Bar */}
      <SectionTitle>Storage & history</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div
          style={{
            display: 'flex',
            justifyContent: 'space-between',
            fontSize: 13,
            marginBottom: 6,
          }}
        >
          <span>Photo storage</span>
          <span>
            {formatBytes(cached)} / {formatBytes(maxCache)}
          </span>
        </div>
        <div
          role="progressbar"
          aria-label="Photo storage used"
          aria-valuenow={Math.round(storagePercent)}
          aria-valuemin={0}
          aria-valuemax={100}
          style={{
            height: 8,
            borderRadius: 999,
            background: 'rgba(255,255,255,0.12)',
            overflow: 'hidden',
          }}
        >
          <div
            style={{
              width: `${storagePercent}%`,
              height: '100%',
              background: 'linear-gradient(90deg, var(--accent-blue), var(--accent-cyan))',
            }}
          />
        </div>

        <label style={{ display: 'block', fontSize: 13, marginTop: 16 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between' }}>
            <span>Storage limit</span>
            <span>{formatBytes(displayedCache)}</span>
          </div>
          <input
            type="range"
            className="slider"
            aria-label="Storage limit"
            min={MIN_CACHE}
            max={MAX_CACHE}
            step={50 * MB}
            value={displayedCache}
            onChange={(e) => changeCacheLimit(Number(e.target.value))}
          />
        </label>

        <div className="settings-field" style={{ marginTop: 14 }}>
          <span>New photos</span>
          <Dropdown<number>
            label="New photos"
            value={downloadsPerDay}
            options={DOWNLOADS_PER_DAY}
            onChange={(photoDownloadsPerDay) =>
              void runPhotoAction(() => updateSettings({ photoDownloadsPerDay }), 'Saved')
            }
          />
          <span className="view-subtitle">
            {downloadsPerDay
              ? `${photoStatus?.downloadsToday ?? 0} of ${downloadsPerDay} today. Saved photos keep rotating after the limit. Each photo filter and display orientation can download up to 3 matching photos to get started, even over the limit.`
              : 'Every rotation can download a new photo. Unlimited uses more of the photographer’s bandwidth.'}
          </span>
        </div>

        <div style={{ marginTop: 14 }}>
          <ToggleRow
            label="Repeat photos after all are shown"
            description="New downloads can include photos you have seen."
            checked={settings?.exhaustionAutoReset ?? true}
            onChange={(next) =>
              void runPhotoAction(() => updateSettings({ exhaustionAutoReset: next }))
            }
          />
        </div>

        {!!photoStatus?.poolCount && (
          <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 4 }}>
            {photoStatus.poolSavedCount ?? 0} of{' '}
            {plural(photoStatus.poolCount, featuredOnly ? 'featured photo' : 'photo')} saved on this
            computer
            {(photoStatus.poolSavedCount ?? 0) < photoStatus.poolCount && cached >= maxCache * 0.95
              ? '. Raise the storage limit to keep more.'
              : ''}
          </div>
        )}
        <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 12 }}>
          {plural(photoStatus?.historyCount ?? 0, 'photo')} shown,{' '}
          {plural(photoStatus?.blacklistCount ?? 0, 'photo')} hidden
        </div>

        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button
            type="button"
            className="button button-primary"
            disabled={photoStatus?.isRefilling || noAlbums}
            onClick={() =>
              void runPhotoAction(async () => {
                const before = useAppStore.getState().photoStatus?.downloadsToday ?? 0;
                await triggerPhotoRefill();
                const after = useAppStore.getState().photoStatus;
                if ((after?.downloadsToday ?? 0) > before) return;
                toast.info(
                  after?.downloadsPerDay && (after.downloadsToday ?? 0) >= after.downloadsPerDay
                    ? 'Today’s new photos are downloaded. More tomorrow, or raise “New photos”.'
                    : 'No new photos right now.',
                );
              })
            }
          >
            <RefreshCw size={14} /> {photoStatus?.isRefilling ? 'Downloading…' : 'Get new photos'}
          </button>
          <button type="button" className="button" onClick={() => void clearCache()}>
            <Trash2 size={14} /> Clear cache
          </button>
          <button
            type="button"
            className="button"
            onClick={() =>
              void runPhotoAction(
                () => resetPhotoHistory(),
                'History reset. Hidden photos can show again.',
              )
            }
          >
            <History size={14} /> Show all photos again
          </button>
        </div>
      </div>

      {/* Browse Official Album Catalog Drawer */}
      <AnimatePresence initial={false}>
        {catalogOpen && (
          <motion.div
            key="catalog"
            initial={{ opacity: 0, height: 0 }}
            animate={{ opacity: 1, height: 'auto' }}
            exit={{ opacity: 0, height: 0 }}
            style={{ overflow: 'hidden' }}
          >
            <div ref={catalogSection} />
            <SectionTitle>Album catalog</SectionTitle>
            {catalogError && (
              <div style={{ fontSize: 12, color: 'var(--danger-text)', marginBottom: 8 }}>
                {catalogError}
              </div>
            )}
            <div style={cardGrid}>
              {publicCatalog.map((album) => (
                <div key={album.albumId} className="card" style={{ padding: 12 }}>
                  <Thumb src={album.coverThumbnailUrl} alt={album.title} height={110} lazy />
                  <div style={{ display: 'flex', gap: 6, marginTop: 8 }}>
                    <Badge>{album.category}</Badge>
                    <Badge tone="muted">{album.imageCount} photos</Badge>
                  </div>
                  <div style={{ fontWeight: 600, marginTop: 6 }}>{album.title}</div>
                  <button
                    type="button"
                    className="button button-primary"
                    style={{ width: '100%', marginTop: 10, fontSize: 12 }}
                    disabled={savedSlugs.has(album.slug)}
                    onClick={() =>
                      void runPhotoAction(async () => {
                        await addAlbum(album.slug, album.title);
                      }, 'Saved')
                    }
                  >
                    {savedSlugs.has(album.slug) ? 'Saved' : 'Add album'}
                  </button>
                </div>
              ))}
              {publicCatalog.length === 0 && !catalogError && (
                <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>Loading catalog…</div>
              )}
            </div>
          </motion.div>
        )}
      </AnimatePresence>

      {/* Saved albums Grid */}
      <SectionTitle>Saved albums</SectionTitle>
      <form onSubmit={submitAlbum} className="saved-album-form">
        <input
          ref={albumField}
          type="text"
          aria-label="Ian Truong Photography album link or slug"
          value={albumInput}
          onChange={(e) => setAlbumInput(e.target.value)}
          placeholder="Paste an album link or slug"
          className="button"
        />
        <button type="submit" className="button">
          <Plus size={14} /> Add
        </button>
      </form>
      {albumMsg && (
        <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 8 }}>
          {albumMsg}
        </div>
      )}
      {savedAlbums.length ? (
        <div style={cardGrid}>
          {savedAlbums.map((album) => (
            <div key={album.albumSlug} className="card" style={{ padding: 12 }}>
              <Thumb src={album.coverThumbnailUrl} alt={album.displayName} height={90} lazy />
              <div className="album-title">{album.displayName}</div>
              {album.imageCount != null && (
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {plural(album.imageCount, 'photo')}
                </div>
              )}
              <label className="album-switch">
                <input
                  type="checkbox"
                  className="toggle-switch"
                  aria-label={`Use ${album.displayName}`}
                  checked={album.isEnabled}
                  onChange={(e) =>
                    void runPhotoAction(() => toggleAlbum(album.albumSlug, e.target.checked))
                  }
                />
                <span>{album.isEnabled ? 'On' : 'Off'}</span>
              </label>
              <div className="album-actions">
                <button
                  type="button"
                  className="icon-button"
                  title="Open on the website"
                  aria-label={`Open ${album.displayName} on the website`}
                  onClick={() => void openExternal(album.albumUrl)}
                >
                  <ExternalLink size={14} />
                </button>
                <button
                  type="button"
                  className="button button-quiet"
                  aria-label={`Remove ${album.displayName}`}
                  onClick={() => void removeSavedAlbum(album.albumSlug, album.displayName)}
                >
                  <Trash2 size={13} /> Remove…
                </button>
              </div>
            </div>
          ))}
        </div>
      ) : (
        <p className="saved-album-hint">No saved albums yet.</p>
      )}

      <section
        ref={favoritesSection}
        className="photo-favorites"
        aria-labelledby="photo-favorites-title"
      >
        <h3 className="section-title" id="photo-favorites-title">
          Favorites{favorites.length ? ` · ${favorites.length}` : ''}
        </h3>
        <p className="photo-section-description">Kept on disk and mixed into rotation.</p>
        {favorites.length ? (
          <div style={cardGrid}>
            {favorites.slice(0, favoritesShown).map((photo) => (
              <PhotoTile key={photo.id} photo={photo}>
                <button
                  type="button"
                  className="button button-primary"
                  disabled={!activeMonitorId || photoActionPending || currentPhoto?.id === photo.id}
                  onClick={() => {
                    if (activeMonitorId)
                      void runPhotoAction(() => applyFavoritePhoto(activeMonitorId, photo.id));
                  }}
                >
                  {currentPhoto?.id === photo.id ? 'Current' : 'Apply'}
                </button>
                <button
                  type="button"
                  className="icon-button"
                  disabled={photoActionPending}
                  aria-label={`Remove ${photoAlbumName(photo)} from favorites`}
                  onClick={() => void runPhotoAction(() => setPhotoFavorite(photo.id, false))}
                >
                  <Heart size={14} fill="currentColor" />
                </button>
              </PhotoTile>
            ))}
          </div>
        ) : (
          <div className="view-subtitle">No favorites yet.</div>
        )}
        <ShowMore
          shown={favoritesShown}
          total={favorites.length}
          onMore={() => setFavoritesShown((n) => n + TILE_PAGE)}
        />
      </section>

      {/* Saved photos: not shown yet first, then the ones rotation repeats */}
      <SectionTitle>Saved on this computer · {saved.length}</SectionTitle>
      <div style={cardGrid}>
        {saved.slice(0, queueShown).map((photo) => (
          <PhotoTile key={photo.id} photo={photo}>
            {photo.id === queue[0]?.id && (onPhotos || playlistPhoto) && (
              <button
                type="button"
                className="button button-primary"
                disabled={photoActionPending || !activeMonitorId || noAlbums}
                onClick={() => void runPhotoAction(() => rotateNextPhoto(activeMonitorId))}
              >
                <SkipForward size={12} /> Show next
              </button>
            )}
            {!notShown.has(photo.id) && <Badge tone="muted">Shown</Badge>}
            <button
              type="button"
              className="button"
              disabled={photoActionPending}
              onClick={() => void hide(photo)}
            >
              <EyeOff size={12} /> Hide
            </button>
          </PhotoTile>
        ))}
        {saved.length === 0 && (
          <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>
            {matchOrientation ? 'No photos for this display yet.' : 'No photos yet.'}
          </div>
        )}
      </div>
      <ShowMore
        shown={queueShown}
        total={saved.length}
        onMore={() => setQueueShown((n) => n + TILE_PAGE)}
      />
    </div>
  );
};
