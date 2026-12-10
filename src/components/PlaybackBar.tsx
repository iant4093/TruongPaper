import React, { useEffect, useRef, useState } from 'react';
import { MonitorOff, Pause, Play, SkipForward } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { photoAlbumTitle, photoPreviewSrc, wallpaperPreviewSrc } from '../lib/format';
import { LoadErrorCard } from './LoadErrorCard';
import { Thumb } from './ui';

/** Everything the bar shows, derived to primitives so unrelated store updates do not re-render it. */
function usePlaybackInfo() {
  return useAppStore(useShallow((s) => {
    const monitor = s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    const { wallpaper, photo } = currentWallpaperForMonitor(monitor, s.wallpapers, s.photoStatus);
    const policy = monitor ? s.policyStateByMonitor[monitor.monitorId] : undefined;
    const autoPaused = s.systemPowerReasons.length > 0 || (!!monitor && !!policy && policy !== 'playing');
    return {
      monitorId: monitor?.monitorId,
      monitorName: monitor?.name,
      paused: monitor?.userPaused ?? false,
      autoPaused,
      kind: monitor?.activeSource.kind,
      activeWallpaperId: monitor?.activeWallpaperId ?? null,
      // Item identity (not title/preview metadata): what "next" actually
      // changes. The monitor's own activeWallpaperId is the identity the
      // backend reports — a library lookup miss must not fall through to a
      // photo id (or null) and misdetect the change.
      itemId: monitor?.activeWallpaperId ?? photo?.id ?? null,
      canRotate: monitor?.activeSource.kind === 'photo_api' || monitor?.activeSource.kind === 'playlist',
      playlistName: monitor?.activeSource.kind === 'playlist'
        ? s.playlists.find((p) => monitor.activeSource.kind === 'playlist' && p.playlistId === monitor.activeSource.playlistId)?.name
        : undefined,
      title: monitor?.activeSource.kind === 'none' ? 'No wallpaper'
        : wallpaper?.title ?? (photo ? photoAlbumTitle(photo, s.photoStatus?.albumTitles) : 'No wallpaper selected'),
      preview: wallpaperPreviewSrc(wallpaper) ?? photoPreviewSrc(photo),
    };
  }));
}

