// src/components/WorkshopPreviewModal.tsx
// Floating Liquid Glass "Workshop Preview & Download" modal driven by
// `steam_inspect_url` + `steam-download://progress` events.
import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { AnimatePresence, motion } from 'framer-motion';
import { MonitorSmartphone, X } from 'lucide-react';
import { errorMessage, isCancelMessage, useAppStore } from '../store/useAppStore';
import { formatBytes, workshopTypeFromTags } from '../lib/format';
import { Badge, Thumb } from './ui';
import { useModalFocus } from '../lib/useModalFocus';
import { toast } from '../store/feedback';
import { ensureApplicationTrusted } from './applicationTrust';
import { invoke } from '@tauri-apps/api/core';
import type { GuestAvailability, WorkshopDownloadSource } from '../types/ipc';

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

/**
 * Downloads started from this modal, keyed by workshop id. Module-level
 * (not a per-instance ref): the modal is remounted by its boundary key when
 * the preview changes, and a per-instance map would forget a still-starting
 * download across that remount — re-enabling the buttons and allowing a
 * duplicate download of the same item. Held as an external store (immutable
 * snapshots swapped on every write, subscribers notified) so a deletion by
 * a since-unmounted instance rerenders the live one: a plain module Map
 * mutated in place never re-renders, and a remounted local `starting` seed
 * would then stick at "Starting download…" forever.
 */
let startingSnapshot: ReadonlyMap<string, WorkshopDownloadSource> = new Map();
const startingListeners = new Set<() => void>();
const notifyStarting = () => { startingListeners.forEach((listener) => listener()); };
const subscribeStarting = (listener: () => void): (() => void) => {
  startingListeners.add(listener);
  return () => { startingListeners.delete(listener); };
};
const getStartingSnapshot = (): ReadonlyMap<string, WorkshopDownloadSource> => startingSnapshot;
const setStartingEntry = (workshopId: string, source: WorkshopDownloadSource | null): void => {
  if (source === null) {
    if (!startingSnapshot.has(workshopId)) return;
    const next = new Map(startingSnapshot);
    next.delete(workshopId);
    startingSnapshot = next;
  } else {
    if (startingSnapshot.get(workshopId) === source) return;
    const next = new Map(startingSnapshot);
    next.set(workshopId, source);
    startingSnapshot = next;
  }
  notifyStarting();
};
const useStartingById = (): ReadonlyMap<string, WorkshopDownloadSource> =>
  useSyncExternalStore(subscribeStarting, getStartingSnapshot, getStartingSnapshot);

/**
 * Per-attempt tokens (apply / cancel / guest probe) in a module-level
 * registry keyed by workshopId + episode, so they survive this component
 * remounting (boundary key) mid-attempt: per-instance refs restart at 0 on
 * remount, letting a superseded attempt from the dead instance collide
 * with — and toast/close over — the live instance's attempt. An episode
 * bump (preview change or unmount) invalidates every token minted under
 * the previous episode.
 */
type AttemptKind = 'apply' | 'cancel' | 'probe';
let previewEpisode = 0;
const attemptRegistry = new Map<string, Record<AttemptKind, number>>();
const attemptsFor = (workshopId: string): Record<AttemptKind, number> => {
  const key = `${workshopId}#${previewEpisode}`;
  let entry = attemptRegistry.get(key);
  if (!entry) { entry = { apply: 0, cancel: 0, probe: 0 }; attemptRegistry.set(key, entry); }
  return entry;
};
// Tokens are globally monotonic per kind (never reset with the episode):
// a token minted in a previous episode must never equal the first token
// minted in the next, or a late settle from the old episode would pass
// the new episode's currency check.
const globalAttemptCounters: Record<AttemptKind, number> = { apply: 0, cancel: 0, probe: 0 };
const nextAttemptToken = (workshopId: string, kind: AttemptKind): number => {
  const entry = attemptsFor(workshopId);
  globalAttemptCounters[kind] += 1;
  entry[kind] = globalAttemptCounters[kind];
  return entry[kind];
};
const isCurrentAttempt = (workshopId: string, kind: AttemptKind, token: number): boolean =>
  attemptsFor(workshopId)[kind] === token;
