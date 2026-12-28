// src/components/views/MonitorsView.tsx
// View 4: "Monitors & Fit" View
import React, { useEffect, useMemo, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Copy, Lock } from 'lucide-react';
import { currentWallpaperForMonitor, useAppStore } from '../../store/useAppStore';
import { canPlayWallpaper, sourceFromKey, sourceKey } from '../../lib/paperFormat';
import { toast } from '../../store/feedback';
import { Dropdown } from '../Dropdown';
import type { MonitorInfo, WallpaperSource } from '../../types/ipc';
import { wallpaperWrites } from '../../lib/writeQueue';
import { Badge, SectionTitle, ToggleRow, ViewHeader } from '../ui';

export function describeSource(
  source: WallpaperSource,
  lookup: {
    wallpaperTitle: (id: string) => string | undefined;
    playlistName: (id: string) => string | undefined;
  },
): string {
  switch (source.kind) {
    case 'photo_api':
      return 'Photos';
    case 'workshop':
      return lookup.wallpaperTitle(source.wallpaperId) ?? source.wallpaperId;
    case 'playlist':
      return `Playlist: ${lookup.playlistName(source.playlistId) ?? source.playlistId}`;
    case 'none':
      return 'No wallpaper';
  }
}

const DIAGRAM_HEIGHT = 170;

/** Per-display volume: updates the store on every tick, debounces the backend write. */
const VolumeSlider: React.FC<{ monitor: MonitorInfo; onError: (message: string) => void }> = ({
  monitor,
  onError,
}) => {
  const { monitorId } = monitor;
  const key = `monitor-volume:${monitorId}`;
  useEffect(() => () => wallpaperWrites.flush(key), [key]);
  const value = monitor.volume ?? 1;
  const change = (volume: number) => {
    useAppStore.setState((state) => ({
      monitors: state.monitors.map((m) => (m.monitorId === monitorId ? { ...m, volume } : m)),
    }));
    wallpaperWrites
      .schedule(key, () => invoke('monitor_set_volume', { monitorId, volume }))
      .catch((error) => {
        onError(error instanceof Error ? error.message : String(error));
        void useAppStore
          .getState()
          .refreshAll()
          .catch(() => {});
      });
  };
  const flush = () => wallpaperWrites.flush(key);
  return (
    <label style={{ display: 'block', fontSize: 13, marginTop: 14 }}>
      <div style={{ display: 'flex', justifyContent: 'space-between' }}>
        <span>Volume</span>
        <span aria-hidden="true">{Math.round(value * 100)}%</span>
      </div>
      <input
        type="range"
        className="slider"
        aria-label={`Volume for ${monitor.name}`}
        min={0}
        max={1}
        step={0.01}
        value={value}
        onChange={(e) => change(Number(e.target.value))}
        onPointerUp={flush}
        onBlur={flush}
        onKeyUp={flush}
      />
    </label>
  );
};

