// src/components/views/MonitorsView.tsx
// View 4: "Monitors & Fit" View
import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Copy, Lock } from 'lucide-react';
import { currentWallpaperForMonitor, useAppStore } from '../../store/useAppStore';
import { sourceFromKey, sourceKey } from '../../lib/format';
import { toast } from '../../store/feedback';
import { Dropdown } from '../Dropdown';
import type { MonitorInfo, WallpaperSource } from '../../types/ipc';
import { wallpaperWrites } from '../../lib/writeQueue';
import { Badge, SectionTitle, ToggleRow, ViewHeader } from '../ui';
import { ensureApplicationTrusted, isApplicationTrusted } from '../applicationTrust';

/** Display name with a stable fallback when the backend sends an empty one. */
export const monitorLabel = (m: MonitorInfo) => m.name?.trim() || m.monitorId || 'Display';
/** The primary display's measured refresh rate (“165 Hz”), or null when none is reported.
 *  The backend sends the primary's rate on every monitor, so only the primary row may show it. */
export const refreshRateLabel = (m: MonitorInfo) =>
  m.isPrimary && Number.isFinite(m.refreshRateHz) && m.refreshRateHz > 0 ? `${Math.round(m.refreshRateHz)} Hz` : null;

export function describeSource(
  source: WallpaperSource,
  lookup: { wallpaperTitle: (id: string) => string | undefined; playlistName: (id: string) => string | undefined }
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
const VolumeSlider: React.FC<{ monitor: MonitorInfo; onError: (message: string) => void; onSuccess?: () => void }> = ({ monitor, onError, onSuccess }) => {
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
      .then(() => onSuccess?.(), (error) => {
        onError(error instanceof Error ? error.message : String(error));
        // Targeted recovery only: refreshLive re-reads displays/photo status and keeps any
        // still-pending optimistic volume, instead of a full reload clobbering newer ticks.
        void useAppStore.getState().refreshLive().catch(() => {});
      });
  };
  const flush = () => wallpaperWrites.flush(key);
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
  const refreshAll = useAppStore((s) => s.refreshAll);
  const [msg, setMsg] = useState<string | null>(null);
  // Application wallpapers the backend has not trusted yet (current executable fingerprint).
  const [untrustedApps, setUntrustedApps] = useState<ReadonlySet<string>>(new Set());
  // Bumped when trust is granted locally, so a still-pending pre-trust check started before
  // the grant cannot resurrect the resolved "not trusted" label afterwards.
  const trustCheckSeq = useRef(0);
  const forgetUntrusted = (wallpaperId: string) => {
    trustCheckSeq.current += 1;
    setUntrustedApps((set) => { const next = new Set(set); next.delete(wallpaperId); return next; });
  };
  useEffect(() => {
    let alive = true;
    const seq = ++trustCheckSeq.current;
    const apps = wallpapers.filter((w) => w.type === 'application');
    if (apps.length === 0) { setUntrustedApps(new Set()); return; }
    void Promise.allSettled(apps.map((w) => isApplicationTrusted(w.wallpaperId))).then((results) => {
      if (!alive || seq !== trustCheckSeq.current) return;
      setUntrustedApps(new Set(apps.filter((_, i) => { const r = results[i]; return !r || r.status !== 'fulfilled' || r.value === false; }).map((w) => w.wallpaperId)));
    });
    return () => { alive = false; };
  }, [wallpapers]);
  const showsOptions = useMemo(() => [
    ['photo_api', 'Photos'] as const,
    ...wallpapers.filter((w) => w.type !== 'photo').map((w) =>
      [`w:${w.wallpaperId}`, w.type === 'application' && untrustedApps.has(w.wallpaperId) ? `${w.title} (Application — not trusted)` : w.title] as const),
    ...playlists.map((p) => [`p:${p.playlistId}`, `Playlist: ${p.name}`] as const),
    ['none', 'No wallpaper (system wallpaper)'] as const,
  ], [wallpapers, playlists, untrustedApps]);
  const setShows = async (monitor: MonitorInfo, key: string) => {
    const source = sourceFromKey(key);
    const label = showsOptions.find(([k]) => k === key)?.[1] ?? 'Photos';
    const name = monitorLabel(monitor);
    if (source.kind === 'workshop') {
      const wallpaper = wallpapers.find((w) => w.wallpaperId === source.wallpaperId);
      if (wallpaper?.type === 'application') {
        try {
          if (!await ensureApplicationTrusted(wallpaper)) {
            toast.info(`“${wallpaper.title}” was not run — it needs your trust first.`);
            return;
          }
          forgetUntrusted(wallpaper.wallpaperId);
        } catch (err) {
          toast.error(err, `Could not check trust for ${wallpaper.title}`);
          return;
        }
      }
    }
    try {
      await applyMonitorSource(monitor.monitorId, source);
      toast.success(`${name} now shows ${label}`);
    } catch (err) {
      toast.error(err, `Could not change ${name}`);
    }
  };
  const [lockScreenPending, setLockScreenPending] = useState(false);
  const [lockScreenStatus, setLockScreenStatus] = useState<string | null>(null);

  const active = monitors.find((m) => m.monitorId === selectedMonitorId) ?? monitors[0] ?? null;
  const { wallpaper, photo } = currentWallpaperForMonitor(active ?? undefined, wallpapers, photoStatus);
  // Span only stretches photos and scenes; the backend runs video/web/application per display
  // and reports it once per load. Derive the warning from every display's source (not just
  // the selected one's) and name the first display that cannot span.
  const spanOffender = settings?.multiMonitorMode === 'span' && monitors.length > 1
    ? monitors.map((m) => ({ monitor: m, item: currentWallpaperForMonitor(m, wallpapers, photoStatus).wallpaper }))
      .find(({ item }) => !!item && (item.type === 'video' || item.type === 'web' || item.type === 'application'))
    : undefined;
  const spanUnsupported = !!spanOffender;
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

  const [cloning, setCloning] = useState(false);
  const cloneToAll = async () => {
    if (!active || cloning) return;
    // Snapshot the source and target list at click time; neither may drift mid-clone.
    const activeId = active.monitorId;
    const activeSource = active.activeSource;
    const targets = monitors.map((m) => m.monitorId);
    if (activeSource.kind === 'workshop') {
      const wallpaper = wallpapers.find((w) => w.wallpaperId === activeSource.wallpaperId);
      if (wallpaper?.type === 'application') {
        let trusted = false;
        try { trusted = await ensureApplicationTrusted(wallpaper); }
        catch (err) { toast.error(err, `Could not check trust for ${wallpaper.title}`); return; }
        if (!trusted) { toast.info(`“${wallpaper.title}” was not run — it needs your trust first.`); return; }
        forgetUntrusted(wallpaper.wallpaperId);
      }
    }
    setCloning(true);
    try {
      for (const monitorId of targets) {
        if (monitorId !== activeId) await applyMonitorSource(monitorId, activeSource);
      }
      toast.success(`Showing ${describeSource(activeSource, lookup)} on all displays`);
    } catch (err) {
      toast.error(err, 'Could not show it on every display');
    } finally {
      setCloning(false);
    }
  };
  // A lock-screen result belongs to the monitor/wallpaper it was produced for.
  useEffect(() => { setLockScreenStatus(null); }, [active?.monitorId, wallpaper?.wallpaperId, photo?.id]);

  const report = (action: Promise<unknown>) => {
    setMsg(null);
    action.then(() => toast.success('Saved'), (err) => toast.error(err));
  };
  const setLockScreen = async () => {
    if (!active) return;
    setLockScreenPending(true);
    setLockScreenStatus(null);
    try {
      await invoke('wallpaper_set_lock_screen', { monitorId: active.monitorId });
      setLockScreenStatus(mac
        ? 'The still is selected in Finder. Add it in System Settings → Wallpaper and enable Show on all Spaces, then lock your Mac to check.'
        : 'Lock screen image set.');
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
        style={{ padding: 20, display: 'flex', alignItems: 'flex-end', justifyContent: 'center', gap: 18, minHeight: DIAGRAM_HEIGHT + 40, flexWrap: 'wrap' }}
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
              <strong style={{ fontSize: 12 }}>{monitorLabel(m)}</strong>
              <span style={{ fontSize: 11, color: 'var(--text-secondary)' }}>
                {m.width}×{m.height}{refreshRateLabel(m) ? ` · ${refreshRateLabel(m)}` : ''}
              </span>
              {m.isPrimary && <Badge>Primary</Badge>}
            </button>
          );
        })}
        {monitors.length === 0 && (
          <div role="status" style={{ color: 'var(--text-muted)', fontSize: 13 }}>
            {loaded ? 'No displays detected.' : loadFailed ? 'Could not load your displays.' : 'Loading…'}
            {loadFailed && (
              <button type="button" className="button" style={{ marginLeft: 10 }}
                onClick={() => void refreshAll().catch(() => {})}>Retry</button>
            )}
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
                  <strong>{monitorLabel(m)}</strong>
                  <span className="view-subtitle">{m.width} × {m.height}{refreshRateLabel(m) ? ` · ${refreshRateLabel(m)}` : ''}</span>
                  {m.activeSource.kind === 'workshop' && untrustedApps.has(m.activeSource.wallpaperId) && (
                    <span><Badge tone="warn">Untrusted application</Badge></span>
                  )}
                </div>
                <Dropdown label={`Shows on ${monitorLabel(m)}`} className="shows-picker" value={sourceKey(m.activeSource)}
                  options={showsOptions} placeholder="Choose what to show" disabled={cloning} onChange={(key) => void setShows(m, key)} />
              </div>
            ))}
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
        {windows && (
          <ToggleRow
            label="Follow the primary display"
            description="Update the lock screen still when the primary wallpaper changes."
            checked={settings?.syncLockScreen ?? false}
            onChange={(syncLockScreen) => {
              setLockScreenStatus(null);
              void updateSettings({ syncLockScreen }).catch((error) => setLockScreenStatus(String(error)));
            }}
          />
        )}
        <div className="view-subtitle">
          Use a still of the selected display’s wallpaper. Workshop items use their preview image.
          {mac && ' Choose the image in System Settings → Wallpaper. The lock screen keeps that still when TruongPaper rotates.'}
        </div>
        <button type="button" className="button" disabled={lockScreenPending || !(photo || wallpaper?.previewPath)}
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
        {settings?.multiMonitorMode !== undefined && (
          <div style={{ marginBottom: 14 }}>
            <ToggleRow
              label="Span one wallpaper across all displays"
              description="Stretch the selected wallpaper over the combined desktop instead of repeating it on each display."
              checked={settings.multiMonitorMode === 'span'}
              onChange={(span) => report(updateSettings({ multiMonitorMode: span ? 'span' : 'independent' }))}
            />
            <div className="view-subtitle" style={{ marginTop: -6 }}>Works for photos and scenes. Videos and web wallpapers show on each display.</div>
          </div>
        )}
        {spanUnsupported && spanOffender && (
          <div role="alert" className="offline-notice" style={{ marginTop: 4 }}>
            <span>
              Span is on, but “{spanOffender.item!.title}” can’t span displays — {monitorLabel(spanOffender.monitor)} keeps showing it on its own.
              Turn off Span above to stretch photos and scenes across every display.
            </span>
          </div>
        )}
        <button
          type="button"
          className="button button-primary"
          disabled={!active || monitors.length < 2 || cloning}
          aria-busy={cloning}
          onClick={() => void cloneToAll()}
        >
          <Copy size={14} /> {cloning ? 'Showing on all displays…' : 'Show the same on all displays'}
        </button>
      </div>
    </div>
  );
};
