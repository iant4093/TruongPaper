import { Dropdown } from './components/Dropdown';
import React, { Suspense, lazy, useCallback, useEffect, useMemo, useState } from 'react';
import {
  Gamepad2,
  Images,
  LayoutGrid,
  ListMusic,
  Monitor,
  PenTool,
  Settings as SettingsIcon,
} from 'lucide-react';
import { PaperContextMenu } from './components/PaperContextMenu';
import { DetailsDialog } from './components/DetailsDialog';
import { FeedbackHost } from './components/Feedback';
import { PlaybackBar } from './components/PlaybackBar';
import { Sidebar } from './components/Sidebar';
import { UpdateNotice } from './components/UpdateNotice';
import { useResidentMemory } from './components/ResourceUsage';
import { formatBytes } from './lib/paperFormat';
import { WindowsCaptionButtons, isWindowsPlatform } from './components/WindowControls';
import { AllWallpapersView } from './components/views/AllWallpapersView';
import { errorMessage, useAppStore } from './store/useAppStore';
import { toast } from './store/feedback';
import { usePageVisible } from './lib/hooks';
import { SkeletonList } from './components/Skeleton';
import { WhatsNewNotice } from './components/WhatsNewNotice';
import { initialPage, rememberPage } from './lib/lastPage';
import { drainCreatorMedia, readDraft } from './creator/draft';
import { useAutoUpdateBusy } from './lib/autoUpdate';
import { usePlaylistDrafts } from './store/playlistDrafts';

// Everything except the Library is split out, so the first screen loads (and parses) less code.
const lazyView = <K extends string, M extends Record<K, Exclude<React.ElementType, string>>>(
  load: () => Promise<M>,
  name: K,
) => lazy(() => load().then((m) => ({ default: m[name] })));
const loaders = {
  photos: () => import('./components/views/PhotosApiView'),
  workshop: () => import('./components/views/SteamWorkshopView'),
  playlists: () => import('./components/views/PlaylistsView'),
  monitors: () => import('./components/views/MonitorsView'),
  settings: () => import('./components/views/SettingsView'),
};
const CreatorView = lazyView(() => import('./creator/CreatorView'), 'CreatorView');
const PhotosApiView = lazyView(loaders.photos, 'PhotosApiView');
const SteamWorkshopView = lazyView(loaders.workshop, 'SteamWorkshopView');
const PlaylistsView = lazyView(loaders.playlists, 'PlaylistsView');
const MonitorsView = lazyView(loaders.monitors, 'MonitorsView');
const SettingsView = lazyView(loaders.settings, 'SettingsView');
const SteamAuthModal = lazyView(() => import('./components/SteamAuthModal'), 'SteamAuthModal');
const WorkshopPreviewModal = lazyView(
  () => import('./components/WorkshopPreviewModal'),
  'WorkshopPreviewModal',
);

export type StudioTab =
  'all' | 'creator' | 'photos' | 'workshop' | 'playlists' | 'monitors' | 'settings';
export const STUDIO_TABS = [
  ['all', 'Library', LayoutGrid],
  ['photos', 'Photography', Images],
  ['workshop', 'Workshop', Gamepad2],
  ['creator', 'Creator', PenTool],
  ['playlists', 'Playlists', ListMusic],
  ['monitors', 'Displays', Monitor],
  ['settings', 'Settings', SettingsIcon],
] as const;
const nativeMacTitlebar = /Mac/.test(navigator.platform);
const windowsCaption = !nativeMacTitlebar && isWindowsPlatform();

/** True from the first time `flag` is true: keeps a lazily loaded modal mounted after it closes. */
function useEverTrue(flag: boolean) {
  const [seen, setSeen] = useState(flag);
  useEffect(() => {
    if (flag) setSeen(true);
  }, [flag]);
  return seen || flag;
}