export const MonitorsView: React.FC = () => {
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const settings = useAppStore((s) => s.settings);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const photoStatus = useAppStore((s) => s.photoStatus);
  const playlists = useAppStore((s) => s.playlists);
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const updateSettings = useAppStore((s) => s.updateSettings);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const [msg, setMsg] = useState<string | null>(null);
  const showsOptions = useMemo(
    () => [
      ['photo_api', 'Photos'] as const,
      ...wallpapers
        .filter((w) => w.type !== 'photo' && canPlayWallpaper(w))
        .map((w) => [`w:${w.wallpaperId}`, w.title] as const),
      ...playlists.map((p) => [`p:${p.playlistId}`, `Playlist: ${p.name}`] as const),
      ['none', 'No wallpaper (system wallpaper)'] as const,
    ],
    [wallpapers, playlists],
  );
  const setShows = (monitor: MonitorInfo, key: string) => {
    const source = sourceFromKey(key);
    const label = showsOptions.find(([k]) => k === key)?.[1] ?? 'Photos';
    applyMonitorSource(monitor.monitorId, source).then(
      () => toast.success(`${monitor.name} now shows ${label}`),
      (err) => toast.error(err, `Could not change ${monitor.name}`),
    );
  };
  const [lockScreenPending, setLockScreenPending] = useState(false);
  const [lockScreenStatus, setLockScreenStatus] = useState<string | null>(null);

  const active = monitors.find((m) => m.monitorId === selectedMonitorId) ?? monitors[0] ?? null;
  const { wallpaper, photo } = currentWallpaperForMonitor(
    active ?? undefined,
    wallpapers,
    photoStatus,
  );
  const mac = /Mac/.test(navigator.platform);
  const windows = /Win/.test(navigator.platform);
  const lookup = {
    wallpaperTitle: (id: string) => wallpapers.find((w) => w.wallpaperId === id)?.title,
    playlistName: (id: string) => playlists.find((p) => p.playlistId === id)?.name,
  };

  // Scale every display by its logical (DPI-independent) size so the diagram is proportional.
  const logical = (m: MonitorInfo) => ({
    w: m.width / (m.scaleFactor || 1),
    h: m.height / (m.scaleFactor || 1),
  });
  const maxLogicalH = Math.max(1, ...monitors.map((m) => logical(m).h));

  const cloneToAll = async () => {
    if (!active) return;
    try {
      for (const m of monitors) {
        if (m.monitorId !== active.monitorId)
          await applyMonitorSource(m.monitorId, active.activeSource);
      }
      toast.success(`Copied ${describeSource(active.activeSource, lookup)} to all displays`);
    } catch (err) {
      toast.error(err, 'Could not show it on every display');
    }
  };
  const report = (action: Promise<unknown>) => {
    setMsg(null);
    action.then(
      () => toast.success('Saved'),
      (err) => toast.error(err),
    );
  };
  const setLockScreen = async () => {
    if (!active) return;
    setLockScreenPending(true);
    setLockScreenStatus(null);
    try {
      await invoke('wallpaper_set_lock_screen', { monitorId: active.monitorId });
      setLockScreenStatus(
        mac
          ? 'The still is selected in Finder. Add it in System Settings → Wallpaper and enable Show on all Spaces, then lock your Mac to check.'
          : 'Lock screen image set.',
      );
    } catch (err) {
      setLockScreenStatus(String(err));
    } finally {
      setLockScreenPending(false);
    }
  };

  return (
    <div>
      <ViewHeader
        title="Displays"
        subtitle={msg ?? `${monitors.length} display${monitors.length === 1 ? '' : 's'} connected`}
      />

      {/* Interactive visual diagram */}
      <div
        className="card"
        style={{
          padding: 20,
          display: 'flex',
          alignItems: 'flex-end',
          justifyContent: 'center',
          gap: 18,
          minHeight: DIAGRAM_HEIGHT + 40,
          flexWrap: 'wrap',
        }}
      >
        {monitors.map((m) => {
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
                outline: selected ? '2px solid var(--accent-cyan)' : 'none',
              }}
            >
              <strong style={{ fontSize: 12 }}>{m.name}</strong>
              <span style={{ fontSize: 11, color: 'var(--text-secondary)' }}>
                {m.width}×{m.height}
              </span>
              {m.isPrimary && <Badge>Primary</Badge>}
            </button>
          );
        })}
        {monitors.length === 0 && (
          <div role="status" style={{ color: 'var(--text-muted)', fontSize: 13 }}>
            {loaded
              ? 'No displays detected.'
              : loadFailed
                ? 'Could not load your displays. Use Retry above.'
                : 'Loading…'}
          </div>
        )}
      </div>

      {monitors.length > 0 && (
        <>
          <SectionTitle>What each display shows</SectionTitle>
          <div className="card shows-list">
            {monitors.map((m) => (
              <div key={m.monitorId} className="shows-row">
                <div className="shows-name">
                  <strong>{m.name}</strong>
                  <span className="view-subtitle">
                    {m.width} × {m.height}
                  </span>
                </div>
                <Dropdown
                  label={`Shows on ${m.name}`}
                  className="shows-picker"
                  value={sourceKey(m.activeSource)}
                  options={showsOptions}
                  placeholder="Choose what to show"
                  onChange={(key) => setShows(m, key)}
                />
              </div>
            ))}
          </div>
        </>
      )}

      {active && active.volume !== undefined && (
        <>
          <SectionTitle>{active.name}</SectionTitle>
          <div className="card" style={{ padding: 16 }}>
            {wallpaper?.type === 'application' ? (
              <p className="view-subtitle">
                Use the Windows volume mixer to adjust this program’s sound.
              </p>
            ) : (
              <VolumeSlider key={active.monitorId} monitor={active} onError={setMsg} />
            )}
          </div>
        </>
      )}

      <SectionTitle>Lock screen</SectionTitle>
      <div className="card lock-screen-card">
        {windows && (
          <ToggleRow
            label="Follow the primary display"
            checked={settings?.syncLockScreen ?? false}
            onChange={(syncLockScreen) => {
              setLockScreenStatus(null);
              void updateSettings({ syncLockScreen }).catch((error) =>
                setLockScreenStatus(String(error)),
              );
            }}
          />
        )}
        {mac && (
          <div className="view-subtitle">Then choose the image in System Settings → Wallpaper.</div>
        )}
        <button
          type="button"
          className="button"
          disabled={lockScreenPending || !(photo || wallpaper?.previewPath)}
          onClick={() => void setLockScreen()}
        >
          <Lock size={14} />{' '}
          {lockScreenPending
            ? 'Preparing image…'
            : mac
              ? 'Prepare Lock Screen Still'
              : 'Set Lock Screen Still'}
        </button>
        {lockScreenStatus && <div role="status">{lockScreenStatus}</div>}
      </div>

      <SectionTitle>Several displays</SectionTitle>
      <div className="card" style={{ padding: 16, fontSize: 13 }}>
        {settings?.multiMonitorMode !== undefined && (
          <div style={{ marginBottom: 14 }}>
            <ToggleRow
              label="Span one wallpaper across all displays"
              checked={settings.multiMonitorMode === 'span'}
              onChange={(span) =>
                report(updateSettings({ multiMonitorMode: span ? 'span' : 'independent' }))
              }
            />
            <div className="view-subtitle" style={{ marginTop: -6 }}>
              Works for photos and scenes. Videos and web wallpapers show on each display.
            </div>
          </div>
        )}
        <button
          type="button"
          className="button button-primary"
          disabled={!active || monitors.length < 2 || settings?.multiMonitorMode === 'span'}
          onClick={() => void cloneToAll()}
        >
          <Copy size={14} /> Copy source to all displays
        </button>
        <div className="view-subtitle">
          {settings?.multiMonitorMode === 'span'
            ? 'Turn off Span to copy this source to each display.'
            : 'In independent mode each display rotates photos and playlists separately.'}
        </div>
      </div>
    </div>
  );
};