const invalidateAttempts = (): void => {
  previewEpisode += 1;
  attemptRegistry.clear();
};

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

  const download = useAppStore((s) => s.downloadWorkshopItem);
  const cancelDownload = useAppStore((s) => s.cancelWorkshopDownload);
  const [cancelling, setCancelling] = useState(false);
  const openAuth = useAppStore((s) => s.openSteamAuthModal);
  // Starting state is fully derived from the module external store above
  // (no local seed): a deletion by a dead instance rerenders this one, and
  // an absent map entry can never leave a stale local "starting" behind.
  const startingById = useStartingById();
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);
  // Episode change (preview opened/switched/closed) invalidates every
  // in-flight attempt token from the previous episode; unmount does too.
  // Close/reopen must not reset the starting download (still pre-progress,
  // no store entry yet) — that state lives in the module store above, not
  // in this reset.
  React.useEffect(() => {
    invalidateAttempts();
    setDownloadError(null);
    setCancelling(false); setApplying(false);
  }, [preview?.workshopId]);
  useEffect(() => () => { invalidateAttempts(); }, []);
  // Keep the stale guest status on screen (and the GG download disabled) while a
  // recheck is in flight: deleting the cached entry alone re-enabled the button
  // before the probe answered. The entry is still dropped in the store so the loader
  // actually re-probes; locally we keep showing the stale value until it resolves.
  // Keyed by workshop id: a stale status retained for one preview must never
  // show on a different preview, and is reset when the id changes.
  const [staleGuest, setStaleGuest] = useState<{ workshopId: string; status: NonNullable<typeof guestStatus> } | null>(null);
  const [guestRefreshing, setGuestRefreshing] = useState(false);
  // Per-probe token (module registry, workshopId+episode): a workshop-id
  // guard alone cannot tell two probes of the SAME item (close/reopen)
  // apart — the first probe settling must not clear the second probe's
  // refreshing state. Only the current token may apply.
  React.useEffect(() => {
    if (!preview) return;
    const workshopId = preview.workshopId;
    const probeToken = nextAttemptToken(workshopId, 'probe');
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
    // Probe through a token-guarded write instead of the store loader: the
    // store merges whatever its invoke resolves, whenever it resolves, so
    // two overlapping probes of the same item (close/reopen) could land out
    // of order and the older answer would win. Here only the latest probe
    // (token still current, same preview still open) may publish its result
    // into the store; a superseded probe's answer is dropped before it can
    // overwrite the newer probe's.
    void (async () => {
      try {
        const result = await invoke<Record<string, GuestAvailability>>('steam_guest_availability', { workshopIds: [workshopId] });
        if (isCurrentAttempt(workshopId, 'probe', probeToken)
          && useAppStore.getState().inspectedWorkshop?.workshopId === workshopId) {
          useAppStore.setState((state) => ({ guestAvailability: { ...state.guestAvailability, ...result } }));
        }
      } catch {
        // The badge is a hint only; a failed check leaves the item unmarked.
      }
    })()
      // Settling is the probe's end signal either way (failures included).
      .finally(() => {
        if (isCurrentAttempt(workshopId, 'probe', probeToken)
          && useAppStore.getState().inspectedWorkshop?.workshopId === workshopId) setGuestRefreshing(false);
      });
    return () => {
      const entry = attemptsFor(workshopId);
      if (entry.probe === probeToken) entry.probe += 1;
    };
  }, [preview?.workshopId]);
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
    ? startingById.get(preview.workshopId) ?? (progressState === 'downloading' ? 'steam' : null)
    : null;
  // A finished, failed or cancelled download ends the "Cancelling…" state, so a new download starts clean.
  React.useEffect(() => { if (progressState !== 'downloading') setCancelling(false); }, [progressState]);
  const requestCancel = () => {
    if (!preview || cancelling) return;
    const cancellingFor = preview.workshopId;
    const attempt = nextAttemptToken(cancellingFor, 'cancel');
    // A settle from a superseded preview/attempt must not clear the current
    // preview's Cancelling state or toast over it.
    const stillCurrent = () => isCurrentAttempt(cancellingFor, 'cancel', attempt)
      && useAppStore.getState().inspectedWorkshop?.workshopId === cancellingFor;
    setCancelling(true);
    cancelDownload(cancellingFor)
      .then((found) => { if (!stillCurrent()) return; if (!found) { setCancelling(false); toast.info('That download is not running yet. Try again in a moment.'); } })
      .catch((e) => { if (!stillCurrent()) return; setCancelling(false); toast.error(e, 'Could not cancel the download'); });
  };
  const startDownload = async (source: WorkshopDownloadSource) => {
    if (!preview || startingSnapshot.has(preview.workshopId)) return;
    const startedFor = preview.workshopId;
    const stillCurrent = () => useAppStore.getState().inspectedWorkshop?.workshopId === startedFor;
    setStartingEntry(startedFor, source);
    setDownloadError(null);
    try { await download(preview.workshopId, source); }
    catch (err) {
      if (!stillCurrent()) return;
      if (isCancelMessage(err)) return; // the user stopped it
      const message = errorMessage(err);
      setDownloadError(message);
      if (source === 'steam' && /^(sign in to steam|steam login required)/i.test(message)) openAuth();
    } finally {
      // Deleting through the external store rerenders whichever instance
      // is live now, even if this starter instance has since unmounted.
      setStartingEntry(startedFor, null);
      if (stillCurrent()) { setCancelling(false); }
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
                        const applyingFor = installed.workshopId ?? preview.workshopId;
                        const attempt = nextAttemptToken(applyingFor, 'apply');
                        setApplying(true);
                        void (async () => {
                          if (installed.type === 'application' && !await ensureApplicationTrusted(installed)) {
                            if (isCurrentAttempt(applyingFor, 'apply', attempt)) {
                              toast.info(`“${installed.title}” was not run — it needs your trust first.`);
                            }
                            return;
                          }
                          // Per-attempt recheck after the trust await: a newer
                          // attempt (or a different preview now open) owns the
                          // screen, and this stale attempt must not select/apply.
                          if (!isCurrentAttempt(applyingFor, 'apply', attempt)
                            || useAppStore.getState().inspectedWorkshop?.workshopId !== applyingFor) return;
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
                          // Guarded by attempt token like cancel/download: a
                          // superseded attempt settling late (remount, newer
                          // preview) must not toast over the current one.
                          .catch((err) => { if (isCurrentAttempt(applyingFor, 'apply', attempt)) toast.error(err, 'Could not set the wallpaper'); })
                          // Only the attempt that owns the busy state clears it:
                          // a superseded attempt settling late must not unbusy
                          // a newer attempt still in flight.
                          .finally(() => { if (isCurrentAttempt(applyingFor, 'apply', attempt)) setApplying(false); });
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