const LoadErrors: React.FC<{
  retryingIds: ReadonlySet<string>;
  actionsDisabled: boolean;
  onRetry: (monitorId: string) => void;
}> = ({ retryingIds, actionsDisabled, onRetry }) => {
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const dismiss = useAppStore((s) => s.dismissWallpaperError);
  const liveIds = new Set(monitors.map((m) => m.monitorId));
  return <>
    {Object.entries(wallpaperErrors).filter(([monitorId]) => liveIds.has(monitorId)).map(([monitorId, failure]) => (
      <LoadErrorCard key={monitorId}
        title={wallpapers.find((w) => w.wallpaperId === failure.wallpaperId)?.title ?? 'Wallpaper'}
        message={failure.message}
        monitorName={monitors.length > 1 ? monitors.find((m) => m.monitorId === monitorId)?.name : undefined}
        retrying={retryingIds.has(monitorId)}
        actionsDisabled={actionsDisabled}
        onRetry={() => onRetry(monitorId)} onDismiss={() => dismiss(monitorId)} />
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
  const retryLoadError = (monitorId: string) => {
    if (retryingIds.has(monitorId) || pending || nextPendingRef.current) return;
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
        // re-read live state once, and if the captured error is gone (landed/
        // cleared) the retry worked — no false error over it (mirrors Tray).
        try { await useAppStore.getState().refreshLive(); } catch { /* fall through to the live check */ }
        if (removalSeqRef.current !== removalSeq) return;
        if (useAppStore.getState().wallpaperErrors[monitorId] === undefined) return;
        toast.error(err, 'Could not set wallpaper');
      })
      .finally(() => setRetryingIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }));
  };
  const runOnce = (action: () => Promise<unknown>) => {
    if (pending || nextPendingRef.current || retryingIds.size > 0) return;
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
  const nextSnapshotRef = useRef<{ monitorId?: string; itemId: string | null } | null>(null);
  const nextAttemptRef = useRef(0);
  useEffect(() => {
    const snap = nextSnapshotRef.current;
    if (!nextPending || !snap) return;
    // Clear only when the SAME monitor's item identity changed: a snapshot diff
    // caused by switching displays must not clear the pending state for the
    // original one.
    if (info.monitorId === snap.monitorId && info.itemId !== snap.itemId) {
      nextSnapshotRef.current = null;
      setNextPending(false);
    }
  }, [info, nextPending]);
  const runNext = () => {
    if (!info.monitorId || pending || nextPending || retryingIds.size > 0) return;
    const snap = { monitorId: info.monitorId, itemId: info.itemId };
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
          if (nextSnapshotRef.current === snap) { nextSnapshotRef.current = null; setNextPending(false); }
        };
        // Photo rotation awaits a status refresh after the rotate itself:
        // that refresh failing does not mean the photo didn't advance.
        // Re-read live state once; if the item identity moved, the next
        // worked — log the refresh failure instead of toasting a false
        // "could not go to the next one" over a successful advance.
        try { await useAppStore.getState().refreshLive(); } catch { /* fall through to the identity check */ }
        if (attempt !== nextAttemptRef.current) return;
        // Non-photo advances (playlist Next) can likewise land before the
        // enqueue reports failure: re-read live state and, if the item
        // identity moved, the next worked — no false error toast over it.
        const fresh = useAppStore.getState();
        const freshMonitor = fresh.monitors.find((m) => m.monitorId === snap.monitorId);
        const freshItem = freshMonitor?.activeWallpaperId
          ?? currentWallpaperForMonitor(freshMonitor, fresh.wallpapers, fresh.photoStatus).photo?.id ?? null;
        if (freshMonitor && freshItem !== snap.itemId) {
          console.warn('Advanced but the next-item report failed', err);
          clearIfSnap();
          return;
        }
        toast.error(err, 'Could not go to the next one');
        clearIfSnap();
      });
    // Failsafe: if the next item is identical (same title/preview/id), the change
    // detection above can never fire — don't strand the button disabled forever.
    window.setTimeout(() => {
      if (nextSnapshotRef.current === snap) {
        nextSnapshotRef.current = null; setNextPending(false);
        // Invalidate the still-in-flight attempt's catch (token check above).
        nextAttemptRef.current += 1;
      }
    }, 8000);
  };
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const none = info.kind === 'none';
  const state = !info.monitorId ? 'No display' : none ? 'System wallpaper' : info.paused ? 'Paused' : info.autoPaused ? 'Auto-paused' : 'Playing';
  const removeWallpaper = () => {
    if (!info.monitorId || pending || nextPending || retryingIds.size > 0) return;
    removalSeqRef.current += 1;
    const monitorId = info.monitorId;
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
        let refreshOk = false;
        let freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
        for (let attempt = 0; attempt < 2 && freshMonitor?.activeSource.kind !== 'none'; attempt += 1) {
          try { await useAppStore.getState().refreshLive(); refreshOk = true; }
          catch { /* inconclusive: retry once, then suppress */ }
          freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
        }
        if (freshMonitor?.activeSource.kind === 'none') {
          toast.success(`${info.monitorName ?? 'This display'} now shows the system wallpaper`);
        } else if (refreshOk) {
          toast.error(new Error(`${info.monitorName ?? 'This display'} did not change`), 'Could not remove the wallpaper');
        }
      },
      async (err) => {
        // The removal may have landed with only its follow-up refresh
        // failing: re-read live state once; if this display is now on the
        // system wallpaper, the removal worked — no false error (mirrors Tray).
        try { await useAppStore.getState().refreshLive(); } catch { /* fall through to the live check */ }
        const freshMonitor = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId);
        if (freshMonitor?.activeSource.kind === 'none') return;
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
  const busy = pending || nextPending || retryingIds.size > 0;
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
      <LoadErrors retryingIds={retryingIds} actionsDisabled={pending || nextPending} onRetry={retryLoadError} />
      <footer ref={footerRef} className="playback-bar" onFocusCapture={captureAction} onClickCapture={captureAction}>
        <div className="now-playing-image"><Thumb src={info.preview} alt={info.title} height={36} /></div>
        <div className="now-playing-copy">
          <div className="now-playing-title" tabIndex={-1}>{info.title}</div>
          <div className="now-playing-meta">
            {state}{info.monitorName ? ` on ${info.monitorName}` : ''}{info.playlistName ? ` · Playlist: ${info.playlistName}` : ''}
          </div>
        </div>
        {!info.canRotate && <span className="playback-hint" id="next-photo-hint">Next is for photos and playlists.</span>}
        <button type="button" className="button playback-control" data-playback-action="remove" disabled={!info.monitorId || none || pending || nextPending || retryingIds.size > 0}
          title="Stop TruongPaper on this display and show the system wallpaper"
          onClick={removeWallpaper}>
          <MonitorOff size={14} />No wallpaper
        </button>
        <button type="button" className="button playback-control" data-playback-action="pause" disabled={!info.monitorId || none || pending || nextPending || retryingIds.size > 0}
          aria-busy={pending || nextPending}
          title={info.paused ? 'Resume playback on this display' : 'Pause playback on this display'}
          onClick={() => { if (info.monitorId) runOnce(() => setPlaybackPaused(!info.paused, info.monitorId).catch((err) => toast.error(err, 'Could not change playback'))); }}>
          {info.paused ? <Play size={14} /> : <Pause size={14} />}{info.paused ? 'Resume' : 'Pause'}
        </button>
        <button type="button" className="button playback-control" data-playback-action="next" disabled={!info.canRotate || !info.monitorId || pending || nextPending || retryingIds.size > 0}
          aria-describedby={info.canRotate ? undefined : 'next-photo-hint'}
          aria-busy={pending || nextPending || retryingIds.size > 0}
          onClick={runNext}>
          {nextLabel}<SkipForward size={14} />
        </button>
      </footer>
    </>
  );
};
