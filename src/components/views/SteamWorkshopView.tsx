// src/components/views/SteamWorkshopView.tsx
// View 2: "Steam Workshop" Library View
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, Search } from 'lucide-react';
import { WorkshopBrowser } from '../WorkshopBrowser';
import { WorkshopImport } from '../WorkshopImport';
import { WallpaperCard, clearDownloadRetrying, isDownloadRetrying, markDownloadRetrying, useRetryingDownloads } from '../WallpaperCard';
import { VirtualGrid } from '../VirtualGrid';
import { isCancelMessage, useAppStore } from '../../store/useAppStore';
import { toast } from '../../store/feedback';
import { WALLPAPER_TYPE_LABEL, wallpaperPreviewSrc } from '../../lib/format';
import { useSlashToFocus } from '../../lib/hooks';
import type { WallpaperItem } from '../../types/ipc';
import { SectionTitle, SegmentedControl, ViewHeader } from '../ui';
import { ensureApplicationTrusted } from '../applicationTrust';

export type WorkshopFilter =
  | 'all'
  | 'scene'
  | 'video'
  | 'web'
  | 'application'
  | 'audio'
  | 'local_steam'
  | 'downloaded';

const FILTERS = [
  ['all', 'All'],
  ['scene', 'Scene'],
  ['video', 'Video'],
  ['web', 'Web'],
  ['application', 'Application'],
  ['audio', 'Reacts to sound'],
  ['local_steam', 'From Steam app'],
  ['downloaded', 'Downloaded'],
] as const satisfies ReadonlyArray<readonly [WorkshopFilter, string]>;

/** Items synced from the local Steam client live under `steamapps/workshop/content/431960`. */
export const isLocalSteamItem = (w: WallpaperItem) =>
  /steamapps[\\/]workshop[\\/]content[\\/]431960/i.test(w.installDir);

export function filterWorkshopItems(
  items: WallpaperItem[],
  filter: WorkshopFilter,
  query: string
): WallpaperItem[] {
  const q = query.trim().toLowerCase();
  return items.filter((w) => {
    if (w.type === 'photo') return false;
    switch (filter) {
      case 'scene':
      case 'video':
      case 'web':
      case 'application':
        if (w.type !== filter) return false;
        break;
      case 'audio':
        if (!w.audioReactive) return false;
        break;
      case 'local_steam':
        if (!isLocalSteamItem(w)) return false;
        break;
      case 'downloaded':
        if (isLocalSteamItem(w)) return false;
        break;
      default:
        break;
    }
    if (!q) return true;
    const haystack = [
      w.title,
      w.workshopId ?? '',
      w.wallpaperId,
      ...(w.projectJson.tags ?? []),
      w.projectJson.description ?? '',
    ]
      .join(' ')
      .toLowerCase();
    return haystack.includes(q);
  });
}

/** The only Steam account hint on this page; the full controls live in Settings. */
export const SteamStatusLine: React.FC = () => {
  const steamAccount = useAppStore((s) => s.steamAccount);
  const openSteamAuthModal = useAppStore((s) => s.openSteamAuthModal);
  return (
    <div className="steam-status" role="status">
      {steamAccount ? <>Steam: signed in as {steamAccount}</> : <>Not signed in to Steam.</>}
      {!steamAccount && <button type="button" className="button button-quiet" onClick={openSteamAuthModal}>Sign in</button>}
    </div>
  );
};

/** Retries in flight live in the shared registry from WallpaperCard
 *  (subscribed via useSyncExternalStore, like Settings' busy registry):
 *  this list unmounts when the user leaves the Workshop tab, and a
 *  mount-snapshotted local set would strand its "Retrying…" mark after the
 *  still-running retry settles while the view is gone. */

