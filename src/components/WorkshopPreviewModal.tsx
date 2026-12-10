// src/components/WorkshopPreviewModal.tsx
// Floating Liquid Glass "Workshop Preview & Download" modal driven by
// `steam_inspect_url` + `steam-download://progress` events.
import React, { useRef, useState } from 'react';
import { AnimatePresence, motion } from 'framer-motion';
import { MonitorSmartphone, X } from 'lucide-react';
import { errorMessage, isCancelMessage, useAppStore } from '../store/useAppStore';
import { formatBytes, workshopTypeFromTags } from '../lib/format';
import { Badge, Thumb } from './ui';
import { useModalFocus } from '../lib/useModalFocus';
import { toast } from '../store/feedback';
import { ensureApplicationTrusted } from './applicationTrust';
import type { WorkshopDownloadSource } from '../types/ipc';

/** Hosts the backend accepts preview images from (`trusted_image_url` in truongpaper-steam). */
const TRUSTED_PREVIEW_HOSTS = ['steamusercontent.com', 'steamstatic.com', 'akamaihd.net'];

/**
 * A Workshop preview is a remote image. Mirror the backend rule exactly: https only, no
 * credentials, and a trusted Steam CDN host (or a subdomain of one). Anything else —
 * http, blob:, data: (including SVG), local paths, look-alike hosts — becomes the
 * neutral placeholder instead.
 */
export function safeWorkshopPreviewUrl(url: string | null | undefined): string | undefined {
  if (!url) return undefined;
  const trimmed = url.trim();
  try {
    const parsed = new URL(trimmed);
    const host = parsed.hostname.toLowerCase();
    const trusted = TRUSTED_PREVIEW_HOSTS.some((domain) => host === domain || host.endsWith(`.${domain}`));
    return parsed.protocol === 'https:' && trusted && parsed.username === '' && parsed.password === '' ? trimmed : undefined;
  } catch {
    return undefined;
  }
}

