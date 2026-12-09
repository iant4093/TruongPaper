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
/** The primary display's reported refresh rate (“165 Hz”), or null when none is reported.
 *  The payload cannot distinguish a measured rate from a 60 Hz fallback, so the label
 *  makes no “measured” claim. The backend sends the primary's rate on every monitor,
 *  so only the primary row may show it. */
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
  // Settlements are tagged to this monitor + tick: a stale tick (or a settlement
  // landing after the user switched displays) must not speak for the current one.
  const changeSeq = useRef(0);
  const aliveRef = useRef(true);
  useEffect(() => {
    aliveRef.current = true;
    return () => { aliveRef.current = false; wallpaperWrites.flush(key); };
  }, [key]);
  const value = monitor.volume ?? 1;
  const change = (volume: number) => {
    const seq = ++changeSeq.current;
    useAppStore.setState((state) => ({
      monitors: state.monitors.map((m) => (m.monitorId === monitorId ? { ...m, volume } : m)),
    }));
    wallpaperWrites
      .schedule(key, () => invoke('monitor_set_volume', { monitorId, volume }))
      .then(() => { if (aliveRef.current && seq === changeSeq.current) onSuccess?.(); }, (error) => {
        if (!aliveRef.current || seq !== changeSeq.current) return;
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
  // Bumped per whole-list check; a locally granted trust invalidates only its own entry
  // (tracked in `justTrustedRef` and filtered out of any still-pending pre-grant check),
  // instead of discarding every other app's pending result with it.
  const trustCheckSeq = useRef(0);
  const justTrustedRef = useRef<Set<string>>(new Set());
  const forgetUntrusted = (wallpaperId: string) => {
    justTrustedRef.current.add(wallpaperId);
    setUntrustedApps((set) => { const next = new Set(set); next.delete(wallpaperId); return next; });
  };
  useEffect(() => {
    let alive = true;
    const seq = ++trustCheckSeq.current;
    // A fresh check is authoritative again (the program may have changed since a grant).
    justTrustedRef.current.clear();
    const apps = wallpapers.filter((w) => w.type === 'application');
    if (apps.length === 0) { setUntrustedApps(new Set()); return; }
    void Promise.allSettled(apps.map((w) => isApplicationTrusted(w.wallpaperId))).then((results) => {
      if (!alive || seq !== trustCheckSeq.current) return;
      setUntrustedApps(new Set(apps.filter((_, i) => {
        if (justTrustedRef.current.has(apps[i].wallpaperId)) return false;
        const r = results[i]; return !r || r.status !== 'fulfilled' || r.value === false;
      }).map((w) => w.wallpaperId)));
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
  // A newer picker change supersedes an older one's toasts: only the latest may speak.
  const showsSeq = useRef(0);
  const setShows = async (monitor: MonitorInfo, key: string) => {
    const seq = ++showsSeq.current;
    const source = sourceFromKey(key);
    let label = showsOptions.find(([k]) => k === key)?.[1] ?? 'Photos';
    const name = monitorLabel(monitor);
    if (source.kind === 'workshop') {
      const wallpaper = wallpapers.find((w) => w.wallpaperId === source.wallpaperId);
      if (wallpaper?.type === 'application') {
        try {
          if (!await ensureApplicationTrusted(wallpaper)) {
            if (seq === showsSeq.current) toast.info(`“${wallpaper.title}” was not run — it needs your trust first.`);
            return;
          }
          forgetUntrusted(wallpaper.wallpaperId);
          // Recompute the label after the grant: the pre-trust label says "not trusted".
          label = label.replace(/\s*\(Application — not trusted\)$/, '');
        } catch (err) {
          if (seq === showsSeq.current) toast.error(err, `Could not check trust for ${wallpaper.title}`);
          return;
        }
      }
    }
    // Gate the apply itself, not just its toast: a newer picker change made while
    // the trust prompt was up supersedes this one and must not be overwritten.
    if (seq !== showsSeq.current) return;
    try {
      await applyMonitorSource(monitor.monitorId, source);
      if (seq === showsSeq.current) toast.success(`${name} now shows ${label}`);
    } catch (err) {
      if (seq === showsSeq.current) toast.error(err, `Could not change ${name}`);
    }
  };
  const [lockScreenPending, setLockScreenPending] = useState(false);
  const [lockScreenStatus, setLockScreenStatus] = useState<string | null>(null);

  const active = monitors.find((m) => m.monitorId === selectedMonitorId) ?? monitors[0] ?? null;
  const { wallpaper, photo } = currentWallpaperForMonitor(active ?? undefined, wallpapers, photoStatus);
  // In span mode the picture on screen is the span source (anchored on the
  // primary display), so lock-screen enablement derives from what is displayed
  // there — not from the merely-selected display's own (possibly different) item.
  const spanSourceMonitor = settings?.multiMonitorMode === 'span'
    ? (monitors.find((m) => m.isPrimary) ?? monitors[0] ?? active) : active;
  const { wallpaper: displayWallpaper, photo: displayPhoto } = currentWallpaperForMonitor(spanSourceMonitor ?? undefined, wallpapers, photoStatus);
  // A volume/other message belongs to the display it was produced for.
  useEffect(() => { setMsg(null); }, [active?.monitorId]);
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
    // Claim the clone synchronously, before any await: a second click during the trust
    // prompt must not start a duplicate clone.
    setCloning(true);
    try {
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
      // Continue past a single display's failure and report the partial result,
      // instead of aborting the remaining displays on the first error.
      let cloned = 0;
      let failed = 0;
      let firstError: unknown = null;
      for (const monitorId of targets) {
        if (monitorId === activeId) continue;
        try { await applyMonitorSource(monitorId, activeSource); cloned += 1; }
        catch (err) { failed += 1; firstError ??= err; }
      }
      if (failed === 0) toast.success(`Showing ${describeSource(activeSource, lookup)} on all displays`);
      else if (cloned > 0) toast.error(firstError, `Showed it on ${cloned + 1} of ${targets.length} displays — the rest could not be changed`);
      else toast.error(firstError, 'Could not show it on every display');
    } catch (err) {
      toast.error(err, 'Could not show it on every display');
    } finally {
      setCloning(false);
    }
  };
  // A lock-screen result belongs to the monitor/wallpaper it was produced for: bumping
  // the sequence on a context switch makes any in-flight call's result stale on arrival.
  const lockScreenSeq = useRef(0);
  useEffect(() => {
    lockScreenSeq.current += 1;
    setLockScreenStatus(null);
    setLockScreenPending(false);
  }, [active?.monitorId, wallpaper?.wallpaperId, photo?.id, displayWallpaper?.wallpaperId, displayPhoto?.id]);

  const report = (action: Promise<unknown>) => {
    setMsg(null);
    action.then(() => toast.success('Saved'), (err) => toast.error(err));
  };
  const setLockScreen = async () => {
    if (!active) return;
    const seq = ++lockScreenSeq.current;
    setLockScreenPending(true);
    setLockScreenStatus(null);
    try {
      await invoke('wallpaper_set_lock_screen', { monitorId: active.monitorId });
      if (seq !== lockScreenSeq.current) return;
      setLockScreenStatus(mac
        ? 'The still is selected in Finder. Add it in System Settings → Wallpaper and enable Show on all Spaces, then lock your Mac to check.'
        : 'Lock screen image set.');
    } catch (err) {
      if (seq === lockScreenSeq.current) setLockScreenStatus(String(err));
    } finally {
      if (seq === lockScreenSeq.current) setLockScreenPending(false);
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
              const seq = lockScreenSeq.current;
              setLockScreenStatus(null);
              void updateSettings({ syncLockScreen }).catch((error) => {
                if (seq === lockScreenSeq.current) setLockScreenStatus(String(error));
              });
            }}
          />
        )}
        <div className="view-subtitle">
          Use a still of the selected display’s wallpaper. Workshop items use their preview image.
          {mac && ' Choose the image in System Settings → Wallpaper. The lock screen keeps that still when TruongPaper rotates.'}
        </div>
        <button type="button" className="button" disabled={lockScreenPending || !(displayPhoto || displayWallpaper?.previewPath)}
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
              Choose a photo or scene for {monitorLabel(spanOffender.monitor)} to stretch one picture across every display, or turn Span off above to run each display independently.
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