const DownloadsList: React.FC<{ onRecoverFocus?: () => void }> = ({ onRecoverFocus }) => {
  const downloadsById = useAppStore((s) => s.downloadsById);
  const downloadWorkshopItem = useAppStore((s) => s.downloadWorkshopItem);
  const dismissDownload = useAppStore((s) => s.dismissDownload);
  const cancelWorkshopDownload = useAppStore((s) => s.cancelWorkshopDownload);
  const [cancelling, setCancelling] = useState<Set<string>>(new Set());
  const retrying = useRetryingDownloads();
  // Recovery callback via ref so download-state effects don't churn on identity.
  const recoverRef = useRef(onRecoverFocus);
  recoverRef.current = onRecoverFocus;
  // Dismiss/Cancel/Retry unmount or disable their focused button: when focus is
  // lost to <body> on settle, mirror the Library and land on the search box.
  const recoverFocus = useCallback(() => {
    requestAnimationFrame(() => {
      if (document.activeElement === document.body) {
        if (recoverRef.current) recoverRef.current();
        else document.querySelector<HTMLInputElement>('[aria-label="Search Workshop library"]')?.focus();
      }
    });
  }, []);
  // A finished or cancelled card forgets its "Cancelling…" mark, so a new download starts clean.
  useEffect(() => {
    setCancelling((set) => {
      const kept = [...set].filter((id) => downloadsById[id]?.state === 'downloading');
      return kept.length === set.size ? set : new Set(kept);
    });
  }, [downloadsById]);
  // A download state flip swaps Cancel for Retry/Dismiss (or removes the card):
  // recover focus lost to <body> the same way the Library does.
  const prevDownloadsRef = useRef<Record<string, (typeof downloadsById)[string]>>({});
  useEffect(() => {
    const prev = prevDownloadsRef.current;
    const changed = Object.keys(prev).some((id) => !downloadsById[id] || downloadsById[id].state !== prev[id].state);
    prevDownloadsRef.current = downloadsById;
    if (changed && document.activeElement === document.body) {
      if (recoverRef.current) recoverRef.current();
      else document.querySelector<HTMLInputElement>('[aria-label="Search Workshop library"]')?.focus();
    }
  }, [downloadsById]);
  const active = Object.values(downloadsById).filter((d) => d.state !== 'completed');
  const cancel = (workshopId: string) => {
    setCancelling((set) => new Set(set).add(workshopId));
    const clear = () => setCancelling((set) => { const next = new Set(set); next.delete(workshopId); return next; });
    cancelWorkshopDownload(workshopId)
      .then((found) => {
        if (found) return;
        clear();
        toast.info('That download is not running yet. Try again in a moment.');
        recoverFocus();
      })
      .catch((e) => { clear(); toast.error(e, 'Could not cancel the download'); recoverFocus(); });
  };
  const dismiss = (workshopId: string) => {
    dismissDownload(workshopId);
    recoverFocus();
  };
  if (active.length === 0) return null;
  return (
    <>
      <SectionTitle>Downloads</SectionTitle>
      {active.map((d) => (
        <div key={d.workshopId} className="card download-card">
          <div className="download-row">
            <span>{d.title}</span>
            <span>{d.state === 'error' ? 'Failed' : `${Math.round(d.progressPercent)}%`}</span>
          </div>
          {d.state === 'error' ? (
            <>
              <div className="download-error">{d.error}</div>
              <div className="download-actions">
                <button type="button" className="button" disabled={retrying.has(d.workshopId)} aria-label={`Retry download: ${d.title}`} aria-busy={retrying.has(d.workshopId)} onClick={() => {
                  if (isDownloadRetrying(d.workshopId)) return;
                  markDownloadRetrying(d.workshopId);
                  // Keep the failed card until the retry makes progress (or fails again):
                  // the store replaces it with the downloading state on the first progress event.
                  downloadWorkshopItem(d.workshopId)
                    .catch((e) => { if (!isCancelMessage(e)) toast.error(e, 'Download failed'); })
                    .finally(() => {
                      clearDownloadRetrying(d.workshopId);
                      recoverFocus();
                    });
                }}>{retrying.has(d.workshopId) ? 'Retrying…' : 'Retry'}</button>
                <button type="button" className="button" disabled={retrying.has(d.workshopId)} aria-label={`Dismiss download: ${d.title}`} onClick={() => dismiss(d.workshopId)}>Dismiss</button>
              </div>
            </>
          ) : (
            <>
              <div className="progress"><div style={{ width: `${Math.min(100, d.progressPercent)}%` }} /></div>
              <div className="download-actions">
                <button type="button" className="button" disabled={cancelling.has(d.workshopId)} onClick={() => cancel(d.workshopId)}>{cancelling.has(d.workshopId) ? 'Cancelling…' : 'Cancel'}</button>
              </div>
            </>
          )}
        </div>
      ))}
    </>
  );
};

