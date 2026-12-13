import React, { useEffect, useRef, useState } from 'react';
import { MonitorOff, Pause, Play, SkipForward } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { photoAlbumTitle, photoPreviewSrc, wallpaperPreviewSrc } from '../lib/format';
import { LoadErrorCard } from './LoadErrorCard';
import { Thumb } from './ui';
import { endPlaybackNext, isPlaybackNextPending, tryBeginPlaybackNext, usePlaybackNextPending } from './SourceDetails';
import { isSpanEligibleMonitor, routedSpanPhoto, spanSourceMonitor } from './views/MonitorsView';

type PlaybackState = ReturnType<typeof useAppStore.getState>;

/** The entry a display actually DRAWS, for the now-playing line: itself,
 *  or — in span mode, when the evidence-derived span source
 *  (`spanSourceMonitor`: geometry-origin, or a non-default source shared
 *  by ≥2 displays — never a bare primary/eligibility-only invention) is
 *  span-eligible and this display is not pinned to its own
 *  video/web/application runtime — the span source's entry. A routed
 *  photo/playlist apply lands its runtime on the span source but keys
 *  its `photoStatus` entry by the apply-target carrier, so the span
 *  source's own lookup misses a photo plainly on screen (the
 *  PhotosApiView/MonitorsView routed resolution): fall back to that
 *  routed carrier entry. With no span evidence each display draws its
 *  own entry. */
function drawnPlaybackFor(state: PlaybackState, monitorId: string | undefined) {
  const monitor = monitorId ? state.monitors.find((m) => m.monitorId === monitorId) : undefined;
  if (!monitor) return { monitor: undefined, wallpaper: undefined, photo: null as ReturnType<typeof currentWallpaperForMonitor>['photo'], drawsSpan: false };
  let drawn = monitor;
  let drawsSpan = false;
  if (state.settings?.multiMonitorMode === 'span') {
    const spanSource = spanSourceMonitor(state.monitors, state.wallpapers, state.photoStatus, state.settings?.multiMonitorMode === 'span');
    if (spanSource) {
      if (spanSource.monitorId === monitor.monitorId) {
        drawn = spanSource;
        drawsSpan = true;
      } else {
        const ownItem = currentWallpaperForMonitor(monitor, state.wallpapers, state.photoStatus).wallpaper;
        const pinnedNative = !!ownItem && (ownItem.type === 'video' || ownItem.type === 'web' || ownItem.type === 'application');
        if (!pinnedNative && isSpanEligibleMonitor(spanSource, state.monitors, state.wallpapers, state.photoStatus)) {
          drawn = spanSource;
          drawsSpan = true;
        }
      }
    }
  }
  const resolved = currentWallpaperForMonitor(drawn, state.wallpapers, state.photoStatus);
  let photo = resolved.photo ?? null;
  if (drawsSpan && !photo && !resolved.wallpaper) {
    photo = routedSpanPhoto(drawn, state.monitors, state.wallpapers, state.photoStatus);
  }
  return { monitor: drawn, wallpaper: resolved.wallpaper, photo, drawsSpan };
}

/** Next-flight clearance snapshot, captured at claim (click) time: the
 *  selected monitor, the DRAWN entry that monitor routed to at click
 *  time (itself, or the evidence-derived span source), whether that draw
 *  was span-routed, a routing epoch (drawn entry id + its source key at
 *  click time), and the item identity drawn then. Clearance compares
 *  against THIS snapshot — it never recomputes current routing
 *  mid-flight, so a routing flip (span toggled, source changed, pin
 *  landed) cannot falsely clear (or strand) the pending Next: only the
 *  captured entry's own item moving counts. */
type NextSnapshot = {
  monitorId?: string;
  drawnMonitorId?: string;
  drawsSpan: boolean;
  routingEpoch: string;
  itemId: string | null;
};