export const WorkshopPreviewModal: React.FC = () => {
  const preview = useAppStore((s) => s.inspectedWorkshop);
  const authModalOpen = useAppStore((s) => s.authModalOpen);
  const downloadsById = useAppStore((s) => s.downloadsById);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const closeWorkshopPreview = useAppStore((s) => s.closeWorkshopPreview);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const selectWallpaper = useAppStore((s) => s.selectWallpaper);
  const guestStatus = useAppStore((s) => (preview ? s.guestAvailability[preview.workshopId] : undefined));
  const loadGuestAvailability = useAppStore((s) => s.loadGuestAvailability);

  const download = useAppStore((s) => s.downloadWorkshopItem);
  const cancelDownload = useAppStore((s) => s.cancelWorkshopDownload);
  const [cancelling, setCancelling] = useState(false);
  const openAuth = useAppStore((s) => s.openSteamAuthModal);
  const [starting, setStarting] = useState<WorkshopDownloadSource | null>(null);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);
  // Downloads started from this modal, keyed by workshop id: close/reopen (even
  // of the same item) must not reset `starting` while the original download is
  // still pre-progress — the store has no downloadsById entry for it yet, so a
  // blind reset would re-enable the buttons and allow a duplicate download.
  const startingByIdRef = useRef<Map<string, WorkshopDownloadSource>>(new Map());
  React.useEffect(() => {
    setDownloadError(null);
    setStarting(preview ? startingByIdRef.current.get(preview.workshopId) ?? null : null);
    setCancelling(false); setApplying(false);
  }, [preview?.workshopId]);
  // Keep the stale guest status on screen (and the GG download disabled) while a
  // recheck is in flight: deleting the cached entry alone re-enabled the button
  // before the probe answered. The entry is still dropped in the store so the loader
  // actually re-probes; locally we keep showing the stale value until it resolves.
  // Keyed by workshop id: a stale status retained for one preview must never
  // show on a different preview, and is reset when the id changes.
  const [staleGuest, setStaleGuest] = useState<{ workshopId: string; status: NonNullable<typeof guestStatus> } | null>(null);
  const [guestRefreshing, setGuestRefreshing] = useState(false);
  // Per-probe token: a workshop-id guard alone cannot tell two probes of the
  // SAME item (close/reopen) apart — the first probe settling must not clear
  // the second probe's refreshing state. Only the current token may apply.
  const probeTokenRef = useRef(0);
  React.useEffect(() => {
    if (!preview) return;
    const probeToken = ++probeTokenRef.current;
    const workshopId = preview.workshopId;
    const captured = useAppStore.getState().guestAvailability[workshopId];
    // Don't overwrite a retained stale status with undefined (close/reopen
    // recapture after the store entry was dropped for reprobing).
    setStaleGuest((prev) => (captured !== undefined
      ? { workshopId, status: captured }
      : prev && prev.workshopId === workshopId ? prev : null));
    setGuestRefreshing(true);
    // A cached "unavailable" is never rechecked by the store loader, so drop the cached
    // entry first: reopening this preview rechecks GGNetwork availability fresh.
    useAppStore.setState((state) => {
      if (!(workshopId in state.guestAvailability)) return state;
      const { [workshopId]: _cached, ...rest } = state.guestAvailability;
      return { guestAvailability: rest };
    });
    void loadGuestAvailability([workshopId])
      // The loader swallows failures, so its promise settling is the probe's end signal.
      .finally(() => {
        if (probeToken === probeTokenRef.current
          && useAppStore.getState().inspectedWorkshop?.workshopId === workshopId) setGuestRefreshing(false);
      });
    return () => { if (probeToken === probeTokenRef.current) probeTokenRef.current += 1; };
  }, [preview?.workshopId, loadGuestAvailability]);
  const displayedGuestStatus = guestStatus
    ?? (staleGuest && preview && staleGuest.workshopId === preview.workshopId ? staleGuest.status : undefined);
  // Disabled while probing in all cases: with no cached status the answer is
  // unknown until the first probe settles, so GG must not be offered yet.
  const guestUnavailable = displayedGuestStatus === 'unavailable' || guestRefreshing;
  const progressState = preview ? downloadsById[preview.workshopId]?.state : undefined;
  // Effective starting state: this modal's in-flight start for the previewed id
  // (survives close/reopen), or any active store download for it. Rendering
  // derives it fresh on every downloadsById change instead of trusting the
  // local reset on preview (re)open.
  const startingForPreview: WorkshopDownloadSource | null = preview
    ? startingByIdRef.current.get(preview.workshopId) ?? starting ?? (progressState === 'downloading' ? 'steam' : null)
    : null;
  // A finished, failed or cancelled download ends the "Cancelling…" state, so a new download starts clean.
  React.useEffect(() => { if (progressState !== 'downloading') setCancelling(false); }, [progressState]);
  const requestCancel = () => {
    if (!preview || cancelling) return;
    setCancelling(true);
    cancelDownload(preview.workshopId)
      .then((found) => { if (!found) { setCancelling(false); toast.info('That download is not running yet. Try again in a moment.'); } })
      .catch((e) => { setCancelling(false); toast.error(e, 'Could not cancel the download'); });
  };
  const startDownload = async (source: WorkshopDownloadSource) => {
    if (!preview || startingByIdRef.current.has(preview.workshopId)) return;
    const startedFor = preview.workshopId;
    const stillCurrent = () => useAppStore.getState().inspectedWorkshop?.workshopId === startedFor;
    startingByIdRef.current.set(startedFor, source);
    setStarting(source); setDownloadError(null);
    try { await download(preview.workshopId, source); }
    catch (err) {
      if (!stillCurrent()) return;
      if (isCancelMessage(err)) return; // the user stopped it
      const message = errorMessage(err);
      setDownloadError(message);
      if (source === 'steam' && /^(sign in to steam|steam login required)/i.test(message)) openAuth();
    } finally {
      startingByIdRef.current.delete(startedFor);
      if (stillCurrent()) { setStarting(null); setCancelling(false); }
    }
  };

  const open = !!preview && !authModalOpen;
  const dialogRef = useRef<HTMLDivElement | null>(null);
  useModalFocus(open, dialogRef, closeWorkshopPreview);
  const progress = preview ? downloadsById[preview.workshopId] : undefined;
  const error = downloadError ?? (!startingForPreview && progress?.state === 'error' ? progress.error : null);
  const installed = preview ? wallpapers.find((w) => w.workshopId === preview.workshopId) : undefined;
  const monitorId = selectedMonitorId ?? monitors[0]?.monitorId;

  const downloadedBytes = preview && progress ? (preview.fileSizeBytes * progress.progressPercent) / 100 : 0;

  return (
    <AnimatePresence>
      {open && preview && (
        <motion.div
          key="workshop-preview"
          role="dialog"
          aria-modal="true"
          aria-label="Workshop Preview"
          onMouseDown={(event) => { if (event.target === event.currentTarget) closeWorkshopPreview(); }}
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          style={{
            position: 'fixed',
            inset: 0,
            zIndex: 90,
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
            background: 'rgba(0, 0, 0, 0.65)',
          }}
        >
          <motion.div
            className="panel"
            ref={dialogRef}
            initial={{ scale: 0.96, y: 12 }}
            animate={{ scale: 1, y: 0 }}
            exit={{ scale: 0.96, y: 12 }}
            style={{ width: 460, maxWidth: 'calc(100vw - 32px)', maxHeight: 'calc(100vh - 32px)', overflowY: 'auto', padding: 22 }}
          >
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 12 }}>
              <div style={{ display: 'flex', gap: 6 }}>
                <Badge>{workshopTypeFromTags(preview.tags)}</Badge>
                <Badge tone="muted">#{preview.workshopId}</Badge>
              </div>
              <button type="button" className="button" aria-label="Close preview" style={{ padding: '6px 10px' }} onClick={closeWorkshopPreview}>
                <X size={14} />
              </button>
            </div>
            <Thumb src={safeWorkshopPreviewUrl(preview.previewUrl)} alt={preview.title} height={200} />
            <h3 style={{ margin: '14px 0 4px', fontSize: 17 }}>{preview.title}</h3>
            <div style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
              {formatBytes(preview.fileSizeBytes)}
              {preview.timeUpdated ? ` • Updated ${new Date(preview.timeUpdated * 1000).toLocaleDateString()}` : ''}
            </div>
            {preview.description && (
              <p style={{ fontSize: 12, color: 'var(--text-muted)', maxHeight: 64, overflow: 'hidden', margin: '8px 0 0' }}>
                {preview.description.replace(/\[[^\]]+\]/g, '')}
              </p>
            )}

            <div style={{ marginTop: 16 }}>
              {!installed && progress?.state !== 'downloading' && (
                <div className="workshop-download-actions">
                  {workshopTypeFromTags(preview.tags) !== 'Application' && (
                    <button className="button button-primary" disabled={!!startingForPreview || guestUnavailable} onClick={() => void startDownload('ggnetwork')}>
                      {displayedGuestStatus === 'unavailable' ? 'Not on GGNetwork' : startingForPreview === 'ggnetwork' || guestRefreshing ? 'Checking GGNetwork…' : 'Download via GGNetwork'}
                    </button>
                  )}
                  <button className="button" disabled={!!startingForPreview} onClick={() => void startDownload('steam')}>
                    {startingForPreview === 'steam' ? 'Starting download…' : progress?.state === 'error' ? 'Retry with Steam' : 'Download with Steam'}
                  </button>
                  {startingForPreview && (
                    <button type="button" className="button" disabled={cancelling} onClick={requestCancel}>
                      {cancelling ? 'Cancelling…' : 'Cancel'}
                    </button>
                  )}
                </div>
              )}
              {!installed && progress?.state !== 'downloading' && workshopTypeFromTags(preview.tags) !== 'Application' && (
                <p style={{ fontSize: 11, color: 'var(--text-muted)', margin: '10px 0 0' }}>
                  GGNetwork is a third-party mirror, not run by Steam or TruongPaper. Downloading with Steam needs your own Steam account.
                </p>
              )}
              {error && <p role="alert" className="workshop-error">{error}</p>}
              {progress?.state === 'downloading' && (
                <>
                  <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 6 }}>
                    Downloading chunks... {Math.round(progress.progressPercent)}% ({formatBytes(downloadedBytes)} /{' '}
                    {formatBytes(preview.fileSizeBytes)})
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'flex-end', marginBottom: 6 }}>
                    <button type="button" className="button" disabled={cancelling} onClick={requestCancel}>{cancelling ? 'Cancelling…' : 'Cancel download'}</button>
                  </div>
                  <div style={{ height: 6, borderRadius: 999, background: 'rgba(255,255,255,0.12)' }}>
                    <div
                      style={{
                        width: `${Math.min(100, progress.progressPercent)}%`,
                        height: '100%',
                        borderRadius: 999,
                        background: 'linear-gradient(90deg, var(--accent-blue), var(--accent-cyan))',
                        transition: 'width 0.3s ease',
                      }}
                    />
                  </div>
                </>
              )}
              {installed && (
                <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                  <span style={{ fontSize: 12, color: 'var(--accent-cyan)', flex: 1 }}>Added to your library</span>
                  {monitorId && (
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={applying}
                      aria-busy={applying}
                      onClick={() => {
                        if (applying) return;
                        const applyingFor = installed.workshopId;
                        setApplying(true);
                        void (async () => {
                          if (installed.type === 'application' && !await ensureApplicationTrusted(installed)) {
                            toast.info(`“${installed.title}” was not run — it needs your trust first.`);
                            return;
                          }
                          // Revalidate the target after the trust await: the monitor list
                          // or selection may have changed while the prompt was up. Fall
                          // back to the current selection, then the first display.
                          const fresh = useAppStore.getState();
                          const validMonitorId = fresh.monitors.some((m) => m.monitorId === monitorId)
                            ? monitorId
                            : fresh.monitors.some((m) => m.monitorId === fresh.selectedMonitorId)
                              ? fresh.selectedMonitorId
                              : fresh.monitors[0]?.monitorId;
                          if (!validMonitorId) { toast.error(new Error('No display is available.'), 'Could not set the wallpaper'); return; }
                          // Select only once trust passes, so declining leaves selection untouched.
                          selectWallpaper(installed.wallpaperId);
                          await applyMonitorSource(validMonitorId, { kind: 'workshop', wallpaperId: installed.wallpaperId });
                          // Close only if this preview is still the open one.
                          if (useAppStore.getState().inspectedWorkshop?.workshopId === applyingFor) closeWorkshopPreview();
                        })()
                          .catch((err) => toast.error(err, 'Could not set the wallpaper'))
                          .finally(() => { if (useAppStore.getState().inspectedWorkshop?.workshopId === applyingFor) setApplying(false); });
                      }}
                    >
                      <MonitorSmartphone size={14} /> {applying ? 'Applying…' : 'Apply Now'}
                    </button>
                  )}
                </div>
              )}
            </div>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
};