const InstalledWorkshopView: React.FC<{ onBrowse: () => void; onOpenDetails: () => void; active?: boolean }> = ({ onBrowse, onOpenDetails, active = true }) => {
  const wallpapers = useAppStore((s) => s.wallpapers);
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const monitors = useAppStore((s) => s.monitors);
  const selectWallpaper = useAppStore((s) => s.selectWallpaper);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const syncLocalSteamFolders = useAppStore((s) => s.syncLocalSteamFolders);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const refreshAll = useAppStore((s) => s.refreshAll);

  const [filter, setFilter] = useState<WorkshopFilter>('all');
  const [query, setQuery] = useState('');
  const [syncing, setSyncing] = useState(false);
  const [applyingId, setApplyingId] = useState<string | null>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  // Both tab contents stay mounted (hidden) once visited: while Installed is hidden its
  // search box must not answer "/" — pass an empty ref until this tab is the active one.
  const inactiveSlashRef = useRef<HTMLInputElement>(null);
  useSlashToFocus(active ? searchRef : inactiveSlashRef);

  const items = useMemo(() => filterWorkshopItems(wallpapers, filter, query), [wallpapers, filter, query]);
  const workshopCount = useMemo(() => wallpapers.filter((w) => w.type !== 'photo').length, [wallpapers]);
  const activeMonitor = monitors.find((m) => m.monitorId === selectedMonitorId) ?? monitors[0];
  const activeMonitorId = activeMonitor?.monitorId ?? null;
  const activeSource = activeMonitor?.activeSource;

  const runSync = async () => {
    setSyncing(true);
    try {
      await syncLocalSteamFolders();
      toast.success('Library refreshed from the Steam app');
    } catch (err) {
      toast.error(err, 'Could not refresh');
    } finally { setSyncing(false); }
  };
  const apply = useCallback((id: string) => {
    if (!activeMonitorId || applyingId) return;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === id);
    const title = wallpaper?.title ?? 'Wallpaper';
    setApplyingId(id);
    void (async () => {
      if (wallpaper?.type === 'application' && !await ensureApplicationTrusted(wallpaper)) {
        toast.info(`“${title}” was not run — it needs your trust first.`);
        return;
      }
      await applyMonitorSource(activeMonitorId, { kind: 'workshop', wallpaperId: id });
      toast.success(`Now showing ${title}`);
    })()
      .catch((err) => toast.error(err, `Could not set ${title}`))
      .finally(() => setApplyingId((current) => (current === id ? null : current)));
  }, [activeMonitorId, applyMonitorSource, applyingId]);
  const details = useCallback((id: string) => { selectWallpaper(id); onOpenDetails(); }, [selectWallpaper, onOpenDetails]);
  const favorite = useCallback((id: string, next: boolean) => {
    return setWallpaperFavorite(id, next).catch((err) => { toast.error(err, 'Could not update favorites'); });
  }, [setWallpaperFavorite]);

  // A load-error Retry button (banner or empty state) unmounts on success:
  // move focus to the search box instead of dropping it on <body>, mirroring
  // the Library. Only while this tab is the active one — while hidden, the
  // search box must not steal focus from the Discover tab.
  const wasLoadFailed = useRef(false);
  useEffect(() => {
    if (wasLoadFailed.current && !loadFailed && active && document.activeElement === document.body) searchRef.current?.focus();
    wasLoadFailed.current = loadFailed;
  }, [loadFailed, active]);
  // Refresh library is disabled while syncing, which drops its focus to
  // <body>: on settle, mirror the Retry recovery above and land on search.
  const wasSyncing = useRef(false);
  useEffect(() => {
    if (wasSyncing.current && !syncing && active && document.activeElement === document.body) searchRef.current?.focus();
    wasSyncing.current = syncing;
  }, [syncing, active]);

  return (
    <div>
      <div className="workshop-installed-summary">{workshopCount} {workshopCount === 1 ? 'wallpaper' : 'wallpapers'}</div>
      <DownloadsList onRecoverFocus={() => searchRef.current?.focus()} />
      <div className="library-filters">
        <SegmentedControl label="Workshop filter" value={filter} options={FILTERS} onChange={setFilter} />
      </div>
      <div className="library-toolbar">
        <label className="field-box library-search">
          <Search size={14} aria-hidden="true" />
          <input ref={searchRef} type="search" aria-label="Search Workshop library" value={query}
            onChange={(e) => setQuery(e.target.value)} placeholder="Search title, tags or Workshop ID…" />
        </label>
        <button type="button" className="button" disabled={syncing} onClick={() => void runSync()}>
          <RefreshCw size={14} /> {syncing ? 'Refreshing…' : 'Refresh library'}
        </button>
      </div>

      {loadFailed && workshopCount > 0 && (
        <div role="alert" className="offline-notice" style={{ marginBottom: 12 }}>
          <span>Could not refresh your installed wallpapers — showing the last loaded list.</span>
          <button type="button" className="button" onClick={() => void refreshAll().catch(() => {})}>Retry</button>
        </div>
      )}
      <VirtualGrid items={items} getKey={(w) => w.wallpaperId} label="Installed Workshop wallpapers"
        renderItem={(w, cell) => (
          <WallpaperCard id={w.wallpaperId} title={w.title} preview={wallpaperPreviewSrc(w)}
            kind={WALLPAPER_TYPE_LABEL[w.type]} badge={w.windowsOnly ? 'Windows only' : isLocalSteamItem(w) ? 'Steam app' : undefined}
            audioReactive={w.audioReactive}
            active={activeSource?.kind === 'workshop' && activeSource.wallpaperId === w.wallpaperId}
            applying={applyingId === w.wallpaperId}
            favorite={!!w.isFavorite} canApply={!!activeMonitorId && (applyingId === null || applyingId === w.wallpaperId)} tabIndex={cell.tabIndex}
            onApply={apply} onDetails={details} onFavorite={favorite} />
        )} />
      {items.length === 0 && !loaded && !loadFailed && (
        <div className="view-loading" role="status">Loading…</div>
      )}
      {items.length === 0 && (loaded || loadFailed) && (
        <div className="empty-state" role="alert">
          {/* Key off the unfiltered count: a stale list exists but the
              filter/search excludes all of it — that is a no-match state,
              not a load failure (the banner above carries the refresh
              failure against the stale list). */}
          {loadFailed && workshopCount === 0
            ? 'Could not load your installed wallpapers.'
            : workshopCount === 0 ? 'No Workshop wallpapers installed yet.' : 'No installed wallpapers match.'}
          <div className="empty-actions">
            <button type="button" className="button button-primary" onClick={onBrowse}>Browse Discover</button>
            {/* Single Retry: with a stale list the banner above already carries
                it, so the empty state only retries when there is no banner. */}
            {loadFailed && workshopCount === 0 && <button type="button" className="button" onClick={() => void refreshAll().catch(() => {})}>Retry</button>}
          </div>
        </div>
      )}
    </div>
  );
};