/** Item identity of the entry a Next snapshot captured at click time, in
 *  a (possibly much later) state: the captured drawn entry's own
 *  reported identity (activeWallpaperId, else its resolved/routed photo
 *  id under the CAPTURED drawsSpan flag) — current routing is never
 *  recomputed. */
function capturedDrawnItemId(state: PlaybackState, snap: NextSnapshot): string | null {
  const entry = snap.drawnMonitorId ? state.monitors.find((m) => m.monitorId === snap.drawnMonitorId) : undefined;
  if (!entry) return null;
  if (entry.activeWallpaperId) return entry.activeWallpaperId;
  const resolved = currentWallpaperForMonitor(entry, state.wallpapers, state.photoStatus);
  if (resolved.photo) return resolved.photo.id;
  if (snap.drawsSpan && !resolved.wallpaper) {
    const routed = routedSpanPhoto(entry, state.monitors, state.wallpapers, state.photoStatus);
    if (routed) return routed.id;
  }
  return null;
}

/** Everything the bar shows, derived to primitives so unrelated store updates do not re-render it. */
function usePlaybackInfo() {
  return useAppStore(useShallow((s) => {
    const monitor = s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    // Now-playing follows the DRAWN entry (span-routed when spanning), not
    // only this display's own assignment: a spanned secondary draws the
    // span source, and a routed photo may be keyed by its carrier.
    const drawn = drawnPlaybackFor(s, monitor?.monitorId);
    const drawnMonitor = drawn.monitor;
    const { wallpaper, photo } = drawn;
    const policy = monitor ? s.policyStateByMonitor[monitor.monitorId] : undefined;
    const autoPaused = s.systemPowerReasons.length > 0 || (!!monitor && !!policy && policy !== 'playing');
    return {
      monitorId: monitor?.monitorId,
      monitorName: monitor?.name,
      paused: monitor?.userPaused ?? false,
      autoPaused,
      kind: drawnMonitor?.activeSource.kind,
      activeWallpaperId: drawnMonitor?.activeWallpaperId ?? null,
      // Item identity (not title/preview metadata): what "next" actually
      // changes. The drawn entry's activeWallpaperId is the identity the
      // backend reports — a library lookup miss must not fall through to a
      // photo id (or null) and misdetect the change. When no entry is
      // drawn from the span (independent/pinned), drawnMonitor IS this
      // display, so its own identity is used exactly as before.
      itemId: drawnMonitor?.activeWallpaperId ?? photo?.id ?? null,
      canRotate: drawnMonitor?.activeSource.kind === 'photo_api' || drawnMonitor?.activeSource.kind === 'playlist',
      playlistName: drawnMonitor?.activeSource.kind === 'playlist'
        ? s.playlists.find((p) => drawnMonitor.activeSource.kind === 'playlist' && p.playlistId === drawnMonitor.activeSource.playlistId)?.name
        : undefined,
      title: drawnMonitor?.activeSource.kind === 'none' ? 'No wallpaper'
        : wallpaper?.title ?? (photo ? photoAlbumTitle(photo, s.photoStatus?.albumTitles) : 'No wallpaper selected'),
      preview: wallpaperPreviewSrc(wallpaper) ?? photoPreviewSrc(photo),
    };
  }));
}

/** One refreshLive attempt that reports whether its snapshot actually
 *  LANDED for the TARGET monitor: refreshLive resolves even when its
 *  snapshot was dropped as superseded (seq moved), in which case the store
 *  is untouched. The check compares the target monitor's own tuple
 *  before/after (not any monitors/photoStatus ref change — a snapshot
 *  landing for OTHER displays proves nothing about this one). A target
 *  monitor that is GONE after the refresh is conclusive (a disconnect):
 *  callers treat landed+missing as suppress-the-toast. A rejection is
 *  inconclusive (false), never landed. */