export const App: React.FC = () => {
  const initAppListeners = useAppStore((s) => s.initAppListeners);
  // While Studio sits hidden in the menu bar, drop the open view (and its decoded images)
  // after a short delay. The web view then gives that memory back; reopening rebuilds it.
  const pageVisible = usePageVisible();
  // Studio opened hidden at login starts dormant, so it does not build the library grid.
  const [dormant, setDormant] = useState(() => typeof document !== 'undefined' && document.hidden);
  const refreshLive = useAppStore((s) => s.refreshLive);
  // Displays can change while Studio sits hidden: reload them when it is shown or focused.
  useEffect(() => {
    if (!pageVisible) return;
    const refresh = () => {
      // The initial load already reads both displays and the Library together.
      if (!useAppStore.getState().loaded) return;
      void refreshLive().catch(() => {});
    };
    refresh();
    window.addEventListener('focus', refresh);
    return () => window.removeEventListener('focus', refresh);
  }, [pageVisible, refreshLive]);
  useEffect(() => {
    if (pageVisible) {
      setDormant(false);
      return;
    }
    const timer = window.setTimeout(() => setDormant(true), 20_000);
    return () => window.clearTimeout(timer);
  }, [pageVisible]);
  // A primitive key keeps this from re-rendering on unrelated display changes (pause, volume, ...).
  const monitorKey = useAppStore((s) =>
    s.monitors.map((m) => `${m.monitorId}\u0000${m.name}`).join('\u0001'),
  );
  const monitors = useMemo(
    () =>
      monitorKey
        ? monitorKey.split('\u0001').map((entry) => entry.split('\u0000') as [string, string])
        : [],
    [monitorKey],
  );
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const systemWallpaper = useAppStore(
    (s) =>
      (s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0])?.activeSource
        ?.kind === 'none',
  );
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const writeError = useAppStore((s) => s.writeError);
  const dismissWriteError = useAppStore((s) => s.dismissWriteError);
  const cachedBytes = useAppStore((s) => s.photoStatus?.cachedBytes ?? 0);
  const ram = useResidentMemory();
  const authOpen = useEverTrue(useAppStore((s) => s.authModalOpen));
  const previewOpen = useEverTrue(useAppStore((s) => !!s.inspectedWorkshop));
  const [activeTab, setActiveTab] = useState<StudioTab>(() =>
    readDraft()
      ? 'creator'
      : initialPage(
          STUDIO_TABS.map(([key]) => key),
          'all',
        ),
  );
  useEffect(() => rememberPage(activeTab), [activeTab]);
  const [creatorRequest, setCreatorRequest] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [openingProject, setOpeningProject] = useState(false);
  const playlistDirty = usePlaylistDrafts((s) => Object.keys(s.drafts).length > 0);
  const removing = useAppStore((s) => s.removingWallpaperIds.length > 0);
  useAutoUpdateBusy(
    editing || openingProject
      ? 'Creator is open on a project'
      : playlistDirty
        ? 'A playlist has unsaved changes'
        : removing
          ? 'A wallpaper is being removed'
          : null,
  );
  useEffect(() => {
    void drainCreatorMedia();
  }, []);
  const onEditing = useCallback((active: boolean) => {
    if (active) setDetailsOpen(false);
    setEditing(active);
  }, []);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loadAttempt, setLoadAttempt] = useState(0);

  useEffect(() => {
    let cancelled = false;
    let cleanup: (() => void) | undefined;
    setLoadError(null);
    initAppListeners()
      .then((fn) => {
        if (cancelled) fn();
        else cleanup = fn;
      })
      .catch((err) => setLoadError(errorMessage(err)));
    return () => {
      cancelled = true;
      cleanup?.();
    };
  }, [initAppListeners, loadAttempt]);

  // Warm the other views once the first screen is up, so switching tabs is instant.
  useEffect(() => {
    const timer = window.setTimeout(() => {
      Object.values(loaders).forEach((load) => void load());
    }, 1500);
    return () => window.clearTimeout(timer);
  }, []);

  // A failed debounced write is reported once, as a message.
  useEffect(() => {
    if (!writeError) return;
    toast.error(writeError);
    dismissWriteError();
  }, [writeError, dismissWriteError]);

  const closeDetails = useCallback(() => setDetailsOpen(false), []);
  const openDetails = useCallback(() => setDetailsOpen(true), []);
  const openCurrentDetails = useCallback(() => {
    const s = useAppStore.getState();
    const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    const source = m?.activeSource;
    if (source?.kind === 'workshop') s.selectWallpaper(source.wallpaperId);
    else if (source?.kind === 'playlist') s.selectPlaylist(source.playlistId);
    else if (source?.kind === 'photo_api') s.selectPhotoSource();
    else return;
    setDetailsOpen(true);
  }, []);

  const activeId = monitors.find(([id]) => id === selectedMonitorId)?.[0] ?? monitors[0]?.[0] ?? '';
  const navigate = (tab: StudioTab) => {
    setActiveTab(tab);
  };
  const openSettings = useCallback(() => {
    if (editing) return;
    setDetailsOpen(false);
    setActiveTab('settings');
  }, [editing]);
  // Command+comma on a Mac, Ctrl+comma on Windows: opens Settings, like other desktop apps.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== ',' || e.repeat || e.altKey || e.shiftKey || !(e.metaKey || e.ctrlKey)) return;
      e.preventDefault();
      openSettings();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [openSettings]);

  const view = (() => {
    switch (activeTab) {
      case 'all':
        return <AllWallpapersView onOpenDetails={openDetails} onNavigate={navigate} />;
      case 'creator':
        return (
          <CreatorView
            request={creatorRequest}
            onConsumed={() => setCreatorRequest(null)}
            onEditing={onEditing}
            onOpening={setOpeningProject}
          />
        );
      case 'photos':
        return <PhotosApiView />;
      case 'workshop':
        return <SteamWorkshopView onOpenDetails={openDetails} />;
      case 'playlists':
        return <PlaylistsView />;
      case 'monitors':
        return <MonitorsView />;
      case 'settings':
        return <SettingsView />;
    }
  })();

  const checkForUpdate = useCallback(
    () =>
      import('./services/updates')
        // Leave a found update alone: re-checking could swap it out during an install.
        .then((updates) => updates.availableUpdate() ?? updates.checkForUpdate())
        .then((update) => update?.version ?? null),
    [],
  );

  return (
    <div
      className={`app-window-frame studio-shell${editing ? ' creator-focused' : ''}${nativeMacTitlebar ? ' native-titlebar' : ''}${windowsCaption ? ' windows-caption' : ''}`}
    >
      <Suspense fallback={null}>
        {authOpen && <SteamAuthModal />}
        {previewOpen && <WorkshopPreviewModal />}
      </Suspense>
      <WhatsNewNotice appName="TruongPaper" />
      <FeedbackHost floatingToasts={editing} />
      {!editing && <PaperContextMenu onOpenSettings={openSettings} />}
      <Sidebar
        appName="TruongPaper"
        pages={STUDIO_TABS.filter(([key]) => key !== 'settings').map(([key, label, icon]) => ({
          key,
          label,
          icon,
        }))}
        active={activeTab}
        onSelect={(tab) => {
          if (!editing) setActiveTab(tab);
        }}
        status={{
          page: 'photos',
          rows: [
            { label: 'Photo storage', value: formatBytes(cachedBytes) },
            { label: 'RAM', value: ram === null ? '—' : formatBytes(ram) },
          ],
        }}
      />
      <UpdateNotice
        appName="TruongPaper"
        check={checkForUpdate}
        onView={openSettings}
        hidden={editing || activeTab === 'settings'}
      />

      <div className="workspace">
        <header className="workspace-titlebar" data-tauri-drag-region>
          <div className="workspace-controls">
            <Monitor size={14} aria-hidden="true" />
            <span className="workspace-label">Display:</span>
            <Dropdown
              className="display-select"
              label="Active display"
              value={activeId}
              options={monitors}
              onChange={selectMonitor}
              placeholder="No displays connected"
            />
          </div>
          <button
            type="button"
            className="button"
            aria-haspopup="dialog"
            disabled={openingProject || monitors.length === 0 || systemWallpaper}
            title={systemWallpaper ? 'This display is using the system wallpaper.' : undefined}
            onClick={(event) => {
              event.currentTarget.focus();
              openCurrentDetails();
            }}
          >
            Current wallpaper
          </button>
          {windowsCaption && <WindowsCaptionButtons />}
        </header>
        <div className="workspace-body">
          <main className="content-viewport">
            {loadError && (
              <div role="alert" className="error-banner error-banner-dismissible">
                <span>{loadError}</span>
                <button
                  type="button"
                  className="button"
                  onClick={() => setLoadAttempt((n) => n + 1)}
                >
                  Retry
                </button>
              </div>
            )}
            <div
              key={activeTab}
              className={`view-content${activeTab === 'settings' ? ' settings-enter' : ''}`}
            >
              <Suspense fallback={<SkeletonList rows={6} />}>
                {dormant && !editing ? null : view}
              </Suspense>
            </div>
          </main>
        </div>
        {!editing && <PlaybackBar />}
      </div>
      {detailsOpen && (
        <DetailsDialog
          onClose={closeDetails}
          onCreator={(id) => {
            closeDetails();
            setCreatorRequest(id);
            navigate('creator');
          }}
          onNavigate={(tab) => {
            closeDetails();
            navigate(tab);
          }}
        />
      )}
    </div>
  );
};
export default App;