const WORKSHOP_TAB_KEY = 'truongpaper.workshopTab';

function loadWorkshopTab(): 'discover' | 'installed' {
  try { return localStorage.getItem(WORKSHOP_TAB_KEY) === 'installed' ? 'installed' : 'discover'; }
  catch { return 'discover'; }
}

export const SteamWorkshopView: React.FC<{ onOpenDetails?: () => void }> = ({ onOpenDetails = () => {} }) => {
  // Remembered like the Library filters: leaving and coming back keeps the tab you were on.
  const [tab, setTabState] = useState<'discover' | 'installed'>(loadWorkshopTab);
  const setTab = (next: 'discover' | 'installed') => {
    setTabState(next);
    try { localStorage.setItem(WORKSHOP_TAB_KEY, next); } catch { /* preferences just reset next launch */ }
  };
  // Both tab contents stay mounted (hidden) once visited, so switching tabs preserves the
  // Installed filter/search and any syncing/cancelling state instead of discarding them.
  const [visited, setVisited] = useState<ReadonlySet<'discover' | 'installed'>>(() => new Set([loadWorkshopTab()]));
  useEffect(() => { setVisited((set) => (set.has(tab) ? set : new Set(set).add(tab))); }, [tab]);
  return <div>
    <ViewHeader title="Workshop" subtitle="Find your next wallpaper." actions={<WorkshopImport />} />
    <SteamStatusLine />
    <div className="workshop-tabs"><SegmentedControl label="Workshop section" value={tab} options={[["discover", "Discover"], ["installed", "Installed"]]} onChange={setTab} /></div>
    {visited.has('discover') && <div hidden={tab !== 'discover'}><WorkshopBrowser active={tab === 'discover'} /></div>}
    {visited.has('installed') && <div hidden={tab !== 'installed'}><InstalledWorkshopView active={tab === 'installed'} onBrowse={() => setTab('discover')} onOpenDetails={onOpenDetails} /></div>}
  </div>;
};