const refreshLiveLanded = async (monitorId: string): Promise<boolean> => {
  const before = useAppStore.getState();
  const beforeMonitor = before.monitors.find((m) => m.monitorId === monitorId);
  const beforeTuple = beforeMonitor ? JSON.stringify(beforeMonitor) : null;
  try { await before.refreshLive(); } catch { return false; }
  const after = useAppStore.getState();
  const afterMonitor = after.monitors.find((m) => m.monitorId === monitorId);
  if (!afterMonitor) return true; // disconnect: conclusive gone
  return JSON.stringify(afterMonitor) !== beforeTuple;
};

const LoadErrorEntry: React.FC<{
  monitorId: string;
  failure: ReturnType<typeof useAppStore.getState>['wallpaperErrors'][string];
  title: string;
  monitorName?: string;
  retrying: boolean;
  actionsDisabled: boolean;
  onRetry: (monitorId: string) => void;
}> = ({ monitorId, failure, title, monitorName, retrying, actionsDisabled, onRetry }) => {
  const dismiss = useAppStore((s) => s.dismissWallpaperError);
  // Per-card gating by TARGET monitor: a Next in flight for this card's own
  // monitor disables it; another display's Next must not block this retry.
  const targetNextPending = usePlaybackNextPending(monitorId);
  return <LoadErrorCard
    title={title}
    message={failure.message}
    monitorName={monitorName}
    retrying={retrying}
    actionsDisabled={actionsDisabled || targetNextPending}
    onRetry={() => onRetry(monitorId)} onDismiss={() => dismiss(monitorId)} />;
};

const LoadErrors: React.FC<{
  retryingIds: ReadonlySet<string>;
  actionsDisabled: boolean;
  onRetry: (monitorId: string) => void;
}> = ({ retryingIds, actionsDisabled, onRetry }) => {
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const liveIds = new Set(monitors.map((m) => m.monitorId));
  return <>
    {Object.entries(wallpaperErrors).filter(([monitorId]) => liveIds.has(monitorId)).map(([monitorId, failure]) => (
      <LoadErrorEntry key={monitorId} monitorId={monitorId} failure={failure}
        title={wallpapers.find((w) => w.wallpaperId === failure.wallpaperId)?.title ?? 'Wallpaper'}
        monitorName={monitors.length > 1 ? monitors.find((m) => m.monitorId === monitorId)?.name : undefined}
        retrying={retryingIds.has(monitorId)}
        actionsDisabled={actionsDisabled}
        onRetry={onRetry} />
    ))}
  </>;
};

export const PlaybackBar: React.FC = () => {
  const info = usePlaybackInfo();
  const setPlaybackPaused = useAppStore((s) => s.setPlaybackPaused);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const [pending, setPending] = useState(false);
  // Unified busy across the footer and the load-error retries: a retry in flight
  // disables the footer (so a late retry cannot override a No-wallpaper removal
  // started meanwhile — removal bumps removalSeqRef, and retries check it), and
  // a footer action in flight disables the retries. Retries are per-monitor.
  const [retryingIds, setRetryingIds] = useState<ReadonlySet<string>>(new Set());
  const removalSeqRef = useRef(0);
  const nextPendingRef = useRef(false);
  const applyMonitorSourceForRetry = useAppStore((s) => s.applyMonitorSource);
  const dismissWallpaperError = useAppStore((s) => s.dismissWallpaperError);
  // Shared per-monitor Next claim (SourceDetails registry): a Next fired
  // from the drawer/context menu disables this bar too, and vice versa.
  // Declared before the guards below so every one of them can gate on it.
  const sharedNextPending = usePlaybackNextPending(info.monitorId ?? null);
  const retryLoadError = (monitorId: string) => {
    if (retryingIds.has(monitorId) || pending || isPlaybackNextPending(monitorId)) return;
    const stateNow = useAppStore.getState();
    const failure = stateNow.wallpaperErrors[monitorId];
    const monitor = stateNow.monitors.find((m) => m.monitorId === monitorId);
    if (!failure || !monitor) return; // missing monitor: no-op (its card is hidden)
    const source = monitor.activeSource;
    const removalSeq = removalSeqRef.current;
    setRetryingIds((set) => new Set(set).add(monitorId));
    applyMonitorSourceForRetry(monitorId, source)
      .then(() => {
        // Dismiss only the error instance captured at retry start, and only if no
        // removal superseded this retry meanwhile.
        if (removalSeqRef.current !== removalSeq) return;
        if (useAppStore.getState().wallpaperErrors[monitorId] === failure) dismissWallpaperError(monitorId);
      })
      .catch(async (err) => {
        // The apply may have landed with only its follow-up refresh failing:
        // re-read live state in a conclusive loop (a dropped refresh resolves
        // without landing, so keep trying until a snapshot actually lands or
        // attempts run out), and if the captured error is gone (landed/
        // cleared) the retry worked — no false error over it (mirrors Tray).
        // A LANDED snapshot with the monitor gone is a disconnect: suppress.
        let landed = false;
        for (let attempt = 0; attempt < 3; attempt += 1) {
          landed = await refreshLiveLanded(monitorId);
          if (removalSeqRef.current !== removalSeq) return;
          const now = useAppStore.getState();
          if (now.wallpaperErrors[monitorId] === undefined) return;
          if (landed && !now.monitors.some((m) => m.monitorId === monitorId)) return;
          if (landed) break;
        }
        void landed;
        toast.error(err, 'Could not set wallpaper');
      })
      .finally(() => setRetryingIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }));
  };
  const runOnce = (action: () => Promise<unknown>) => {
    if (pending || nextPendingRef.current || sharedNextPending || retryingIds.size > 0) return;
    setPending(true);
    void Promise.resolve(action()).finally(() => setPending(false));
  };
  // "Next" stays pending until the display's item actually changes (the store's
  // wallpaper://changed handling updates the item identity), not merely until
  // the enqueue call resolves — a fast ack would re-enable it before the next
  // item is on screen and invites double-advances. Title/preview are metadata:
  // a refresh that only touches them must not clear the pending state.
  const [nextPending, setNextPending] = useState(false);
  nextPendingRef.current = nextPending;
  const nextClaimRef = useRef<{ monitorId: string; token: number } | null>(null);
  const releaseNextClaim = () => {
    const claim = nextClaimRef.current;
    if (!claim) return;
    nextClaimRef.current = null;
    endPlaybackNext(claim.monitorId, claim.token);
  };
  const nextSnapshotRef = useRef<NextSnapshot | null>(null);
  const nextAttemptRef = useRef(0);
  useEffect(() => {
    const snap = nextSnapshotRef.current;
    if (!nextPending || !snap) return;
    // Clear only when the CAPTURED (click-time) drawn entry's item identity
    // changed: current routing/info is never recomputed for clearance, so a
    // routing flip or a display switch cannot clear (or strand) this flight.
    if (capturedDrawnItemId(useAppStore.getState(), snap) !== snap.itemId) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
    }
  }, [info, nextPending]);
  // Clearance for the SNAPSHOT monitor regardless of which display is
  // currently shown: switching displays after Next must not strand the
  // original claim/local pending until the failsafe (which also left the
  // newly displayed monitor's controls disabled via the shared claim).
  useEffect(() => useAppStore.subscribe((state) => {
    const snap = nextSnapshotRef.current;
    if (!nextPendingRef.current || !snap?.monitorId) return;
    const m = state.monitors.find((x) => x.monitorId === snap.monitorId);
    // Missing monitor in a landed subscription snapshot is CONCLUSIVE
    // (a disconnect — mirroring the catch path's landed+missing handling):
    // clear the pending Next now instead of stranding the footer disabled
    // until the 8s failsafe.
    if (!m) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
      return;
    }
    // Captured-routing identity: resolve the item of the entry captured at
    // click time (span-routed then, keyed by its carrier) — do NOT recompute
    // drawn routing from current state, which could switch entries mid-flight
    // and falsely clear (or strand) this clearance.
    if (capturedDrawnItemId(state, snap) !== snap.itemId) {
      nextSnapshotRef.current = null;
      setNextPending(false);
      releaseNextClaim();
    }
  }), []);
  const runNext = () => {
    if (!info.monitorId || pending || nextPending || sharedNextPending || retryingIds.size > 0) return;
    const claimToken = tryBeginPlaybackNext(info.monitorId);
    if (claimToken === null) return;
    nextClaimRef.current = { monitorId: info.monitorId, token: claimToken };
    // Snapshot identity + routing at CLAIM time (not the render-time info,
    // and never recomputed mid-flight): the drawn entry this display routes
    // to right now, its span-routing flag, and a routing epoch for it.
    const stateAtClaim = useAppStore.getState();
    const drawnAtClaim = drawnPlaybackFor(stateAtClaim, info.monitorId);
    const snap: NextSnapshot = {
      monitorId: info.monitorId,
      drawnMonitorId: drawnAtClaim.monitor?.monitorId,
      drawsSpan: drawnAtClaim.drawsSpan,
      routingEpoch: `${drawnAtClaim.monitor?.monitorId ?? ''}:${JSON.stringify(drawnAtClaim.monitor?.activeSource ?? null)}`,
      itemId: drawnAtClaim.monitor?.activeWallpaperId ?? drawnAtClaim.photo?.id ?? null,
    };
    const attempt = ++nextAttemptRef.current;
    nextSnapshotRef.current = snap;
    setNextPending(true);
    playbackNext(info.monitorId)
      .catch(async (err) => {
        // Attempt-token check: the failsafe (below) or a newer Next attempt
        // superseding this one during the awaits makes this catch stale —
        // it must neither toast over the newer attempt nor clear its state.
        if (attempt !== nextAttemptRef.current) return;
        const clearIfSnap = () => {
          if (nextSnapshotRef.current === snap) { nextSnapshotRef.current = null; setNextPending(false); releaseNextClaim(); }
        };
        // Photo rotation awaits a status refresh after the rotate itself,
        // and non-photo advances can land before the enqueue reports
        // failure: either way a failed follow-up does not mean the advance
        // didn't land. Loop refreshLive until CONCLUSIVE: a dropped
        // refresh resolves without landing (stale identity would false-
        // toast), so retry while no snapshot has landed; a landed snapshot
        // whose identity moved means the next worked (warn only), a landed
        // snapshot with the same identity is a real failure, and a landed
        // snapshot missing the monitor is a disconnect (suppress the toast).
        // Attempts exhausted without landing falls through to the error.
        for (let refreshAttempt = 0; refreshAttempt < 3; refreshAttempt += 1) {
          const landed = await refreshLiveLanded(snap.monitorId!);
          if (attempt !== nextAttemptRef.current) return;
          const fresh = useAppStore.getState();
          const freshMonitor = fresh.monitors.find((m) => m.monitorId === snap.monitorId);
          if (!freshMonitor) {
            if (landed) { clearIfSnap(); return; }
            continue;
          }
          // Captured-routing identity only (see the subscription clearance):
          // recomputing drawn routing here could switch entries mid-flight.
          if (capturedDrawnItemId(fresh, snap) !== snap.itemId) {
            console.warn('Advanced but the next-item report failed', err);
            clearIfSnap();
            return;
          }
          if (landed) break;
        }
        toast.error(err, 'Could not go to the next one');
        clearIfSnap();
      });
    // Failsafe: if the next item is identical (same title/preview/id), the change
    // detection above can never fire — don't strand the button disabled forever.
    window.setTimeout(() => {
      if (nextSnapshotRef.current === snap) {
        nextSnapshotRef.current = null; setNextPending(false); releaseNextClaim();
        // Invalidate the still-in-flight attempt's catch (token check above).
        nextAttemptRef.current += 1;
      }
    }, 8000);
  };
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const none = info.kind === 'none';
  const state = !info.monitorId ? 'No display' : none ? 'System wallpaper' : info.paused ? 'Paused' : info.autoPaused ? 'Auto-paused' : 'Playing';
  const removeWallpaper = () => {
    if (!info.monitorId || pending || nextPending || sharedNextPending || retryingIds.size > 0) return;
    removalSeqRef.current += 1;
    const monitorId = info.monitorId;
    // Removal verification baseline, captured at click time: the TARGET
    // entry's own tuple (its raw monitors_list entry in the store, NOT the
    // drawn/span entry), and whether this display was a spanned secondary
    // (drawing the evidence-derived span source) at click time. For a
    // spanned secondary the backend records 'none' on the TARGET entry
    // while the REPORTED (drawn/masked) activeSource keeps showing the
    // span source — verifying on the reported kind alone would falsely
    // claim "did not change". Their own-entry tuple landing (via
    // refreshLiveLanded, which compares the target entry's tuple) is the
    // verification evidence for that case instead.
    const stateAtRemoval = useAppStore.getState();
    const ownEntryAtRemoval = stateAtRemoval.monitors.find((m) => m.monitorId === monitorId);
    const ownTupleAtRemoval = ownEntryAtRemoval ? JSON.stringify(ownEntryAtRemoval) : null;
    const drawnAtRemoval = drawnPlaybackFor(stateAtRemoval, monitorId);
    const spannedSecondaryAtRemoval = !!drawnAtRemoval.monitor && drawnAtRemoval.monitor.monitorId !== monitorId;
    const ownTupleChangedFromRemoval = (entry: typeof ownEntryAtRemoval): boolean =>
      !!entry && ownTupleAtRemoval !== null && JSON.stringify(entry) !== ownTupleAtRemoval;
    runOnce(() => applyMonitorSource(monitorId, { kind: 'none' }).then(
      async () => {
        // Only claim the system wallpaper once this display has actually
        // landed on 'none': re-read live state (like the catch below) and
        // verify the tuple before the success toast. The check must use a
        // FRESH fetch result, not stale local state: refreshLive may reject
        // or drop its snapshot (superseded seq), leaving the store showing
        // the pre-removal source — retry once for a fresh read, and if the
        // refresh stays inconclusive suppress the "did not change" toast
        // (the apply itself resolved) instead of falsely claiming failure.
        // refreshOk means a snapshot actually LANDED (refs changed): a
        // resolved-but-dropped refresh proves nothing about the source, so
        // it must not license the "did not change" toast. Loop until the
        // source lands on 'none', a landed snapshot is conclusive, the
        // monitor disconnects (suppress — there is no display to contradict),
        // or attempts run out inconclusively (suppress: the apply resolved).
        let refreshOk = false;
        let freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
        for (let attempt = 0; attempt < 3 && freshMonitor?.activeSource.kind !== 'none'; attempt += 1) {
          if (!freshMonitor) break;
          refreshOk = await refreshLiveLanded(monitorId);
          freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
          if (refreshOk) break;
        }
        // Verify via the TARGET entry's own activeSource (the raw
        // monitors_list entry for the selected monitor, looked up by id
        // above — not the drawn/span entry). For a spanned secondary the
        // reported (drawn) kind stays the span source's even though the
        // backend recorded 'none' on the target entry, so a landed
        // own-entry tuple change (refreshOk from refreshLiveLanded against
        // the own-entry tuple, or a tuple change since click time) is the
        // conclusive landing evidence there instead of the kind check.
        if (freshMonitor?.activeSource.kind === 'none'
          || (spannedSecondaryAtRemoval && freshMonitor && (refreshOk || ownTupleChangedFromRemoval(freshMonitor)))) {
          toast.success(`${info.monitorName ?? 'This display'} now shows the system wallpaper`);
        } else if (freshMonitor && refreshOk) {
          toast.error(new Error(`${info.monitorName ?? 'This display'} did not change`), 'Could not remove the wallpaper');
        }
      },
      async (err) => {
        // The removal may have landed with only its follow-up refresh
        // failing: re-read live state in the same conclusive loop as the
        // success path — until a snapshot lands (then 'none' = worked, a
        // missing monitor = disconnect suppress, still-present source =
        // real failure) or attempts run out on dropped refreshes.
        for (let attempt = 0; attempt < 3; attempt += 1) {
          const landed = await refreshLiveLanded(monitorId);
          const freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
          if (freshMonitor?.activeSource.kind === 'none') return;
          // Spanned secondary: the drawn/reported kind stays the span
          // source's while the backend records 'none' on the target entry —
          // a landed own-entry tuple change proves the removal landed.
          if (spannedSecondaryAtRemoval && ownTupleChangedFromRemoval(freshMonitor)) return;
          if (landed && !freshMonitor) return;
          if (landed) break;
        }
        toast.error(err, 'Could not remove the wallpaper');
      },
    ));
  };
  const nextLabel = info.kind === 'playlist' ? 'Next in playlist' : 'Next photo';
  // Disabling the footer while pending drops the focused action's focus to
  // <body>: remember which action held it (focus or click) and restore it
  // on re-enable, but only when focus was actually lost to <body>.
  const footerRef = useRef<HTMLElement>(null);
  const hadFocusActionRef = useRef<string | null>(null);
  const programmaticRefocusRef = useRef(false);
  const prevBusyRef = useRef(false);
  // Focus leaving the footer for a real outside control ends the remembered
  // action immediately, instead of leaving it stale until the next busy
  // settle could steal focus back. A WKWebView outside click on a
  // non-focusable element fires no focusin elsewhere — focus just drops
  // to <body> (focusout with no relatedTarget) — so clear on that too,
  // except for our own programmatic disable-blur, which the busy state
  // (and the away-press record below) distinguish from a user click-away.
  const pointerAwayRef = useRef(false);
  const busyRef = useRef(false);
  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (target instanceof Node && footerRef.current && footerRef.current.contains(target)) {
        pointerAwayRef.current = false;
        return;
      }
      if (target instanceof Node && footerRef.current && !footerRef.current.contains(target)) {
        hadFocusActionRef.current = null;
      }
    };
    const onPointerDown = (event: Event) => {
      const target = event.target;
      pointerAwayRef.current = !!(target instanceof Node && footerRef.current && !footerRef.current.contains(target));
    };
    // No pointerup clear: an away-press is consumed at the busy settle below
    // (if the user clicked away during the flight, the settle must not steal
    // focus back). Clearing on pointerup would lose exactly that record when
    // focus was already on <body> (no focusout to consume it against).
    const onFocusOut = (event: FocusEvent) => {
      const target = event.target;
      if (!(target instanceof Node) || !footerRef.current?.contains(target)) return;
      const next = event.relatedTarget as Node | null;
      if (next) {
        if (!footerRef.current.contains(next)) hadFocusActionRef.current = null;
      } else if (pointerAwayRef.current || !busyRef.current) {
        // Lost to <body>: a user click-away (away press, or idle — our own
        // disable-blur only happens while busy) ends the remembered action.
        hadFocusActionRef.current = null;
      }
    };
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('focusout', onFocusOut);
    document.addEventListener('pointerdown', onPointerDown, true);
    return () => {
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('focusout', onFocusOut);
      document.removeEventListener('pointerdown', onPointerDown, true);
    };
  }, []);
  const busy = pending || nextPending || sharedNextPending || retryingIds.size > 0;
  busyRef.current = busy;
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = busy;
    // A new busy cycle starts here: an away-press recorded before it (or
    // never consumed by a previous cycle) must not block this cycle's
    // recovery. Away-presses during the flight register after this point.
    if (!wasBusy && busy) pointerAwayRef.current = false;
    const action = hadFocusActionRef.current;
    if (!action) {
      // Consume a stale away-press on settle so it cannot poison a later
      // cycle whose action never had focus recorded.
      if (wasBusy && !busy) pointerAwayRef.current = false;
      return;
    }
    const activeEl = document.activeElement;
    if (activeEl !== document.body) {
      // Focus is on a real control (the action itself, or wherever the user
      // deliberately put it): never steal it back.
      hadFocusActionRef.current = null;
      pointerAwayRef.current = false;
      return;
    }
    if (!wasBusy || busy) return;
    hadFocusActionRef.current = null;
    // Consume an away-press registered during the flight: the user clicked
    // away (possibly on a non-focusable element, which only drops focus to
    // <body>), so the settle must not steal focus back to the footer.
    if (pointerAwayRef.current) { pointerAwayRef.current = false; return; }
    const target = footerRef.current?.querySelector<HTMLElement>(`[data-playback-action="${action}"]:not(:disabled)`);
    if (!target) {
      // All actions disabled (e.g. no monitors): land on the now-playing
      // heading (tabIndex -1) rather than stranding focus on <body>.
      footerRef.current?.querySelector<HTMLElement>('.now-playing-title')?.focus();
    }
    if (target) {
      // Tag this restore so its own focus event does not re-set the stale action.
      programmaticRefocusRef.current = true;
      target.focus();
      programmaticRefocusRef.current = false;
    }
  }, [busy, info.monitorId]);
  const captureAction = (event: React.SyntheticEvent) => {
    if (programmaticRefocusRef.current) return;
    const action = (event.target as HTMLElement).closest?.<HTMLElement>('[data-playback-action]')?.dataset.playbackAction;
    if (action) hadFocusActionRef.current = action;
  };
  return (
    <>
      <LoadErrors retryingIds={retryingIds} actionsDisabled={pending} onRetry={retryLoadError} />
      <footer ref={footerRef} className="playback-bar" onFocusCapture={captureAction} onClickCapture={captureAction}>
        <div className="now-playing-image"><Thumb src={info.preview} alt={info.title} height={36} /></div>
        <div className="now-playing-copy">
          <div className="now-playing-title" tabIndex={-1}>{info.title}</div>
          <div className="now-playing-meta">
            {state}{info.monitorName ? ` on ${info.monitorName}` : ''}{info.playlistName ? ` · Playlist: ${info.playlistName}` : ''}
          </div>
        </div>
        {!info.canRotate && <span className="playback-hint" id="next-photo-hint">Next is for photos and playlists.</span>}
        <button type="button" className="button playback-control" data-playback-action="remove" disabled={!info.monitorId || none || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-busy={busy}
          title="Stop TruongPaper on this display and show the system wallpaper"
          onClick={removeWallpaper}>
          <MonitorOff size={14} />No wallpaper
        </button>
        <button type="button" className="button playback-control" data-playback-action="pause" disabled={!info.monitorId || none || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-busy={busy}
          title={info.paused ? 'Resume playback on this display' : 'Pause playback on this display'}
          onClick={() => { if (info.monitorId) runOnce(() => setPlaybackPaused(!info.paused, info.monitorId).catch((err) => toast.error(err, 'Could not change playback'))); }}>
          {info.paused ? <Play size={14} /> : <Pause size={14} />}{info.paused ? 'Resume' : 'Pause'}
        </button>
        <button type="button" className="button playback-control" data-playback-action="next" disabled={!info.canRotate || !info.monitorId || pending || nextPending || sharedNextPending || retryingIds.size > 0}
          aria-describedby={info.canRotate ? undefined : 'next-photo-hint'}
          aria-busy={pending || nextPending || sharedNextPending || retryingIds.size > 0}
          onClick={runNext}>
          {nextLabel}<SkipForward size={14} />
        </button>
      </footer>
    </>
  );
};
